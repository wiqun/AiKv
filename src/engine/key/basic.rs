//! Key 基础命令与通用服务器命令 (`DEL`, `UNLINK`, `EXISTS`, `TYPE`, `PING`, `TIME`, `DBSIZE`, `FLUSH*`, `OBJECT`).

use bytes::Bytes;

use crate::codec::{DataType, decode_meta_header, encode_meta_key};
use crate::common::{Error, Result, key_slot};
use crate::engine::context::{ExecCtx, bulk_vec, is_expired, load_live_meta_raw, ok_resp};
use crate::engine::key::scan::scan_keyspace_stats;
use crate::protocol::RespValue;
use crate::storage::{CfKind, StoreView};

pub(super) fn cmd_del(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let mut deleted = 0i64;
    for key in args {
        let mk = encode_meta_key(key);
        let Some(raw) = ctx.overlay.get_pinned(CfKind::Meta, &mk)? else {
            continue;
        };
        let hdr = crate::codec::decode_meta_header(&raw)?;
        if !crate::engine::context::is_expired(hdr.expire_ms, ctx.now_ms) {
            ctx.overlay.delete(CfKind::Meta, mk);
            deleted += 1;
        }
    }
    Ok(RespValue::Integer(deleted))
}

pub(super) fn cmd_exists(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    if args.is_empty() {
        return Ok(RespValue::Integer(0));
    }
    let total_len: usize = args.iter().map(|k| 2 + k.len()).sum();
    let mut buf = Vec::with_capacity(total_len);
    let mut ranges = Vec::with_capacity(args.len());
    for key in args {
        let start = buf.len();
        buf.extend_from_slice(&key_slot(key).to_be_bytes());
        buf.extend_from_slice(key);
        ranges.push((start, buf.len()));
    }
    let key_refs: Vec<&[u8]> = ranges.iter().map(|&(s, e)| &buf[s..e]).collect();
    let raws = ctx.overlay.multi_get_pinned(CfKind::Meta, &key_refs)?;
    let mut count = 0i64;
    for raw in raws.into_iter().flatten() {
        let hdr = decode_meta_header(&raw)?;
        if !is_expired(hdr.expire_ms, ctx.now_ms) {
            count += 1;
        }
    }
    Ok(RespValue::Integer(count))
}

pub(super) fn type_str(dt: DataType) -> &'static str {
    match dt {
        DataType::String => "string",
        DataType::Hash => "hash",
        DataType::Set => "set",
        DataType::ZSet => "zset",
        DataType::List => "list",
        DataType::Stream => "stream",
        DataType::Json => "ReJSON-RL",
    }
}

pub(super) fn cmd_type(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let label = match load_live_meta_raw(ctx.overlay, &args[0], ctx.now_ms)? {
        Some((_, hdr)) => type_str(hdr.data_type),
        None => "none",
    };
    Ok(RespValue::SimpleString(label.into()))
}

pub(super) fn cmd_ping(args: &[Bytes]) -> Result<RespValue> {
    if args.is_empty() {
        Ok(RespValue::SimpleString("PONG".into()))
    } else if args.len() == 1 {
        Ok(bulk_vec(args[0].to_vec()))
    } else {
        Err(Error::WrongArity("ping".into()))
    }
}

pub(super) fn cmd_time(ctx: &ExecCtx<'_, '_>) -> Result<RespValue> {
    let (sec, usec) = ctx.engine.clock().now_sec_usec();
    Ok(RespValue::Array(Some(vec![
        bulk_vec(sec.to_string().into_bytes()),
        bulk_vec(usec.to_string().into_bytes()),
    ])))
}

pub(super) fn cmd_dbsize(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    if args.len() == 1 && args[0].eq_ignore_ascii_case(b"SCAN") {
        let snap = scan_keyspace_stats(ctx.overlay, ctx.now_ms)?;
        ctx.engine
            .update_keyspace_cache_at(snap, ctx.engine.now_ms());
        return Ok(ok_resp());
    }
    if !args.is_empty() {
        return Err(Error::Syntax("syntax error".into()));
    }
    let ttl = ctx.engine.dbsize_cache_ttl_ms();
    let last = ctx.engine.keyspace_last_completed_ms();
    if ttl > 0 && last > 0 && ctx.now_ms.saturating_sub(last) < ttl {
        return Ok(RespValue::Integer(
            ctx.engine.keyspace_scan_snapshot().keys as i64,
        ));
    }
    let snap = scan_keyspace_stats(ctx.overlay, ctx.now_ms)?;
    ctx.engine
        .update_keyspace_cache_at(snap, ctx.engine.now_ms());
    Ok(RespValue::Integer(snap.keys as i64))
}

pub(super) fn cmd_flush(ctx: &mut ExecCtx<'_, '_>) -> Result<RespValue> {
    let mut keys = Vec::new();
    ctx.overlay
        .scan_range_uncached(CfKind::Meta, &[], None, false, &mut |k, _| {
            keys.push(k.to_vec());
            Ok(true)
        })?;
    for mk in keys {
        ctx.overlay.delete(CfKind::Meta, mk);
    }
    ctx.engine.update_keyspace_cache_at(
        crate::engine::KeyspaceScanSnapshot {
            keys: 0,
            expires: 0,
            avg_ttl_ms: 0,
            scanned_at_sec: ctx.now_ms / 1000,
        },
        ctx.now_ms,
    );
    Ok(ok_resp())
}

pub(super) fn cmd_object(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    if args.len() != 2 {
        return Err(Error::WrongArity("object".into()));
    }
    let sub = String::from_utf8_lossy(&args[0]).to_ascii_uppercase();
    let is_known = matches!(sub.as_str(), "ENCODING" | "REFCOUNT" | "IDLETIME" | "FREQ");
    if !is_known {
        return Err(Error::Command(format!("Unknown OBJECT subcommand '{sub}'")));
    }
    let mk = encode_meta_key(&args[1]);
    let Some(raw) = ctx.overlay.get_pinned(CfKind::Meta, &mk)? else {
        return Ok(RespValue::BulkString(None));
    };
    let hdr = decode_meta_header(&raw)?;
    if is_expired(hdr.expire_ms, ctx.now_ms) {
        return Ok(RespValue::BulkString(None));
    }
    match sub.as_str() {
        "ENCODING" => Ok(RespValue::BulkString(Some(Bytes::from(format!(
            "{:?}",
            hdr.data_type
        ))))),
        "REFCOUNT" => Ok(RespValue::Integer(1)),
        _ => Ok(RespValue::Integer(0)),
    }
}
