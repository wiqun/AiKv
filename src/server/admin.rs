//! 连接态管理, `RESP2`/`RESP3` 握手 (`HELLO`), `AUTH`, `INFO`, `CONFIG` 与运维命令.

use std::sync::Arc;

use bytes::Bytes;
use rustc_hash::FxHashSet;
use tokio::sync::watch;

use crate::codec::decode_meta_header;
use crate::codec::encode_meta_key;
use crate::common::{
    AiKvConfig, CommandFlags, CommandMeta, DEFAULT_DB_INDEX, Error, KeySpec, MetricOp, Result,
    ServerMetrics, all_commands, command_count, is_bitfield_lsb_first, key_slot, lookup_bytes,
};
use crate::protocol::{ProtocolVersion, RespValue};
use crate::pubsub::{SubscriberId, glob_match};
use crate::server::backend::ExecutionBackend;
use crate::server::worker::StorageWorkerPool;
use crate::storage::{CfKind, StoreView};

/// 单条 TCP 连接的会话元信息.
pub(crate) struct ConnMeta {
    pub(crate) id: u64,
    pub(crate) name: Option<String>,
    pub(crate) protocol: ProtocolVersion,
    pub(crate) authenticated: bool,
    pub(crate) asking: bool,
    pub(crate) readonly: bool,
    pub(crate) subscriber_id: Option<SubscriberId>,
    pub(crate) subscribed_channels: FxHashSet<Bytes>,
}

impl ConnMeta {
    pub(crate) fn new(id: u64, require_auth: bool) -> Self {
        Self {
            id,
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
    pub(crate) backend: &'a Arc<dyn ExecutionBackend>,
    pub(crate) io_pool: &'a Arc<StorageWorkerPool>,
    pub(crate) metrics: &'a Arc<ServerMetrics>,
    pub(crate) shutdown_tx: &'a watch::Sender<bool>,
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
        "INFO" => handle_info(ctx.config, ctx.backend, ctx.metrics),
        "CONFIG" => handle_config(ctx.config, args)?,
        "COMMAND" => handle_command(args)?,
        "OBJECT" => handle_object(ctx.backend, ctx.io_pool, conn, args).await?,
        "SAVE" | "BGSAVE" => handle_save(ctx.backend, ctx.io_pool).await?,
        "SHUTDOWN" => return handle_shutdown(ctx, args).await,
        "CLUSTER" => ctx.backend.handle_cluster_command(args).await?,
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
    backend: &Arc<dyn ExecutionBackend>,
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
        RespValue::SimpleString(k.into()),
        RespValue::SimpleString(v.into()),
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

fn handle_info(
    cfg: &AiKvConfig,
    backend: &Arc<dyn ExecutionBackend>,
    metrics: &Arc<ServerMetrics>,
) -> RespValue {
    let snap = metrics.snapshot();
    let cache = backend.data_db().block_cache_stats();
    let lsb = if is_bitfield_lsb_first() {
        "lsb"
    } else {
        "msb"
    };
    let text = format!(
        "# Server\r\naikv_version:{}\r\nbitfield_mode:{lsb}\r\n\
         # Clients\r\nconnected_clients:{}\r\ntotal_connections_received:{}\r\n\
         # Stats\r\ntotal_commands_processed:{}\r\ntotal_errors:{}\r\n\
         read_commands:{}\r\nwrite_commands:{}\r\nscript_commands:{}\r\n\
         eval_cache_hits:{}\r\neval_cache_misses:{}\r\n\
         block_cache_hits:{}\r\nblock_cache_misses:{}\r\n\
         # Cluster\r\ncluster_enabled:{}\r\n\
         # Keyspace\r\ndb0:keys=0\r\n",
        env!("CARGO_PKG_VERSION"),
        snap.active_connections,
        snap.total_connections,
        snap.total_commands,
        snap.total_errors,
        snap.op_counts[MetricOp::Read as usize],
        snap.op_counts[MetricOp::Write as usize],
        snap.op_counts[MetricOp::Script as usize],
        snap.eval_cache_hits,
        snap.eval_cache_misses,
        cache.hits,
        cache.misses,
        u8::from(cfg.cluster.enabled && backend.is_cluster_enabled()),
    );
    RespValue::BulkString(Some(Bytes::from(text)))
}

fn handle_config(cfg: &AiKvConfig, args: &[Bytes]) -> Result<RespValue> {
    let sub = String::from_utf8_lossy(&args[0]).to_ascii_uppercase();
    if sub != "GET" || args.len() != 2 {
        return Err(Error::Command(format!(
            "Unsupported CONFIG subcommand '{sub}'"
        )));
    }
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

async fn handle_object(
    backend: &Arc<dyn ExecutionBackend>,
    io_pool: &Arc<StorageWorkerPool>,
    conn: &ConnMeta,
    args: &[Bytes],
) -> Result<RespValue> {
    if args.len() != 2 {
        return Err(Error::WrongArity("object".into()));
    }
    let sub = String::from_utf8_lossy(&args[0]).to_ascii_uppercase();
    let key = args[1].clone();
    let slot = Some(key_slot(&key));
    backend.check_route(slot, false, conn.asking, conn.readonly)?;
    backend
        .prepare_read(slot, conn.asking, conn.readonly)
        .await?;
    let db = Arc::clone(backend.data_db());
    let exists = io_pool
        .run(move || {
            let mk = encode_meta_key(&key);
            let Some(raw) = db.get_pinned(CfKind::Meta, &mk)? else {
                return Ok(None);
            };
            let hdr = decode_meta_header(&raw)?;
            Ok::<_, Error>(Some(hdr.data_type))
        })
        .await??;
    let Some(dt) = exists else {
        return Ok(RespValue::BulkString(None));
    };
    match sub.as_str() {
        "ENCODING" => Ok(RespValue::BulkString(Some(Bytes::from(format!("{dt:?}"))))),
        "REFCOUNT" => Ok(RespValue::Integer(1)),
        "IDLETIME" | "FREQ" => Ok(RespValue::Integer(0)),
        _ => Err(Error::Command(format!("Unknown OBJECT subcommand '{sub}'"))),
    }
}

async fn handle_save(
    backend: &Arc<dyn ExecutionBackend>,
    io_pool: &Arc<StorageWorkerPool>,
) -> Result<RespValue> {
    let db = Arc::clone(backend.data_db());
    io_pool.run(move || db.flush_all()).await??;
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
