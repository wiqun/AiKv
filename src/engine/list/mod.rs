//! List 类命令实现 (13 条), 维护 `[head, tail)` 连续无空洞游标不变量.

use bytes::Bytes;

use crate::codec::{DataType, MetaValue, SubkeyTag, encode_meta_key, encode_subkey};
use crate::common::{Error, Result};
use crate::engine::context::{ExecCtx, load_typed_meta};
use crate::protocol::RespValue;
use crate::storage::{CfKind, StoreView};

mod push_pop;
mod range;

pub(super) const LIST_INITIAL_CURSOR: u64 = u64::MAX / 2;

pub(crate) fn dispatch(ctx: &mut ExecCtx<'_, '_>, cmd: &str, args: &[Bytes]) -> Result<RespValue> {
    match cmd {
        "LPUSH" => push_pop::cmd_push(ctx, args, true, false),
        "LPUSHX" => push_pop::cmd_push(ctx, args, true, true),
        "RPUSH" => push_pop::cmd_push(ctx, args, false, false),
        "RPUSHX" => push_pop::cmd_push(ctx, args, false, true),
        "LPOP" => push_pop::cmd_pop(ctx, args, true),
        "RPOP" => push_pop::cmd_pop(ctx, args, false),
        "LLEN" => range::cmd_llen(ctx, args),
        "LRANGE" => range::cmd_lrange(ctx, args),
        "LINDEX" => range::cmd_lindex(ctx, args),
        "LSET" => range::cmd_lset(ctx, args),
        "LREM" => range::cmd_lrem(ctx, args),
        "LTRIM" => range::cmd_ltrim(ctx, args),
        "LINSERT" => range::cmd_linsert(ctx, args),
        _ => Err(Error::UnknownCommand(cmd.to_string())),
    }
}

pub(super) struct ListMeta {
    pub expire_ms: u64,
    pub version: u64,
    pub size: u64,
    pub head: u64,
    pub tail: u64,
}

pub(super) fn load_list_meta(
    view: &dyn StoreView,
    key: &[u8],
    now_ms: u64,
) -> Result<Option<ListMeta>> {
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

pub(super) fn save_list_meta(ctx: &mut ExecCtx<'_, '_>, key: &[u8], meta: &ListMeta) {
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

pub(super) fn list_subkey(key: &[u8], version: u64, seq: u64) -> Vec<u8> {
    encode_subkey(key, version, SubkeyTag::List, &seq.to_be_bytes())
}

pub(super) fn load_all_elements(
    view: &dyn StoreView,
    key: &[u8],
    meta: &ListMeta,
) -> Result<Vec<Vec<u8>>> {
    let mut items = Vec::with_capacity(meta.size as usize);
    for seq in meta.head..meta.tail {
        if let Some(val) = view.get_pinned(CfKind::Subkey, &list_subkey(key, meta.version, seq))? {
            items.push(val.to_vec());
        }
    }
    Ok(items)
}

pub(super) fn write_compacted_list(
    ctx: &mut ExecCtx<'_, '_>,
    key: &[u8],
    expire_ms: u64,
    items: &[Vec<u8>],
) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::CommandEngine;
    use crate::engine::context::bulk_vec;
    use crate::engine::tests::exec_mem as exec;
    use crate::storage::MemStoreView;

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
            base.get_pinned(CfKind::Meta, &encode_meta_key(b"l"))
                .expect("get")
                .is_none()
        );
    }
}
