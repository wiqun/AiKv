//! List 两端推入与弹出命令 (`LPUSH`, `LPUSHX`, `RPUSH`, `RPUSHX`, `LPOP`, `RPOP`).

use bytes::Bytes;

use crate::codec::{validate_collection_element, validate_collection_key};
use crate::common::{Error, Result};
use crate::engine::context::{ExecCtx, nil_bulk, parse_i64};
use crate::engine::list::{
    LIST_INITIAL_CURSOR, ListMeta, list_subkey, load_list_meta, save_list_meta,
};
use crate::protocol::RespValue;
use crate::storage::{CfKind, StoreView};

pub(super) fn cmd_push(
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

pub(super) fn cmd_pop(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes], left: bool) -> Result<RespValue> {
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
