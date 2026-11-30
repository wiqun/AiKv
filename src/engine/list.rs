//! List 类命令实现 (13 条), 维护 `[head, tail)` 连续无空洞游标不变量.

use bytes::Bytes;

use crate::codec::{
    DataType, MetaValue, SubkeyTag, encode_meta_key, encode_subkey, validate_collection_element,
    validate_collection_key,
};
use crate::common::{Error, Result};
use crate::engine::context::{ExecCtx, load_typed_meta, nil_bulk, ok_resp, parse_i64};
use crate::protocol::RespValue;
use crate::storage::{CfKind, StoreView};

const LIST_INITIAL_CURSOR: u64 = u64::MAX / 2;

pub(crate) fn dispatch(ctx: &mut ExecCtx<'_, '_>, cmd: &str, args: &[Bytes]) -> Result<RespValue> {
    match cmd {
        "LPUSH" => cmd_push(ctx, args, true, false),
        "LPUSHX" => cmd_push(ctx, args, true, true),
        "RPUSH" => cmd_push(ctx, args, false, false),
        "RPUSHX" => cmd_push(ctx, args, false, true),
        "LPOP" => cmd_pop(ctx, args, true),
        "RPOP" => cmd_pop(ctx, args, false),
        "LLEN" => cmd_llen(ctx, args),
        "LRANGE" => cmd_lrange(ctx, args),
        "LINDEX" => cmd_lindex(ctx, args),
        "LSET" => cmd_lset(ctx, args),
        "LREM" => cmd_lrem(ctx, args),
        "LTRIM" => cmd_ltrim(ctx, args),
        "LINSERT" => cmd_linsert(ctx, args),
        _ => Err(Error::UnknownCommand(cmd.to_string())),
    }
}

struct ListMeta {
    expire_ms: u64,
    version: u64,
    size: u64,
    head: u64,
    tail: u64,
}

fn load_list_meta(view: &dyn StoreView, key: &[u8], now_ms: u64) -> Result<Option<ListMeta>> {
    let Some(meta) = load_typed_meta(view, key, now_ms, DataType::List)? else {
        return Ok(None);
    };
    match meta {
        MetaValue::List {
            expire_ms,
            version,
            size,
            head,
            tail,
        } => Ok(Some(ListMeta {
            expire_ms,
            version,
            size,
            head,
            tail,
        })),
        _ => Err(Error::WrongType),
    }
}

fn save_list_meta(ctx: &mut ExecCtx<'_, '_>, key: &[u8], meta: &ListMeta) {
    let mk = encode_meta_key(key);
    if meta.size == 0 {
        ctx.overlay.delete(CfKind::Meta, mk);
    } else {
        let encoded = MetaValue::List {
            expire_ms: meta.expire_ms,
            version: meta.version,
            size: meta.size,
            head: meta.head,
            tail: meta.tail,
        }
        .encode();
        ctx.overlay.put(CfKind::Meta, mk, encoded);
    }
}

fn list_subkey(key: &[u8], version: u64, seq: u64) -> Vec<u8> {
    encode_subkey(key, version, SubkeyTag::List, &seq.to_be_bytes())
}

fn load_all_elements(view: &dyn StoreView, key: &[u8], meta: &ListMeta) -> Result<Vec<Vec<u8>>> {
    let mut items = Vec::with_capacity(meta.size as usize);
    for seq in meta.head..meta.tail {
        if let Some(val) = view.get_pinned(CfKind::Subkey, &list_subkey(key, meta.version, seq))? {
            items.push(val.to_vec());
        }
    }
    Ok(items)
}

fn write_compacted_list(ctx: &mut ExecCtx<'_, '_>, key: &[u8], expire_ms: u64, items: &[Vec<u8>]) {
    if items.is_empty() {
        ctx.overlay.delete(CfKind::Meta, encode_meta_key(key));
        return;
    }
    let version = ctx.engine.versions().next_version_at(ctx.now_ms);
    let head = LIST_INITIAL_CURSOR;
    let tail = head + items.len() as u64;
    for (idx, item) in items.iter().enumerate() {
        ctx.overlay.put(
            CfKind::Subkey,
            list_subkey(key, version, head + idx as u64),
            item.clone(),
        );
    }
    let meta = ListMeta {
        expire_ms,
        version,
        size: items.len() as u64,
        head,
        tail,
    };
    save_list_meta(ctx, key, &meta);
}

fn cmd_push(
    ctx: &mut ExecCtx<'_, '_>,
    args: &[Bytes],
    left: bool,
    only_if_exists: bool,
) -> Result<RespValue> {
    let key = &args[0];
    validate_collection_key(key)?;
    for item in &args[1..] {
        validate_collection_element(item)?;
    }
    let existing = load_list_meta(ctx.overlay, key, ctx.now_ms)?;
    if only_if_exists && existing.is_none() {
        return Ok(RespValue::Integer(0));
    }
    let mut meta = existing.unwrap_or_else(|| ListMeta {
        expire_ms: 0,
        version: ctx.engine.versions().next_version_at(ctx.now_ms),
        size: 0,
        head: LIST_INITIAL_CURSOR,
        tail: LIST_INITIAL_CURSOR,
    });
    for item in &args[1..] {
        let seq = if left {
            meta.head -= 1;
            meta.head
        } else {
            let cur = meta.tail;
            meta.tail += 1;
            cur
        };
        ctx.overlay.put(
            CfKind::Subkey,
            list_subkey(key, meta.version, seq),
            item.to_vec(),
        );
        meta.size += 1;
    }
    save_list_meta(ctx, key, &meta);
    Ok(RespValue::Integer(meta.size as i64))
}

fn parse_pop_count(args: &[Bytes]) -> Result<(bool, usize)> {
    if args.len() > 2 {
        return Err(Error::Syntax("syntax error".into()));
    }
    if args.len() == 1 {
        return Ok((false, 1));
    }
    let c = parse_i64(&args[1])?;
    if c < 0 {
        return Err(Error::Command(
            "value is out of range, must be positive".into(),
        ));
    }
    Ok((true, c as usize))
}

fn cmd_pop(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes], left: bool) -> Result<RespValue> {
    let (has_count, count) = parse_pop_count(args)?;
    let Some(mut meta) = load_list_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(if has_count {
            RespValue::Array(Some(Vec::new()))
        } else {
            nil_bulk()
        });
    };
    if count == 0 {
        return Ok(RespValue::Array(Some(Vec::new())));
    }
    let take = (count as u64).min(meta.size) as usize;
    let mut popped = Vec::with_capacity(take);
    for _ in 0..take {
        let seq = if left {
            let cur = meta.head;
            meta.head += 1;
            cur
        } else {
            meta.tail -= 1;
            meta.tail
        };
        let sk = list_subkey(&args[0], meta.version, seq);
        if let Some(val) = ctx.overlay.get_pinned(CfKind::Subkey, &sk)? {
            popped.push(RespValue::BulkString(Some(val)));
        }
        ctx.overlay.delete(CfKind::Subkey, sk);
        meta.size = meta.size.saturating_sub(1);
    }
    save_list_meta(ctx, &args[0], &meta);
    if has_count {
        Ok(RespValue::Array(Some(popped)))
    } else {
        Ok(popped.into_iter().next().unwrap_or_else(nil_bulk))
    }
}

fn cmd_llen(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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

fn cmd_lrange(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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

fn cmd_lindex(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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

fn cmd_lset(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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

fn cmd_ltrim(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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

fn cmd_lrem(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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

fn cmd_linsert(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::CommandEngine;
    use crate::engine::context::bulk_vec;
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
    fn eng_list_01_cursor_trim_lrem_linsert_and_empty_cleanup() {
        let engine = CommandEngine::new(1).expect("engine");
        let base = MemStoreView::default();

        exec(&engine, &base, "RPUSH", &[b"l", b"b", b"c", b"b", b"d"]).expect("rpush");
        exec(&engine, &base, "LPUSH", &[b"l", b"a"]).expect("lpush");
        assert_eq!(
            exec(&engine, &base, "LLEN", &[b"l"]).expect("llen"),
            RespValue::Integer(5)
        );
        assert_eq!(
            exec(&engine, &base, "LINDEX", &[b"l", b"-1"]).expect("lidx"),
            bulk_vec(b"d".to_vec())
        );

        assert_eq!(
            exec(&engine, &base, "LREM", &[b"l", b"-1", b"b"]).expect("lrem"),
            RespValue::Integer(1)
        );
        assert_eq!(
            exec(&engine, &base, "LINSERT", &[b"l", b"BEFORE", b"c", b"x"]).expect("lins"),
            RespValue::Integer(5)
        );
        assert_eq!(
            exec(&engine, &base, "LRANGE", &[b"l", b"0", b"-1"]).expect("lrange"),
            RespValue::Array(Some(vec![
                bulk_vec(b"a".to_vec()),
                bulk_vec(b"b".to_vec()),
                bulk_vec(b"x".to_vec()),
                bulk_vec(b"c".to_vec()),
                bulk_vec(b"d".to_vec()),
            ]))
        );

        exec(&engine, &base, "LTRIM", &[b"l", b"1", b"2"]).expect("ltrim");
        assert_eq!(
            exec(&engine, &base, "LPOP", &[b"l"]).expect("lpop"),
            bulk_vec(b"b".to_vec())
        );
        assert_eq!(
            exec(&engine, &base, "RPOP", &[b"l", b"2"]).expect("rpop"),
            RespValue::Array(Some(vec![bulk_vec(b"x".to_vec())]))
        );
        assert_eq!(
            exec(&engine, &base, "LLEN", &[b"l"]).expect("llen0"),
            RespValue::Integer(0)
        );
        assert!(
            base.cfs[CfKind::Meta as usize]
                .read()
                .get(&encode_meta_key(b"l"))
                .is_none()
        );
    }
}
