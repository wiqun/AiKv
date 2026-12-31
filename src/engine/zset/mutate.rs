//! ZSet 写入, 删除与弹出命令 (`ZADD`, `ZREM`, `ZINCRBY`, `ZPOPMIN`, `ZPOPMAX`).

use bytes::Bytes;
use rustc_hash::FxHashSet;

use crate::codec::{
    SubkeyTag, decode_subkey, encode_subkey, encode_subkey_prefix, prefix_upper_bound,
    validate_collection_element, validate_collection_key,
};
use crate::common::{Error, Result};
use crate::engine::context::{
    ExecCtx, bulk_vec, format_f64, nil_bulk, parse_f64_allow_inf, parse_i64,
};
use crate::engine::zset::{
    decode_zscore_payload, load_zset_meta, read_member_score, save_zset_meta, zscore_subkey,
};
use crate::protocol::RespValue;
use crate::storage::{CfKind, StoreView};

#[derive(Default)]
struct ZAddOpts {
    nx: bool,
    xx: bool,
    gt: bool,
    lt: bool,
    ch: bool,
    incr: bool,
}

fn parse_zadd_opts(args: &[Bytes]) -> Result<(ZAddOpts, usize)> {
    let mut opts = ZAddOpts::default();
    let mut idx = 0usize;
    while idx < args.len() {
        let token = &args[idx];
        if token.eq_ignore_ascii_case(b"NX") {
            opts.nx = true;
        } else if token.eq_ignore_ascii_case(b"XX") {
            opts.xx = true;
        } else if token.eq_ignore_ascii_case(b"GT") {
            opts.gt = true;
        } else if token.eq_ignore_ascii_case(b"LT") {
            opts.lt = true;
        } else if token.eq_ignore_ascii_case(b"CH") {
            opts.ch = true;
        } else if token.eq_ignore_ascii_case(b"INCR") {
            opts.incr = true;
        } else {
            break;
        }
        idx += 1;
    }
    if opts.nx && opts.xx {
        return Err(Error::Syntax(
            "XX and NX options at the same time are not compatible".into(),
        ));
    }
    if opts.gt && opts.lt {
        return Err(Error::Syntax(
            "GT, LT, and/or NX options at the same time are not compatible".into(),
        ));
    }
    if opts.nx && (opts.gt || opts.lt) {
        return Err(Error::Syntax(
            "GT, LT, and/or NX options at the same time are not compatible".into(),
        ));
    }
    let rem = args.len() - idx;
    if rem == 0 || !rem.is_multiple_of(2) || (opts.incr && rem != 2) {
        return Err(Error::Syntax("syntax error".into()));
    }
    Ok((opts, idx))
}

fn should_update_score(opts: &ZAddOpts, old_score: Option<f64>, new_score: f64) -> bool {
    match old_score {
        None => !opts.xx,
        Some(old) => {
            if opts.nx {
                return false;
            }
            if opts.gt && new_score <= old {
                return false;
            }
            if opts.lt && new_score >= old {
                return false;
            }
            true
        }
    }
}

struct ZAddStats {
    size: u64,
    added: i64,
    changed: i64,
    incr_result: Option<f64>,
    check_existing: bool,
}

fn apply_zadd_pair(
    ctx: &mut ExecCtx<'_, '_>,
    key: &[u8],
    version: u64,
    opts: &ZAddOpts,
    req_score: f64,
    member: &[u8],
    stats: &mut ZAddStats,
) -> Result<()> {
    let old_score = if stats.check_existing {
        read_member_score(ctx.overlay, key, version, member)?
    } else {
        None
    };
    let target_score = if opts.incr {
        let next = old_score.unwrap_or(0.0) + req_score;
        if next.is_nan() {
            return Err(Error::Command(
                "resulting score is not a number (NaN)".into(),
            ));
        }
        next
    } else {
        req_score
    };
    if !should_update_score(opts, old_score, target_score) {
        return Ok(());
    }
    stats.incr_result = Some(target_score);
    write_zset_member_score(ctx, key, version, member, old_score, target_score, stats)
}

fn write_zset_member_score(
    ctx: &mut ExecCtx<'_, '_>,
    key: &[u8],
    version: u64,
    member: &[u8],
    old_score: Option<f64>,
    target_score: f64,
    stats: &mut ZAddStats,
) -> Result<()> {
    if let Some(old) = old_score {
        if old != target_score {
            ctx.overlay
                .delete(CfKind::Subkey, zscore_subkey(key, version, old, member)?);
            ctx.overlay.put(
                CfKind::Subkey,
                zscore_subkey(key, version, target_score, member)?,
                Vec::new(),
            );
            ctx.overlay.put(
                CfKind::Subkey,
                encode_subkey(key, version, SubkeyTag::ZSetMember, member),
                target_score.to_be_bytes().to_vec(),
            );
            stats.changed += 1;
        }
    } else {
        ctx.overlay.put(
            CfKind::Subkey,
            zscore_subkey(key, version, target_score, member)?,
            Vec::new(),
        );
        ctx.overlay.put(
            CfKind::Subkey,
            encode_subkey(key, version, SubkeyTag::ZSetMember, member),
            target_score.to_be_bytes().to_vec(),
        );
        stats.size += 1;
        stats.added += 1;
        stats.changed += 1;
    }
    Ok(())
}

pub(super) fn cmd_zadd(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let key = &args[0];
    validate_collection_key(key)?;
    let (opts, start) = parse_zadd_opts(&args[1..])?;
    let pairs = &args[1 + start..];
    let mut parsed_pairs = Vec::with_capacity(pairs.len() / 2);
    for chunk in pairs.as_chunks::<2>().0 {
        let sc = parse_f64_allow_inf(&chunk[0])?;
        validate_collection_element(&chunk[1])?;
        parsed_pairs.push((sc, &chunk[1]));
    }
    let existing_meta = load_zset_meta(ctx.overlay, key, ctx.now_ms)?;
    let existed = existing_meta.is_some();
    let (expire_ms, version, orig_size) = match existing_meta {
        Some(m) => m,
        None => (0, ctx.engine.versions().next_version_at(ctx.now_ms), 0),
    };
    let mut stats = ZAddStats {
        size: orig_size,
        added: 0,
        changed: 0,
        incr_result: None,
        check_existing: existed || parsed_pairs.len() > 1,
    };
    for (sc, member) in parsed_pairs {
        apply_zadd_pair(ctx, key, version, &opts, sc, member, &mut stats)?;
    }
    if stats.size > 0 && (!existed || stats.size != orig_size) {
        save_zset_meta(ctx, key, expire_ms, version, stats.size);
    }
    if opts.incr {
        return Ok(match stats.incr_result {
            Some(s) => bulk_vec(format_f64(s).into_bytes()),
            None => nil_bulk(),
        });
    }
    Ok(RespValue::Integer(if opts.ch {
        stats.changed
    } else {
        stats.added
    }))
}

pub(super) fn cmd_zrem(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let key = &args[0];
    let Some((expire_ms, version, mut size)) = load_zset_meta(ctx.overlay, key, ctx.now_ms)? else {
        return Ok(RespValue::Integer(0));
    };
    let members = &args[1..];
    if members.len() == 1 {
        let member_sk = encode_subkey(key, version, SubkeyTag::ZSetMember, &members[0]);
        if let Some(raw) = ctx.overlay.get_pinned(CfKind::Subkey, &member_sk)? {
            let arr: [u8; 8] = raw
                .as_ref()
                .try_into()
                .map_err(|_| Error::Codec("invalid ZSetMember score".into()))?;
            let old_score = f64::from_be_bytes(arr);
            ctx.overlay.delete(CfKind::Subkey, member_sk);
            ctx.overlay.delete(
                CfKind::Subkey,
                zscore_subkey(key, version, old_score, &members[0])?,
            );
            size = size.saturating_sub(1);
            save_zset_meta(ctx, key, expire_ms, version, size);
            return Ok(RespValue::Integer(1));
        }
        return Ok(RespValue::Integer(0));
    }
    let prefix = encode_subkey_prefix(key, version, SubkeyTag::ZSetMember);
    let has_dup = if members.len() <= 1 {
        false
    } else if members.len() <= 16 {
        members
            .iter()
            .enumerate()
            .any(|(i, member)| members[..i].iter().any(|prev| prev == member))
    } else {
        let mut seen = FxHashSet::default();
        members.iter().any(|member| !seen.insert(member))
    };
    if has_dup {
        // 重复 member 必须按出现顺序逐条删除, 避免批量快照重复扣减 size.
        let mut removed = 0i64;
        for member in members {
            let member_sk = encode_subkey(key, version, SubkeyTag::ZSetMember, member);
            if let Some(raw) = ctx.overlay.get_pinned(CfKind::Subkey, &member_sk)? {
                let arr: [u8; 8] = raw
                    .as_ref()
                    .try_into()
                    .map_err(|_| Error::Codec("invalid ZSetMember score".into()))?;
                let old_score = f64::from_be_bytes(arr);
                ctx.overlay.delete(CfKind::Subkey, member_sk);
                ctx.overlay.delete(
                    CfKind::Subkey,
                    zscore_subkey(key, version, old_score, member)?,
                );
                size = size.saturating_sub(1);
                removed += 1;
            }
        }
        if removed > 0 {
            save_zset_meta(ctx, key, expire_ms, version, size);
        }
        return Ok(RespValue::Integer(removed));
    }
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
    let raws = if members.len() >= 16 {
        ctx.overlay.multi_get_pinned(CfKind::Subkey, &key_refs)?
    } else {
        let mut out = Vec::with_capacity(members.len());
        for key in &key_refs {
            out.push(ctx.overlay.get_pinned(CfKind::Subkey, key)?);
        }
        out
    };
    let mut removed = 0i64;
    for (idx, raw) in raws.iter().enumerate() {
        let Some(raw) = raw else {
            continue;
        };
        let arr: [u8; 8] = raw
            .as_ref()
            .try_into()
            .map_err(|_| Error::Codec("invalid ZSetMember score".into()))?;
        let old_score = f64::from_be_bytes(arr);
        let member = &members[idx];
        let (start, end) = ranges[idx];
        ctx.overlay.delete(CfKind::Subkey, buf[start..end].to_vec());
        ctx.overlay.delete(
            CfKind::Subkey,
            zscore_subkey(key, version, old_score, member)?,
        );
        size = size.saturating_sub(1);
        removed += 1;
    }
    if removed > 0 {
        save_zset_meta(ctx, key, expire_ms, version, size);
    }
    Ok(RespValue::Integer(removed))
}

pub(super) fn cmd_zincrby(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let synth = [
        args[0].clone(),
        Bytes::from_static(b"INCR"),
        args[1].clone(),
        args[2].clone(),
    ];
    cmd_zadd(ctx, &synth)
}

pub(super) fn cmd_zpop(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes], max: bool) -> Result<RespValue> {
    if args.len() > 2 {
        return Err(Error::Syntax("syntax error".into()));
    }
    let count = if args.len() == 2 {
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
    let Some((expire_ms, version, mut size)) = load_zset_meta(ctx.overlay, &args[0], ctx.now_ms)?
    else {
        return Ok(RespValue::Array(Some(Vec::new())));
    };
    if count == 0 {
        return Ok(RespValue::Array(Some(Vec::new())));
    }
    let prefix = encode_subkey_prefix(&args[0], version, SubkeyTag::ZSetScore);
    let end = prefix_upper_bound(&prefix);
    let mut popped = Vec::new();
    ctx.overlay
        .scan_range(CfKind::Subkey, &prefix, end.as_deref(), max, &mut |k, _| {
            let dec = decode_subkey(k)?;
            let (score, member) = decode_zscore_payload(dec.payload)?;
            popped.push((k.to_vec(), member.to_vec(), score));
            Ok(popped.len() < count)
        })?;
    let mut out = Vec::with_capacity(popped.len() * 2);
    for (score_sk, member, score) in popped {
        ctx.overlay.delete(CfKind::Subkey, score_sk);
        ctx.overlay.delete(
            CfKind::Subkey,
            encode_subkey(&args[0], version, SubkeyTag::ZSetMember, &member),
        );
        size = size.saturating_sub(1);
        out.push(bulk_vec(member));
        out.push(bulk_vec(format_f64(score).into_bytes()));
    }
    save_zset_meta(ctx, &args[0], expire_ms, version, size);
    Ok(RespValue::Array(Some(out)))
}
