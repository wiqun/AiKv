//! Key TTL 生命周期命令 (`EXPIRE`, `EXPIREAT`, `TTL`, `PTTL`, `PERSIST`).

use bytes::Bytes;

use crate::codec::{decode_meta_header, encode_meta_key, patch_expire_ms};
use crate::common::{Error, Result};
use crate::engine::context::{ExecCtx, is_expired, load_live_meta, meta_expire_ms, parse_i64};
use crate::protocol::RespValue;
use crate::storage::{CfKind, StoreView};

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

pub(super) fn cmd_expire(
    ctx: &mut ExecCtx<'_, '_>,
    args: &[Bytes],
    absolute: bool,
    millis: bool,
) -> Result<RespValue> {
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
    let unit_ms = if millis {
        val as u64
    } else {
        (val as u64).saturating_mul(1000)
    };
    let new_exp = if val <= 0 {
        1
    } else if absolute {
        unit_ms
    } else {
        ctx.now_ms.saturating_add(unit_ms)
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

pub(super) fn cmd_ttl(ctx: &ExecCtx<'_, '_>, args: &[Bytes], millis: bool) -> Result<RespValue> {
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

pub(super) fn cmd_persist(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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
