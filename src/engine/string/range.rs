//! String 长度与局部读写命令 (`STRLEN`, `GETRANGE`/`SUBSTR`, `SETRANGE`, `APPEND`).

use bytes::Bytes;

use crate::codec::{DataType, normalize_slice_bounds};
use crate::common::{Error, Result};
use crate::engine::context::{
    ExecCtx, MAX_PROTO_BULK_LEN, blob_byte_len, bulk_vec, load_typed_meta, mutate_string_region,
    parse_i64, read_string_slice,
};
use crate::protocol::RespValue;

pub(super) fn cmd_strlen(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let Some(meta) = load_typed_meta(ctx.overlay, &args[0], ctx.now_ms, DataType::String)? else {
        return Ok(RespValue::Integer(0));
    };
    Ok(RespValue::Integer(blob_byte_len(&meta)? as i64))
}

pub(super) fn cmd_getrange(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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

pub(super) fn cmd_setrange(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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

pub(super) fn cmd_append(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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
