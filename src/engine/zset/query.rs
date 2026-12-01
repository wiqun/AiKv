//! ZSet 单点查询命令 (`ZSCORE`, `ZMSCORE`, `ZRANK`, `ZREVRANK`, `ZCARD`).

use bytes::Bytes;

use crate::codec::{SubkeyTag, encode_subkey_prefix, prefix_upper_bound};
use crate::common::Result;
use crate::engine::context::{ExecCtx, bulk_vec, format_f64, nil_bulk};
use crate::engine::zset::{load_zset_meta, read_member_score, zscore_subkey};
use crate::protocol::RespValue;
use crate::storage::{CfKind, StoreView};

pub(super) fn cmd_zscore(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let Some((_, version, _)) = load_zset_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(nil_bulk());
    };
    Ok(
        match read_member_score(ctx.overlay, &args[0], version, &args[1])? {
            Some(s) => bulk_vec(format_f64(s).into_bytes()),
            None => nil_bulk(),
        },
    )
}

pub(super) fn cmd_zmscore(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let meta = load_zset_meta(ctx.overlay, &args[0], ctx.now_ms)?;
    let mut out = Vec::with_capacity(args.len() - 1);
    match meta {
        None => out.resize(args.len() - 1, nil_bulk()),
        Some((_, version, _)) => {
            for member in &args[1..] {
                match read_member_score(ctx.overlay, &args[0], version, member)? {
                    Some(s) => out.push(bulk_vec(format_f64(s).into_bytes())),
                    None => out.push(nil_bulk()),
                }
            }
        }
    }
    Ok(RespValue::Array(Some(out)))
}

pub(super) fn cmd_zrank(ctx: &ExecCtx<'_, '_>, args: &[Bytes], reverse: bool) -> Result<RespValue> {
    let Some((_, version, _)) = load_zset_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(nil_bulk());
    };
    let Some(target_score) = read_member_score(ctx.overlay, &args[0], version, &args[1])? else {
        return Ok(nil_bulk());
    };
    let target_sk = zscore_subkey(&args[0], version, target_score, &args[1])?;
    let prefix = encode_subkey_prefix(&args[0], version, SubkeyTag::ZSetScore);
    let end = prefix_upper_bound(&prefix);
    let mut rank = 0i64;
    let mut found = false;
    ctx.overlay.scan_range(
        CfKind::Subkey,
        &prefix,
        end.as_deref(),
        reverse,
        &mut |k, _| {
            if k == target_sk.as_slice() {
                found = true;
                return Ok(false);
            }
            rank += 1;
            Ok(true)
        },
    )?;
    Ok(if found {
        RespValue::Integer(rank)
    } else {
        nil_bulk()
    })
}

pub(super) fn cmd_zcard(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let Some((_, _, size)) = load_zset_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(RespValue::Integer(0));
    };
    Ok(RespValue::Integer(size as i64))
}
