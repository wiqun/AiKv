//! String 基础读写与批量设置命令 (`GET`, `SET`, `SETNX`, `SETEX`, `PSETEX`, `GETSET`, `MGET`, `MSET`, `MSETNX`).

use bytes::Bytes;

use crate::codec::{DataType, MetaValue, encode_meta_key};
use crate::common::{Error, Result};
use crate::engine::context::{
    ExecCtx, bulk_vec, load_live_meta, load_typed_meta, meta_expire_ms, nil_bulk, ok_resp,
    parse_i64, read_blob, write_blob,
};
use crate::protocol::RespValue;
use crate::storage::CfKind;

pub(super) fn cmd_get(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let Some(meta) = load_typed_meta(ctx.overlay, &args[0], ctx.now_ms, DataType::String)? else {
        return Ok(nil_bulk());
    };
    let data = read_blob(ctx.overlay, &args[0], &meta)?;
    Ok(bulk_vec(data))
}

#[derive(Default)]
struct SetOptions {
    nx: bool,
    xx: bool,
    get: bool,
    keep_ttl: bool,
    expire_ms: Option<u64>,
}

fn parse_set_options(args: &[Bytes], now_ms: u64) -> Result<SetOptions> {
    let mut opts = SetOptions::default();
    let mut i = 0usize;
    while i < args.len() {
        let opt = String::from_utf8_lossy(&args[i]).to_ascii_uppercase();
        match opt.as_str() {
            "NX" => opts.nx = true,
            "XX" => opts.xx = true,
            "GET" => opts.get = true,
            "KEEPTTL" => {
                if opts.expire_ms.is_some() {
                    return Err(Error::Syntax("syntax error".into()));
                }
                opts.keep_ttl = true;
            }
            "EX" | "PX" | "EXAT" | "PXAT" => {
                if opts.keep_ttl || opts.expire_ms.is_some() || i + 1 >= args.len() {
                    return Err(Error::Syntax("syntax error".into()));
                }
                let raw = parse_i64(&args[i + 1])?;
                if raw <= 0 {
                    return Err(Error::Command(
                        "invalid expire time in 'set' command".into(),
                    ));
                }
                let v = raw as u64;
                let exp = match opt.as_str() {
                    "EX" => now_ms.saturating_add(v.saturating_mul(1000)),
                    "PX" => now_ms.saturating_add(v),
                    "EXAT" => v.saturating_mul(1000),
                    _ => v,
                };
                opts.expire_ms = Some(exp);
                i += 1;
            }
            _ => return Err(Error::Syntax("syntax error".into())),
        }
        i += 1;
    }
    if opts.nx && opts.xx {
        return Err(Error::Syntax(
            "XX and NX options at the same time are not compatible".into(),
        ));
    }
    Ok(opts)
}

pub(super) fn cmd_set(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let key = &args[0];
    let val = &args[1];
    let opts = parse_set_options(&args[2..], ctx.now_ms)?;
    let needs_existing = opts.nx || opts.xx || opts.get || opts.keep_ttl;
    let existing = if needs_existing {
        load_live_meta(ctx.overlay, key, ctx.now_ms)?
    } else {
        None
    };

    let prev_reply = if opts.get {
        match &existing {
            Some(meta) => {
                let bytes = read_blob(ctx.overlay, key, meta)?;
                bulk_vec(bytes)
            }
            None => nil_bulk(),
        }
    } else {
        ok_resp()
    };

    if (opts.nx && existing.is_some()) || (opts.xx && existing.is_none()) {
        return Ok(if opts.get { prev_reply } else { nil_bulk() });
    }

    let expire_ms = if opts.keep_ttl {
        existing.as_ref().map_or(0, meta_expire_ms)
    } else {
        opts.expire_ms.unwrap_or(0)
    };

    if expire_ms > 0 && expire_ms <= ctx.now_ms {
        ctx.overlay.delete(CfKind::Meta, encode_meta_key(key));
    } else {
        write_blob(
            ctx.overlay,
            ctx.engine.versions(),
            ctx.now_ms,
            key,
            DataType::String,
            expire_ms,
            val,
        )?;
    }
    Ok(prev_reply)
}

pub(super) fn cmd_setnx(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    if load_live_meta(ctx.overlay, &args[0], ctx.now_ms)?.is_some() {
        return Ok(RespValue::Integer(0));
    }
    write_blob(
        ctx.overlay,
        ctx.engine.versions(),
        ctx.now_ms,
        &args[0],
        DataType::String,
        0,
        &args[1],
    )?;
    Ok(RespValue::Integer(1))
}

pub(super) fn cmd_setex(
    ctx: &mut ExecCtx<'_, '_>,
    args: &[Bytes],
    unit_ms: u64,
) -> Result<RespValue> {
    let ttl = parse_i64(&args[1])?;
    if ttl <= 0 {
        return Err(Error::Command(
            "invalid expire time in 'setex' command".into(),
        ));
    }
    let expire_ms = ctx
        .now_ms
        .saturating_add((ttl as u64).saturating_mul(unit_ms));
    write_blob(
        ctx.overlay,
        ctx.engine.versions(),
        ctx.now_ms,
        &args[0],
        DataType::String,
        expire_ms,
        &args[2],
    )?;
    Ok(ok_resp())
}

pub(super) fn cmd_getset(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let existing = load_typed_meta(ctx.overlay, &args[0], ctx.now_ms, DataType::String)?;
    let reply = match &existing {
        Some(meta) => bulk_vec(read_blob(ctx.overlay, &args[0], meta)?),
        None => nil_bulk(),
    };
    write_blob(
        ctx.overlay,
        ctx.engine.versions(),
        ctx.now_ms,
        &args[0],
        DataType::String,
        0,
        &args[1],
    )?;
    Ok(reply)
}

pub(super) fn cmd_mget(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let mut out = Vec::with_capacity(args.len());
    for key in args {
        match load_live_meta(ctx.overlay, key, ctx.now_ms)? {
            Some(meta)
                if matches!(
                    meta,
                    MetaValue::InlineString { .. } | MetaValue::ChunkedString { .. }
                ) =>
            {
                let data = read_blob(ctx.overlay, key, &meta)?;
                out.push(bulk_vec(data));
            }
            _ => out.push(nil_bulk()),
        }
    }
    Ok(RespValue::Array(Some(out)))
}

pub(super) fn cmd_mset(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    if !args.len().is_multiple_of(2) {
        return Err(Error::WrongArity("mset".into()));
    }
    for pair in args.as_chunks::<2>().0 {
        write_blob(
            ctx.overlay,
            ctx.engine.versions(),
            ctx.now_ms,
            &pair[0],
            DataType::String,
            0,
            &pair[1],
        )?;
    }
    Ok(ok_resp())
}

pub(super) fn cmd_msetnx(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    if !args.len().is_multiple_of(2) {
        return Err(Error::WrongArity("msetnx".into()));
    }
    for pair in args.as_chunks::<2>().0 {
        if load_live_meta(ctx.overlay, &pair[0], ctx.now_ms)?.is_some() {
            return Ok(RespValue::Integer(0));
        }
    }
    for pair in args.as_chunks::<2>().0 {
        write_blob(
            ctx.overlay,
            ctx.engine.versions(),
            ctx.now_ms,
            &pair[0],
            DataType::String,
            0,
            &pair[1],
        )?;
    }
    Ok(RespValue::Integer(1))
}
