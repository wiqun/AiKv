//! 命令统一分发器 (`Dispatcher`): 鉴权, 路由校验, 两级写锁, `CommandEngine`/`ScriptRuntime` 派发与指标采集.

use std::sync::Arc;
use std::time::Instant;

use bytes::{Bytes, BytesMut};
use tokio::sync::watch;

use crate::common::{
    AiKvConfig, CommandCategory, CommandFlags, CommandMeta, Error, Result, ServerMetrics,
    check_arity, extract_keys, lookup_bytes,
};
use crate::engine::{CommandEngine, extract_atom_exec_keys};
use crate::protocol::{RespValue, encode};
use crate::pubsub::{PubSubHub, SubscriberId};
use crate::script::ScriptRuntime;
use crate::server::ServerRuntimeInfo;
use crate::server::admin::{ConnMeta, dispatch_admin};
use crate::server::backend::{BatchItem, ExecutionBackend, has_single_first_key};
use crate::server::script_batch::ScriptPipelineItem;
use crate::server::slowlog::SlowLog;
use crate::server::worker::StorageWorkerPool;

pub(crate) enum DispatchOutcome {
    Reply(RespValue),
    ReplyMany(Vec<RespValue>),
    Close(RespValue),
}

/// 服务端只读共享上下文: 由 `Dispatcher`, `admin` 与 `info` 直接借用, 消除逐层参数搬运.
pub(crate) struct ServerContext {
    pub(crate) config: Arc<AiKvConfig>,
    pub(crate) engine: Arc<CommandEngine>,
    pub(crate) scripts: Arc<ScriptRuntime>,
    pub(crate) backend: ExecutionBackend,
    pub(crate) io_pool: Arc<StorageWorkerPool>,
    pub(crate) pubsub: Arc<PubSubHub>,
    pub(crate) metrics: Arc<ServerMetrics>,
    pub(crate) runtime: Arc<ServerRuntimeInfo>,
    pub(crate) slowlog: Arc<SlowLog>,
    pub(crate) shutdown_tx: watch::Sender<bool>,
}

pub(crate) struct Dispatcher {
    ctx: Arc<ServerContext>,
}

impl Dispatcher {
    pub(crate) fn new(ctx: ServerContext) -> Arc<Self> {
        Arc::new(Self { ctx: Arc::new(ctx) })
    }

    #[inline]
    pub(crate) fn ctx(&self) -> &ServerContext {
        &self.ctx
    }

    #[inline]
    pub(crate) fn context(&self) -> &Arc<ServerContext> {
        &self.ctx
    }
    pub(crate) async fn dispatch(
        &self,
        conn: &mut ConnMeta,
        raw_cmd: Bytes,
        args: Vec<Bytes>,
    ) -> DispatchOutcome {
        let started = Instant::now();
        let meta = lookup_bytes(&raw_cmd);
        let cmd_id = meta.map(|m| m.id);
        match self
            .dispatch_inner(conn, raw_cmd, meta, args, started)
            .await
        {
            Ok(outcome) => outcome,
            Err(err) => {
                let msg = err.to_resp_error();
                self.record_err_metrics(
                    cmd_id,
                    &msg,
                    started.elapsed().as_micros() as u64,
                    conn.peer_addr.as_deref().unwrap_or(""),
                );
                self.record_route_err_metrics(&err);
                DispatchOutcome::Reply(RespValue::Error(msg))
            }
        }
    }

    async fn dispatch_inner(
        &self,
        conn: &mut ConnMeta,
        raw_cmd: Bytes,
        meta: Option<&'static CommandMeta>,
        args: Vec<Bytes>,
        started: Instant,
    ) -> Result<DispatchOutcome> {
        let Some(meta) = meta else {
            return Err(Error::UnknownCommand(
                String::from_utf8_lossy(&raw_cmd).into_owned(),
            ));
        };
        if !conn.authenticated && !matches!(meta.name, "AUTH" | "HELLO" | "QUIT") {
            return Err(Error::NoAuth);
        }
        if !conn.subscribed_channels.is_empty() {
            return self.dispatch_pubsub_mode(conn, meta, &args);
        }
        check_arity(meta, args.len() + 1)?;
        let asking = std::mem::take(&mut conn.asking);
        if meta.name == "ASKING" {
            conn.asking = asking;
        }
        self.route_by_category(conn, meta, args, asking, started)
            .await
    }

    fn dispatch_pubsub_mode(
        &self,
        conn: &mut ConnMeta,
        meta: &'static CommandMeta,
        args: &[Bytes],
    ) -> Result<DispatchOutcome> {
        match meta.name {
            "SUBSCRIBE" => Ok(DispatchOutcome::ReplyMany(
                self.handle_subscribe(conn, args),
            )),
            "UNSUBSCRIBE" => Ok(DispatchOutcome::ReplyMany(
                self.handle_unsubscribe(conn, args),
            )),
            "PING" => {
                let payload = args.first().cloned().unwrap_or_default();
                Ok(DispatchOutcome::Reply(RespValue::Push(vec![
                    RespValue::BulkString(Some(Bytes::from_static(b"pong"))),
                    RespValue::BulkString(Some(payload)),
                ])))
            }
            "QUIT" => Ok(DispatchOutcome::Close(RespValue::SimpleString("OK".into()))),
            _ => Err(Error::Command(format!(
                "Can't execute '{}': only SUBSCRIBE / UNSUBSCRIBE / PING / QUIT are allowed in this context",
                meta.name.to_ascii_lowercase()
            ))),
        }
    }

    async fn route_by_category(
        &self,
        conn: &mut ConnMeta,
        meta: &'static CommandMeta,
        args: Vec<Bytes>,
        asking: bool,
        started: Instant,
    ) -> Result<DispatchOutcome> {
        match meta.category {
            CommandCategory::Server if meta.is_engine_server_cmd() => {
                self.exec_data_cmd(conn, meta, args, asking, started).await
            }
            CommandCategory::Server | CommandCategory::Cluster => {
                let (resp, close) = dispatch_admin(&self.ctx, conn, meta.name, &args).await?;
                let slow_args =
                    (!matches!(meta.name, "AUTH" | "SLOWLOG")).then_some(args.as_slice());
                self.record_outcome(conn, meta, slow_args, &resp, started);
                Ok(if close {
                    DispatchOutcome::Close(resp)
                } else {
                    DispatchOutcome::Reply(resp)
                })
            }
            CommandCategory::PubSub => self.exec_pubsub_cmd(conn, meta, &args, started),
            CommandCategory::Script => {
                self.exec_script_cmd(conn, meta, args, asking, started)
                    .await
            }
            CommandCategory::Transaction => {
                self.exec_atom_cmd(conn, meta, args, asking, started).await
            }
            _ => self.exec_data_cmd(conn, meta, args, asking, started).await,
        }
    }

    fn exec_pubsub_cmd(
        &self,
        conn: &mut ConnMeta,
        meta: &'static CommandMeta,
        args: &[Bytes],
        started: Instant,
    ) -> Result<DispatchOutcome> {
        let out = match meta.name {
            "PUBLISH" => {
                let cnt = self.ctx.backend.publish_message(&args[0], &args[1]);
                self.ctx.metrics.record_pubsub_published();
                DispatchOutcome::Reply(RespValue::Integer(cnt as i64))
            }
            "SUBSCRIBE" => DispatchOutcome::ReplyMany(self.handle_subscribe(conn, args)),
            "UNSUBSCRIBE" => DispatchOutcome::ReplyMany(self.handle_unsubscribe(conn, args)),
            _ => return Err(Error::UnknownCommand(meta.name.to_string())),
        };
        self.ctx
            .metrics
            .record_command(meta.id, started.elapsed().as_micros() as u64, false);
        Ok(out)
    }

    fn handle_subscribe(&self, conn: &mut ConnMeta, channels: &[Bytes]) -> Vec<RespValue> {
        let Some(id) = conn.subscriber_id else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(channels.len());
        for ch in channels {
            conn.subscribed_channels.insert(ch.clone());
            let total = self.ctx.pubsub.subscribe(id, std::slice::from_ref(ch));
            out.push(pubsub_ack("subscribe", Some(ch.clone()), total));
        }
        out
    }

    fn handle_unsubscribe(&self, conn: &mut ConnMeta, channels: &[Bytes]) -> Vec<RespValue> {
        let Some(id) = conn.subscriber_id else {
            return Vec::new();
        };
        let targets: Vec<Bytes> = if channels.is_empty() {
            conn.subscribed_channels.iter().cloned().collect()
        } else {
            channels.to_vec()
        };
        if targets.is_empty() {
            let total = self.ctx.pubsub.unsubscribe(id, &[]);
            return vec![pubsub_ack("unsubscribe", None, total)];
        }
        let mut out = Vec::with_capacity(targets.len());
        for ch in targets {
            conn.subscribed_channels.remove(&ch);
            let total = self.ctx.pubsub.unsubscribe(id, std::slice::from_ref(&ch));
            out.push(pubsub_ack("unsubscribe", Some(ch), total));
        }
        out
    }

    async fn exec_script_cmd(
        &self,
        conn: &ConnMeta,
        meta: &'static CommandMeta,
        args: Vec<Bytes>,
        asking: bool,
        started: Instant,
    ) -> Result<DispatchOutcome> {
        if meta.name == "SCRIPT" {
            let sr = Arc::clone(&self.ctx.scripts);
            let resp = self
                .ctx
                .io_pool
                .run(move || sr.dispatch_script_command(&args))
                .await??;
            self.record_outcome(conn, meta, None, &resp, started);
            return Ok(DispatchOutcome::Reply(resp));
        }
        let (keys, argv) = crate::script::parse_eval_args(&args)?;
        let ro = meta.name.ends_with("_RO");
        let resp = self
            .ctx
            .backend
            .execute_script_eval(
                &self.ctx.scripts,
                meta.name,
                &args[0],
                keys,
                argv,
                ro,
                asking,
                conn.readonly,
            )
            .await?;
        let slow_args = self.ctx.slowlog.is_enabled().then_some(args.as_slice());
        self.record_outcome(conn, meta, slow_args, &resp, started);
        Ok(DispatchOutcome::Reply(resp))
    }

    async fn exec_atom_cmd(
        &self,
        conn: &ConnMeta,
        meta: &'static CommandMeta,
        args: Vec<Bytes>,
        asking: bool,
        started: Instant,
    ) -> Result<DispatchOutcome> {
        let slow_args = self.ctx.slowlog.is_enabled().then(|| args.clone());
        let keys = extract_atom_exec_keys(&args[0])?;
        let resp = self
            .ctx
            .backend
            .execute_atom_cmd(meta, args, &keys, asking, conn.readonly)
            .await?;
        self.record_outcome(conn, meta, slow_args.as_deref(), &resp, started);
        Ok(DispatchOutcome::Reply(resp))
    }

    async fn exec_data_cmd(
        &self,
        conn: &ConnMeta,
        meta: &'static CommandMeta,
        args: Vec<Bytes>,
        asking: bool,
        started: Instant,
    ) -> Result<DispatchOutcome> {
        let resp = self
            .ctx
            .backend
            .execute_data_cmd(meta, &args, asking, conn.readonly)
            .await?;
        let slow_args = self.ctx.slowlog.is_enabled().then_some(args.as_slice());
        self.record_outcome(conn, meta, slow_args, &resp, started);
        Ok(DispatchOutcome::Reply(resp))
    }

    pub(crate) fn unregister_pubsub(&self, id: SubscriberId) {
        self.ctx.pubsub.unregister_subscriber(id);
    }

    fn record_route_err_metrics(&self, err: &Error) {
        match err {
            Error::CrossSlot => self.ctx.metrics.record_cross_slot_reject(),
            Error::Moved { .. } => self.ctx.metrics.record_redirect_moved(),
            Error::Ask { .. } => self.ctx.metrics.record_redirect_ask(),
            _ => {}
        }
    }

    fn record_err_metrics(
        &self,
        cmd_id: Option<u16>,
        msg: &str,
        elapsed_us: u64,
        client_addr: &str,
    ) {
        let kind = crate::common::ErrorStatKind::from_resp_error(msg);
        self.ctx.metrics.record_error_kind(kind);
        let cmd_name = cmd_id
            .and_then(|id| crate::common::all_commands().get(id as usize))
            .map_or("unknown", |m| m.name);
        self.ctx
            .slowlog
            .maybe_log_error(kind.as_str(), cmd_name, msg, client_addr);
        if let Some(id) = cmd_id {
            self.ctx.metrics.record_command(id, elapsed_us, true);
        }
    }

    fn record_resp_metrics(
        &self,
        cmd_id: u16,
        resp: &RespValue,
        elapsed_us: u64,
        client_addr: &str,
    ) {
        let failed = if let RespValue::Error(msg) = resp {
            let kind = crate::common::ErrorStatKind::from_resp_error(msg);
            self.ctx.metrics.record_error_kind(kind);
            let cmd_name = crate::common::all_commands()
                .get(cmd_id as usize)
                .map_or("unknown", |m| m.name);
            self.ctx
                .slowlog
                .maybe_log_error(kind.as_str(), cmd_name, msg, client_addr);
            true
        } else {
            false
        };
        self.ctx.metrics.record_command(cmd_id, elapsed_us, failed);
    }

    fn record_outcome(
        &self,
        conn: &ConnMeta,
        meta: &'static CommandMeta,
        slow_args: Option<&[Bytes]>,
        resp: &RespValue,
        started: Instant,
    ) {
        let elapsed_us = started.elapsed().as_micros() as u64;
        let client_addr = conn.peer_addr.as_deref().unwrap_or("");
        self.record_resp_metrics(meta.id, resp, elapsed_us, client_addr);
        if let Some(args) = slow_args {
            self.ctx.slowlog.maybe_record(
                meta.name,
                args,
                elapsed_us,
                conn.peer_addr.as_deref().unwrap_or(""),
                conn.name.as_deref(),
            );
        }
    }

    pub(crate) async fn dispatch_pipeline(
        &self,
        conn: &mut ConnMeta,
        frames: Vec<(Bytes, Vec<Bytes>)>,
        write_buf: &mut BytesMut,
    ) -> bool {
        if !self.ctx.backend.supports_pipeline_batch()
            || !conn.authenticated
            || !conn.subscribed_channels.is_empty()
        {
            for (cmd, args) in frames {
                if !self.dispatch_and_encode(conn, cmd, args, write_buf).await {
                    return false;
                }
            }
            return true;
        }
        let mut pending: Vec<BatchItem> = Vec::with_capacity(frames.len());
        let mut pending_scripts: Vec<ScriptPipelineItem> = Vec::new();
        let mut has_write = false;
        for (cmd, args) in frames {
            if !conn.asking
                && let Some((meta, is_write)) = try_batch_meta(&cmd, &args)
            {
                self.flush_script_pipeline_run(conn, &mut pending_scripts, write_buf)
                    .await;
                has_write |= is_write;
                pending.push((meta, args));
                continue;
            }
            if !conn.asking
                && let Some(meta) = try_script_batch_meta(&cmd, &args)
            {
                self.flush_pipeline_run(conn, &mut pending, &mut has_write, write_buf)
                    .await;
                pending_scripts.push(ScriptPipelineItem { meta, args });
                continue;
            }
            self.flush_pipeline_run(conn, &mut pending, &mut has_write, write_buf)
                .await;
            self.flush_script_pipeline_run(conn, &mut pending_scripts, write_buf)
                .await;
            if !self.dispatch_and_encode(conn, cmd, args, write_buf).await {
                return false;
            }
        }
        self.flush_pipeline_run(conn, &mut pending, &mut has_write, write_buf)
            .await;
        self.flush_script_pipeline_run(conn, &mut pending_scripts, write_buf)
            .await;
        true
    }

    async fn dispatch_and_encode(
        &self,
        conn: &mut ConnMeta,
        cmd: Bytes,
        args: Vec<Bytes>,
        write_buf: &mut BytesMut,
    ) -> bool {
        match self.dispatch(conn, cmd, args).await {
            DispatchOutcome::Reply(resp) => {
                encode(&resp, conn.protocol, write_buf);
                true
            }
            DispatchOutcome::ReplyMany(list) => {
                for item in &list {
                    encode(item, conn.protocol, write_buf);
                }
                true
            }
            DispatchOutcome::Close(resp) => {
                encode(&resp, conn.protocol, write_buf);
                false
            }
        }
    }

    async fn flush_pipeline_run(
        &self,
        conn: &ConnMeta,
        pending: &mut Vec<BatchItem>,
        has_write: &mut bool,
        write_buf: &mut BytesMut,
    ) {
        if pending.is_empty() {
            return;
        }
        let was_write = std::mem::replace(has_write, false);
        if pending.len() == 1
            && let Some((meta, args)) = pending.pop()
        {
            let started = Instant::now();
            let cmd_id = meta.id;
            let outcome = self.exec_data_cmd(conn, meta, args, false, started).await;
            self.encode_single_result(outcome, cmd_id, started, conn.protocol, write_buf);
            return;
        }
        let items = std::mem::take(pending);
        let cmd_ids: Vec<u16> = items.iter().map(|(m, _)| m.id).collect();
        let started = Instant::now();
        let batch_res = self
            .ctx
            .backend
            .execute_pipeline_batch(items, was_write, conn.readonly)
            .await;
        let elapsed_us = started.elapsed().as_micros() as u64;
        self.encode_batch_results(batch_res, &cmd_ids, elapsed_us, conn.protocol, write_buf);
    }

    async fn flush_script_pipeline_run(
        &self,
        conn: &ConnMeta,
        pending: &mut Vec<ScriptPipelineItem>,
        write_buf: &mut BytesMut,
    ) {
        if pending.is_empty() {
            return;
        }
        if pending.len() == 1
            && let Some(item) = pending.pop()
        {
            let started = Instant::now();
            let cmd_id = item.meta.id;
            let outcome = self
                .exec_script_cmd(conn, item.meta, item.args, false, started)
                .await;
            self.encode_single_result(outcome, cmd_id, started, conn.protocol, write_buf);
            return;
        }
        let items = std::mem::take(pending);
        let cmd_ids: Vec<u16> = items.iter().map(|i| i.meta.id).collect();
        let started = Instant::now();
        let batch_res = self
            .ctx
            .backend
            .execute_script_pipeline(&self.ctx.scripts, items, conn.readonly)
            .await;
        let elapsed_us = started.elapsed().as_micros() as u64;
        self.encode_batch_results(batch_res, &cmd_ids, elapsed_us, conn.protocol, write_buf);
    }

    fn encode_single_result(
        &self,
        res: Result<DispatchOutcome>,
        cmd_id: u16,
        started: Instant,
        ver: crate::protocol::ProtocolVersion,
        write_buf: &mut BytesMut,
    ) {
        match res {
            Ok(DispatchOutcome::Reply(resp)) => encode(&resp, ver, write_buf),
            Ok(DispatchOutcome::ReplyMany(list)) => {
                for item in &list {
                    encode(item, ver, write_buf);
                }
            }
            Ok(DispatchOutcome::Close(resp)) => encode(&resp, ver, write_buf),
            Err(err) => {
                let msg = err.to_resp_error();
                self.record_err_metrics(
                    Some(cmd_id),
                    &msg,
                    started.elapsed().as_micros() as u64,
                    "",
                );
                self.record_route_err_metrics(&err);
                encode(&RespValue::Error(msg), ver, write_buf);
            }
        }
    }

    fn encode_batch_results(
        &self,
        batch_res: Result<Vec<Result<RespValue>>>,
        cmd_ids: &[u16],
        total_us: u64,
        ver: crate::protocol::ProtocolVersion,
        write_buf: &mut BytesMut,
    ) {
        let per_cmd_us = total_us / (cmd_ids.len().max(1) as u64);
        match batch_res {
            Ok(results) => {
                for (res, &cmd_id) in results.into_iter().zip(cmd_ids) {
                    match res {
                        Ok(resp) => {
                            self.record_resp_metrics(cmd_id, &resp, per_cmd_us, "");
                            encode(&resp, ver, write_buf);
                        }
                        Err(err) => {
                            let msg = err.to_resp_error();
                            self.record_err_metrics(Some(cmd_id), &msg, per_cmd_us, "");
                            self.record_route_err_metrics(&err);
                            encode(&RespValue::Error(msg), ver, write_buf);
                        }
                    }
                }
            }
            Err(err) => {
                let msg = err.to_resp_error();
                let resp = RespValue::Error(msg.clone());
                for &cmd_id in cmd_ids {
                    self.record_err_metrics(Some(cmd_id), &msg, per_cmd_us, "");
                    self.record_route_err_metrics(&err);
                    encode(&resp, ver, write_buf);
                }
            }
        }
    }
}

fn try_script_batch_meta(raw_cmd: &Bytes, args: &[Bytes]) -> Option<&'static CommandMeta> {
    let meta = lookup_bytes(raw_cmd)?;
    if !matches!(meta.name, "EVAL" | "EVALSHA" | "EVAL_RO" | "EVALSHA_RO") {
        return None;
    }
    if check_arity(meta, args.len() + 1).is_err() {
        return None;
    }
    Some(meta)
}

fn try_batch_meta(raw_cmd: &Bytes, args: &[Bytes]) -> Option<(&'static CommandMeta, bool)> {
    let meta = lookup_bytes(raw_cmd)?;
    if !meta.is_pipeline_batchable() || check_arity(meta, args.len() + 1).is_err() {
        return None;
    }
    let is_ro = meta.flags.contains(CommandFlags::READONLY);
    if !is_ro && !has_single_first_key(meta, args) {
        let slices: Vec<&[u8]> = args.iter().map(Bytes::as_ref).collect();
        if extract_keys(meta, &slices)
            .ok()
            .is_none_or(|k| k.is_empty())
        {
            return None;
        }
    }
    Some((meta, !is_ro))
}

fn pubsub_ack(kind: &'static str, channel: Option<Bytes>, total: usize) -> RespValue {
    RespValue::Push(vec![
        RespValue::BulkString(Some(Bytes::from_static(kind.as_bytes()))),
        RespValue::BulkString(channel),
        RespValue::Integer(total as i64),
    ])
}
