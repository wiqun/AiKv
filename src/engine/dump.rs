//! `DUMP` / `RESTORE` 命令实现, 基于 `codec::dump` RDB 子集与 `CRC64-Jones`.

use bytes::Bytes;

use crate::codec::dump::DumpStreamEntry;
use crate::codec::{
    DataType, DumpValue, MetaValue, StreamId, SubkeyTag, decode_dump, decode_sortable_score,
    decode_subkey, encode_dump, encode_meta_key, encode_sortable_score, encode_subkey,
    encode_subkey_prefix, prefix_upper_bound, validate_collection_element, validate_collection_key,
};
use crate::common::{Error, Result};
use crate::engine::context::{
    ExecCtx, bulk_vec, load_live_meta, nil_bulk, ok_resp, parse_i64, read_blob, write_blob,
};
use crate::engine::stream::{decode_stream_fields, encode_stream_field_pairs};
use crate::protocol::RespValue;
use crate::storage::{CfKind, StoreView};

pub(crate) fn cmd_dump(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let key = &args[0];
    let Some(meta) = load_live_meta(ctx.overlay, key, ctx.now_ms)? else {
        return Ok(nil_bulk());
    };
    let dump_val = match meta {
        MetaValue::InlineString { .. } | MetaValue::ChunkedString { .. } => {
            DumpValue::String(read_blob(ctx.overlay, key, &meta)?)
        }
        MetaValue::InlineJson { .. } | MetaValue::ChunkedJson { .. } => {
            DumpValue::Json(read_blob(ctx.overlay, key, &meta)?)
        }
        MetaValue::Hash { version, .. } => DumpValue::Hash(dump_hash(ctx.overlay, key, version)?),
        MetaValue::Set { version, .. } => DumpValue::Set(dump_set(ctx.overlay, key, version)?),
        MetaValue::ZSet { version, .. } => DumpValue::ZSet(dump_zset(ctx.overlay, key, version)?),
        MetaValue::List {
            version,
            head,
            tail,
            ..
        } => DumpValue::List(dump_list(ctx.overlay, key, version, head, tail)?),
        MetaValue::Stream { version, .. } => {
            DumpValue::Stream(dump_stream(ctx.overlay, key, version)?)
        }
    };
    Ok(bulk_vec(encode_dump(&dump_val)?))
}

fn dump_hash(view: &dyn StoreView, key: &[u8], version: u64) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let prefix = encode_subkey_prefix(key, version, SubkeyTag::Hash);
    let end = prefix_upper_bound(&prefix);
    let mut pairs = Vec::new();
    view.scan_range(
        CfKind::Subkey,
        &prefix,
        end.as_deref(),
        false,
        &mut |k, v| {
            pairs.push((decode_subkey(k)?.payload.to_vec(), v.to_vec()));
            Ok(true)
        },
    )?;
    Ok(pairs)
}

fn dump_set(view: &dyn StoreView, key: &[u8], version: u64) -> Result<Vec<Vec<u8>>> {
    let prefix = encode_subkey_prefix(key, version, SubkeyTag::Set);
    let end = prefix_upper_bound(&prefix);
    let mut items = Vec::new();
    view.scan_range(
        CfKind::Subkey,
        &prefix,
        end.as_deref(),
        false,
        &mut |k, _| {
            items.push(decode_subkey(k)?.payload.to_vec());
            Ok(true)
        },
    )?;
    Ok(items)
}

fn dump_zset(view: &dyn StoreView, key: &[u8], version: u64) -> Result<Vec<(Vec<u8>, f64)>> {
    let prefix = encode_subkey_prefix(key, version, SubkeyTag::ZSetScore);
    let end = prefix_upper_bound(&prefix);
    let mut items = Vec::new();
    view.scan_range(
        CfKind::Subkey,
        &prefix,
        end.as_deref(),
        false,
        &mut |k, _| {
            let dec = decode_subkey(k)?;
            if dec.payload.len() >= 8 {
                let score = decode_sortable_score(&dec.payload[..8])?;
                items.push((dec.payload[8..].to_vec(), score));
            }
            Ok(true)
        },
    )?;
    Ok(items)
}

fn dump_list(
    view: &dyn StoreView,
    key: &[u8],
    version: u64,
    head: u64,
    tail: u64,
) -> Result<Vec<Vec<u8>>> {
    let mut items = Vec::new();
    for seq in head..tail {
        let sk = encode_subkey(key, version, SubkeyTag::List, &seq.to_be_bytes());
        if let Some(v) = view.get_pinned(CfKind::Subkey, &sk)? {
            items.push(v.to_vec());
        }
    }
    Ok(items)
}

fn dump_stream(view: &dyn StoreView, key: &[u8], version: u64) -> Result<Vec<DumpStreamEntry>> {
    let prefix = encode_subkey_prefix(key, version, SubkeyTag::Stream);
    let end = prefix_upper_bound(&prefix);
    let mut entries = Vec::new();
    view.scan_range(
        CfKind::Subkey,
        &prefix,
        end.as_deref(),
        false,
        &mut |k, v| {
            let id = StreamId::decode_be(decode_subkey(k)?.payload)?;
            entries.push((id, decode_stream_fields(v)?));
            Ok(true)
        },
    )?;
    Ok(entries)
}

pub(crate) fn cmd_restore(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let key = &args[0];
    let ttl_raw = parse_i64(&args[1])?;
    if ttl_raw < 0 {
        return Err(Error::Command("Invalid TTL value, must be >= 0".into()));
    }
    let mut replace = false;
    let mut absttl = false;
    for opt in &args[3..] {
        match String::from_utf8_lossy(opt).to_ascii_uppercase().as_str() {
            "REPLACE" => replace = true,
            "ABSTTL" => absttl = true,
            _ => return Err(Error::Syntax("syntax error".into())),
        }
    }
    if !replace && load_live_meta(ctx.overlay, key, ctx.now_ms)?.is_some() {
        return Err(Error::BusyKey);
    }
    let val = decode_dump(&args[2])?;
    let expire_ms = if ttl_raw == 0 {
        0
    } else if absttl {
        ttl_raw as u64
    } else {
        ctx.now_ms.saturating_add(ttl_raw as u64)
    };
    if expire_ms > 0 && expire_ms <= ctx.now_ms {
        ctx.overlay.delete(CfKind::Meta, encode_meta_key(key));
        return Ok(ok_resp());
    }
    restore_value(ctx, key, expire_ms, val)?;
    Ok(ok_resp())
}

fn restore_value(
    ctx: &mut ExecCtx<'_, '_>,
    key: &[u8],
    expire_ms: u64,
    val: DumpValue,
) -> Result<()> {
    let version = ctx.engine.versions().next_version_at(ctx.now_ms);
    match val {
        DumpValue::String(data) => write_blob(
            ctx.overlay,
            ctx.engine.versions(),
            ctx.now_ms,
            key,
            DataType::String,
            expire_ms,
            &data,
        ),
        DumpValue::Json(data) => write_blob(
            ctx.overlay,
            ctx.engine.versions(),
            ctx.now_ms,
            key,
            DataType::Json,
            expire_ms,
            &data,
        ),
        DumpValue::Hash(pairs) => restore_hash(ctx, key, version, expire_ms, &pairs),
        DumpValue::Set(items) => restore_set(ctx, key, version, expire_ms, &items),
        DumpValue::ZSet(items) => restore_zset(ctx, key, version, expire_ms, &items),
        DumpValue::List(items) => restore_list(ctx, key, version, expire_ms, &items),
        DumpValue::Stream(entries) => restore_stream(ctx, key, version, expire_ms, &entries),
    }
}

fn restore_hash(
    ctx: &mut ExecCtx<'_, '_>,
    key: &[u8],
    version: u64,
    expire_ms: u64,
    pairs: &[(Vec<u8>, Vec<u8>)],
) -> Result<()> {
    validate_collection_key(key)?;
    for (f, v) in pairs {
        validate_collection_element(f)?;
        ctx.overlay.put(
            CfKind::Subkey,
            encode_subkey(key, version, SubkeyTag::Hash, f),
            v.clone(),
        );
    }
    let mk = encode_meta_key(key);
    if pairs.is_empty() {
        ctx.overlay.delete(CfKind::Meta, mk);
    } else {
        ctx.overlay.put(
            CfKind::Meta,
            mk,
            MetaValue::Hash {
                expire_ms,
                version,
                size: pairs.len() as u64,
            }
            .encode(),
        );
    }
    Ok(())
}

fn restore_set(
    ctx: &mut ExecCtx<'_, '_>,
    key: &[u8],
    version: u64,
    expire_ms: u64,
    items: &[Vec<u8>],
) -> Result<()> {
    validate_collection_key(key)?;
    for m in items {
        validate_collection_element(m)?;
        ctx.overlay.put(
            CfKind::Subkey,
            encode_subkey(key, version, SubkeyTag::Set, m),
            Vec::new(),
        );
    }
    let mk = encode_meta_key(key);
    if items.is_empty() {
        ctx.overlay.delete(CfKind::Meta, mk);
    } else {
        ctx.overlay.put(
            CfKind::Meta,
            mk,
            MetaValue::Set {
                expire_ms,
                version,
                size: items.len() as u64,
            }
            .encode(),
        );
    }
    Ok(())
}

fn restore_zset(
    ctx: &mut ExecCtx<'_, '_>,
    key: &[u8],
    version: u64,
    expire_ms: u64,
    items: &[(Vec<u8>, f64)],
) -> Result<()> {
    validate_collection_key(key)?;
    for (m, s) in items {
        validate_collection_element(m)?;
        let mut p = Vec::with_capacity(8 + m.len());
        p.extend_from_slice(&encode_sortable_score(*s)?);
        p.extend_from_slice(m);
        ctx.overlay.put(
            CfKind::Subkey,
            encode_subkey(key, version, SubkeyTag::ZSetScore, &p),
            Vec::new(),
        );
        ctx.overlay.put(
            CfKind::Subkey,
            encode_subkey(key, version, SubkeyTag::ZSetMember, m),
            s.to_be_bytes().to_vec(),
        );
    }
    let mk = encode_meta_key(key);
    if items.is_empty() {
        ctx.overlay.delete(CfKind::Meta, mk);
    } else {
        ctx.overlay.put(
            CfKind::Meta,
            mk,
            MetaValue::ZSet {
                expire_ms,
                version,
                size: items.len() as u64,
            }
            .encode(),
        );
    }
    Ok(())
}

fn restore_list(
    ctx: &mut ExecCtx<'_, '_>,
    key: &[u8],
    version: u64,
    expire_ms: u64,
    items: &[Vec<u8>],
) -> Result<()> {
    validate_collection_key(key)?;
    let head = u64::MAX / 2;
    for (idx, item) in items.iter().enumerate() {
        validate_collection_element(item)?;
        ctx.overlay.put(
            CfKind::Subkey,
            encode_subkey(
                key,
                version,
                SubkeyTag::List,
                &(head + idx as u64).to_be_bytes(),
            ),
            item.clone(),
        );
    }
    let mk = encode_meta_key(key);
    if items.is_empty() {
        ctx.overlay.delete(CfKind::Meta, mk);
    } else {
        ctx.overlay.put(
            CfKind::Meta,
            mk,
            MetaValue::List {
                expire_ms,
                version,
                size: items.len() as u64,
                head,
                tail: head + items.len() as u64,
            }
            .encode(),
        );
    }
    Ok(())
}

fn restore_stream(
    ctx: &mut ExecCtx<'_, '_>,
    key: &[u8],
    version: u64,
    expire_ms: u64,
    entries: &[DumpStreamEntry],
) -> Result<()> {
    validate_collection_key(key)?;
    let mut last_id = StreamId::MIN;
    for (id, fields) in entries {
        ctx.overlay.put(
            CfKind::Subkey,
            encode_subkey(key, version, SubkeyTag::Stream, &id.encode_be()),
            encode_stream_field_pairs(fields),
        );
        if *id > last_id {
            last_id = *id;
        }
    }
    let meta = MetaValue::Stream {
        expire_ms,
        version,
        length: entries.len() as u64,
        last_id,
        entries_added: entries.len() as u64,
        max_deleted_id: StreamId::MIN,
    };
    ctx.overlay
        .put(CfKind::Meta, encode_meta_key(key), meta.encode());
    Ok(())
}
