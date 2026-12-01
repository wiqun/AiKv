//! 命令统一分发器 (`Dispatcher`): 鉴权, 路由校验, 两级写锁, `CommandEngine`/`ScriptRuntime` 派发与指标采集.

use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use tokio::sync::{oneshot, watch};

use crate::common::{
    AiKvConfig, CommandCategory, CommandFlags, CommandMeta, Error, MetricOp, Result, ServerMetrics,
    check_arity, extract_keys, key_slot, lookup_bytes, single_slot,
};
use crate::engine::{CommandEngine, extract_atom_exec_keys};
use crate::protocol::RespValue;
use crate::pubsub::{PubSubHub, SubscriberId};
use crate::script::{EvalRequest, ScriptRuntime};
use crate::server::admin::{AdminCtx, ConnMeta, dispatch_admin};
use crate::server::backend::{ExecRoute, ExecutionBackend};
use crate::server::locks::LockManager;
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
    pub(crate) pubsub: Arc<PubSubHub>,
    pub(crate) metrics: Arc<ServerMetrics>,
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
                if matches!(err, Error::CrossSlot) {
                    self.metrics.record_cross_slot_reject();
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
                    shutdown_tx: &self.shutdown_tx,
                    now_ms: self.engine.now_ms(),
                };
                let (resp, close) = dispatch_admin(&ctx, conn, meta.name, &args).await?;
                self.record_metric(MetricOp::ClusterAdmin, started);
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
            CommandCategory::Transaction => self.exec_atom_cmd(conn, args, asking, started).await,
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
        let (keys, argv) = parse_eval_args(&args)?;
        let ro = meta.name.ends_with("_RO");
        let slot = self.resolve_slot_and_route(&keys, !ro, asking, conn.readonly)?;
        let key_refs: Vec<&[u8]> = keys.iter().map(Bytes::as_ref).collect();
        let _guard = if ro {
            None
        } else {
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
        self.record_metric(MetricOp::Script, started);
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
        let req = EvalRequest {
            view: self.backend.read_snapshot(),
            keys,
            argv,
            read_only,
        };
        if cmd.starts_with("EVALSHA") {
            let sha = std::str::from_utf8(head)
                .map_err(|_| Error::NoScript("No matching script. Please use EVAL.".into()))?;
            self.scripts.submit_evalsha(sha, req, move |res| {
                let _ = tx.send(res);
            })?;
        } else {
            self.scripts.submit_eval(head, req, move |res| {
                let _ = tx.send(res);
            })?;
        }
        rx.await
            .map_err(|_| Error::Script("script worker dropped before completion".into()))?
    }

    async fn exec_atom_cmd(
        &self,
        conn: &ConnMeta,
        args: Vec<Bytes>,
        asking: bool,
        started: Instant,
    ) -> Result<DispatchOutcome> {
        let keys = extract_atom_exec_keys(&args[0])?;
        let slot = self.resolve_slot_and_route(&keys, true, asking, conn.readonly)?;
        let key_refs: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
        let _guard = self.locks.lock_keys_write(&key_refs).await;
        let route = ExecRoute {
            slot,
            is_write: true,
            asking,
            readonly_conn: conn.readonly,
        };
        let resp = self
            .backend
            .execute_and_commit(Arc::clone(&self.engine), route, "ATOM.EXEC".into(), args)
            .await?;
        self.record_metric(MetricOp::AtomExec, started);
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
        let arg_slices: Vec<&[u8]> = args.iter().map(Bytes::as_ref).collect();
        let keys = extract_keys(meta, &arg_slices)?;
        let slot = self.resolve_slot_and_route(&keys, !is_ro, asking, conn.readonly)?;
        let _guard = if is_ro {
            None
        } else {
            Some(self.locks.lock_keys_write(&keys).await)
        };
        let route = ExecRoute {
            slot,
            is_write: !is_ro,
            asking,
            readonly_conn: conn.readonly,
        };
        let resp = self
            .backend
            .execute_and_commit(Arc::clone(&self.engine), route, meta.name.to_string(), args)
            .await?;
        self.record_metric(
            if is_ro {
                MetricOp::Read
            } else {
                MetricOp::Write
            },
            started,
        );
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
}

fn is_engine_server_cmd(name: &str) -> bool {
    matches!(
        name,
        "PING" | "ECHO" | "TIME" | "DBSIZE" | "FLUSHDB" | "FLUSHALL" | "OBJECT"
    )
}

fn parse_eval_args(args: &[Bytes]) -> Result<(Vec<Bytes>, Vec<Bytes>)> {
    let raw_cnt = std::str::from_utf8(&args[1]).map_err(|_| Error::NotInteger)?;
    let numkeys: isize = raw_cnt.parse().map_err(|_| Error::NotInteger)?;
    if numkeys < 0 {
        return Err(Error::Syntax("Number of keys can't be negative".into()));
    }
    let numkeys = numkeys as usize;
    let rest = &args[2..];
    if rest.len() < numkeys {
        return Err(Error::Syntax(
            "Number of keys can't be greater than number of args".into(),
        ));
    }
    Ok((rest[..numkeys].to_vec(), rest[numkeys..].to_vec()))
}

fn pubsub_ack(kind: &'static str, channel: Option<Bytes>, total: usize) -> RespValue {
    RespValue::Push(vec![
        RespValue::BulkString(Some(Bytes::from_static(kind.as_bytes()))),
        RespValue::BulkString(channel),
        RespValue::Integer(total as i64),
    ])
}
