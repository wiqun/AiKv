//! String 类命令实现 (19 条): `GET`/`SET`/`MGET`/`MSET`/`SETRANGE`/`APPEND`/`INCR*` 等.

use bytes::Bytes;

use crate::codec::{DataType, MetaValue, encode_meta_key, normalize_slice_bounds};
use crate::common::{Error, Result};
use crate::engine::context::{
    ExecCtx, MAX_PROTO_BULK_LEN, blob_byte_len, bulk_vec, format_f64, load_live_meta,
    load_typed_meta, meta_expire_ms, mutate_string_region, nil_bulk, ok_resp, parse_f64_finite,
    parse_i64, read_blob, read_string_slice, write_blob,
};
use crate::protocol::RespValue;
use crate::storage::CfKind;

pub(crate) fn dispatch(ctx: &mut ExecCtx<'_, '_>, cmd: &str, args: &[Bytes]) -> Result<RespValue> {
    match cmd {
        "GET" => cmd_get(ctx, args),
        "SET" => cmd_set(ctx, args),
        "SETNX" => cmd_setnx(ctx, args),
        "SETEX" => cmd_setex(ctx, args, 1000),
        "PSETEX" => cmd_setex(ctx, args, 1),
        "GETSET" => cmd_getset(ctx, args),
        "MGET" => cmd_mget(ctx, args),
        "MSET" => cmd_mset(ctx, args),
        "MSETNX" => cmd_msetnx(ctx, args),
        "STRLEN" => cmd_strlen(ctx, args),
        "GETRANGE" | "SUBSTR" => cmd_getrange(ctx, args),
        "SETRANGE" => cmd_setrange(ctx, args),
        "APPEND" => cmd_append(ctx, args),
        "INCR" => cmd_incr_by(ctx, &args[0], 1),
        "DECR" => cmd_incr_by(ctx, &args[0], -1),
        "INCRBY" => {
            let delta = parse_i64(&args[1])?;
            cmd_incr_by(ctx, &args[0], delta)
        }
        "DECRBY" => {
            let delta = parse_i64(&args[1])?;
            let neg = delta.checked_neg().ok_or(Error::NotInteger)?;
            cmd_incr_by(ctx, &args[0], neg)
        }
        "INCRBYFLOAT" => cmd_incrbyfloat(ctx, args),
        _ => Err(Error::UnknownCommand(cmd.to_string())),
    }
}

fn cmd_get(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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

fn cmd_set(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let key = &args[0];
    let val = &args[1];
    let opts = parse_set_options(&args[2..], ctx.now_ms)?;
    let existing = load_live_meta(ctx.overlay, key, ctx.now_ms)?;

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

fn cmd_setnx(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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

fn cmd_setex(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes], unit_ms: u64) -> Result<RespValue> {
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

fn cmd_getset(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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

fn cmd_mget(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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

fn cmd_mset(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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

fn cmd_msetnx(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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

fn cmd_strlen(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let Some(meta) = load_typed_meta(ctx.overlay, &args[0], ctx.now_ms, DataType::String)? else {
        return Ok(RespValue::Integer(0));
    };
    Ok(RespValue::Integer(blob_byte_len(&meta)? as i64))
}

fn cmd_getrange(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let start = parse_i64(&args[1])?;
    let end = parse_i64(&args[2])?;
    let Some(meta) = load_typed_meta(ctx.overlay, &args[0], ctx.now_ms, DataType::String)? else {
        return Ok(bulk_vec(Vec::new()));
    };
    let total = blob_byte_len(&meta)?;
    let Some((s, e)) = normalize_slice_bounds(total, start as isize, end as isize) else {
        return Ok(bulk_vec(Vec::new()));
    };
    let slice = read_string_slice(ctx.overlay, &args[0], &meta, s, e - s + 1)?;
    Ok(bulk_vec(slice))
}

fn cmd_setrange(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let offset_i64 = parse_i64(&args[1])?;
    if offset_i64 < 0 {
        return Err(Error::Command("offset is out of range".into()));
    }
    let offset = offset_i64 as usize;
    let patch = &args[2];
    let existing = load_typed_meta(ctx.overlay, &args[0], ctx.now_ms, DataType::String)?;
    if patch.is_empty() {
        let len = match &existing {
            Some(meta) => blob_byte_len(meta)?,
            None => 0,
        };
        return Ok(RespValue::Integer(len as i64));
    }
    let new_len = mutate_string_region(ctx, &args[0], existing, offset, patch)?;
    Ok(RespValue::Integer(new_len as i64))
}

fn cmd_append(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let existing = load_typed_meta(ctx.overlay, &args[0], ctx.now_ms, DataType::String)?;
    let cur_len = match &existing {
        Some(meta) => blob_byte_len(meta)?,
        None => 0,
    };
    if args[1].is_empty() {
        return Ok(RespValue::Integer(cur_len as i64));
    }
    if cur_len.saturating_add(args[1].len()) > MAX_PROTO_BULK_LEN {
        return Err(Error::Command(
            "string exceeds maximum allowed size (512MB)".into(),
        ));
    }
    let new_len = mutate_string_region(ctx, &args[0], existing, cur_len, &args[1])?;
    Ok(RespValue::Integer(new_len as i64))
}

fn cmd_incr_by(ctx: &mut ExecCtx<'_, '_>, key: &[u8], delta: i64) -> Result<RespValue> {
    let existing = load_typed_meta(ctx.overlay, key, ctx.now_ms, DataType::String)?;
    let (expire_ms, cur_val) = match &existing {
        Some(meta) => {
            let bytes = read_blob(ctx.overlay, key, meta)?;
            (meta_expire_ms(meta), parse_i64(&bytes)?)
        }
        None => (0, 0),
    };
    let next = cur_val.checked_add(delta).ok_or(Error::NotInteger)?;
    let next_bytes = next.to_string().into_bytes();
    write_blob(
        ctx.overlay,
        ctx.engine.versions(),
        ctx.now_ms,
        key,
        DataType::String,
        expire_ms,
        &next_bytes,
    )?;
    Ok(RespValue::Integer(next))
}

fn cmd_incrbyfloat(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let delta = parse_f64_finite(&args[1])?;
    let existing = load_typed_meta(ctx.overlay, &args[0], ctx.now_ms, DataType::String)?;
    let (expire_ms, cur_val) = match &existing {
        Some(meta) => {
            let bytes = read_blob(ctx.overlay, &args[0], meta)?;
            (meta_expire_ms(meta), parse_f64_finite(&bytes)?)
        }
        None => (0, 0.0),
    };
    let next = cur_val + delta;
    if !next.is_finite() {
        return Err(Error::Command(
            "increment would produce NaN or Infinity".into(),
        ));
    }
    let formatted = format_f64(next);
    write_blob(
        ctx.overlay,
        ctx.engine.versions(),
        ctx.now_ms,
        &args[0],
        DataType::String,
        expire_ms,
        formatted.as_bytes(),
    )?;
    Ok(bulk_vec(formatted.into_bytes()))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::common::{CHUNKED_STRING_SEGMENT_BYTES, INLINE_STRING_THRESHOLD_BYTES};
    use crate::engine::{CommandEngine, ManualClock};
    use crate::storage::view::StoreView;
    use crate::storage::view::tests::MemStoreView;
    use crate::storage::{CfKind, StorageOp};

    fn new_engine() -> (CommandEngine, Arc<ManualClock>) {
        let clock = Arc::new(ManualClock::new(1_000_000));
        let engine = CommandEngine::with_clock(1, clock.clone()).expect("engine");
        (engine, clock)
    }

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
    fn eng_str_01_set_ttl_drop_vs_keepttl_and_rmw_preserve() {
        let (engine, clock) = new_engine();
        let base = MemStoreView::default();

        assert_eq!(
            exec(&engine, &base, "SET", &[b"k", b"v1", b"EX", b"30", b"NX"]).expect("nx"),
            RespValue::SimpleString("OK".into())
        );
        assert_eq!(
            exec(&engine, &base, "TTL", &[b"k"]).expect("ttl1"),
            RespValue::Integer(30)
        );
        assert_eq!(
            exec(&engine, &base, "SET", &[b"k", b"v2"]).expect("bare set"),
            RespValue::SimpleString("OK".into())
        );
        assert_eq!(
            exec(&engine, &base, "TTL", &[b"k"]).expect("ttl cleared"),
            RespValue::Integer(-1)
        );

        exec(&engine, &base, "SET", &[b"k", b"10", b"EX", b"20"]).expect("with ex");
        exec(&engine, &base, "SET", &[b"k", b"15", b"KEEPTTL"]).expect("keepttl");
        assert_eq!(
            exec(&engine, &base, "TTL", &[b"k"]).expect("ttl kept"),
            RespValue::Integer(20)
        );
        assert_eq!(
            exec(&engine, &base, "INCRBY", &[b"k", b"5"]).expect("incr"),
            RespValue::Integer(20)
        );
        assert_eq!(
            exec(&engine, &base, "APPEND", &[b"k", b"0"]).expect("append"),
            RespValue::Integer(3)
        );
        assert_eq!(
            exec(&engine, &base, "SETRANGE", &[b"k", b"1", b"9"]).expect("setrange"),
            RespValue::Integer(3)
        );
        assert_eq!(
            exec(&engine, &base, "TTL", &[b"k"]).expect("ttl preserved"),
            RespValue::Integer(20)
        );

        clock.advance_ms(20_001);
        assert_eq!(
            exec(&engine, &base, "GET", &[b"k"]).expect("expired"),
            RespValue::BulkString(None)
        );
    }

    #[test]
    fn eng_str_02_inline_and_chunked_1_5mib_partial_rw() {
        let (engine, _) = new_engine();
        let base = MemStoreView::default();

        // 16 KiB stays InlineString
        let blob16 = vec![b'A'; 16 * 1024];
        exec(&engine, &base, "SET", &[b"b16", &blob16]).expect("set 16k");
        let meta16 = MetaValue::decode(
            &base
                .get_pinned(CfKind::Meta, &encode_meta_key(b"b16"))
                .expect("pin")
                .expect("exists"),
        )
        .expect("dec");
        assert!(matches!(meta16, MetaValue::InlineString { .. }));

        // 1.5 MiB sparse SETRANGE promotes to ChunkedString and only writes touched 4 KiB chunk
        let off = 1_572_864 - 12;
        let off_s = off.to_string();
        assert!(off > INLINE_STRING_THRESHOLD_BYTES);
        let (_, batch) = engine
            .execute(
                &base,
                "SETRANGE",
                &[
                    Bytes::from_static(b"big"),
                    Bytes::from(off_s.clone()),
                    Bytes::from_static(b"123456789012"),
                ],
            )
            .expect("big setrange");
        assert_eq!(batch.len(), 2); // 1 Subkey chunk + 1 MetaCF
        exec(
            &engine,
            &base,
            "SETRANGE",
            &[b"big", off_s.as_bytes(), b"123456789012"],
        )
        .expect("apply");

        let end_s = (1_572_864 - 1).to_string();
        assert_eq!(
            exec(
                &engine,
                &base,
                "GETRANGE",
                &[b"big", off_s.as_bytes(), end_s.as_bytes()]
            )
            .expect("getrange"),
            RespValue::BulkString(Some(Bytes::from_static(b"123456789012")))
        );
        assert_eq!(
            exec(&engine, &base, "GETRANGE", &[b"big", b"0", b"3"]).expect("hole"),
            RespValue::BulkString(Some(Bytes::from_static(&[0u8; 4])))
        );
        assert_eq!(CHUNKED_STRING_SEGMENT_BYTES, 4096);
    }

    #[test]
    fn eng_str_03_binary_key_0x01_and_msetnx_atomicity() {
        let (engine, _) = new_engine();
        let base = MemStoreView::default();

        let bin_k = b"ok\x01str";
        let bin_v = b"\x00\x01\xffhello";
        exec(&engine, &base, "SET", &[bin_k, bin_v]).expect("bin set");
        assert_eq!(
            exec(&engine, &base, "GET", &[bin_k]).expect("bin get"),
            RespValue::BulkString(Some(Bytes::from_static(bin_v)))
        );

        assert_eq!(
            exec(
                &engine,
                &base,
                "MSETNX",
                &[bin_k, b"new", b"fresh_key", b"val"]
            )
            .expect("msetnx fail"),
            RespValue::Integer(0)
        );
        assert_eq!(
            exec(&engine, &base, "GET", &[b"fresh_key"]).expect("not written"),
            RespValue::BulkString(None)
        );
    }
}
