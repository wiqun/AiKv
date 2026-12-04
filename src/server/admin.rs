//! 连接态管理, `RESP2`/`RESP3` 握手 (`HELLO`), `AUTH`, `INFO`, `CONFIG` 与运维命令.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use rustc_hash::FxHashSet;
use tokio::sync::watch;

use crate::common::{
    AiKvConfig, CommandFlags, CommandMeta, DEFAULT_DB_INDEX, Error, KeySpec, Result, ServerMetrics,
    all_commands, command_count, lookup_bytes,
};
use crate::engine::CommandEngine;
use crate::protocol::ProtocolVersion;
use crate::protocol::RespValue;
use crate::pubsub::{PubSubHub, SubscriberId, glob_match};
use crate::script::ScriptRuntime;
use crate::server::ServerRuntimeInfo;
use crate::server::backend::ExecutionBackend;
use crate::server::info::{self, InfoCtx};
use crate::server::slowlog::SlowLog;
use crate::server::worker::StorageWorkerPool;

/// 单条 TCP 连接的会话元信息.
pub(crate) struct ConnMeta {
    pub(crate) id: u64,
    pub(crate) peer_addr: Option<String>,
    pub(crate) name: Option<String>,
    pub(crate) protocol: ProtocolVersion,
    pub(crate) authenticated: bool,
    pub(crate) asking: bool,
    pub(crate) readonly: bool,
    pub(crate) subscriber_id: Option<SubscriberId>,
    pub(crate) subscribed_channels: FxHashSet<Bytes>,
}

impl ConnMeta {
    pub(crate) fn new(id: u64, peer_addr: Option<String>, require_auth: bool) -> Self {
        Self {
            id,
            peer_addr,
            name: None,
            protocol: ProtocolVersion::Resp2,
            authenticated: !require_auth,
            asking: false,
            readonly: false,
            subscriber_id: None,
            subscribed_channels: FxHashSet::default(),
        }
    }
}

pub(crate) struct AdminCtx<'a> {
    pub(crate) config: &'a AiKvConfig,
    pub(crate) backend: &'a ExecutionBackend,
    pub(crate) io_pool: &'a Arc<StorageWorkerPool>,
    pub(crate) metrics: &'a Arc<ServerMetrics>,
    pub(crate) runtime: &'a Arc<ServerRuntimeInfo>,
    pub(crate) scripts: &'a Arc<ScriptRuntime>,
    pub(crate) pubsub: &'a Arc<PubSubHub>,
    pub(crate) engine: &'a Arc<CommandEngine>,
    pub(crate) slowlog: &'a Arc<SlowLog>,
    pub(crate) shutdown_tx: &'a watch::Sender<bool>,
    pub(crate) now_ms: u64,
}

pub(crate) async fn dispatch_admin(
    ctx: &AdminCtx<'_>,
    conn: &mut ConnMeta,
    cmd: &str,
    args: &[Bytes],
) -> Result<(RespValue, bool)> {
    let resp = match cmd {
        "HELLO" => handle_hello(ctx.config, ctx.backend, conn, args)?,
        "AUTH" => handle_auth(ctx.config, conn, args)?,
        "QUIT" => return Ok((RespValue::SimpleString("OK".into()), true)),
        "SELECT" => handle_select(args)?,
        "CLIENT" => handle_client(conn, args)?,
        "SLOWLOG" => handle_slowlog(ctx.slowlog, args)?,
        "INFO" => {
            let info_ctx = InfoCtx {
                cfg: ctx.config,
                backend: ctx.backend,
                metrics: ctx.metrics,
                runtime: ctx.runtime,
                scripts: ctx.scripts,
                pubsub: ctx.pubsub,
                engine: ctx.engine,
            };
            info::handle_info(&info_ctx, args)
        }
        "CONFIG" => handle_config(ctx.config, ctx.slowlog, args)?,
        "COMMAND" => handle_command(args)?,
        "SAVE" | "BGSAVE" => handle_save(ctx.backend, ctx.io_pool, ctx.runtime).await?,
        "SHUTDOWN" => return handle_shutdown(ctx, args).await,
        "CLUSTER" => ctx.backend.handle_cluster_command(args, ctx.now_ms).await?,
        "READONLY" => {
            conn.readonly = true;
            RespValue::SimpleString("OK".into())
        }
        "READWRITE" => {
            conn.readonly = false;
            RespValue::SimpleString("OK".into())
        }
        "ASKING" => {
            conn.asking = true;
            RespValue::SimpleString("OK".into())
        }
        _ => return Err(Error::UnknownCommand(cmd.to_string())),
    };
    Ok((resp, false))
}

fn handle_hello(
    cfg: &AiKvConfig,
    backend: &ExecutionBackend,
    conn: &mut ConnMeta,
    args: &[Bytes],
) -> Result<RespValue> {
    let Some(start_idx) = parse_hello_version(conn, args)? else {
        return Ok(RespValue::Error(
            "NOPROTO unsupported protocol version".into(),
        ));
    };
    parse_hello_options(cfg, conn, &args[start_idx..])?;
    let mode = if backend.is_cluster_enabled() {
        "cluster"
    } else {
        "standalone"
    };
    Ok(RespValue::Map(vec![
        kv_str("server", "aikv"),
        kv_str("version", env!("CARGO_PKG_VERSION")),
        (
            RespValue::SimpleString("proto".into()),
            RespValue::Integer(i64::from(conn.protocol.as_u8())),
        ),
        (
            RespValue::SimpleString("id".into()),
            RespValue::Integer(conn.id as i64),
        ),
        kv_str("mode", mode),
        kv_str("role", "master"),
        (
            RespValue::SimpleString("modules".into()),
            RespValue::Array(Some(Vec::new())),
        ),
    ]))
}

fn parse_hello_version(conn: &mut ConnMeta, args: &[Bytes]) -> Result<Option<usize>> {
    let Some(ver_raw) = args.first() else {
        return Ok(Some(0));
    };
    match String::from_utf8_lossy(ver_raw).as_ref() {
        "2" => conn.protocol = ProtocolVersion::Resp2,
        "3" => conn.protocol = ProtocolVersion::Resp3,
        _ => return Ok(None),
    }
    Ok(Some(1))
}

fn parse_hello_options(cfg: &AiKvConfig, conn: &mut ConnMeta, opts: &[Bytes]) -> Result<()> {
    let mut idx = 0usize;
    while idx < opts.len() {
        let opt = String::from_utf8_lossy(&opts[idx]).to_ascii_uppercase();
        match opt.as_str() {
            "AUTH" if idx + 2 < opts.len() => {
                handle_auth(cfg, conn, &opts[idx + 1..idx + 3])?;
                idx += 3;
            }
            "SETNAME" if idx + 1 < opts.len() => {
                conn.name = Some(String::from_utf8_lossy(&opts[idx + 1]).into_owned());
                idx += 2;
            }
            _ => return Err(Error::Syntax("syntax error in HELLO".into())),
        }
    }
    Ok(())
}

fn kv_str(k: &str, v: &str) -> (RespValue, RespValue) {
    (
        RespValue::SimpleString(k.to_owned().into()),
        RespValue::SimpleString(v.to_owned().into()),
    )
}

fn handle_auth(cfg: &AiKvConfig, conn: &mut ConnMeta, args: &[Bytes]) -> Result<RespValue> {
    let Some(expected) = cfg.server.requirepass.as_deref() else {
        return Err(Error::Command(
            "Client sent AUTH, but no password is set".into(),
        ));
    };
    let provided = match args.len() {
        1 => &args[0],
        2 => &args[1],
        _ => return Err(Error::WrongArity("auth".into())),
    };
    if provided.as_ref() == expected.as_bytes() {
        conn.authenticated = true;
        Ok(RespValue::SimpleString("OK".into()))
    } else {
        Ok(RespValue::Error(
            "WRONGPASS invalid username-password pair or user is disabled.".into(),
        ))
    }
}

fn handle_select(args: &[Bytes]) -> Result<RespValue> {
    let idx: isize = std::str::from_utf8(&args[0])
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or(Error::NotInteger)?;
    if idx == DEFAULT_DB_INDEX as isize {
        Ok(RespValue::SimpleString("OK".into()))
    } else {
        Err(Error::Command("DB index is out of range".into()))
    }
}

fn handle_client(conn: &mut ConnMeta, args: &[Bytes]) -> Result<RespValue> {
    let sub = String::from_utf8_lossy(&args[0]).to_ascii_uppercase();
    match sub.as_str() {
        "SETINFO" => Ok(RespValue::SimpleString("OK".into())),
        "SETNAME" if args.len() == 2 => {
            let name = String::from_utf8_lossy(&args[1]).into_owned();
            conn.name = if name.is_empty() { None } else { Some(name) };
            Ok(RespValue::SimpleString("OK".into()))
        }
        "GETNAME" if args.len() == 1 => Ok(RespValue::BulkString(
            conn.name.as_ref().map(|n| Bytes::from(n.clone())),
        )),
        "ID" if args.len() == 1 => Ok(RespValue::Integer(conn.id as i64)),
        "PING" => Ok(RespValue::SimpleString("PONG".into())),
        _ => Err(Error::Command(format!("Unknown CLIENT subcommand '{sub}'"))),
    }
}

fn handle_slowlog(slowlog: &SlowLog, args: &[Bytes]) -> Result<RespValue> {
    let sub = String::from_utf8_lossy(&args[0]).to_ascii_uppercase();
    match sub.as_str() {
        "GET" => {
            if args.len() > 2 {
                return Err(Error::WrongArity("slowlog|get".into()));
            }
            let count = if let Some(raw) = args.get(1) {
                let n: isize = std::str::from_utf8(raw)
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .ok_or(Error::NotInteger)?;
                if n < 0 {
                    return Err(Error::Command(
                        "count can't be negative in SLOWLOG GET".into(),
                    ));
                }
                Some(n as usize)
            } else {
                None
            };
            let list = slowlog
                .get(count)
                .into_iter()
                .map(|e| e.to_resp())
                .collect();
            Ok(RespValue::Array(Some(list)))
        }
        "LEN" => {
            if args.len() != 1 {
                return Err(Error::WrongArity("slowlog|len".into()));
            }
            Ok(RespValue::Integer(slowlog.len() as i64))
        }
        "RESET" => {
            if args.len() != 1 {
                return Err(Error::WrongArity("slowlog|reset".into()));
            }
            slowlog.reset();
            Ok(RespValue::SimpleString("OK".into()))
        }
        _ => Err(Error::Command(format!(
            "Unknown subcommand or wrong number of arguments for '{sub}'"
        ))),
    }
}

fn handle_config(cfg: &AiKvConfig, slowlog: &SlowLog, args: &[Bytes]) -> Result<RespValue> {
    let sub = String::from_utf8_lossy(&args[0]).to_ascii_uppercase();
    match sub.as_str() {
        "GET" if args.len() == 2 => {
            let pat = &args[1];
            let pairs = [
                ("bind", cfg.server.bind.clone()),
                ("maxclients", cfg.server.max_clients.to_string()),
                (
                    "requirepass",
                    cfg.server.requirepass.clone().unwrap_or_default(),
                ),
                ("databases", "1".to_string()),
                ("timeout", (cfg.server.idle_timeout_ms / 1000).to_string()),
                ("save", "".to_string()),
                ("appendonly", "yes".to_string()),
                (
                    "slowlog-log-slower-than",
                    slowlog.slower_than_us().to_string(),
                ),
                ("slowlog-max-len", slowlog.max_len().to_string()),
            ];
            let mut out = Vec::new();
            for (k, v) in pairs {
                if glob_match(pat, k.as_bytes()) {
                    out.push(RespValue::BulkString(Some(Bytes::from(k))));
                    out.push(RespValue::BulkString(Some(Bytes::from(v))));
                }
            }
            Ok(RespValue::Array(Some(out)))
        }
        "SET" if args.len() >= 3 && (args.len() - 1).is_multiple_of(2) => {
            let mut updates: Vec<(bool, i64)> = Vec::with_capacity((args.len() - 1) / 2);
            for [k_raw, v_raw] in args[1..].as_chunks::<2>().0 {
                let key = String::from_utf8_lossy(k_raw).to_ascii_lowercase();
                let val_str = std::str::from_utf8(v_raw)
                    .map_err(|_| Error::Command(format!("Invalid CONFIG value for '{key}'")))?;
                match key.as_str() {
                    "slowlog-log-slower-than" => {
                        let v: i64 = val_str.parse().map_err(|_| {
                            Error::Command(format!("Invalid argument '{val_str}' for '{key}'"))
                        })?;
                        updates.push((true, v));
                    }
                    "slowlog-max-len" => {
                        let v: usize = val_str.parse().map_err(|_| {
                            Error::Command(format!("Invalid argument '{val_str}' for '{key}'"))
                        })?;
                        updates.push((false, v as i64));
                    }
                    _ => {
                        return Err(Error::Command(format!(
                            "Unsupported CONFIG SET parameter '{key}'"
                        )));
                    }
                }
            }
            for (is_threshold, val) in updates {
                if is_threshold {
                    slowlog.set_slower_than_us(val);
                } else {
                    slowlog.set_max_len(val as usize);
                }
            }
            Ok(RespValue::SimpleString("OK".into()))
        }
        _ => Err(Error::Command(format!(
            "Unsupported CONFIG subcommand '{sub}'"
        ))),
    }
}

fn handle_command(args: &[Bytes]) -> Result<RespValue> {
    let Some(sub_raw) = args.first() else {
        let list = all_commands().iter().map(command_entry_resp).collect();
        return Ok(RespValue::Array(Some(list)));
    };
    let sub = String::from_utf8_lossy(sub_raw).to_ascii_uppercase();
    match sub.as_str() {
        "COUNT" => Ok(RespValue::Integer(command_count() as i64)),
        "DOCS" => Ok(RespValue::Map(Vec::new())),
        "INFO" => {
            let out = args[1..]
                .iter()
                .map(|raw| match lookup_bytes(raw) {
                    Some(m) => command_entry_resp(m),
                    None => RespValue::BulkString(None),
                })
                .collect();
            Ok(RespValue::Array(Some(out)))
        }
        _ => Err(Error::Command(format!(
            "Unknown COMMAND subcommand '{sub}'"
        ))),
    }
}

fn command_entry_resp(m: &CommandMeta) -> RespValue {
    let mut flags = Vec::new();
    if m.flags.contains(CommandFlags::READONLY) {
        flags.push(RespValue::SimpleString("readonly".into()));
    }
    if m.flags.contains(CommandFlags::WRITE) {
        flags.push(RespValue::SimpleString("write".into()));
    }
    if m.flags.contains(CommandFlags::FAST) {
        flags.push(RespValue::SimpleString("fast".into()));
    }
    if m.flags.contains(CommandFlags::ADMIN) {
        flags.push(RespValue::SimpleString("admin".into()));
    }
    if m.flags.contains(CommandFlags::PUBSUB) {
        flags.push(RespValue::SimpleString("pubsub".into()));
    }
    if m.flags.contains(CommandFlags::MOVABLEKEYS) {
        flags.push(RespValue::SimpleString("movablekeys".into()));
    }
    let (first, last, step) = match m.key_spec {
        KeySpec::Range { first, last, step } => (first as i64, last as i64, step as i64),
        KeySpec::Counted { first_key, .. } => (first_key as i64, 1, 1),
        KeySpec::None | KeySpec::Dynamic => (0, 0, 0),
    };
    RespValue::Array(Some(vec![
        RespValue::BulkString(Some(Bytes::from(m.name.to_ascii_lowercase()))),
        RespValue::Integer(m.arity as i64),
        RespValue::Array(Some(flags)),
        RespValue::Integer(first),
        RespValue::Integer(last),
        RespValue::Integer(step),
    ]))
}

async fn handle_save(
    backend: &ExecutionBackend,
    io_pool: &Arc<StorageWorkerPool>,
    runtime: &Arc<ServerRuntimeInfo>,
) -> Result<RespValue> {
    let started = Instant::now();
    runtime
        .persistence
        .in_progress
        .store(true, Ordering::Release);
    let db = Arc::clone(backend.data_db());
    let res = io_pool.run(move || db.flush_all()).await?;
    let elapsed_sec = started.elapsed().as_secs();
    let now_sec = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    runtime
        .persistence
        .in_progress
        .store(false, Ordering::Release);
    runtime
        .persistence
        .last_time_sec
        .store(now_sec, Ordering::Relaxed);
    runtime
        .persistence
        .last_duration_sec
        .store(elapsed_sec, Ordering::Relaxed);
    runtime
        .persistence
        .last_status_ok
        .store(res.is_ok(), Ordering::Relaxed);
    res?;
    Ok(RespValue::SimpleString("OK".into()))
}

async fn handle_shutdown(ctx: &AdminCtx<'_>, args: &[Bytes]) -> Result<(RespValue, bool)> {
    let nosave = args.iter().any(|a| a.eq_ignore_ascii_case(b"NOSAVE"));
    if !nosave {
        let db = Arc::clone(ctx.backend.data_db());
        ctx.io_pool.run(move || db.flush_all()).await??;
    }
    let _ = ctx.shutdown_tx.send(true);
    Ok((RespValue::SimpleString("OK".into()), true))
}
