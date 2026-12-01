//! Streams 类命令实现 (5 条): `XADD`/`XDEL`/`XRANGE`/`XREVRANGE`/`XLEN`.

use bytes::Bytes;

use crate::codec::{DataType, MetaValue, StreamId, encode_meta_key};
use crate::common::{Error, Result};
use crate::engine::context::{ExecCtx, load_typed_meta};
use crate::protocol::RespValue;
use crate::storage::{CfKind, StoreView};

mod read;
mod write;

pub(crate) fn dispatch(ctx: &mut ExecCtx<'_, '_>, cmd: &str, args: &[Bytes]) -> Result<RespValue> {
    match cmd {
        "XADD" => write::cmd_xadd(ctx, args),
        "XDEL" => write::cmd_xdel(ctx, args),
        "XRANGE" => read::cmd_xrange(ctx, args, false),
        "XREVRANGE" => read::cmd_xrange(ctx, args, true),
        "XLEN" => read::cmd_xlen(ctx, args),
        _ => Err(Error::UnknownCommand(cmd.to_string())),
    }
}

pub(crate) struct StreamMeta {
    pub expire_ms: u64,
    pub version: u64,
    pub length: u64,
    pub last_id: StreamId,
    pub entries_added: u64,
    pub max_deleted_id: StreamId,
}

pub(super) fn load_stream_meta(
    view: &dyn StoreView,
    key: &[u8],
    now_ms: u64,
) -> Result<Option<StreamMeta>> {
    let Some(meta) = load_typed_meta(view, key, now_ms, DataType::Stream)? else {
        return Ok(None);
    };
    match meta {
        MetaValue::Stream {
            expire_ms,
            version,
            length,
            last_id,
            entries_added,
            max_deleted_id,
        } => Ok(Some(StreamMeta {
            expire_ms,
            version,
            length,
            last_id,
            entries_added,
            max_deleted_id,
        })),
        _ => Err(Error::WrongType),
    }
}

pub(super) fn save_stream_meta(ctx: &mut ExecCtx<'_, '_>, key: &[u8], meta: &StreamMeta) {
    let encoded = MetaValue::Stream {
        expire_ms: meta.expire_ms,
        version: meta.version,
        length: meta.length,
        last_id: meta.last_id,
        entries_added: meta.entries_added,
        max_deleted_id: meta.max_deleted_id,
    }
    .encode();
    ctx.overlay.put(CfKind::Meta, encode_meta_key(key), encoded);
}

pub(crate) fn encode_stream_fields(pairs: &[Bytes]) -> Vec<u8> {
    let count = (pairs.len() / 2) as u32;
    let mut out = Vec::new();
    out.extend_from_slice(&count.to_be_bytes());
    for pair in pairs.as_chunks::<2>().0 {
        out.extend_from_slice(&(pair[0].len() as u32).to_be_bytes());
        out.extend_from_slice(&pair[0]);
        out.extend_from_slice(&(pair[1].len() as u32).to_be_bytes());
        out.extend_from_slice(&pair[1]);
    }
    out
}

pub(crate) fn encode_stream_field_pairs(pairs: &[(Vec<u8>, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&(pairs.len() as u32).to_be_bytes());
    for (k, v) in pairs {
        out.extend_from_slice(&(k.len() as u32).to_be_bytes());
        out.extend_from_slice(k);
        out.extend_from_slice(&(v.len() as u32).to_be_bytes());
        out.extend_from_slice(v);
    }
    out
}

pub(crate) fn decode_stream_fields(raw: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    if raw.len() < 4 {
        return Err(Error::Codec("truncated stream entry".into()));
    }
    let count = u32::from_be_bytes(
        raw[..4]
            .try_into()
            .map_err(|_| Error::Codec("slice".into()))?,
    ) as usize;
    let mut cur = 4usize;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let k = read_len_prefixed(raw, &mut cur)?;
        let v = read_len_prefixed(raw, &mut cur)?;
        out.push((k, v));
    }
    Ok(out)
}

fn read_len_prefixed(raw: &[u8], cur: &mut usize) -> Result<Vec<u8>> {
    if *cur + 4 > raw.len() {
        return Err(Error::Codec("truncated stream field length".into()));
    }
    let len = u32::from_be_bytes(
        raw[*cur..*cur + 4]
            .try_into()
            .map_err(|_| Error::Codec("slice".into()))?,
    ) as usize;
    *cur += 4;
    if *cur + len > raw.len() {
        return Err(Error::Codec("truncated stream field data".into()));
    }
    let slice = raw[*cur..*cur + len].to_vec();
    *cur += len;
    Ok(slice)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::engine::context::bulk_vec;
    use crate::engine::tests::exec_mem as exec;
    use crate::engine::{CommandEngine, ManualClock};
    use crate::storage::MemStoreView;

    #[test]
    fn eng_strm_01_monotonic_xadd_xrevrange_xdel_and_empty_stream() {
        let clock = Arc::new(ManualClock::new(1_700_000_000_000));
        let engine = CommandEngine::with_clock(1, clock).expect("engine");
        let base = MemStoreView::default();

        let id1 = exec(
            &engine,
            &base,
            "XADD",
            &[b"s", b"*", b"id", b"101", b"ver", b"1"],
        )
        .expect("xadd1");
        let id2 = exec(
            &engine,
            &base,
            "XADD",
            &[b"s", b"*", b"id", b"102", b"ver", b"1"],
        )
        .expect("xadd2");
        assert_eq!(id1, bulk_vec(b"1700000000000-0".to_vec()));
        assert_eq!(id2, bulk_vec(b"1700000000000-1".to_vec()));
        assert!(
            exec(
                &engine,
                &base,
                "XADD",
                &[b"s", b"1700000000000-0", b"k", b"v"]
            )
            .is_err()
        );

        let RespValue::Array(Some(rev)) = exec(
            &engine,
            &base,
            "XREVRANGE",
            &[b"s", b"+", b"-", b"COUNT", b"1"],
        )
        .expect("rev") else {
            panic!("array");
        };
        assert_eq!(rev.len(), 1);
        assert_eq!(
            exec(
                &engine,
                &base,
                "XDEL",
                &[b"s", b"1700000000000-0", b"1700000000000-1"]
            )
            .expect("xdel"),
            RespValue::Integer(2)
        );
        assert_eq!(
            exec(&engine, &base, "XLEN", &[b"s"]).expect("xlen"),
            RespValue::Integer(0)
        );
        let id3 = exec(&engine, &base, "XADD", &[b"s", b"*", b"id", b"103"]).expect("xadd3");
        assert_eq!(id3, bulk_vec(b"1700000000000-2".to_vec()));
    }
}
