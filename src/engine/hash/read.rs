//! Hash 只读查询与遍历命令 (`HGET`, `HMGET`, `HEXISTS`, `HLEN`, `HKEYS`, `HVALS`, `HGETALL`).

use bytes::Bytes;

use crate::codec::{
    SubkeyTag, decode_subkey, encode_subkey, encode_subkey_prefix, prefix_upper_bound,
};
use crate::common::Result;
use crate::engine::context::{ExecCtx, bulk_vec, nil_bulk};
use crate::engine::hash::load_hash_meta;
use crate::protocol::RespValue;
use crate::storage::{CfKind, StoreView};

#[derive(Clone, Copy)]
pub(super) enum ScanMode {
    Keys,
    Vals,
    Both,
}

pub(super) fn cmd_hget(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let Some((_, version, _)) = load_hash_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(nil_bulk());
    };
    let sk = encode_subkey(&args[0], version, SubkeyTag::Hash, &args[1]);
    match ctx.overlay.get_pinned(CfKind::Subkey, &sk)? {
        Some(v) => Ok(RespValue::BulkString(Some(v))),
        None => Ok(nil_bulk()),
    }
}

pub(super) fn cmd_hmget(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let meta = load_hash_meta(ctx.overlay, &args[0], ctx.now_ms)?;
    let mut out = Vec::with_capacity(args.len() - 1);
    match meta {
        None => {
            for _ in &args[1..] {
                out.push(nil_bulk());
            }
        }
        Some((_, version, _)) => {
            for field in &args[1..] {
                let sk = encode_subkey(&args[0], version, SubkeyTag::Hash, field);
                match ctx.overlay.get_pinned(CfKind::Subkey, &sk)? {
                    Some(v) => out.push(RespValue::BulkString(Some(v))),
                    None => out.push(nil_bulk()),
                }
            }
        }
    }
    Ok(RespValue::Array(Some(out)))
}

pub(super) fn cmd_hexists(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let Some((_, version, _)) = load_hash_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(RespValue::Integer(0));
    };
    let sk = encode_subkey(&args[0], version, SubkeyTag::Hash, &args[1]);
    let exists = ctx.overlay.get_pinned(CfKind::Subkey, &sk)?.is_some();
    Ok(RespValue::Integer(i64::from(exists)))
}

pub(super) fn cmd_hlen(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let Some((_, _, size)) = load_hash_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(RespValue::Integer(0));
    };
    Ok(RespValue::Integer(size as i64))
}

pub(super) fn cmd_hscan_kind(
    ctx: &ExecCtx<'_, '_>,
    args: &[Bytes],
    mode: ScanMode,
) -> Result<RespValue> {
    let Some((_, version, _)) = load_hash_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(RespValue::Array(Some(Vec::new())));
    };
    let prefix = encode_subkey_prefix(&args[0], version, SubkeyTag::Hash);
    let end = prefix_upper_bound(&prefix);
    let mut out = Vec::new();
    ctx.overlay.scan_range(
        CfKind::Subkey,
        &prefix,
        end.as_deref(),
        false,
        &mut |k, v| {
            let dec = decode_subkey(k)?;
            match mode {
                ScanMode::Keys => out.push(bulk_vec(dec.payload.to_vec())),
                ScanMode::Vals => out.push(bulk_vec(v.to_vec())),
                ScanMode::Both => {
                    out.push(bulk_vec(dec.payload.to_vec()));
                    out.push(bulk_vec(v.to_vec()));
                }
            }
            Ok(true)
        },
    )?;
    Ok(RespValue::Array(Some(out)))
}
