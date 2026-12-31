//! Set 基础增删查命令 (`SADD`, `SREM`, `SISMEMBER`, `SMISMEMBER`, `SMEMBERS`, `SCARD`).

use bytes::Bytes;

use crate::codec::{
    SubkeyTag, encode_subkey, encode_subkey_prefix, validate_collection_element,
    validate_collection_key,
};
use crate::common::Result;
use crate::engine::context::{ExecCtx, bulk_vec};
use crate::engine::set::{load_set_meta, save_set_meta, scan_members};
use crate::protocol::RespValue;
use crate::storage::{CfKind, StoreView};

pub(super) fn cmd_sadd(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let key = &args[0];
    validate_collection_key(key)?;
    for m in &args[1..] {
        validate_collection_element(m)?;
    }
    let (expire_ms, version, mut size) = match load_set_meta(ctx.overlay, key, ctx.now_ms)? {
        Some(m) => m,
        None => (0, ctx.engine.versions().next_version_at(ctx.now_ms), 0),
    };
    let mut added = 0i64;
    for m in &args[1..] {
        let sk = encode_subkey(key, version, SubkeyTag::Set, m);
        if ctx.overlay.get_pinned(CfKind::Subkey, &sk)?.is_none() {
            ctx.overlay.put(CfKind::Subkey, sk, Vec::new());
            size += 1;
            added += 1;
        }
    }
    save_set_meta(ctx, key, expire_ms, version, size);
    Ok(RespValue::Integer(added))
}

pub(super) fn cmd_srem(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let key = &args[0];
    let Some((expire_ms, version, mut size)) = load_set_meta(ctx.overlay, key, ctx.now_ms)? else {
        return Ok(RespValue::Integer(0));
    };
    let mut removed = 0i64;
    for m in &args[1..] {
        let sk = encode_subkey(key, version, SubkeyTag::Set, m);
        if ctx.overlay.get_pinned(CfKind::Subkey, &sk)?.is_some() {
            ctx.overlay.delete(CfKind::Subkey, sk);
            size = size.saturating_sub(1);
            removed += 1;
        }
    }
    if removed > 0 {
        save_set_meta(ctx, key, expire_ms, version, size);
    }
    Ok(RespValue::Integer(removed))
}

pub(super) fn cmd_sismember(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let Some((_, version, _)) = load_set_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(RespValue::Integer(0));
    };
    let sk = encode_subkey(&args[0], version, SubkeyTag::Set, &args[1]);
    let hit = ctx.overlay.get_pinned(CfKind::Subkey, &sk)?.is_some();
    Ok(RespValue::Integer(i64::from(hit)))
}

pub(super) fn cmd_smismember(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let meta = load_set_meta(ctx.overlay, &args[0], ctx.now_ms)?;
    let members = &args[1..];
    let mut out = Vec::with_capacity(members.len());
    match meta {
        None => out.resize(members.len(), RespValue::Integer(0)),
        Some((_, version, _)) => {
            let prefix = encode_subkey_prefix(&args[0], version, SubkeyTag::Set);
            let total_len: usize = members.iter().map(|m| prefix.len() + m.len()).sum();
            let mut buf = Vec::with_capacity(total_len);
            let mut ranges = Vec::with_capacity(members.len());
            for member in members {
                let start = buf.len();
                buf.extend_from_slice(&prefix);
                buf.extend_from_slice(member);
                ranges.push((start, buf.len()));
            }
            let key_refs: Vec<&[u8]> = ranges.iter().map(|&(s, e)| &buf[s..e]).collect();
            let raws = ctx.overlay.multi_get_pinned(CfKind::Subkey, &key_refs)?;
            for raw in raws {
                out.push(RespValue::Integer(i64::from(raw.is_some())));
            }
        }
    }
    Ok(RespValue::Array(Some(out)))
}

pub(super) fn cmd_smembers(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let Some((_, version, _)) = load_set_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(RespValue::Array(Some(Vec::new())));
    };
    let members = scan_members(ctx.overlay, &args[0], version)?;
    Ok(RespValue::Array(Some(
        members.into_iter().map(bulk_vec).collect(),
    )))
}

pub(super) fn cmd_scard(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let Some((_, _, size)) = load_set_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(RespValue::Integer(0));
    };
    Ok(RespValue::Integer(size as i64))
}
