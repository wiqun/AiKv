//! Set 类命令实现 (8 条), 基于统一 `MetaKey + CollectionVersion + SubkeyTag::Set`.

use bytes::Bytes;

use crate::codec::{
    DataType, MetaValue, SubkeyTag, decode_subkey, encode_meta_key, encode_subkey,
    encode_subkey_prefix, prefix_upper_bound, validate_collection_element, validate_collection_key,
};
use crate::common::{Error, Result};
use crate::engine::context::{ExecCtx, bulk_vec, load_typed_meta, nil_bulk, parse_i64};
use crate::protocol::RespValue;
use crate::storage::{CfKind, StoreView};

pub(crate) fn dispatch(ctx: &mut ExecCtx<'_, '_>, cmd: &str, args: &[Bytes]) -> Result<RespValue> {
    match cmd {
        "SADD" => cmd_sadd(ctx, args),
        "SREM" => cmd_srem(ctx, args),
        "SISMEMBER" => cmd_sismember(ctx, args),
        "SMISMEMBER" => cmd_smismember(ctx, args),
        "SMEMBERS" => cmd_smembers(ctx, args),
        "SCARD" => cmd_scard(ctx, args),
        "SPOP" => cmd_spop(ctx, args),
        "SRANDMEMBER" => cmd_srandmember(ctx, args),
        _ => Err(Error::UnknownCommand(cmd.to_string())),
    }
}

fn load_set_meta(view: &dyn StoreView, key: &[u8], now_ms: u64) -> Result<Option<(u64, u64, u64)>> {
    let Some(meta) = load_typed_meta(view, key, now_ms, DataType::Set)? else {
        return Ok(None);
    };
    match meta {
        MetaValue::Set {
            expire_ms,
            version,
            size,
        } => Ok(Some((expire_ms, version, size))),
        _ => Err(Error::WrongType),
    }
}

fn save_set_meta(ctx: &mut ExecCtx<'_, '_>, key: &[u8], expire_ms: u64, version: u64, size: u64) {
    let mk = encode_meta_key(key);
    if size == 0 {
        ctx.overlay.delete(CfKind::Meta, mk);
    } else {
        let meta = MetaValue::Set {
            expire_ms,
            version,
            size,
        };
        ctx.overlay.put(CfKind::Meta, mk, meta.encode());
    }
}

fn scan_members(view: &dyn StoreView, key: &[u8], version: u64) -> Result<Vec<Vec<u8>>> {
    let prefix = encode_subkey_prefix(key, version, SubkeyTag::Set);
    let end = prefix_upper_bound(&prefix);
    let mut members = Vec::new();
    view.scan_range(
        CfKind::Subkey,
        &prefix,
        end.as_deref(),
        false,
        &mut |k, _| {
            let dec = decode_subkey(k)?;
            members.push(dec.payload.to_vec());
            Ok(true)
        },
    )?;
    Ok(members)
}

fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn cmd_sadd(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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

fn cmd_srem(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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

fn cmd_sismember(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let Some((_, version, _)) = load_set_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(RespValue::Integer(0));
    };
    let sk = encode_subkey(&args[0], version, SubkeyTag::Set, &args[1]);
    let hit = ctx.overlay.get_pinned(CfKind::Subkey, &sk)?.is_some();
    Ok(RespValue::Integer(i64::from(hit)))
}

fn cmd_smismember(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let meta = load_set_meta(ctx.overlay, &args[0], ctx.now_ms)?;
    let mut out = Vec::with_capacity(args.len() - 1);
    match meta {
        None => out.resize(args.len() - 1, RespValue::Integer(0)),
        Some((_, version, _)) => {
            for m in &args[1..] {
                let sk = encode_subkey(&args[0], version, SubkeyTag::Set, m);
                let hit = ctx.overlay.get_pinned(CfKind::Subkey, &sk)?.is_some();
                out.push(RespValue::Integer(i64::from(hit)));
            }
        }
    }
    Ok(RespValue::Array(Some(out)))
}

fn cmd_smembers(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let Some((_, version, _)) = load_set_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(RespValue::Array(Some(Vec::new())));
    };
    let members = scan_members(ctx.overlay, &args[0], version)?;
    Ok(RespValue::Array(Some(
        members.into_iter().map(bulk_vec).collect(),
    )))
}

fn cmd_scard(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let Some((_, _, size)) = load_set_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(RespValue::Integer(0));
    };
    Ok(RespValue::Integer(size as i64))
}

fn cmd_spop(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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

fn cmd_srandmember(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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
    fn eng_set_01_all_cmds_and_empty_cleanup() {
        let engine = CommandEngine::new(1).expect("engine");
        let base = MemStoreView::default();

        assert_eq!(
            exec(&engine, &base, "SADD", &[b"s", b"a", b"b", b"c", b"a"]).expect("sadd"),
            RespValue::Integer(3)
        );
        assert_eq!(
            exec(&engine, &base, "SCARD", &[b"s"]).expect("scard"),
            RespValue::Integer(3)
        );
        assert_eq!(
            exec(&engine, &base, "SISMEMBER", &[b"s", b"b"]).expect("ism"),
            RespValue::Integer(1)
        );
        assert_eq!(
            exec(&engine, &base, "SMISMEMBER", &[b"s", b"a", b"z"]).expect("mism"),
            RespValue::Array(Some(vec![RespValue::Integer(1), RespValue::Integer(0)]))
        );
        let RespValue::Array(Some(rand_neg)) =
            exec(&engine, &base, "SRANDMEMBER", &[b"s", b"-5"]).expect("rand")
        else {
            panic!("array");
        };
        assert_eq!(rand_neg.len(), 5);
        assert!(
            matches!(exec(&engine, &base, "SPOP", &[b"s", b"2"]).expect("spop"), RespValue::Array(Some(v)) if v.len() == 2)
        );
        assert_eq!(
            exec(&engine, &base, "SCARD", &[b"s"]).expect("scard1"),
            RespValue::Integer(1)
        );
        let _ = exec(&engine, &base, "SPOP", &[b"s"]).expect("spop1");
        assert!(
            base.cfs[CfKind::Meta as usize]
                .read()
                .get(&encode_meta_key(b"s"))
                .is_none()
        );
    }
}
