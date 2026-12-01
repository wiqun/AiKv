//! List 索引, 范围查询与结构调整命令 (`LLEN`, `LRANGE`, `LINDEX`, `LSET`, `LTRIM`, `LREM`, `LINSERT`).

use bytes::Bytes;

use crate::codec::{encode_meta_key, validate_collection_element, validate_collection_key};
use crate::common::{Error, Result};
use crate::engine::context::{ExecCtx, nil_bulk, ok_resp, parse_i64};
use crate::engine::list::{
    list_subkey, load_all_elements, load_list_meta, save_list_meta, write_compacted_list,
};
use crate::protocol::RespValue;
use crate::storage::{CfKind, StoreView};

pub(super) fn cmd_llen(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let Some(meta) = load_list_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(RespValue::Integer(0));
    };
    Ok(RespValue::Integer(meta.size as i64))
}

fn normalize_list_range(len: u64, start_raw: i64, stop_raw: i64) -> Option<(u64, u64)> {
    if len == 0 {
        return None;
    }
    let n = len as i64;
    let s = if start_raw < 0 {
        n + start_raw
    } else {
        start_raw
    }
    .max(0);
    let e = if stop_raw < 0 { n + stop_raw } else { stop_raw }.min(n - 1);
    if e < 0 || s >= n || s > e {
        return None;
    }
    Some((s as u64, e as u64))
}

pub(super) fn cmd_lrange(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let start = parse_i64(&args[1])?;
    let stop = parse_i64(&args[2])?;
    let Some(meta) = load_list_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(RespValue::Array(Some(Vec::new())));
    };
    let Some((s, e)) = normalize_list_range(meta.size, start, stop) else {
        return Ok(RespValue::Array(Some(Vec::new())));
    };
    let mut out = Vec::with_capacity((e - s + 1) as usize);
    for idx in s..=e {
        let sk = list_subkey(&args[0], meta.version, meta.head + idx);
        if let Some(val) = ctx.overlay.get_pinned(CfKind::Subkey, &sk)? {
            out.push(RespValue::BulkString(Some(val)));
        }
    }
    Ok(RespValue::Array(Some(out)))
}

pub(super) fn cmd_lindex(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let idx_raw = parse_i64(&args[1])?;
    let Some(meta) = load_list_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(nil_bulk());
    };
    let n = meta.size as i64;
    let idx = if idx_raw < 0 { n + idx_raw } else { idx_raw };
    if idx < 0 || idx >= n {
        return Ok(nil_bulk());
    }
    let sk = list_subkey(&args[0], meta.version, meta.head + idx as u64);
    Ok(match ctx.overlay.get_pinned(CfKind::Subkey, &sk)? {
        Some(v) => RespValue::BulkString(Some(v)),
        None => nil_bulk(),
    })
}

pub(super) fn cmd_lset(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let key = &args[0];
    validate_collection_key(key)?;
    validate_collection_element(&args[2])?;
    let idx_raw = parse_i64(&args[1])?;
    let Some(meta) = load_list_meta(ctx.overlay, key, ctx.now_ms)? else {
        return Err(Error::Command("no such key".into()));
    };
    let n = meta.size as i64;
    let idx = if idx_raw < 0 { n + idx_raw } else { idx_raw };
    if idx < 0 || idx >= n {
        return Err(Error::Command("index out of range".into()));
    }
    let sk = list_subkey(key, meta.version, meta.head + idx as u64);
    ctx.overlay.put(CfKind::Subkey, sk, args[2].to_vec());
    Ok(ok_resp())
}

pub(super) fn cmd_ltrim(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let start = parse_i64(&args[1])?;
    let stop = parse_i64(&args[2])?;
    let Some(mut meta) = load_list_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(ok_resp());
    };
    let Some((s, e)) = normalize_list_range(meta.size, start, stop) else {
        ctx.overlay.delete(CfKind::Meta, encode_meta_key(&args[0]));
        return Ok(ok_resp());
    };
    let new_head = meta.head + s;
    let new_tail = meta.head + e + 1;
    for seq in meta.head..new_head {
        ctx.overlay
            .delete(CfKind::Subkey, list_subkey(&args[0], meta.version, seq));
    }
    for seq in new_tail..meta.tail {
        ctx.overlay
            .delete(CfKind::Subkey, list_subkey(&args[0], meta.version, seq));
    }
    meta.head = new_head;
    meta.tail = new_tail;
    meta.size = new_tail - new_head;
    save_list_meta(ctx, &args[0], &meta);
    Ok(ok_resp())
}

pub(super) fn cmd_lrem(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let count = parse_i64(&args[1])?;
    let target = args[2].as_ref();
    let Some(meta) = load_list_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(RespValue::Integer(0));
    };
    let mut items = load_all_elements(ctx.overlay, &args[0], &meta)?;
    let mut removed = 0i64;
    if count >= 0 {
        let limit = if count == 0 {
            usize::MAX
        } else {
            count as usize
        };
        items.retain(|elem| {
            if (removed as usize) < limit && elem.as_slice() == target {
                removed += 1;
                false
            } else {
                true
            }
        });
    } else {
        let limit = count.unsigned_abs() as usize;
        let mut idx = items.len();
        while idx > 0 && (removed as usize) < limit {
            idx -= 1;
            if items[idx].as_slice() == target {
                items.remove(idx);
                removed += 1;
            }
        }
    }
    if removed > 0 {
        write_compacted_list(ctx, &args[0], meta.expire_ms, &items);
    }
    Ok(RespValue::Integer(removed))
}

pub(super) fn cmd_linsert(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let key = &args[0];
    validate_collection_key(key)?;
    validate_collection_element(&args[3])?;
    let before = match String::from_utf8_lossy(&args[1])
        .to_ascii_uppercase()
        .as_str()
    {
        "BEFORE" => true,
        "AFTER" => false,
        _ => return Err(Error::Syntax("syntax error".into())),
    };
    let Some(meta) = load_list_meta(ctx.overlay, key, ctx.now_ms)? else {
        return Ok(RespValue::Integer(0));
    };
    let mut items = load_all_elements(ctx.overlay, key, &meta)?;
    let Some(pos) = items.iter().position(|e| e.as_slice() == args[2].as_ref()) else {
        return Ok(RespValue::Integer(-1));
    };
    let insert_at = if before { pos } else { pos + 1 };
    items.insert(insert_at, args[3].to_vec());
    write_compacted_list(ctx, key, meta.expire_ms, &items);
    Ok(RespValue::Integer(items.len() as i64))
}
