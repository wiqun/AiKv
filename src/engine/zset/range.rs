//! ZSet 区间查询与按区间删除命令实现 (11 条).

use bytes::Bytes;

use super::{decode_zscore_payload, load_zset_meta, save_zset_meta};
use crate::codec::{
    SubkeyTag, decode_subkey, encode_sortable_score, encode_subkey, encode_subkey_prefix,
    prefix_upper_bound,
};
use crate::common::{Error, Result};
use crate::engine::context::{ExecCtx, bulk_vec, format_f64_bytes, parse_f64_allow_inf, parse_i64};
use crate::protocol::RespValue;
use crate::storage::{CfKind, StoreView};

pub(crate) fn dispatch(ctx: &mut ExecCtx<'_, '_>, cmd: &str, args: &[Bytes]) -> Result<RespValue> {
    match cmd {
        "ZRANGE" => cmd_zrange(ctx, args, false),
        "ZREVRANGE" => cmd_zrange(ctx, args, true),
        "ZRANGEBYSCORE" => cmd_zrange_score(ctx, args, false),
        "ZREVRANGEBYSCORE" => cmd_zrange_score(ctx, args, true),
        "ZRANGEBYLEX" => cmd_zrange_lex(ctx, args, false),
        "ZREVRANGEBYLEX" => cmd_zrange_lex(ctx, args, true),
        "ZCOUNT" => cmd_zcount(ctx, args),
        "ZLEXCOUNT" => cmd_zlexcount(ctx, args),
        "ZREMRANGEBYRANK" => cmd_zremrange_rank(ctx, args),
        "ZREMRANGEBYSCORE" => cmd_zremrange_score(ctx, args),
        "ZREMRANGEBYLEX" => cmd_zremrange_lex(ctx, args),
        _ => Err(Error::UnknownCommand(cmd.to_string())),
    }
}

#[derive(Clone, Copy)]
struct ScoreBound {
    val: f64,
    inclusive: bool,
}

impl ScoreBound {
    fn parse(raw: &[u8]) -> Result<Self> {
        let s = std::str::from_utf8(raw)
            .map_err(|_| Error::Command("min or max is not a float".into()))?;
        if let Some(rest) = s.strip_prefix('(') {
            let val = parse_f64_allow_inf(rest.as_bytes())
                .map_err(|_| Error::Command("min or max is not a float".into()))?;
            Ok(Self {
                val,
                inclusive: false,
            })
        } else {
            let val = parse_f64_allow_inf(s.as_bytes())
                .map_err(|_| Error::Command("min or max is not a float".into()))?;
            Ok(Self {
                val,
                inclusive: true,
            })
        }
    }

    fn matches(self, score: f64, is_min: bool) -> bool {
        if is_min {
            if self.inclusive {
                score >= self.val
            } else {
                score > self.val
            }
        } else if self.inclusive {
            score <= self.val
        } else {
            score < self.val
        }
    }
}

enum LexBound {
    Min,
    Max,
    Inclusive(Vec<u8>),
    Exclusive(Vec<u8>),
}

impl LexBound {
    fn parse(raw: &[u8]) -> Result<Self> {
        if raw == b"-" {
            return Ok(Self::Min);
        }
        if raw == b"+" {
            return Ok(Self::Max);
        }
        if let Some(rest) = raw.strip_prefix(b"[") {
            return Ok(Self::Inclusive(rest.to_vec()));
        }
        if let Some(rest) = raw.strip_prefix(b"(") {
            return Ok(Self::Exclusive(rest.to_vec()));
        }
        Err(Error::Command(
            "min or max not valid string range item".into(),
        ))
    }

    fn matches(&self, member: &[u8], is_min: bool) -> bool {
        match (self, is_min) {
            (Self::Min, true) | (Self::Max, false) => true,
            (Self::Max, true) | (Self::Min, false) => false,
            (Self::Inclusive(b), true) => member >= b.as_slice(),
            (Self::Exclusive(b), true) => member > b.as_slice(),
            (Self::Inclusive(b), false) => member <= b.as_slice(),
            (Self::Exclusive(b), false) => member < b.as_slice(),
        }
    }
}

struct RangeOpts {
    by_score: bool,
    by_lex: bool,
    rev: bool,
    with_scores: bool,
    limit: Option<(usize, usize)>,
}

fn parse_range_opts(args: &[Bytes], force_rev: bool) -> Result<RangeOpts> {
    let mut opts = RangeOpts {
        by_score: false,
        by_lex: false,
        rev: force_rev,
        with_scores: false,
        limit: None,
    };
    let mut i = 0usize;
    while i < args.len() {
        let tok = String::from_utf8_lossy(&args[i]).to_ascii_uppercase();
        match tok.as_str() {
            "BYSCORE" => opts.by_score = true,
            "BYLEX" => opts.by_lex = true,
            "REV" => opts.rev = true,
            "WITHSCORES" => opts.with_scores = true,
            "LIMIT" => {
                if i + 2 >= args.len() {
                    return Err(Error::Syntax("syntax error".into()));
                }
                let off = parse_i64(&args[i + 1])?;
                let cnt = parse_i64(&args[2 + i])?;
                let off_u = if off < 0 { 0 } else { off as usize };
                let cnt_u = if cnt < 0 { usize::MAX } else { cnt as usize };
                opts.limit = Some((off_u, cnt_u));
                i += 2;
            }
            _ => return Err(Error::Syntax("syntax error".into())),
        }
        i += 1;
    }
    if opts.by_score && opts.by_lex {
        return Err(Error::Syntax("syntax error".into()));
    }
    Ok(opts)
}

type ZSetEntry = (Vec<u8>, Vec<u8>, f64);

fn collect_rank_entries(
    ctx: &ExecCtx<'_, '_>,
    key: &[u8],
    version: u64,
    reverse: bool,
    skip: usize,
    take: usize,
) -> Result<Vec<ZSetEntry>> {
    if take == 0 {
        return Ok(Vec::new());
    }
    let prefix = encode_subkey_prefix(key, version, SubkeyTag::ZSetScore);
    let end = prefix_upper_bound(&prefix);
    let target_end = skip.saturating_add(take);
    let mut seen = 0usize;
    let mut out = Vec::with_capacity(take.min(64));
    ctx.overlay.scan_range(
        CfKind::Subkey,
        &prefix,
        end.as_deref(),
        reverse,
        &mut |k, _| {
            if seen >= skip {
                let dec = decode_subkey(k)?;
                let (score, member) = decode_zscore_payload(dec.payload)?;
                out.push((k.to_vec(), member.to_vec(), score));
            }
            seen += 1;
            Ok(seen < target_end)
        },
    )?;
    Ok(out)
}

fn format_pairs(items: Vec<(Vec<u8>, f64)>, with_scores: bool) -> RespValue {
    let cap = if with_scores {
        items.len() * 2
    } else {
        items.len()
    };
    let mut out = Vec::with_capacity(cap);
    for (member, score) in items {
        out.push(bulk_vec(member));
        if with_scores {
            out.push(RespValue::BulkString(Some(format_f64_bytes(score))));
        }
    }
    RespValue::Array(Some(out))
}

fn slice_with_limit(
    items: Vec<(Vec<u8>, f64)>,
    limit: Option<(usize, usize)>,
) -> Vec<(Vec<u8>, f64)> {
    let Some((off, cnt)) = limit else {
        return items;
    };
    if off >= items.len() || cnt == 0 {
        return Vec::new();
    }
    items.into_iter().skip(off).take(cnt).collect()
}

fn cmd_zrange(ctx: &ExecCtx<'_, '_>, args: &[Bytes], force_rev: bool) -> Result<RespValue> {
    let opts = parse_range_opts(&args[3..], force_rev)?;
    if opts.by_score {
        return exec_score_range(
            ctx,
            &args[0],
            &args[1],
            &args[2],
            opts.rev,
            opts.with_scores,
            opts.limit,
        );
    }
    if opts.by_lex {
        return exec_lex_range(ctx, &args[0], &args[1], &args[2], opts.rev, opts.limit);
    }
    let start = parse_i64(&args[1])?;
    let stop = parse_i64(&args[2])?;
    let Some((_, version, size)) = load_zset_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(RespValue::Array(Some(Vec::new())));
    };
    let n = size as i64;
    let s = if start < 0 { n + start } else { start }.max(0);
    let e = if stop < 0 { n + stop } else { stop }.min(n - 1);
    if e < 0 || s >= n || s > e {
        return Ok(RespValue::Array(Some(Vec::new())));
    }
    let entries = collect_rank_entries(
        ctx,
        &args[0],
        version,
        opts.rev,
        s as usize,
        (e - s + 1) as usize,
    )?;
    let selected: Vec<(Vec<u8>, f64)> = entries.into_iter().map(|(_, m, sc)| (m, sc)).collect();
    Ok(format_pairs(selected, opts.with_scores))
}

fn cmd_zrange_score(ctx: &ExecCtx<'_, '_>, args: &[Bytes], reverse: bool) -> Result<RespValue> {
    let opts = parse_range_opts(&args[3..], reverse)?;
    exec_score_range(
        ctx,
        &args[0],
        &args[1],
        &args[2],
        reverse,
        opts.with_scores,
        opts.limit,
    )
}

fn collect_entries(
    ctx: &ExecCtx<'_, '_>,
    key: &[u8],
    version: u64,
    reverse: bool,
) -> Result<Vec<ZSetEntry>> {
    collect_rank_entries(ctx, key, version, reverse, 0, usize::MAX)
}

fn score_scan_bounds(prefix: &[u8], min_v: f64, max_v: f64) -> Result<(Vec<u8>, Option<Vec<u8>>)> {
    let min_bytes = encode_sortable_score(min_v)?;
    let max_bytes = encode_sortable_score(max_v)?;
    let mut start = Vec::with_capacity(prefix.len() + 8);
    start.extend_from_slice(prefix);
    start.extend_from_slice(&min_bytes);
    let mut max_prefix = Vec::with_capacity(prefix.len() + 8);
    max_prefix.extend_from_slice(prefix);
    max_prefix.extend_from_slice(&max_bytes);
    Ok((start, prefix_upper_bound(&max_prefix)))
}

fn exec_score_range(
    ctx: &ExecCtx<'_, '_>,
    key: &[u8],
    b1: &[u8],
    b2: &[u8],
    reverse: bool,
    with_scores: bool,
    limit: Option<(usize, usize)>,
) -> Result<RespValue> {
    let (min_raw, max_raw) = if reverse { (b2, b1) } else { (b1, b2) };
    let min_b = ScoreBound::parse(min_raw)?;
    let max_b = ScoreBound::parse(max_raw)?;
    if min_b.val > max_b.val {
        return Ok(RespValue::Array(Some(Vec::new())));
    }
    let Some((_, version, size)) = load_zset_meta(ctx.overlay, key, ctx.now_ms)? else {
        return Ok(RespValue::Array(Some(Vec::new())));
    };
    let (offset, count) = limit.unwrap_or((0, usize::MAX));
    if count == 0 {
        return Ok(RespValue::Array(Some(Vec::new())));
    }
    let prefix = encode_subkey_prefix(key, version, SubkeyTag::ZSetScore);
    let prefix_len = prefix.len();
    let (start, end) = score_scan_bounds(&prefix, min_b.val, max_b.val)?;
    let est = count.min(size as usize).min(4096);
    let mut out = Vec::with_capacity(if with_scores { est * 2 } else { est });
    let mut matched = 0usize;
    let mut emitted = 0usize;
    ctx.overlay.scan_range(
        CfKind::Subkey,
        &start,
        end.as_deref(),
        reverse,
        &mut |k, _| {
            let payload = if k.len() >= prefix_len {
                &k[prefix_len..]
            } else {
                decode_subkey(k)?.payload
            };
            let (sc, member) = decode_zscore_payload(payload)?;
            if min_b.matches(sc, true) && max_b.matches(sc, false) {
                if matched >= offset {
                    out.push(RespValue::BulkString(Some(Bytes::copy_from_slice(member))));
                    if with_scores {
                        out.push(RespValue::BulkString(Some(format_f64_bytes(sc))));
                    }
                    emitted += 1;
                }
                matched += 1;
            }
            Ok(emitted < count)
        },
    )?;
    Ok(RespValue::Array(Some(out)))
}

fn cmd_zrange_lex(ctx: &ExecCtx<'_, '_>, args: &[Bytes], reverse: bool) -> Result<RespValue> {
    let opts = parse_range_opts(&args[3..], reverse)?;
    exec_lex_range(ctx, &args[0], &args[1], &args[2], reverse, opts.limit)
}

fn exec_lex_range(
    ctx: &ExecCtx<'_, '_>,
    key: &[u8],
    b1: &[u8],
    b2: &[u8],
    reverse: bool,
    limit: Option<(usize, usize)>,
) -> Result<RespValue> {
    let (min_raw, max_raw) = if reverse { (b2, b1) } else { (b1, b2) };
    let min_b = LexBound::parse(min_raw)?;
    let max_b = LexBound::parse(max_raw)?;
    let Some((_, version, _)) = load_zset_meta(ctx.overlay, key, ctx.now_ms)? else {
        return Ok(RespValue::Array(Some(Vec::new())));
    };
    let all = collect_entries(ctx, key, version, reverse)?;
    let filtered: Vec<(Vec<u8>, f64)> = all
        .into_iter()
        .filter(|(_, m, _)| min_b.matches(m, true) && max_b.matches(m, false))
        .map(|(_, m, sc)| (m, sc))
        .collect();
    Ok(format_pairs(slice_with_limit(filtered, limit), false))
}

fn cmd_zcount(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let min_b = ScoreBound::parse(&args[1])?;
    let max_b = ScoreBound::parse(&args[2])?;
    let Some((_, version, _)) = load_zset_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(RespValue::Integer(0));
    };
    if min_b.val > max_b.val {
        return Ok(RespValue::Integer(0));
    }
    let prefix = encode_subkey_prefix(&args[0], version, SubkeyTag::ZSetScore);
    let prefix_len = prefix.len();
    let (start, end) = score_scan_bounds(&prefix, min_b.val, max_b.val)?;
    let mut cnt = 0i64;
    ctx.overlay.scan_range(
        CfKind::Subkey,
        &start,
        end.as_deref(),
        false,
        &mut |k, _| {
            if !k.starts_with(&prefix) {
                return Ok(true);
            }
            let payload = &k[prefix_len..];
            let (sc, _) = decode_zscore_payload(payload)?;
            if min_b.matches(sc, true) && max_b.matches(sc, false) {
                cnt += 1;
            }
            Ok(true)
        },
    )?;
    Ok(RespValue::Integer(cnt))
}

fn cmd_zlexcount(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let min_b = LexBound::parse(&args[1])?;
    let max_b = LexBound::parse(&args[2])?;
    let Some((_, version, _)) = load_zset_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(RespValue::Integer(0));
    };
    let all = collect_entries(ctx, &args[0], version, false)?;
    let cnt = all
        .iter()
        .filter(|(_, m, _)| min_b.matches(m, true) && max_b.matches(m, false))
        .count();
    Ok(RespValue::Integer(cnt as i64))
}

fn remove_selected(
    ctx: &mut ExecCtx<'_, '_>,
    key: &[u8],
    expire_ms: u64,
    version: u64,
    mut size: u64,
    targets: Vec<(Vec<u8>, Vec<u8>)>,
) -> i64 {
    let removed = targets.len() as i64;
    for (score_sk, member) in targets {
        ctx.overlay.delete(CfKind::Subkey, score_sk);
        ctx.overlay.delete(
            CfKind::Subkey,
            encode_subkey(key, version, SubkeyTag::ZSetMember, &member),
        );
        size = size.saturating_sub(1);
    }
    if removed > 0 {
        save_zset_meta(ctx, key, expire_ms, version, size);
    }
    removed
}

fn cmd_zremrange_rank(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let start = parse_i64(&args[1])?;
    let stop = parse_i64(&args[2])?;
    let Some((expire_ms, version, size)) = load_zset_meta(ctx.overlay, &args[0], ctx.now_ms)?
    else {
        return Ok(RespValue::Integer(0));
    };
    let n = size as i64;
    let s = if start < 0 { n + start } else { start }.max(0);
    let e = if stop < 0 { n + stop } else { stop }.min(n - 1);
    if e < 0 || s >= n || s > e {
        return Ok(RespValue::Integer(0));
    }
    let entries = collect_rank_entries(
        ctx,
        &args[0],
        version,
        false,
        s as usize,
        (e - s + 1) as usize,
    )?;
    let targets: Vec<(Vec<u8>, Vec<u8>)> = entries.into_iter().map(|(sk, m, _)| (sk, m)).collect();
    Ok(RespValue::Integer(remove_selected(
        ctx, &args[0], expire_ms, version, size, targets,
    )))
}

fn cmd_zremrange_score(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let min_b = ScoreBound::parse(&args[1])?;
    let max_b = ScoreBound::parse(&args[2])?;
    let Some((expire_ms, version, size)) = load_zset_meta(ctx.overlay, &args[0], ctx.now_ms)?
    else {
        return Ok(RespValue::Integer(0));
    };
    if min_b.val > max_b.val {
        return Ok(RespValue::Integer(0));
    }
    let prefix = encode_subkey_prefix(&args[0], version, SubkeyTag::ZSetScore);
    let prefix_len = prefix.len();
    let (start, end) = score_scan_bounds(&prefix, min_b.val, max_b.val)?;
    let mut targets: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    ctx.overlay.scan_range(
        CfKind::Subkey,
        &start,
        end.as_deref(),
        false,
        &mut |k, _| {
            if !k.starts_with(&prefix) {
                return Ok(true);
            }
            let payload = &k[prefix_len..];
            let (sc, member) = decode_zscore_payload(payload)?;
            if min_b.matches(sc, true) && max_b.matches(sc, false) {
                targets.push((k.to_vec(), member.to_vec()));
            }
            Ok(true)
        },
    )?;
    Ok(RespValue::Integer(remove_selected(
        ctx, &args[0], expire_ms, version, size, targets,
    )))
}

fn cmd_zremrange_lex(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let min_b = LexBound::parse(&args[1])?;
    let max_b = LexBound::parse(&args[2])?;
    let Some((expire_ms, version, size)) = load_zset_meta(ctx.overlay, &args[0], ctx.now_ms)?
    else {
        return Ok(RespValue::Integer(0));
    };
    let all = collect_entries(ctx, &args[0], version, false)?;
    let targets: Vec<(Vec<u8>, Vec<u8>)> = all
        .into_iter()
        .filter(|(_, m, _)| min_b.matches(m, true) && max_b.matches(m, false))
        .map(|(sk, m, _)| (sk, m))
        .collect();
    Ok(RespValue::Integer(remove_selected(
        ctx, &args[0], expire_ms, version, size, targets,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::encode_meta_key;
    use crate::engine::CommandEngine;
    use crate::storage::MemStoreView;

    use crate::engine::tests::exec_mem as exec;

    #[test]
    fn eng_zset_01_53bit_bitpack_ranges_lex_and_cleanup() {
        let engine = CommandEngine::new(1).expect("engine");
        let base = MemStoreView::default();

        let packed: u64 = (1_048_575u64 << 32) + 1_700_000_001;
        let packed_s = packed.to_string();
        exec(
            &engine,
            &base,
            "ZADD",
            &[b"z", packed_s.as_bytes(), b"m1", b"-100", b"__cnt"],
        )
        .expect("zadd");
        assert_eq!(
            exec(&engine, &base, "ZSCORE", &[b"z", b"m1"]).expect("zscore"),
            bulk_vec(packed_s.into_bytes())
        );
        assert_eq!(
            exec(&engine, &base, "ZINCRBY", &[b"z", b"1", b"__cnt"]).expect("zincrby"),
            bulk_vec(b"-99".to_vec())
        );
        assert_eq!(
            exec(
                &engine,
                &base,
                "ZRANGEBYSCORE",
                &[b"z", b"(-100", b"+inf", b"WITHSCORES", b"LIMIT", b"0", b"1"]
            )
            .expect("zbyscore"),
            RespValue::Array(Some(vec![
                bulk_vec(b"__cnt".to_vec()),
                bulk_vec(b"-99".to_vec())
            ]))
        );

        exec(
            &engine,
            &base,
            "ZADD",
            &[b"lex", b"0", b"a", b"0", b"b", b"0", b"c"],
        )
        .expect("lex");
        assert_eq!(
            exec(
                &engine,
                &base,
                "ZRANGEBYLEX",
                &[b"lex", b"(a", b"+", b"LIMIT", b"0", b"2"]
            )
            .expect("bylex"),
            RespValue::Array(Some(vec![bulk_vec(b"b".to_vec()), bulk_vec(b"c".to_vec())]))
        );
        assert_eq!(
            exec(&engine, &base, "ZLEXCOUNT", &[b"lex", b"[a", b"[b"]).expect("lc"),
            RespValue::Integer(2)
        );
        assert_eq!(
            exec(&engine, &base, "ZREMRANGEBYLEX", &[b"lex", b"-", b"+"]).expect("reml"),
            RespValue::Integer(3)
        );
        assert!(
            base.get_pinned(CfKind::Meta, &encode_meta_key(b"lex"))
                .expect("get")
                .is_none()
        );
    }

    #[test]
    fn eng_zset_02_score_count_and_remove_bounds() {
        let engine = CommandEngine::new(1).expect("engine");
        let base = MemStoreView::default();
        exec(
            &engine,
            &base,
            "ZADD",
            &[b"z", b"1", b"a", b"2", b"b", b"2", b"c", b"3", b"d"],
        )
        .expect("zadd");
        assert_eq!(
            exec(&engine, &base, "ZCOUNT", &[b"z", b"2", b"2"]).expect("zcount inclusive"),
            RespValue::Integer(2)
        );
        assert_eq!(
            exec(&engine, &base, "ZCOUNT", &[b"z", b"(2", b"3"]).expect("zcount exclusive"),
            RespValue::Integer(1)
        );
        assert_eq!(
            exec(&engine, &base, "ZREMRANGEBYSCORE", &[b"z", b"(1", b"2"]).expect("zremrange"),
            RespValue::Integer(2)
        );
        assert_eq!(
            exec(&engine, &base, "ZCARD", &[b"z"]).expect("zcard"),
            RespValue::Integer(2)
        );
        assert_eq!(
            exec(
                &engine,
                &base,
                "ZREM",
                &[b"z", b"a", b"a", b"missing", b"d"]
            )
            .expect("zrem"),
            RespValue::Integer(2)
        );
        assert!(
            base.get_pinned(CfKind::Meta, &encode_meta_key(b"z"))
                .expect("get")
                .is_none()
        );
    }

    #[test]
    fn zadd_idempotent_and_score_update_skip_meta_write() {
        let engine = CommandEngine::new(1).expect("engine");
        let base = MemStoreView::default();
        exec(&engine, &base, "ZADD", &[b"zk", b"10", b"m1", b"20", b"m2"]).expect("init");

        let mut overlay = crate::storage::TxOverlay::new(&base);
        let mut ctx = ExecCtx {
            engine: &engine,
            overlay: &mut overlay,
            now_ms: 1000,
        };
        let args = vec![
            Bytes::from_static(b"zk"),
            Bytes::from_static(b"10"),
            Bytes::from_static(b"m1"),
        ];
        assert_eq!(
            super::super::dispatch(&mut ctx, "ZADD", &args).expect("idem"),
            RespValue::Integer(0)
        );
        let args_upd = vec![
            Bytes::from_static(b"zk"),
            Bytes::from_static(b"15.5"),
            Bytes::from_static(b"m1"),
        ];
        assert_eq!(
            super::super::dispatch(&mut ctx, "ZADD", &args_upd).expect("upd"),
            RespValue::Integer(0)
        );
        let has_meta_write = overlay.into_batch().ops().iter().any(|op| {
            matches!(
                op,
                crate::storage::StorageOp::Put {
                    cf: CfKind::Meta,
                    ..
                }
            )
        });
        assert!(!has_meta_write);

        exec(&engine, &base, "ZADD", &[b"zk", b"15.5", b"m1"]).expect("commit upd");
        assert_eq!(
            exec(
                &engine,
                &base,
                "ZRANGEBYSCORE",
                &[b"zk", b"-inf", b"+inf", b"WITHSCORES", b"LIMIT", b"0", b"2"]
            )
            .expect("zrangebyscore"),
            RespValue::Array(Some(vec![
                bulk_vec(b"m1".to_vec()),
                bulk_vec(b"15.5".to_vec()),
                bulk_vec(b"m2".to_vec()),
                bulk_vec(b"20".to_vec()),
            ]))
        );
    }
}
