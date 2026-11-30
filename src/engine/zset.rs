//! ZSet 核心命令实现 (10 条): `ZADD`/`ZREM`/`ZSCORE`/`ZMSCORE`/`ZRANK`/`ZREVRANK`/`ZCARD`/`ZINCRBY`/`ZPOPMIN`/`ZPOPMAX`.

use bytes::Bytes;

use crate::codec::{
    DataType, MetaValue, SubkeyTag, decode_sortable_score, decode_subkey, encode_meta_key,
    encode_sortable_score, encode_subkey, encode_subkey_prefix, prefix_upper_bound,
    validate_collection_element, validate_collection_key,
};
use crate::common::{Error, Result};
use crate::engine::context::{
    ExecCtx, bulk_vec, format_f64, load_typed_meta, nil_bulk, parse_f64_allow_inf, parse_i64,
};
use crate::engine::zset_range;
use crate::protocol::RespValue;
use crate::storage::{CfKind, StoreView};

pub(crate) fn dispatch(ctx: &mut ExecCtx<'_, '_>, cmd: &str, args: &[Bytes]) -> Result<RespValue> {
    match cmd {
        "ZADD" => cmd_zadd(ctx, args),
        "ZREM" => cmd_zrem(ctx, args),
        "ZSCORE" => cmd_zscore(ctx, args),
        "ZMSCORE" => cmd_zmscore(ctx, args),
        "ZRANK" => cmd_zrank(ctx, args, false),
        "ZREVRANK" => cmd_zrank(ctx, args, true),
        "ZCARD" => cmd_zcard(ctx, args),
        "ZINCRBY" => cmd_zincrby(ctx, args),
        "ZPOPMIN" => cmd_zpop(ctx, args, false),
        "ZPOPMAX" => cmd_zpop(ctx, args, true),
        _ => zset_range::dispatch(ctx, cmd, args),
    }
}

pub(crate) fn load_zset_meta(
    view: &dyn StoreView,
    key: &[u8],
    now_ms: u64,
) -> Result<Option<(u64, u64, u64)>> {
    let Some(meta) = load_typed_meta(view, key, now_ms, DataType::ZSet)? else {
        return Ok(None);
    };
    match meta {
        MetaValue::ZSet {
            expire_ms,
            version,
            size,
        } => Ok(Some((expire_ms, version, size))),
        _ => Err(Error::WrongType),
    }
}

pub(crate) fn save_zset_meta(
    ctx: &mut ExecCtx<'_, '_>,
    key: &[u8],
    expire_ms: u64,
    version: u64,
    size: u64,
) {
    let mk = encode_meta_key(key);
    if size == 0 {
        ctx.overlay.delete(CfKind::Meta, mk);
    } else {
        let meta = MetaValue::ZSet {
            expire_ms,
            version,
            size,
        };
        ctx.overlay.put(CfKind::Meta, mk, meta.encode());
    }
}

pub(crate) fn zscore_subkey(
    key: &[u8],
    version: u64,
    score: f64,
    member: &[u8],
) -> Result<Vec<u8>> {
    let sortable = encode_sortable_score(score)?;
    let mut payload = Vec::with_capacity(8 + member.len());
    payload.extend_from_slice(&sortable);
    payload.extend_from_slice(member);
    Ok(encode_subkey(key, version, SubkeyTag::ZSetScore, &payload))
}

pub(crate) fn decode_zscore_payload(payload: &[u8]) -> Result<(f64, &[u8])> {
    if payload.len() < 8 {
        return Err(Error::Codec("truncated ZSetScore payload".into()));
    }
    let score = decode_sortable_score(&payload[..8])?;
    Ok((score, &payload[8..]))
}

fn read_member_score(
    view: &dyn StoreView,
    key: &[u8],
    version: u64,
    member: &[u8],
) -> Result<Option<f64>> {
    let sk = encode_subkey(key, version, SubkeyTag::ZSetMember, member);
    let Some(raw) = view.get_pinned(CfKind::Subkey, &sk)? else {
        return Ok(None);
    };
    let arr: [u8; 8] = raw
        .as_ref()
        .try_into()
        .map_err(|_| Error::Codec("invalid ZSetMember score".into()))?;
    Ok(Some(f64::from_be_bytes(arr)))
}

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
        let token = String::from_utf8_lossy(&args[idx]).to_ascii_uppercase();
        match token.as_str() {
            "NX" => opts.nx = true,
            "XX" => opts.xx = true,
            "GT" => opts.gt = true,
            "LT" => opts.lt = true,
            "CH" => opts.ch = true,
            "INCR" => opts.incr = true,
            _ => break,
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
}

fn apply_zadd_pair(
    ctx: &mut ExecCtx<'_, '_>,
    key: &[u8],
    version: u64,
    opts: &ZAddOpts,
    pair: &[Bytes; 2],
    stats: &mut ZAddStats,
) -> Result<()> {
    let req_score = parse_f64_allow_inf(&pair[0])?;
    let member = &pair[1];
    let old_score = read_member_score(ctx.overlay, key, version, member)?;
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

fn cmd_zadd(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let key = &args[0];
    validate_collection_key(key)?;
    let (opts, start) = parse_zadd_opts(&args[1..])?;
    let pairs = &args[1 + start..];
    for chunk in pairs.as_chunks::<2>().0 {
        let _ = parse_f64_allow_inf(&chunk[0])?;
        validate_collection_element(&chunk[1])?;
    }
    let (expire_ms, version, size) = match load_zset_meta(ctx.overlay, key, ctx.now_ms)? {
        Some(m) => m,
        None => (0, ctx.engine.versions().next_version_at(ctx.now_ms), 0),
    };
    let mut stats = ZAddStats {
        size,
        added: 0,
        changed: 0,
        incr_result: None,
    };
    for chunk in pairs.as_chunks::<2>().0 {
        apply_zadd_pair(ctx, key, version, &opts, chunk, &mut stats)?;
    }
    if stats.size > 0 {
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

fn cmd_zrem(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let key = &args[0];
    let Some((expire_ms, version, mut size)) = load_zset_meta(ctx.overlay, key, ctx.now_ms)? else {
        return Ok(RespValue::Integer(0));
    };
    let mut removed = 0i64;
    for member in &args[1..] {
        if let Some(old_score) = read_member_score(ctx.overlay, key, version, member)? {
            ctx.overlay.delete(
                CfKind::Subkey,
                encode_subkey(key, version, SubkeyTag::ZSetMember, member),
            );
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
    Ok(RespValue::Integer(removed))
}

fn cmd_zscore(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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

fn cmd_zmscore(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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

fn cmd_zrank(ctx: &ExecCtx<'_, '_>, args: &[Bytes], reverse: bool) -> Result<RespValue> {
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

fn cmd_zcard(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let Some((_, _, size)) = load_zset_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(RespValue::Integer(0));
    };
    Ok(RespValue::Integer(size as i64))
}

fn cmd_zincrby(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let synth = [
        args[0].clone(),
        Bytes::from_static(b"INCR"),
        args[1].clone(),
        args[2].clone(),
    ];
    cmd_zadd(ctx, &synth)
}

fn cmd_zpop(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes], max: bool) -> Result<RespValue> {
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
