//! String 数值自增自减命令 (`INCR`, `DECR`, `INCRBY`, `DECRBY`, `INCRBYFLOAT`).

use bytes::Bytes;

use crate::codec::DataType;
use crate::common::{Error, Result};
use crate::engine::context::{
    ExecCtx, bulk_vec, format_f64, load_typed_meta, meta_expire_ms, parse_f64_finite, parse_i64,
    read_blob, write_blob,
};
use crate::protocol::RespValue;

pub(super) fn cmd_incrby_arg(
    ctx: &mut ExecCtx<'_, '_>,
    args: &[Bytes],
    negate: bool,
) -> Result<RespValue> {
    let raw = parse_i64(&args[1])?;
    let delta = if negate {
        raw.checked_neg().ok_or(Error::NotInteger)?
    } else {
        raw
    };
    cmd_incr_by(ctx, &args[0], delta)
}

pub(super) fn cmd_incr_by(ctx: &mut ExecCtx<'_, '_>, key: &[u8], delta: i64) -> Result<RespValue> {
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

pub(super) fn cmd_incrbyfloat(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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
