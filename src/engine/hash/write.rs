//! Hash 写入与自增命令 (`HSET`, `HMSET`, `HSETNX`, `HDEL`, `HINCRBY`, `HINCRBYFLOAT`).

use bytes::Bytes;
use rustc_hash::FxHashSet;

use crate::codec::{
    SubkeyTag, encode_subkey, encode_subkey_prefix, validate_collection_element,
    validate_collection_key,
};
use crate::common::{Error, Result};
use crate::engine::context::{ExecCtx, bulk_vec, format_f64, ok_resp, parse_f64_finite, parse_i64};
use crate::engine::hash::{load_hash_meta, save_hash_meta};
use crate::protocol::RespValue;
use crate::storage::{CfKind, StoreView};

pub(super) fn cmd_hset(
    ctx: &mut ExecCtx<'_, '_>,
    args: &[Bytes],
    is_hmset: bool,
) -> Result<RespValue> {
    let key = &args[0];
    let rest = &args[1..];
    if rest.is_empty() || !rest.len().is_multiple_of(2) {
        return Err(Error::WrongArity(
            if is_hmset { "hmset" } else { "hset" }.into(),
        ));
    }
    validate_collection_key(key)?;
    for pair in rest.as_chunks::<2>().0 {
        validate_collection_element(&pair[0])?;
    }
    let (existed, expire_ms, version, orig_size) =
        match load_hash_meta(ctx.overlay, key, ctx.now_ms)? {
            Some((e, v, s)) => (true, e, v, s),
            None => (
                false,
                0,
                ctx.engine.versions().next_version_at(ctx.now_ms),
                0,
            ),
        };
    let mut size = orig_size;
    let mut added = 0i64;
    if !existed && rest.len() == 2 {
        let sk = encode_subkey(key, version, SubkeyTag::Hash, &rest[0]);
        ctx.overlay.put(CfKind::Subkey, sk, rest[1].to_vec());
        size = 1;
        added = 1;
    } else if rest.len() == 2 {
        let sk = encode_subkey(key, version, SubkeyTag::Hash, &rest[0]);
        match ctx.overlay.get_pinned(CfKind::Subkey, &sk)? {
            None => {
                size += 1;
                added += 1;
                ctx.overlay.put(CfKind::Subkey, sk, rest[1].to_vec());
            }
            Some(old) if old.as_ref() != rest[1].as_ref() => {
                ctx.overlay.put(CfKind::Subkey, sk, rest[1].to_vec());
            }
            Some(_) => {}
        }
    } else {
        let chunks = rest.as_chunks::<2>().0;
        let has_dup = if chunks.len() <= 1 {
            false
        } else if chunks.len() <= 16 {
            chunks
                .iter()
                .enumerate()
                .any(|(i, pair)| chunks[..i].iter().any(|prev| prev[0] == pair[0]))
        } else {
            let mut seen = FxHashSet::default();
            chunks.iter().any(|pair| !seen.insert(&pair[0]))
        };
        if has_dup {
            // 重复字段必须按出现顺序逐条读改写, 避免批量快照下重复计数/重复扣减大小.
            for pair in chunks {
                let sk = encode_subkey(key, version, SubkeyTag::Hash, &pair[0]);
                match ctx.overlay.get_pinned(CfKind::Subkey, &sk)? {
                    None => {
                        size += 1;
                        added += 1;
                        ctx.overlay.put(CfKind::Subkey, sk, pair[1].to_vec());
                    }
                    Some(old) if old.as_ref() != pair[1].as_ref() => {
                        ctx.overlay.put(CfKind::Subkey, sk, pair[1].to_vec());
                    }
                    Some(_) => {}
                }
            }
        } else {
            let prefix = encode_subkey_prefix(key, version, SubkeyTag::Hash);
            let total_len: usize = chunks.iter().map(|pair| prefix.len() + pair[0].len()).sum();
            let mut buf = Vec::with_capacity(total_len);
            let mut ranges = Vec::with_capacity(chunks.len());
            for pair in chunks {
                let start = buf.len();
                buf.extend_from_slice(&prefix);
                buf.extend_from_slice(&pair[0]);
                ranges.push((start, buf.len()));
            }
            let key_refs: Vec<&[u8]> = ranges.iter().map(|&(s, e)| &buf[s..e]).collect();
            let raws = if chunks.len() >= 16 {
                ctx.overlay.multi_get_pinned(CfKind::Subkey, &key_refs)?
            } else {
                let mut out = Vec::with_capacity(chunks.len());
                for key in &key_refs {
                    out.push(ctx.overlay.get_pinned(CfKind::Subkey, key)?);
                }
                out
            };
            for (idx, (pair, raw)) in chunks.iter().zip(raws).enumerate() {
                let (start, end) = ranges[idx];
                match raw {
                    None => {
                        size += 1;
                        added += 1;
                        ctx.overlay
                            .put(CfKind::Subkey, buf[start..end].to_vec(), pair[1].to_vec());
                    }
                    Some(old) if old.as_ref() != pair[1].as_ref() => {
                        ctx.overlay
                            .put(CfKind::Subkey, buf[start..end].to_vec(), pair[1].to_vec());
                    }
                    // T34: 字段值未变化时跳过重复 Put/Raft 共识写 (保留 100% Redis 语义).
                    Some(_) => {}
                }
            }
        }
    }
    if !existed || size != orig_size {
        save_hash_meta(ctx, key, expire_ms, version, size);
    }
    Ok(if is_hmset {
        ok_resp()
    } else {
        RespValue::Integer(added)
    })
}

pub(super) fn cmd_hsetnx(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let key = &args[0];
    validate_collection_key(key)?;
    validate_collection_element(&args[1])?;
    let (existed, expire_ms, version, size) = match load_hash_meta(ctx.overlay, key, ctx.now_ms)? {
        Some((e, v, s)) => (true, e, v, s),
        None => (
            false,
            0,
            ctx.engine.versions().next_version_at(ctx.now_ms),
            0,
        ),
    };
    let sk = encode_subkey(key, version, SubkeyTag::Hash, &args[1]);
    if existed && ctx.overlay.get_pinned(CfKind::Subkey, &sk)?.is_some() {
        return Ok(RespValue::Integer(0));
    }
    ctx.overlay.put(CfKind::Subkey, sk, args[2].to_vec());
    save_hash_meta(ctx, key, expire_ms, version, size + 1);
    Ok(RespValue::Integer(1))
}

pub(super) fn cmd_hdel(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let key = &args[0];
    let Some((expire_ms, version, mut size)) = load_hash_meta(ctx.overlay, key, ctx.now_ms)? else {
        return Ok(RespValue::Integer(0));
    };
    let fields = &args[1..];
    if fields.len() == 1 {
        let sk = encode_subkey(key, version, SubkeyTag::Hash, &fields[0]);
        if ctx.overlay.get_pinned(CfKind::Subkey, &sk)?.is_some() {
            ctx.overlay.delete(CfKind::Subkey, sk);
            size = size.saturating_sub(1);
            save_hash_meta(ctx, key, expire_ms, version, size);
            return Ok(RespValue::Integer(1));
        }
        return Ok(RespValue::Integer(0));
    }
    let prefix = encode_subkey_prefix(key, version, SubkeyTag::Hash);
    let has_dup = if fields.len() <= 1 {
        false
    } else if fields.len() <= 16 {
        fields
            .iter()
            .enumerate()
            .any(|(i, field)| fields[..i].iter().any(|prev| prev == field))
    } else {
        let mut seen = FxHashSet::default();
        fields.iter().any(|field| !seen.insert(field))
    };
    if has_dup {
        let mut deleted = 0i64;
        for field in fields {
            let sk = encode_subkey(key, version, SubkeyTag::Hash, field);
            if ctx.overlay.get_pinned(CfKind::Subkey, &sk)?.is_some() {
                ctx.overlay.delete(CfKind::Subkey, sk);
                size = size.saturating_sub(1);
                deleted += 1;
            }
        }
        if deleted > 0 {
            save_hash_meta(ctx, key, expire_ms, version, size);
        }
        return Ok(RespValue::Integer(deleted));
    }
    let total_len: usize = fields.iter().map(|f| prefix.len() + f.len()).sum();
    let mut buf = Vec::with_capacity(total_len);
    let mut ranges = Vec::with_capacity(fields.len());
    for field in fields {
        let start = buf.len();
        buf.extend_from_slice(&prefix);
        buf.extend_from_slice(field);
        ranges.push((start, buf.len()));
    }
    let key_refs: Vec<&[u8]> = ranges.iter().map(|&(s, e)| &buf[s..e]).collect();
    let raws = if fields.len() >= 16 {
        ctx.overlay.multi_get_pinned(CfKind::Subkey, &key_refs)?
    } else {
        let mut out = Vec::with_capacity(fields.len());
        for key in &key_refs {
            out.push(ctx.overlay.get_pinned(CfKind::Subkey, key)?);
        }
        out
    };
    let mut deleted = 0i64;
    for (idx, raw) in raws.iter().enumerate() {
        if raw.is_some() {
            let (start, end) = ranges[idx];
            ctx.overlay.delete(CfKind::Subkey, buf[start..end].to_vec());
            size = size.saturating_sub(1);
            deleted += 1;
        }
    }
    if deleted > 0 {
        save_hash_meta(ctx, key, expire_ms, version, size);
    }
    Ok(RespValue::Integer(deleted))
}

pub(super) fn cmd_hincrby(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let key = &args[0];
    validate_collection_key(key)?;
    validate_collection_element(&args[1])?;
    let delta = parse_i64(&args[2])?;
    let (existed, expire_ms, version, orig_size) =
        match load_hash_meta(ctx.overlay, key, ctx.now_ms)? {
            Some((e, v, s)) => (true, e, v, s),
            None => (
                false,
                0,
                ctx.engine.versions().next_version_at(ctx.now_ms),
                0,
            ),
        };
    let mut size = orig_size;
    let sk = encode_subkey(key, version, SubkeyTag::Hash, &args[1]);
    let cur = if !existed {
        size += 1;
        0
    } else {
        match ctx.overlay.get_pinned(CfKind::Subkey, &sk)? {
            Some(v) => parse_i64(&v)?,
            None => {
                size += 1;
                0
            }
        }
    };
    let next = cur.checked_add(delta).ok_or(Error::NotInteger)?;
    ctx.overlay.put(
        CfKind::Subkey,
        sk,
        itoa::Buffer::new().format(next).as_bytes().to_vec(),
    );
    if !existed || size != orig_size {
        save_hash_meta(ctx, key, expire_ms, version, size);
    }
    Ok(RespValue::Integer(next))
}

pub(super) fn cmd_hincrbyfloat(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let key = &args[0];
    validate_collection_key(key)?;
    validate_collection_element(&args[1])?;
    let delta = parse_f64_finite(&args[2])?;
    let (existed, expire_ms, version, orig_size) =
        match load_hash_meta(ctx.overlay, key, ctx.now_ms)? {
            Some((e, v, s)) => (true, e, v, s),
            None => (
                false,
                0,
                ctx.engine.versions().next_version_at(ctx.now_ms),
                0,
            ),
        };
    let mut size = orig_size;
    let sk = encode_subkey(key, version, SubkeyTag::Hash, &args[1]);
    let cur = if !existed {
        size += 1;
        0.0
    } else {
        match ctx.overlay.get_pinned(CfKind::Subkey, &sk)? {
            Some(v) => parse_f64_finite(&v)?,
            None => {
                size += 1;
                0.0
            }
        }
    };
    let next = cur + delta;
    if !next.is_finite() {
        return Err(Error::Command(
            "increment would produce NaN or Infinity".into(),
        ));
    }
    let formatted = format_f64(next);
    ctx.overlay
        .put(CfKind::Subkey, sk, formatted.as_bytes().to_vec());
    if !existed || size != orig_size {
        save_hash_meta(ctx, key, expire_ms, version, size);
    }
    Ok(bulk_vec(formatted.into_bytes()))
}
