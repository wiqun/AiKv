//! ZSet 核心命令实现 (21 条), 维护 `ZSetMember` 与 `ZSetScore` 双索引.

use bytes::Bytes;

use crate::codec::{
    DataType, MetaValue, SubkeyTag, decode_sortable_score, encode_meta_key, encode_sortable_score,
    encode_subkey,
};
use crate::common::{Error, Result};
use crate::engine::context::{ExecCtx, load_typed_meta};
use crate::protocol::RespValue;
use crate::storage::{CfKind, StoreView};

mod mutate;
mod query;
mod range;

pub(crate) fn dispatch(ctx: &mut ExecCtx<'_, '_>, cmd: &str, args: &[Bytes]) -> Result<RespValue> {
    match cmd {
        "ZADD" => mutate::cmd_zadd(ctx, args),
        "ZREM" => mutate::cmd_zrem(ctx, args),
        "ZSCORE" => query::cmd_zscore(ctx, args),
        "ZMSCORE" => query::cmd_zmscore(ctx, args),
        "ZRANK" => query::cmd_zrank(ctx, args, false),
        "ZREVRANK" => query::cmd_zrank(ctx, args, true),
        "ZCARD" => query::cmd_zcard(ctx, args),
        "ZINCRBY" => mutate::cmd_zincrby(ctx, args),
        "ZPOPMIN" => mutate::cmd_zpop(ctx, args, false),
        "ZPOPMAX" => mutate::cmd_zpop(ctx, args, true),
        _ => range::dispatch(ctx, cmd, args),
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

pub(super) fn read_member_score(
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
