//! Hash 类命令实现 (13 条), 基于统一 `MetaKey + CollectionVersion + SubkeyTag::Hash`.

use bytes::Bytes;

use crate::codec::{DataType, MetaValue, encode_meta_key};
use crate::common::{Error, Result};
use crate::engine::context::{ExecCtx, load_typed_meta};
use crate::protocol::RespValue;
use crate::storage::{CfKind, StoreView};

mod read;
mod write;

pub(crate) fn dispatch(ctx: &mut ExecCtx<'_, '_>, cmd: &str, args: &[Bytes]) -> Result<RespValue> {
    match cmd {
        "HSET" => write::cmd_hset(ctx, args, false),
        "HMSET" => write::cmd_hset(ctx, args, true),
        "HSETNX" => write::cmd_hsetnx(ctx, args),
        "HGET" => read::cmd_hget(ctx, args),
        "HMGET" => read::cmd_hmget(ctx, args),
        "HDEL" => write::cmd_hdel(ctx, args),
        "HEXISTS" => read::cmd_hexists(ctx, args),
        "HLEN" => read::cmd_hlen(ctx, args),
        "HKEYS" => read::cmd_hscan_kind(ctx, args, read::ScanMode::Keys),
        "HVALS" => read::cmd_hscan_kind(ctx, args, read::ScanMode::Vals),
        "HGETALL" => read::cmd_hscan_kind(ctx, args, read::ScanMode::Both),
        "HINCRBY" => write::cmd_hincrby(ctx, args),
        "HINCRBYFLOAT" => write::cmd_hincrbyfloat(ctx, args),
        _ => Err(Error::UnknownCommand(cmd.to_string())),
    }
}

pub(super) fn load_hash_meta(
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

pub(super) fn save_hash_meta(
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
        let meta = MetaValue::Hash {
            expire_ms,
            version,
            size,
        };
        ctx.overlay.put(CfKind::Meta, mk, meta.encode());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::CommandEngine;
    use crate::engine::context::{bulk_vec, nil_bulk};
    use crate::engine::tests::exec_mem as exec;
    use crate::storage::{MemStoreView, StoreView};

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
            base.get_pinned(CfKind::Meta, &encode_meta_key(b"h"))
                .expect("get")
                .is_none()
        );
    }

    #[test]
    fn eng_hash_02_duplicate_fields_keep_sequential_semantics() {
        let engine = CommandEngine::new(1).expect("engine");
        let base = MemStoreView::default();

        assert_eq!(
            exec(
                &engine,
                &base,
                "HSET",
                &[b"h", b"f1", b"a", b"f1", b"b", b"f2", b"c"]
            )
            .expect("dup hset"),
            RespValue::Integer(2)
        );
        assert_eq!(
            exec(&engine, &base, "HGET", &[b"h", b"f1"]).expect("hget f1"),
            bulk_vec(b"b".to_vec())
        );
        assert_eq!(
            exec(&engine, &base, "HSET", &[b"h", b"f1", b"d", b"f1", b"d"]).expect("dup update"),
            RespValue::Integer(0)
        );
        assert_eq!(
            exec(&engine, &base, "HLEN", &[b"h"]).expect("hlen"),
            RespValue::Integer(2)
        );
        assert_eq!(
            exec(&engine, &base, "HDEL", &[b"h", b"f1", b"f1", b"nope"]).expect("dup hdel"),
            RespValue::Integer(1)
        );
        assert_eq!(
            exec(&engine, &base, "HLEN", &[b"h"]).expect("hlen2"),
            RespValue::Integer(1)
        );
        assert_eq!(
            exec(&engine, &base, "HDEL", &[b"h", b"f2", b"f2"]).expect("hdel last"),
            RespValue::Integer(1)
        );
        assert!(
            base.get_pinned(CfKind::Meta, &encode_meta_key(b"h"))
                .expect("get")
                .is_none()
        );
    }
}
