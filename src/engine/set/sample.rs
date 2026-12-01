//! Set 随机抽样与弹出命令 (`SPOP`, `SRANDMEMBER`).

use bytes::Bytes;

use crate::codec::{SubkeyTag, encode_subkey};
use crate::common::{Error, Result};
use crate::engine::context::{ExecCtx, bulk_vec, nil_bulk, parse_i64};
use crate::engine::set::{load_set_meta, save_set_meta, scan_members};
use crate::protocol::RespValue;
use crate::storage::CfKind;

fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

pub(super) fn cmd_spop(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let has_count = args.len() > 1;
    if args.len() > 2 {
        return Err(Error::Syntax("syntax error".into()));
    }
    let count = if has_count {
        let c = parse_i64(&args[1])?;
        if c < 0 {
            return Err(Error::Command(
                "value is out of range, must be positive".into(),
            ));
        }
        c as usize
    } else {
        1
    };
    let Some((expire_ms, version, mut size)) = load_set_meta(ctx.overlay, &args[0], ctx.now_ms)?
    else {
        return Ok(if has_count {
            RespValue::Array(Some(Vec::new()))
        } else {
            nil_bulk()
        });
    };
    if count == 0 {
        return Ok(RespValue::Array(Some(Vec::new())));
    }
    let mut members = scan_members(ctx.overlay, &args[0], version)?;
    let mut seed = ctx.now_ms ^ version ^ size;
    let take = count.min(members.len());
    let mut popped = Vec::with_capacity(take);
    for _ in 0..take {
        let idx = (splitmix64(&mut seed) as usize) % members.len();
        let m = members.swap_remove(idx);
        let sk = encode_subkey(&args[0], version, SubkeyTag::Set, &m);
        ctx.overlay.delete(CfKind::Subkey, sk);
        size = size.saturating_sub(1);
        popped.push(bulk_vec(m));
    }
    save_set_meta(ctx, &args[0], expire_ms, version, size);
    if has_count {
        Ok(RespValue::Array(Some(popped)))
    } else {
        Ok(popped.into_iter().next().unwrap_or_else(nil_bulk))
    }
}

pub(super) fn cmd_srandmember(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let has_count = args.len() > 1;
    if args.len() > 2 {
        return Err(Error::Syntax("syntax error".into()));
    }
    let count = if has_count { parse_i64(&args[1])? } else { 1 };
    let Some((_, version, size)) = load_set_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(if has_count {
            RespValue::Array(Some(Vec::new()))
        } else {
            nil_bulk()
        });
    };
    if count == 0 {
        return Ok(RespValue::Array(Some(Vec::new())));
    }
    let mut members = scan_members(ctx.overlay, &args[0], version)?;
    if members.is_empty() {
        return Ok(if has_count {
            RespValue::Array(Some(Vec::new()))
        } else {
            nil_bulk()
        });
    }
    let mut seed = ctx.now_ms ^ version ^ size;
    if !has_count {
        let idx = (splitmix64(&mut seed) as usize) % members.len();
        return Ok(bulk_vec(members.swap_remove(idx)));
    }
    let mut out = Vec::new();
    if count < 0 {
        let total = count.unsigned_abs() as usize;
        for _ in 0..total {
            let idx = (splitmix64(&mut seed) as usize) % members.len();
            out.push(bulk_vec(members[idx].clone()));
        }
    } else {
        let take = (count as usize).min(members.len());
        for _ in 0..take {
            let idx = (splitmix64(&mut seed) as usize) % members.len();
            out.push(bulk_vec(members.swap_remove(idx)));
        }
    }
    Ok(RespValue::Array(Some(out)))
}
