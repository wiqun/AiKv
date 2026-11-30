//! Hash 类命令实现 (13 条), 基于统一 `MetaKey + CollectionVersion + SubkeyTag::Hash`.

use bytes::Bytes;

use crate::codec::{
    DataType, MetaValue, SubkeyTag, decode_subkey, encode_meta_key, encode_subkey,
    encode_subkey_prefix, prefix_upper_bound, validate_collection_element, validate_collection_key,
};
use crate::common::{Error, Result};
use crate::engine::context::{
    ExecCtx, bulk_vec, format_f64, load_typed_meta, nil_bulk, ok_resp, parse_f64_finite, parse_i64,
};
use crate::protocol::RespValue;
use crate::storage::{CfKind, StoreView};

pub(crate) fn dispatch(ctx: &mut ExecCtx<'_, '_>, cmd: &str, args: &[Bytes]) -> Result<RespValue> {
    match cmd {
        "HSET" => cmd_hset(ctx, args, false),
        "HMSET" => cmd_hset(ctx, args, true),
        "HSETNX" => cmd_hsetnx(ctx, args),
        "HGET" => cmd_hget(ctx, args),
        "HMGET" => cmd_hmget(ctx, args),
        "HDEL" => cmd_hdel(ctx, args),
        "HEXISTS" => cmd_hexists(ctx, args),
        "HLEN" => cmd_hlen(ctx, args),
        "HKEYS" => cmd_hscan_kind(ctx, args, ScanMode::Keys),
        "HVALS" => cmd_hscan_kind(ctx, args, ScanMode::Vals),
        "HGETALL" => cmd_hscan_kind(ctx, args, ScanMode::Both),
        "HINCRBY" => cmd_hincrby(ctx, args),
        "HINCRBYFLOAT" => cmd_hincrbyfloat(ctx, args),
        _ => Err(Error::UnknownCommand(cmd.to_string())),
    }
}

#[derive(Clone, Copy)]
enum ScanMode {
    Keys,
    Vals,
    Both,
}

fn load_hash_meta(
    view: &dyn StoreView,
    key: &[u8],
    now_ms: u64,
) -> Result<Option<(u64, u64, u64)>> {
    let Some(meta) = load_typed_meta(view, key, now_ms, DataType::Hash)? else {
        return Ok(None);
    };
    match meta {
        MetaValue::Hash {
            expire_ms,
            version,
            size,
        } => Ok(Some((expire_ms, version, size))),
        _ => Err(Error::WrongType),
    }
}

fn save_hash_meta(ctx: &mut ExecCtx<'_, '_>, key: &[u8], expire_ms: u64, version: u64, size: u64) {
    let mk = encode_meta_key(key);
    if size == 0 {
        ctx.overlay.delete(CfKind::Meta, mk);
    } else {
        let meta = MetaValue::Hash {
            expire_ms,
            version,
            size,
        };
        ctx.overlay.put(CfKind::Meta, mk, meta.encode());
    }
}

fn cmd_hset(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes], is_hmset: bool) -> Result<RespValue> {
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
    let (expire_ms, version, mut size) = match load_hash_meta(ctx.overlay, key, ctx.now_ms)? {
        Some(m) => m,
        None => (0, ctx.engine.versions().next_version_at(ctx.now_ms), 0),
    };
    let mut added = 0i64;
    for pair in rest.as_chunks::<2>().0 {
        let sk = encode_subkey(key, version, SubkeyTag::Hash, &pair[0]);
        if ctx.overlay.get_pinned(CfKind::Subkey, &sk)?.is_none() {
            size += 1;
            added += 1;
        }
        ctx.overlay.put(CfKind::Subkey, sk, pair[1].to_vec());
    }
    save_hash_meta(ctx, key, expire_ms, version, size);
    Ok(if is_hmset {
        ok_resp()
    } else {
        RespValue::Integer(added)
    })
}

fn cmd_hsetnx(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let key = &args[0];
    validate_collection_key(key)?;
    validate_collection_element(&args[1])?;
    let (expire_ms, version, size) = match load_hash_meta(ctx.overlay, key, ctx.now_ms)? {
        Some(m) => m,
        None => (0, ctx.engine.versions().next_version_at(ctx.now_ms), 0),
    };
    let sk = encode_subkey(key, version, SubkeyTag::Hash, &args[1]);
    if ctx.overlay.get_pinned(CfKind::Subkey, &sk)?.is_some() {
        return Ok(RespValue::Integer(0));
    }
    ctx.overlay.put(CfKind::Subkey, sk, args[2].to_vec());
    save_hash_meta(ctx, key, expire_ms, version, size + 1);
    Ok(RespValue::Integer(1))
}

fn cmd_hget(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let Some((_, version, _)) = load_hash_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(nil_bulk());
    };
    let sk = encode_subkey(&args[0], version, SubkeyTag::Hash, &args[1]);
    match ctx.overlay.get_pinned(CfKind::Subkey, &sk)? {
        Some(v) => Ok(RespValue::BulkString(Some(v))),
        None => Ok(nil_bulk()),
    }
}

fn cmd_hmget(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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

fn cmd_hdel(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let key = &args[0];
    let Some((expire_ms, version, mut size)) = load_hash_meta(ctx.overlay, key, ctx.now_ms)? else {
        return Ok(RespValue::Integer(0));
    };
    let mut deleted = 0i64;
    for field in &args[1..] {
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
    Ok(RespValue::Integer(deleted))
}

fn cmd_hexists(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let Some((_, version, _)) = load_hash_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(RespValue::Integer(0));
    };
    let sk = encode_subkey(&args[0], version, SubkeyTag::Hash, &args[1]);
    let exists = ctx.overlay.get_pinned(CfKind::Subkey, &sk)?.is_some();
    Ok(RespValue::Integer(i64::from(exists)))
}

fn cmd_hlen(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let Some((_, _, size)) = load_hash_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(RespValue::Integer(0));
    };
    Ok(RespValue::Integer(size as i64))
}

fn cmd_hscan_kind(ctx: &ExecCtx<'_, '_>, args: &[Bytes], mode: ScanMode) -> Result<RespValue> {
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

fn cmd_hincrby(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let key = &args[0];
    validate_collection_key(key)?;
    validate_collection_element(&args[1])?;
    let delta = parse_i64(&args[2])?;
    let (expire_ms, version, mut size) = match load_hash_meta(ctx.overlay, key, ctx.now_ms)? {
        Some(m) => m,
        None => (0, ctx.engine.versions().next_version_at(ctx.now_ms), 0),
    };
    let sk = encode_subkey(key, version, SubkeyTag::Hash, &args[1]);
    let cur = match ctx.overlay.get_pinned(CfKind::Subkey, &sk)? {
        Some(v) => parse_i64(&v)?,
        None => {
            size += 1;
            0
        }
    };
    let next = cur.checked_add(delta).ok_or(Error::NotInteger)?;
    ctx.overlay
        .put(CfKind::Subkey, sk, next.to_string().into_bytes());
    save_hash_meta(ctx, key, expire_ms, version, size);
    Ok(RespValue::Integer(next))
}

fn cmd_hincrbyfloat(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let key = &args[0];
    validate_collection_key(key)?;
    validate_collection_element(&args[1])?;
    let delta = parse_f64_finite(&args[2])?;
    let (expire_ms, version, mut size) = match load_hash_meta(ctx.overlay, key, ctx.now_ms)? {
        Some(m) => m,
        None => (0, ctx.engine.versions().next_version_at(ctx.now_ms), 0),
    };
    let sk = encode_subkey(key, version, SubkeyTag::Hash, &args[1]);
    let cur = match ctx.overlay.get_pinned(CfKind::Subkey, &sk)? {
        Some(v) => parse_f64_finite(&v)?,
        None => {
            size += 1;
            0.0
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
    save_hash_meta(ctx, key, expire_ms, version, size);
    Ok(bulk_vec(formatted.into_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::CommandEngine;
    use crate::storage::StorageOp;
    use crate::storage::view::tests::MemStoreView;

    fn exec(
        engine: &CommandEngine,
        base: &MemStoreView,
        cmd: &str,
        args: &[&[u8]],
    ) -> Result<RespValue> {
        let b_args: Vec<Bytes> = args.iter().map(|a| Bytes::copy_from_slice(a)).collect();
        let (resp, batch) = engine.execute(base, cmd, &b_args)?;
        for op in batch.ops() {
            match op {
                StorageOp::Put { cf, key, value } => base.insert(*cf, key, value),
                StorageOp::Delete { cf, key } => {
                    base.cfs[*cf as usize].write().remove(key);
                }
                StorageOp::DeleteRange { .. } => {}
            }
        }
        Ok(resp)
    }

    #[test]
    fn eng_hash_01_all_cmds_guards_and_empty_cleanup() {
        let engine = CommandEngine::new(1).expect("engine");
        let base = MemStoreView::default();

        assert_eq!(
            exec(&engine, &base, "HSET", &[b"h", b"f1", b"v1", b"f2", b"10"]).expect("hset"),
            RespValue::Integer(2)
        );
        assert_eq!(
            exec(&engine, &base, "HSETNX", &[b"h", b"f1", b"x"]).expect("nx0"),
            RespValue::Integer(0)
        );
        assert_eq!(
            exec(&engine, &base, "HINCRBY", &[b"h", b"f2", b"5"]).expect("hincr"),
            RespValue::Integer(15)
        );
        assert_eq!(
            exec(&engine, &base, "HINCRBYFLOAT", &[b"h", b"f2", b"0.5"]).expect("hf"),
            bulk_vec(b"15.5".to_vec())
        );
        assert_eq!(
            exec(&engine, &base, "HLEN", &[b"h"]).expect("hlen"),
            RespValue::Integer(2)
        );
        assert_eq!(
            exec(&engine, &base, "HEXISTS", &[b"h", b"f1"]).expect("hex"),
            RespValue::Integer(1)
        );
        assert_eq!(
            exec(&engine, &base, "HMGET", &[b"h", b"f1", b"missing"]).expect("hmget"),
            RespValue::Array(Some(vec![bulk_vec(b"v1".to_vec()), nil_bulk()]))
        );

        // Guard checks
        let big = vec![b'x'; 65_536];
        assert!(exec(&engine, &base, "HSET", &[b"h", &big, b"v"]).is_err());
        assert!(exec(&engine, &base, "HSET", &[b"bad\x01h", b"f", b"v"]).is_err());

        // Delete all fields -> MetaKey auto-removed
        assert_eq!(
            exec(&engine, &base, "HDEL", &[b"h", b"f1", b"f2"]).expect("hdel"),
            RespValue::Integer(2)
        );
        assert_eq!(
            exec(&engine, &base, "HLEN", &[b"h"]).expect("hlen0"),
            RespValue::Integer(0)
        );
        assert!(
            base.cfs[CfKind::Meta as usize]
                .read()
                .get(&encode_meta_key(b"h"))
                .is_none()
        );
    }
}
