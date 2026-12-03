//! 命令统一分发器 (`Dispatcher`): 鉴权, 路由校验, 两级写锁, `CommandEngine`/`ScriptRuntime` 派发与指标采集.

use std::sync::Arc;
use std::time::Instant;

use bytes::{Bytes, BytesMut};
use tokio::sync::{oneshot, watch};

use crate::common::{
    AiKvConfig, CommandCategory, CommandFlags, CommandMeta, Error, KeySpec, MetricOp, Result,
    ServerMetrics, check_arity, extract_keys, key_slot, lookup_bytes, single_slot,
};
use crate::engine::{CommandEngine, extract_atom_exec_keys};
use crate::protocol::{RespValue, encode};
use crate::pubsub::{PubSubHub, SubscriberId};
use crate::script::{EvalRequest, ScriptRuntime};
use crate::server::admin::{AdminCtx, ConnMeta, dispatch_admin};
use crate::server::backend::{BatchItem, ExecRoute, ExecutionBackend};
use crate::server::coalescer::StandaloneCoalescer;
use crate::server::locks::LockManager;
use crate::server::slowlog::SlowLog;
use crate::server::worker::StorageWorkerPool;

pub(crate) enum DispatchOutcome {
    Reply(RespValue),
    ReplyMany(Vec<RespValue>),
    Close(RespValue),
}

pub(crate) struct Dispatcher {
    pub(crate) config: Arc<AiKvConfig>,
    pub(crate) engine: Arc<CommandEngine>,
    pub(crate) scripts: Arc<ScriptRuntime>,
    pub(crate) backend: Arc<dyn ExecutionBackend>,
    pub(crate) io_pool: Arc<StorageWorkerPool>,
    pub(crate) locks: Arc<LockManager>,
    pub(crate) coalescer: Option<Arc<StandaloneCoalescer>>,
    pub(crate) pubsub: Arc<PubSubHub>,
    pub(crate) metrics: Arc<ServerMetrics>,
    pub(crate) slowlog: Arc<SlowLog>,
    pub(crate) shutdown_tx: watch::Sender<bool>,
}

impl Dispatcher {
    pub(crate) async fn dispatch(
        &self,
        conn: &mut ConnMeta,
        raw_cmd: Bytes,
        args: Vec<Bytes>,
    ) -> DispatchOutcome {
        let started = Instant::now();
        match self.dispatch_inner(conn, raw_cmd, args, started).await {
            Ok(outcome) => outcome,
            Err(err) => {
                self.metrics.record_error();
                match err {
                    Error::CrossSlot => self.metrics.record_cross_slot_reject(),
                    Error::Moved { .. } => self.metrics.record_redirect_moved(),
                    Error::Ask { .. } => self.metrics.record_redirect_ask(),
                    _ => {}
                }
                DispatchOutcome::Reply(RespValue::Error(err.to_resp_error()))
            }
        }
    }

    async fn dispatch_inner(
        &self,
        conn: &mut ConnMeta,
        raw_cmd: Bytes,
        args: Vec<Bytes>,
        started: Instant,
    ) -> Result<DispatchOutcome> {
        let Some(meta) = lookup_bytes(&raw_cmd) else {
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
            CommandCategory::Server if is_engine_server_cmd(meta.name) => {
                self.exec_data_cmd(conn, meta, args, asking, started).await
            }
            CommandCategory::Server | CommandCategory::Cluster => {
                let ctx = AdminCtx {
                    config: &self.config,
                    backend: &self.backend,
                    io_pool: &self.io_pool,
                    metrics: &self.metrics,
                    slowlog: &self.slowlog,
                    shutdown_tx: &self.shutdown_tx,
                    now_ms: self.engine.now_ms(),
                };
                let (resp, close) = dispatch_admin(&ctx, conn, meta.name, &args).await?;
                if matches!(meta.name, "AUTH" | "SLOWLOG") {
                    self.record_metric(MetricOp::ClusterAdmin, started);
                } else {
                    self.finish_op(conn, meta.name, &args, MetricOp::ClusterAdmin, started);
                }
                Ok(if close {
                    DispatchOutcome::Close(resp)
                } else {
                    DispatchOutcome::Reply(resp)
                })
            }
            CommandCategory::PubSub => self.exec_pubsub_cmd(conn, meta.name, &args, started),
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
        cmd: &str,
        args: &[Bytes],
        started: Instant,
    ) -> Result<DispatchOutcome> {
        let out = match cmd {
            "PUBLISH" => {
                let cnt = self.backend.publish_message(&args[0], &args[1]);
                self.metrics.record_pubsub_published();
                DispatchOutcome::Reply(RespValue::Integer(cnt as i64))
            }
            "SUBSCRIBE" => DispatchOutcome::ReplyMany(self.handle_subscribe(conn, args)),
            "UNSUBSCRIBE" => DispatchOutcome::ReplyMany(self.handle_unsubscribe(conn, args)),
            _ => return Err(Error::UnknownCommand(cmd.to_string())),
        };
        self.record_metric(MetricOp::PubSub, started);
        Ok(out)
    }

    fn handle_subscribe(&self, conn: &mut ConnMeta, channels: &[Bytes]) -> Vec<RespValue> {
        let Some(id) = conn.subscriber_id else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(channels.len());
        for ch in channels {
            conn.subscribed_channels.insert(ch.clone());
            let total = self.pubsub.subscribe(id, std::slice::from_ref(ch));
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
            let total = self.pubsub.unsubscribe(id, &[]);
            return vec![pubsub_ack("unsubscribe", None, total)];
        }
        let mut out = Vec::with_capacity(targets.len());
        for ch in targets {
            conn.subscribed_channels.remove(&ch);
            let total = self.pubsub.unsubscribe(id, std::slice::from_ref(&ch));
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
            let sr = Arc::clone(&self.scripts);
            let resp = self
                .io_pool
                .run(move || sr.dispatch_script_command(&args))
                .await??;
            self.record_metric(MetricOp::Script, started);
            return Ok(DispatchOutcome::Reply(resp));
        }
        let (keys, argv) = crate::script::parse_eval_args(&args)?;
        let ro = meta.name.ends_with("_RO");
        let slot = self.resolve_slot_and_route(&keys, !ro, asking, conn.readonly)?;
        let _guard = if ro {
            None
        } else if let [single] = keys.as_slice() {
            Some(self.locks.lock_slots_exclusive(&[single.as_ref()]).await)
        } else {
            let key_refs: Vec<&[u8]> = keys.iter().map(Bytes::as_ref).collect();
            Some(self.locks.lock_slots_exclusive(&key_refs).await)
        };
        self.backend
            .prepare_read(slot, asking, ro && conn.readonly)
            .await?;
        let out = self
            .run_eval_async(meta.name, &args[0], keys, argv, ro)
            .await?;
        if !ro && !out.batch.is_empty() {
            self.backend.commit_batch(slot, asking, out.batch).await?;
        }
        self.finish_op(conn, meta.name, &args, MetricOp::Script, started);
        Ok(DispatchOutcome::Reply(out.value))
    }

    async fn run_eval_async(
        &self,
        cmd: &str,
        head: &Bytes,
        keys: Vec<Bytes>,
        argv: Vec<Bytes>,
        read_only: bool,
    ) -> Result<crate::script::ScriptOutput> {
        let (tx, rx) = oneshot::channel();
        let standalone_write = !self.backend.is_cluster_enabled() && !read_only;
        let view: Arc<dyn crate::storage::StoreView> = if standalone_write && !keys.is_empty() {
            Arc::clone(self.backend.data_db()) as Arc<dyn crate::storage::StoreView>
        } else {
            self.backend.read_snapshot()
        };
        let commit_target = standalone_write.then(|| {
            (
                Arc::clone(self.backend.data_db()),
                self.config.storage.sync_wal,
            )
        });
        let on_done = move |mut res: Result<crate::script::ScriptOutput>| {
            if let (Ok(out), Some((db, sync_wal))) = (&mut res, &commit_target)
                && !out.batch.is_empty()
            {
                if let Err(err) = db.apply_batch(&out.batch, *sync_wal) {
                    res = Err(err);
                } else {
                    out.batch = crate::storage::StorageBatch::new();
                }
            }
            let _ = tx.send(res);
        };
        let req = EvalRequest {
            view,
            keys,
            argv,
            read_only,
        };
        if cmd.starts_with("EVALSHA") {
            let sha = std::str::from_utf8(head)
                .map_err(|_| Error::NoScript("No matching script. Please use EVAL.".into()))?;
            self.scripts.submit_evalsha(sha, req, on_done)?;
        } else {
            self.scripts.submit_eval(head, req, on_done)?;
        }
        rx.await
            .map_err(|_| Error::Script("script worker dropped before completion".into()))?
    }

    async fn exec_atom_cmd(
        &self,
        conn: &ConnMeta,
        meta: &'static CommandMeta,
        args: Vec<Bytes>,
        asking: bool,
        started: Instant,
    ) -> Result<DispatchOutcome> {
        let slow_args = self.slowlog.is_enabled().then(|| args.clone());
        let keys = extract_atom_exec_keys(&args[0])?;
        let slot = self.resolve_slot_and_route(&keys, true, asking, conn.readonly)?;
        let key_refs: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
        let resp = if self.backend.is_cluster_enabled() {
            let _guard = self.locks.lock_keys_write(&key_refs).await;
            let route = ExecRoute {
                slot,
                is_write: true,
                asking,
                readonly_conn: conn.readonly,
            };
            self.backend
                .execute_and_commit(Arc::clone(&self.engine), route, meta, args)
                .await?
        } else {
            let route = ExecRoute {
                slot,
                is_write: true,
                asking,
                readonly_conn: conn.readonly,
            };
            self.exec_standalone_write_locked(&key_refs, route, meta, &args)
                .await?
        };
        if let Some(ref sa) = slow_args {
            self.finish_op(conn, meta.name, sa, MetricOp::AtomExec, started);
        } else {
            self.record_metric(MetricOp::AtomExec, started);
        }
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
        let is_ro = meta.flags.contains(CommandFlags::READONLY);
        if has_single_first_key(meta, &args) {
            return self
                .exec_single_key_data_cmd(conn, meta, args, is_ro, asking, started)
                .await;
        }
        let arg_slices: Vec<&[u8]> = args.iter().map(Bytes::as_ref).collect();
        let keys = extract_keys(meta, &arg_slices)?;
        let slot = self.resolve_slot_and_route(&keys, !is_ro, asking, conn.readonly)?;
        let slow_args = self.slowlog.is_enabled().then(|| args.clone());
        let resp = if !is_ro
            && keys.len() == 1
            && let (Some(coalescer), Some(s)) = (&self.coalescer, slot)
        {
            if let Some(fast) = coalescer.try_fast_direct(keys[0], s, meta, &args) {
                fast?
            } else {
                let key = Bytes::copy_from_slice(keys[0]);
                coalescer.submit(key, s, meta, args).await?
            }
        } else {
            let route = ExecRoute {
                slot,
                is_write: !is_ro,
                asking,
                readonly_conn: conn.readonly,
            };
            if !self.backend.is_cluster_enabled() && !matches!(meta.name, "KEYS" | "SCAN") {
                if is_ro {
                    match self
                        .backend
                        .execute_standalone_direct(&self.engine, route, meta, &args)
                    {
                        Some(r) => r?,
                        None => {
                            self.backend
                                .execute_and_commit(Arc::clone(&self.engine), route, meta, args)
                                .await?
                        }
                    }
                } else {
                    self.exec_standalone_write_locked(&keys, route, meta, &args)
                        .await?
                }
            } else {
                let _guard = if is_ro {
                    None
                } else {
                    Some(self.locks.lock_keys_write(&keys).await)
                };
                self.backend
                    .execute_and_commit(Arc::clone(&self.engine), route, meta, args)
                    .await?
            }
        };
        let op = if is_ro {
            MetricOp::Read
        } else {
            MetricOp::Write
        };
        if let Some(ref sa) = slow_args {
            self.finish_op(conn, meta.name, sa, op, started);
        } else {
            self.record_metric(op, started);
        }
        Ok(DispatchOutcome::Reply(resp))
    }

    async fn exec_single_key_data_cmd(
        &self,
        conn: &ConnMeta,
        meta: &'static CommandMeta,
        args: Vec<Bytes>,
        is_ro: bool,
        asking: bool,
        started: Instant,
    ) -> Result<DispatchOutcome> {
        let key_ref = [args[0].as_ref()];
        let slot = self.resolve_slot_and_route(&key_ref, !is_ro, asking, conn.readonly)?;
        let slow_args = self.slowlog.is_enabled().then(|| args.clone());
        let resp = if !is_ro && let (Some(coalescer), Some(s)) = (&self.coalescer, slot) {
            if let Some(fast) = coalescer.try_fast_direct(&args[0], s, meta, &args) {
                fast?
            } else {
                coalescer.submit(args[0].clone(), s, meta, args).await?
            }
        } else {
            let route = ExecRoute {
                slot,
                is_write: !is_ro,
                asking,
                readonly_conn: conn.readonly,
            };
            if !self.backend.is_cluster_enabled() && !matches!(meta.name, "KEYS" | "SCAN") {
                if is_ro {
                    match self
                        .backend
                        .execute_standalone_direct(&self.engine, route, meta, &args)
                    {
                        Some(r) => r?,
                        None => {
                            self.backend
                                .execute_and_commit(Arc::clone(&self.engine), route, meta, args)
                                .await?
                        }
                    }
                } else {
                    self.exec_standalone_write_locked(&key_ref, route, meta, &args)
                        .await?
                }
            } else {
                let _guard = if is_ro {
                    None
                } else {
                    Some(self.locks.lock_keys_write(&key_ref).await)
                };
                self.backend
                    .execute_and_commit(Arc::clone(&self.engine), route, meta, args)
                    .await?
            }
        };
        let op = if is_ro {
            MetricOp::Read
        } else {
            MetricOp::Write
        };
        if let Some(ref sa) = slow_args {
            self.finish_op(conn, meta.name, sa, op, started);
        } else {
            self.record_metric(op, started);
        }
        Ok(DispatchOutcome::Reply(resp))
    }

    fn resolve_slot_and_route<K: AsRef<[u8]>>(
        &self,
        keys: &[K],
        is_write: bool,
        asking: bool,
        readonly_conn: bool,
    ) -> Result<Option<u16>> {
        let slot = if self.backend.is_cluster_enabled() {
            single_slot(keys.iter().map(AsRef::as_ref))?
        } else {
            keys.first().map(|k| key_slot(k.as_ref()))
        };
        self.backend
            .check_route(slot, is_write, asking, readonly_conn)?;
        Ok(slot)
    }

    pub(crate) fn unregister_pubsub(&self, id: SubscriberId) {
        self.pubsub.unregister_subscriber(id);
    }

    fn record_metric(&self, op: MetricOp, started: Instant) {
        self.metrics
            .record_op(op, started.elapsed().as_micros() as u64);
    }

    fn finish_op(
        &self,
        conn: &ConnMeta,
        cmd: &str,
        args: &[Bytes],
        op: MetricOp,
        started: Instant,
    ) {
        let elapsed_us = started.elapsed().as_micros() as u64;
        self.metrics.record_op(op, elapsed_us);
        self.slowlog.maybe_record(
            cmd,
            args,
            elapsed_us,
            conn.peer_addr.as_deref().unwrap_or(""),
            conn.name.as_deref(),
        );
    }

    pub(crate) async fn dispatch_pipeline(
        &self,
        conn: &mut ConnMeta,
        frames: Vec<(Bytes, Vec<Bytes>)>,
        write_buf: &mut BytesMut,
    ) -> bool {
        if self.backend.is_cluster_enabled()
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
        let mut has_write = false;
        for (cmd, args) in frames {
            if let Some((meta, is_write)) = try_batch_meta(&cmd, &args) {
                conn.asking = false;
                has_write |= is_write;
                pending.push((meta, args));
                continue;
            }
            self.flush_pipeline_run(conn, &mut pending, &mut has_write, write_buf)
                .await;
            if !self.dispatch_and_encode(conn, cmd, args, write_buf).await {
                return false;
            }
        }
        self.flush_pipeline_run(conn, &mut pending, &mut has_write, write_buf)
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
            let outcome = self.exec_data_cmd(conn, meta, args, false, started).await;
            self.encode_single_result(outcome, conn.protocol, write_buf);
            return;
        }
        let items = std::mem::take(pending);
        let ops: Vec<MetricOp> = items
            .iter()
            .map(|(m, _)| {
                if m.flags.contains(CommandFlags::READONLY) {
                    MetricOp::Read
                } else {
                    MetricOp::Write
                }
            })
            .collect();
        let started = Instant::now();
        let batch_res = if was_write {
            self.run_locked_write_batch(items).await
        } else if let Some(res) = self
            .backend
            .execute_readonly_batch_direct(&self.engine, &items)
        {
            Ok(res)
        } else {
            self.backend
                .execute_readonly_batch(Arc::clone(&self.engine), items)
                .await
        };
        let elapsed_us = started.elapsed().as_micros() as u64;
        self.encode_batch_results(batch_res, &ops, elapsed_us, conn.protocol, write_buf);
    }

    async fn exec_standalone_write_locked(
        &self,
        keys: &[&[u8]],
        route: ExecRoute,
        meta: &'static CommandMeta,
        args: &[Bytes],
    ) -> Result<RespValue> {
        if let Some(guard) = self.locks.try_lock_keys_write_sync(keys) {
            let opt = self
                .backend
                .execute_standalone_direct(&self.engine, route, meta, args);
            drop(guard);
            if let Some(r) = opt {
                return r;
            }
        } else {
            let _slot_guards = self.locks.lock_slot_reads_async(keys).await;
            let _key_guards = self.locks.lock_sync_keys_only(keys);
            if let Some(r) = self
                .backend
                .execute_standalone_direct(&self.engine, route, meta, args)
            {
                return r;
            }
        }
        let _guard = self.locks.lock_keys_write(keys).await;
        self.backend
            .execute_and_commit(Arc::clone(&self.engine), route, meta, args.to_vec())
            .await
    }

    async fn run_locked_write_batch(
        &self,
        items: Vec<BatchItem>,
    ) -> Result<Vec<Result<RespValue>>> {
        let mut write_keys: Vec<Vec<u8>> = Vec::with_capacity(items.len());
        for (meta, args) in &items {
            if !meta.flags.contains(CommandFlags::READONLY) {
                let slices: Vec<&[u8]> = args.iter().map(Bytes::as_ref).collect();
                for k in extract_keys(meta, &slices)? {
                    write_keys.push(k.to_vec());
                }
            }
        }
        let key_refs: Vec<&[u8]> = write_keys.iter().map(Vec::as_slice).collect();
        if let Some(_guard) = self.locks.try_lock_keys_write_sync(&key_refs)
            && let Some(res) = self
                .backend
                .execute_write_batch_direct(&self.engine, &items)
        {
            return Ok(res);
        }
        {
            let _slot_guards = self.locks.lock_slot_reads_async(&key_refs).await;
            let _key_guards = self.locks.lock_sync_keys_only(&key_refs);
            if let Some(res) = self
                .backend
                .execute_write_batch_direct(&self.engine, &items)
            {
                return Ok(res);
            }
        }
        let _guard = self.locks.lock_keys_write(&key_refs).await;
        self.backend
            .execute_write_batch(Arc::clone(&self.engine), items)
            .await
    }

    fn encode_single_result(
        &self,
        res: Result<DispatchOutcome>,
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
                self.metrics.record_error();
                encode(&RespValue::Error(err.to_resp_error()), ver, write_buf);
            }
        }
    }

    fn encode_batch_results(
        &self,
        batch_res: Result<Vec<Result<RespValue>>>,
        ops: &[MetricOp],
        total_us: u64,
        ver: crate::protocol::ProtocolVersion,
        write_buf: &mut BytesMut,
    ) {
        let per_cmd_us = total_us / (ops.len().max(1) as u64);
        match batch_res {
            Ok(results) => {
                for (res, &op) in results.into_iter().zip(ops) {
                    match res {
                        Ok(resp) => {
                            self.metrics.record_op(op, per_cmd_us);
                            encode(&resp, ver, write_buf);
                        }
                        Err(err) => {
                            self.metrics.record_error();
                            encode(&RespValue::Error(err.to_resp_error()), ver, write_buf);
                        }
                    }
                }
            }
            Err(err) => {
                let resp = RespValue::Error(err.to_resp_error());
                for _ in ops {
                    self.metrics.record_error();
                    encode(&resp, ver, write_buf);
                }
            }
        }
    }
}

fn has_single_first_key(meta: &CommandMeta, args: &[Bytes]) -> bool {
    !args.is_empty()
        && matches!(
            meta.key_spec,
            KeySpec::Range {
                first: 1,
                last: 1,
                step: 1
            } | KeySpec::Range {
                first: 1,
                last: -1,
                step: 1
            } if matches!(meta.key_spec, KeySpec::Range { last: 1, .. }) || args.len() == 1
        )
}

fn try_batch_meta(raw_cmd: &Bytes, args: &[Bytes]) -> Option<(&'static CommandMeta, bool)> {
    let meta = lookup_bytes(raw_cmd)?;
    if !is_pipeline_batchable(meta) || check_arity(meta, args.len() + 1).is_err() {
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

fn is_pipeline_batchable(meta: &CommandMeta) -> bool {
    matches!(
        meta.category,
        CommandCategory::String
            | CommandCategory::Bitmap
            | CommandCategory::Hash
            | CommandCategory::List
            | CommandCategory::Set
            | CommandCategory::ZSet
            | CommandCategory::Stream
            | CommandCategory::Json
            | CommandCategory::Key
    ) && !matches!(meta.name, "KEYS" | "SCAN")
}

fn is_engine_server_cmd(name: &str) -> bool {
    matches!(
        name,
        "PING" | "ECHO" | "TIME" | "DBSIZE" | "FLUSHDB" | "FLUSHALL" | "OBJECT"
    )
}

fn pubsub_ack(kind: &'static str, channel: Option<Bytes>, total: usize) -> RespValue {
    RespValue::Push(vec![
        RespValue::BulkString(Some(Bytes::from_static(kind.as_bytes()))),
        RespValue::BulkString(channel),
        RespValue::Integer(total as i64),
    ])
}
