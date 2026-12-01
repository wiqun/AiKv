//! Key 生命周期, `KEYS`/`SCAN` 与通用服务器信息命令实现 (`DUMP`/`RESTORE` 委托至 `dump.rs`).

use bytes::Bytes;

use crate::codec::{
    DataType, decode_meta_header, decode_meta_key, encode_meta_key, patch_expire_ms,
};
use crate::common::{Error, Result};
use crate::engine::context::{
    ExecCtx, bulk_vec, is_expired, load_live_meta, meta_data_type, meta_expire_ms, ok_resp,
    parse_i64, parse_u64,
};
use crate::engine::dump;
use crate::protocol::RespValue;
use crate::pubsub::glob_match;
use crate::storage::{CfKind, StoreView};

pub(crate) fn dispatch(ctx: &mut ExecCtx<'_, '_>, cmd: &str, args: &[Bytes]) -> Result<RespValue> {
    match cmd {
        "DEL" | "UNLINK" => cmd_del(ctx, args),
        "EXISTS" => cmd_exists(ctx, args),
        "TYPE" => cmd_type(ctx, args),
        "EXPIRE" => cmd_expire(ctx, args, false),
        "EXPIREAT" => cmd_expire(ctx, args, true),
        "TTL" => cmd_ttl(ctx, args, false),
        "PTTL" => cmd_ttl(ctx, args, true),
        "PERSIST" => cmd_persist(ctx, args),
        "KEYS" => cmd_keys(ctx, args),
        "SCAN" => cmd_scan(ctx, args),
        "DUMP" => dump::cmd_dump(ctx, args),
        "RESTORE" => dump::cmd_restore(ctx, args),
        "PING" => cmd_ping(args),
        "ECHO" => Ok(bulk_vec(args[0].to_vec())),
        "TIME" => cmd_time(ctx),
        "DBSIZE" => cmd_dbsize(ctx),
        "FLUSHDB" | "FLUSHALL" => cmd_flush(ctx),
        "OBJECT" => cmd_object(ctx, args),
        _ => Err(Error::UnknownCommand(cmd.to_string())),
    }
}

fn cmd_del(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let mut deleted = 0i64;
    for key in args {
        if load_live_meta(ctx.overlay, key, ctx.now_ms)?.is_some() {
            ctx.overlay.delete(CfKind::Meta, encode_meta_key(key));
            deleted += 1;
        }
    }
    Ok(RespValue::Integer(deleted))
}

fn cmd_exists(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let mut count = 0i64;
    for key in args {
        if load_live_meta(ctx.overlay, key, ctx.now_ms)?.is_some() {
            count += 1;
        }
    }
    Ok(RespValue::Integer(count))
}

fn type_str(dt: DataType) -> &'static str {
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

fn cmd_type(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let label = match load_live_meta(ctx.overlay, &args[0], ctx.now_ms)? {
        Some(m) => type_str(meta_data_type(&m)),
        None => "none",
    };
    Ok(RespValue::SimpleString(label.into()))
}

#[derive(Default)]
struct ExpireFlags {
    nx: bool,
    xx: bool,
    gt: bool,
    lt: bool,
}

fn parse_expire_flags(args: &[Bytes]) -> Result<ExpireFlags> {
    let mut flags = ExpireFlags::default();
    for a in args {
        match String::from_utf8_lossy(a).to_ascii_uppercase().as_str() {
            "NX" => flags.nx = true,
            "XX" => flags.xx = true,
            "GT" => flags.gt = true,
            "LT" => flags.lt = true,
            _ => return Err(Error::Syntax("unsupported option".into())),
        }
    }
    if flags.nx && (flags.xx || flags.gt || flags.lt) {
        return Err(Error::Command(
            "NX and XX, GT or LT options at the same time are not compatible".into(),
        ));
    }
    if flags.gt && flags.lt {
        return Err(Error::Command(
            "GT and LT options at the same time are not compatible".into(),
        ));
    }
    Ok(flags)
}

fn should_apply_expire(flags: &ExpireFlags, cur_exp: u64, new_exp: u64) -> bool {
    if flags.nx && cur_exp != 0 {
        return false;
    }
    if flags.xx && cur_exp == 0 {
        return false;
    }
    if flags.gt && (cur_exp == 0 || new_exp <= cur_exp) {
        return false;
    }
    if flags.lt && cur_exp != 0 && new_exp >= cur_exp {
        return false;
    }
    true
}

fn cmd_expire(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes], absolute: bool) -> Result<RespValue> {
    let val = parse_i64(&args[1])?;
    let flags = parse_expire_flags(&args[2..])?;
    let mk = encode_meta_key(&args[0]);
    let Some(raw) = ctx.overlay.get_pinned(CfKind::Meta, &mk)? else {
        return Ok(RespValue::Integer(0));
    };
    let hdr = decode_meta_header(&raw)?;
    if is_expired(hdr.expire_ms, ctx.now_ms) {
        return Ok(RespValue::Integer(0));
    }
    let new_exp = if val <= 0 {
        1
    } else if absolute {
        (val as u64).saturating_mul(1000)
    } else {
        ctx.now_ms.saturating_add((val as u64).saturating_mul(1000))
    };
    if !should_apply_expire(&flags, hdr.expire_ms, new_exp) {
        return Ok(RespValue::Integer(0));
    }
    if val <= 0 || new_exp <= ctx.now_ms {
        ctx.overlay.delete(CfKind::Meta, mk);
        return Ok(RespValue::Integer(1));
    }
    let mut updated = raw.to_vec();
    patch_expire_ms(&mut updated, new_exp)?;
    ctx.overlay.put(CfKind::Meta, mk, updated);
    Ok(RespValue::Integer(1))
}

fn cmd_ttl(ctx: &ExecCtx<'_, '_>, args: &[Bytes], millis: bool) -> Result<RespValue> {
    let Some(meta) = load_live_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(RespValue::Integer(-2));
    };
    let exp = meta_expire_ms(&meta);
    if exp == 0 {
        return Ok(RespValue::Integer(-1));
    }
    let rem_ms = exp.saturating_sub(ctx.now_ms);
    let val = if millis {
        rem_ms
    } else {
        rem_ms.saturating_add(500) / 1000
    };
    Ok(RespValue::Integer(val as i64))
}

fn cmd_persist(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let mk = encode_meta_key(&args[0]);
    let Some(raw) = ctx.overlay.get_pinned(CfKind::Meta, &mk)? else {
        return Ok(RespValue::Integer(0));
    };
    let hdr = decode_meta_header(&raw)?;
    if is_expired(hdr.expire_ms, ctx.now_ms) || hdr.expire_ms == 0 {
        return Ok(RespValue::Integer(0));
    }
    let mut updated = raw.to_vec();
    patch_expire_ms(&mut updated, 0)?;
    ctx.overlay.put(CfKind::Meta, mk, updated);
    Ok(RespValue::Integer(1))
}

fn collect_live_keys(
    view: &dyn StoreView,
    now_ms: u64,
    pattern: Option<&[u8]>,
    type_filter: Option<&str>,
) -> Result<Vec<Vec<u8>>> {
    let mut out = Vec::new();
    view.scan_range(CfKind::Meta, &[], None, false, &mut |k, v| {
        let Ok(hdr) = decode_meta_header(v) else {
            return Ok(true);
        };
        if is_expired(hdr.expire_ms, now_ms) {
            return Ok(true);
        }
        if let Some(tf) = type_filter
            && !type_str(hdr.data_type).eq_ignore_ascii_case(tf)
        {
            return Ok(true);
        }
        let Ok((_, user_key)) = decode_meta_key(k) else {
            return Ok(true);
        };
        if pattern.is_some_and(|pat| !glob_match(pat, user_key)) {
            return Ok(true);
        }
        out.push(user_key.to_vec());
        Ok(true)
    })?;
    Ok(out)
}

fn cmd_keys(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let keys = collect_live_keys(ctx.overlay, ctx.now_ms, Some(&args[0]), None)?;
    Ok(RespValue::Array(Some(
        keys.into_iter().map(bulk_vec).collect(),
    )))
}

fn cmd_scan(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let cursor = parse_u64(&args[0])? as usize;
    let mut pattern: Option<Bytes> = None;
    let mut count = 10usize;
    let mut type_filter: Option<String> = None;
    let mut i = 1usize;
    while i < args.len() {
        let opt = String::from_utf8_lossy(&args[i]).to_ascii_uppercase();
        if i + 1 >= args.len() {
            return Err(Error::Syntax("syntax error".into()));
        }
        match opt.as_str() {
            "MATCH" => pattern = Some(args[i + 1].clone()),
            "COUNT" => {
                let c = parse_i64(&args[i + 1])?;
                if c <= 0 {
                    return Err(Error::Syntax("syntax error".into()));
                }
                count = c as usize;
            }
            "TYPE" => type_filter = Some(String::from_utf8_lossy(&args[i + 1]).to_string()),
            _ => return Err(Error::Syntax("syntax error".into())),
        }
        i += 2;
    }
    let keys = collect_live_keys(
        ctx.overlay,
        ctx.now_ms,
        pattern.as_deref(),
        type_filter.as_deref(),
    )?;
    if cursor >= keys.len() {
        return Ok(RespValue::Array(Some(vec![
            bulk_vec(b"0".to_vec()),
            RespValue::Array(Some(Vec::new())),
        ])));
    }
    let end = cursor.saturating_add(count).min(keys.len());
    let next_cursor = if end >= keys.len() { 0 } else { end };
    let batch: Vec<RespValue> = keys[cursor..end].iter().cloned().map(bulk_vec).collect();
    Ok(RespValue::Array(Some(vec![
        bulk_vec(next_cursor.to_string().into_bytes()),
        RespValue::Array(Some(batch)),
    ])))
}

fn cmd_ping(args: &[Bytes]) -> Result<RespValue> {
    if args.is_empty() {
        Ok(RespValue::SimpleString("PONG".into()))
    } else if args.len() == 1 {
        Ok(bulk_vec(args[0].to_vec()))
    } else {
        Err(Error::WrongArity("ping".into()))
    }
}

fn cmd_time(ctx: &ExecCtx<'_, '_>) -> Result<RespValue> {
    let (sec, usec) = ctx.engine.clock().now_sec_usec();
    Ok(RespValue::Array(Some(vec![
        bulk_vec(sec.to_string().into_bytes()),
        bulk_vec(usec.to_string().into_bytes()),
    ])))
}

fn cmd_dbsize(ctx: &ExecCtx<'_, '_>) -> Result<RespValue> {
    let keys = collect_live_keys(ctx.overlay, ctx.now_ms, None, None)?;
    Ok(RespValue::Integer(keys.len() as i64))
}

fn cmd_flush(ctx: &mut ExecCtx<'_, '_>) -> Result<RespValue> {
    let mut keys = Vec::new();
    ctx.overlay
        .scan_range(CfKind::Meta, &[], None, false, &mut |k, _| {
            keys.push(k.to_vec());
            Ok(true)
        })?;
    for mk in keys {
        ctx.overlay.delete(CfKind::Meta, mk);
    }
    Ok(ok_resp())
}

fn cmd_object(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::engine::{CommandEngine, ManualClock};
    use crate::storage::StorageOp;
    use crate::storage::view::tests::MemStoreView;

    fn exec(
        engine: &CommandEngine,
        base: &MemStoreView,
        cmd: &str,
        args: &[&[u8]],
    ) -> Result<RespValue> {
        let b_args: Vec<Bytes> = args.iter().map(|a| Bytes::copy_from_slice(a)).collect();
        let (resp, batch) = engine.execute(base, cmd, &b_args)?;
        for op in batch.ops() {
            match op {
                StorageOp::Put { cf, key, value } => base.insert(*cf, key, value),
                StorageOp::Delete { cf, key } => {
                    base.cfs[*cf as usize].write().remove(key);
                }
                StorageOp::DeleteRange { .. } => {}
            }
        }
        Ok(resp)
    }

    #[test]
    fn eng_key_01_expire_flags_and_manual_clock() {
        let clock = Arc::new(ManualClock::new(10_000));
        let engine = CommandEngine::with_clock(1, clock.clone()).expect("engine");
        let base = MemStoreView::default();

        exec(&engine, &base, "SET", &[b"k", b"v"]).expect("set");
        assert_eq!(
            exec(&engine, &base, "EXPIRE", &[b"k", b"10", b"XX"]).expect("xx0"),
            RespValue::Integer(0)
        );
        assert_eq!(
            exec(&engine, &base, "EXPIRE", &[b"k", b"10", b"NX"]).expect("nx1"),
            RespValue::Integer(1)
        );
        assert_eq!(
            exec(&engine, &base, "EXPIRE", &[b"k", b"5", b"GT"]).expect("gt0"),
            RespValue::Integer(0)
        );
        assert_eq!(
            exec(&engine, &base, "EXPIRE", &[b"k", b"20", b"GT"]).expect("gt1"),
            RespValue::Integer(1)
        );
        assert_eq!(
            exec(&engine, &base, "PERSIST", &[b"k"]).expect("persist"),
            RespValue::Integer(1)
        );
        assert_eq!(
            exec(&engine, &base, "TTL", &[b"k"]).expect("ttl-1"),
            RespValue::Integer(-1)
        );

        exec(&engine, &base, "EXPIRE", &[b"k", b"5"]).expect("exp5");
        clock.advance_ms(5_001);
        assert_eq!(
            exec(&engine, &base, "EXISTS", &[b"k"]).expect("ex0"),
            RespValue::Integer(0)
        );
    }

    #[test]
    fn eng_key_02_dump_restore_and_scan_time_flush() {
        let clock = Arc::new(ManualClock::new(50_000));
        let engine = CommandEngine::with_clock(1, clock).expect("engine");
        let base = MemStoreView::default();

        exec(
            &engine,
            &base,
            "HSET",
            &[b"src", b"f1", b"v1", b"f2", b"\x00\x01"],
        )
        .expect("hset");
        exec(&engine, &base, "EXPIRE", &[b"src", b"60"]).expect("exp");
        let RespValue::BulkString(Some(dumped)) =
            exec(&engine, &base, "DUMP", &[b"src"]).expect("dump")
        else {
            panic!("dump bulk");
        };

        exec(&engine, &base, "RESTORE", &[b"dst", b"60000", &dumped]).expect("restore");
        assert!(matches!(
            exec(&engine, &base, "RESTORE", &[b"dst", b"60000", &dumped]),
            Err(Error::BusyKey)
        ));
        assert_eq!(
            exec(&engine, &base, "HGET", &[b"dst", b"f2"]).expect("hget"),
            bulk_vec(b"\x00\x01".to_vec())
        );
        assert_eq!(
            exec(&engine, &base, "DBSIZE", &[]).expect("dbsize"),
            RespValue::Integer(2)
        );
        assert_eq!(
            exec(&engine, &base, "TIME", &[]).expect("time"),
            RespValue::Array(Some(vec![
                bulk_vec(b"50".to_vec()),
                bulk_vec(b"0".to_vec())
            ]))
        );
        let _ = exec(
            &engine,
            &base,
            "SCAN",
            &[b"0", b"MATCH", b"d*", b"COUNT", b"10"],
        )
        .expect("scan");
        exec(&engine, &base, "FLUSHDB", &[]).expect("flush");
        assert_eq!(
            exec(&engine, &base, "DBSIZE", &[]).expect("db0"),
            RespValue::Integer(0)
        );
    }

    #[test]
    fn object_subcommands_and_lazy_expiry_with_manual_clock() {
        let clock = Arc::new(ManualClock::new(20_000));
        let engine = CommandEngine::with_clock(1, clock.clone()).expect("engine");
        let base = MemStoreView::default();

        exec(&engine, &base, "SET", &[b"ok", b"v", b"EX", b"5"]).expect("set");
        assert_eq!(
            exec(&engine, &base, "OBJECT", &[b"ENCODING", b"ok"]).expect("enc"),
            bulk_vec(b"String".to_vec())
        );
        assert_eq!(
            exec(&engine, &base, "OBJECT", &[b"REFCOUNT", b"ok"]).expect("ref"),
            RespValue::Integer(1)
        );
        assert_eq!(
            exec(&engine, &base, "OBJECT", &[b"IDLETIME", b"ok"]).expect("idle"),
            RespValue::Integer(0)
        );
        assert_eq!(
            exec(&engine, &base, "OBJECT", &[b"FREQ", b"ok"]).expect("freq"),
            RespValue::Integer(0)
        );

        clock.advance_ms(5_001);
        assert_eq!(
            exec(&engine, &base, "OBJECT", &[b"ENCODING", b"ok"]).expect("exp enc"),
            RespValue::BulkString(None)
        );
        assert_eq!(
            exec(&engine, &base, "OBJECT", &[b"REFCOUNT", b"ok"]).expect("exp ref"),
            RespValue::BulkString(None)
        );
        assert!(exec(&engine, &base, "OBJECT", &[b"BOGUS", b"ok"]).is_err());
        assert!(exec(&engine, &base, "OBJECT", &[b"ENCODING"]).is_err());
    }
}
