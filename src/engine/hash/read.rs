//! Hash 只读查询与遍历命令 (`HGET`, `HMGET`, `HEXISTS`, `HLEN`, `HKEYS`, `HVALS`, `HGETALL`).

use bytes::Bytes;

use crate::codec::{
    SubkeyTag, decode_subkey, encode_subkey_prefix, prefix_upper_bound, with_subkey,
};
use crate::common::Result;
use crate::engine::context::{ExecCtx, nil_bulk};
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
    match with_subkey(&args[0], version, SubkeyTag::Hash, &args[1], |sk| {
        ctx.overlay.get_pinned(CfKind::Subkey, sk)
    })? {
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
            let prefix = encode_subkey_prefix(&args[0], version, SubkeyTag::Hash);
            let total_len: usize = args[1..].iter().map(|f| prefix.len() + f.len()).sum();
            let mut buf = Vec::with_capacity(total_len);
            let mut ranges = Vec::with_capacity(args.len() - 1);
            for field in &args[1..] {
                let start = buf.len();
                buf.extend_from_slice(&prefix);
                buf.extend_from_slice(field);
                ranges.push((start, buf.len()));
            }
            let key_refs: Vec<&[u8]> = ranges.iter().map(|&(s, e)| &buf[s..e]).collect();
            for val in ctx.overlay.multi_get_pinned(CfKind::Subkey, &key_refs)? {
                match val {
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
    let exists = with_subkey(&args[0], version, SubkeyTag::Hash, &args[1], |sk| {
        ctx.overlay.get_pinned(CfKind::Subkey, sk)
    })?
    .is_some();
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
    let Some((_, version, size)) = load_hash_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(RespValue::Array(Some(Vec::new())));
    };
    let prefix = encode_subkey_prefix(&args[0], version, SubkeyTag::Hash);
    let prefix_len = prefix.len();
    let end = prefix_upper_bound(&prefix);
    let cap = (size as usize).min(4096);
    let mut out = Vec::with_capacity(if matches!(mode, ScanMode::Both) {
        cap.saturating_mul(2)
    } else {
        cap
    });
    ctx.overlay.scan_range(
        CfKind::Subkey,
        &prefix,
        end.as_deref(),
        false,
        &mut |k, v| {
            let field = if k.len() >= prefix_len {
                &k[prefix_len..]
            } else {
                decode_subkey(k)?.payload
            };
            match mode {
                ScanMode::Keys => {
                    out.push(RespValue::BulkString(Some(Bytes::copy_from_slice(field))))
                }
                ScanMode::Vals => out.push(RespValue::BulkString(Some(Bytes::copy_from_slice(v)))),
                ScanMode::Both => {
                    out.push(RespValue::BulkString(Some(Bytes::copy_from_slice(field))));
                    out.push(RespValue::BulkString(Some(Bytes::copy_from_slice(v))));
                }
            }
            Ok(true)
        },
    )?;
    Ok(RespValue::Array(Some(out)))
}
