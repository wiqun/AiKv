//! Streams 类命令实现 (5 条): `XADD`/`XDEL`/`XRANGE`/`XREVRANGE`/`XLEN`.

use bytes::Bytes;

use crate::codec::{
    DataType, MetaValue, StreamId, SubkeyTag, decode_subkey, encode_meta_key, encode_subkey,
    encode_subkey_prefix, prefix_upper_bound, validate_collection_element, validate_collection_key,
};
use crate::common::{Error, Result};
use crate::engine::context::{ExecCtx, bulk_vec, load_typed_meta, parse_i64, parse_u64};
use crate::protocol::RespValue;
use crate::storage::{CfKind, StoreView};

pub(crate) fn dispatch(ctx: &mut ExecCtx<'_, '_>, cmd: &str, args: &[Bytes]) -> Result<RespValue> {
    match cmd {
        "XADD" => cmd_xadd(ctx, args),
        "XDEL" => cmd_xdel(ctx, args),
        "XRANGE" => cmd_xrange(ctx, args, false),
        "XREVRANGE" => cmd_xrange(ctx, args, true),
        "XLEN" => cmd_xlen(ctx, args),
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

fn load_stream_meta(view: &dyn StoreView, key: &[u8], now_ms: u64) -> Result<Option<StreamMeta>> {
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

fn save_stream_meta(ctx: &mut ExecCtx<'_, '_>, key: &[u8], meta: &StreamMeta) {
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

fn generate_stream_id(raw_id: &[u8], now_ms: u64, last_id: StreamId) -> Result<StreamId> {
    let s = std::str::from_utf8(raw_id).map_err(|_| {
        Error::Command("Invalid stream ID specified as stream command argument".into())
    })?;
    if s == "*" {
        return Ok(if now_ms > last_id.ms {
            StreamId { ms: now_ms, seq: 0 }
        } else {
            StreamId {
                ms: last_id.ms,
                seq: last_id.seq.checked_add(1).ok_or_else(|| {
                    Error::Command("The stream has reached the maximum possible ID".into())
                })?,
            }
        });
    }
    if let Some((ms_s, "*")) = s.split_once('-') {
        let ms = parse_u64(ms_s.as_bytes()).map_err(|_| {
            Error::Command("Invalid stream ID specified as stream command argument".into())
        })?;
        if ms > last_id.ms {
            return Ok(StreamId { ms, seq: 0 });
        }
        if ms == last_id.ms {
            return Ok(StreamId {
                ms,
                seq: last_id.seq.checked_add(1).ok_or_else(|| {
                    Error::Command("The stream has reached the maximum possible ID".into())
                })?,
            });
        }
        return Err(Error::Command(
            "The ID specified in XADD is equal or smaller than the target stream top item".into(),
        ));
    }
    let id = StreamId::parse_str(s)?;
    if id == StreamId::MIN {
        return Err(Error::Command(
            "The ID specified in XADD must be greater than 0-0".into(),
        ));
    }
    if id <= last_id {
        return Err(Error::Command(
            "The ID specified in XADD is equal or smaller than the target stream top item".into(),
        ));
    }
    Ok(id)
}

fn parse_xadd_options(args: &[Bytes]) -> Result<(bool, Option<u64>, usize)> {
    let (mut i, mut nomkstream, mut maxlen) = (1usize, false, None);
    while i < args.len() {
        match String::from_utf8_lossy(&args[i])
            .to_ascii_uppercase()
            .as_str()
        {
            "NOMKSTREAM" => {
                nomkstream = true;
                i += 1;
            }
            "MAXLEN" => {
                i += 1;
                if i < args.len() && matches!(args[i].as_ref(), b"=" | b"~") {
                    i += 1;
                }
                if i >= args.len() {
                    return Err(Error::Syntax("syntax error".into()));
                }
                let cap = parse_i64(&args[i])?;
                if cap < 0 {
                    return Err(Error::Command("The MAXLEN argument must be >= 0.".into()));
                }
                maxlen = Some(cap as u64);
                i += 1;
            }
            _ => break,
        }
    }
    Ok((nomkstream, maxlen, i))
}

fn cmd_xadd(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let key = &args[0];
    validate_collection_key(key)?;
    let (nomkstream, maxlen, i) = parse_xadd_options(args)?;
    if i + 2 >= args.len() || !(args.len() - i - 1).is_multiple_of(2) {
        return Err(Error::WrongArity("xadd".into()));
    }
    for f in &args[i + 1..] {
        validate_collection_element(f)?;
    }
    let existing = load_stream_meta(ctx.overlay, key, ctx.now_ms)?;
    if nomkstream && existing.is_none() {
        return Ok(RespValue::BulkString(None));
    }
    let mut meta = existing.unwrap_or_else(|| StreamMeta {
        expire_ms: 0,
        version: ctx.engine.versions().next_version_at(ctx.now_ms),
        length: 0,
        last_id: StreamId::MIN,
        entries_added: 0,
        max_deleted_id: StreamId::MIN,
    });
    let new_id = generate_stream_id(&args[i], ctx.now_ms, meta.last_id)?;
    let sk = encode_subkey(key, meta.version, SubkeyTag::Stream, &new_id.encode_be());
    ctx.overlay
        .put(CfKind::Subkey, sk, encode_stream_fields(&args[i + 1..]));
    meta.last_id = new_id;
    meta.length += 1;
    meta.entries_added += 1;
    if let Some(cap) = maxlen
        && meta.length > cap
    {
        let drop_cnt = (meta.length - cap) as usize;
        trim_stream_front(ctx, key, &mut meta, drop_cnt)?;
    }
    save_stream_meta(ctx, key, &meta);
    Ok(bulk_vec(new_id.format_id().into_bytes()))
}

fn trim_stream_front(
    ctx: &mut ExecCtx<'_, '_>,
    key: &[u8],
    meta: &mut StreamMeta,
    drop_cnt: usize,
) -> Result<()> {
    let prefix = encode_subkey_prefix(key, meta.version, SubkeyTag::Stream);
    let end = prefix_upper_bound(&prefix);
    let mut to_del = Vec::with_capacity(drop_cnt);
    ctx.overlay.scan_range(
        CfKind::Subkey,
        &prefix,
        end.as_deref(),
        false,
        &mut |k, _| {
            to_del.push(k.to_vec());
            Ok(to_del.len() < drop_cnt)
        },
    )?;
    for sk in to_del {
        ctx.overlay.delete(CfKind::Subkey, sk);
        meta.length = meta.length.saturating_sub(1);
    }
    Ok(())
}

fn cmd_xdel(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let Some(mut meta) = load_stream_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(RespValue::Integer(0));
    };
    let mut deleted = 0i64;
    for raw_id in &args[1..] {
        let s = std::str::from_utf8(raw_id).map_err(|_| {
            Error::Command("Invalid stream ID specified as stream command argument".into())
        })?;
        let id = StreamId::parse_str(s)?;
        let sk = encode_subkey(&args[0], meta.version, SubkeyTag::Stream, &id.encode_be());
        if ctx.overlay.get_pinned(CfKind::Subkey, &sk)?.is_some() {
            ctx.overlay.delete(CfKind::Subkey, sk);
            meta.length = meta.length.saturating_sub(1);
            if id > meta.max_deleted_id {
                meta.max_deleted_id = id;
            }
            deleted += 1;
        }
    }
    if deleted > 0 {
        save_stream_meta(ctx, &args[0], &meta);
    }
    Ok(RespValue::Integer(deleted))
}

fn parse_range_id(raw: &[u8], is_start: bool) -> Result<(StreamId, bool)> {
    let s = std::str::from_utf8(raw).map_err(|_| {
        Error::Command("Invalid stream ID specified as stream command argument".into())
    })?;
    if let Some(rest) = s.strip_prefix('(') {
        let id = StreamId::parse_str(rest)?;
        return Ok((id, true));
    }
    if s == "-" {
        return Ok((StreamId::MIN, false));
    }
    if s == "+" {
        return Ok((StreamId::MAX, false));
    }
    if let Some((ms_s, seq_s)) = s.split_once('-') {
        let ms = parse_u64(ms_s.as_bytes()).map_err(|_| {
            Error::Command("Invalid stream ID specified as stream command argument".into())
        })?;
        let seq = parse_u64(seq_s.as_bytes()).map_err(|_| {
            Error::Command("Invalid stream ID specified as stream command argument".into())
        })?;
        return Ok((StreamId { ms, seq }, false));
    }
    let ms = parse_u64(s.as_bytes()).map_err(|_| {
        Error::Command("Invalid stream ID specified as stream command argument".into())
    })?;
    let seq = if is_start { 0 } else { u64::MAX };
    Ok((StreamId { ms, seq }, false))
}

fn parse_xrange_count(args: &[Bytes]) -> Result<usize> {
    if args.len() <= 3 {
        return Ok(usize::MAX);
    }
    if args.len() != 5 || !String::from_utf8_lossy(&args[3]).eq_ignore_ascii_case("COUNT") {
        return Err(Error::Syntax("syntax error".into()));
    }
    let c = parse_i64(&args[4])?;
    if c < 0 {
        return Err(Error::Command("COUNT can't be negative".into()));
    }
    Ok(c as usize)
}

fn cmd_xrange(ctx: &ExecCtx<'_, '_>, args: &[Bytes], reverse: bool) -> Result<RespValue> {
    let (b1_raw, b2_raw) = if reverse {
        (&args[2], &args[1])
    } else {
        (&args[1], &args[2])
    };
    let (min_id, min_excl) = parse_range_id(b1_raw, true)?;
    let (max_id, max_excl) = parse_range_id(b2_raw, false)?;
    let count = parse_xrange_count(args)?;
    let Some(meta) = load_stream_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(RespValue::Array(Some(Vec::new())));
    };
    if count == 0 {
        return Ok(RespValue::Array(Some(Vec::new())));
    }
    let prefix = encode_subkey_prefix(&args[0], meta.version, SubkeyTag::Stream);
    let end = prefix_upper_bound(&prefix);
    let mut out = Vec::new();
    ctx.overlay.scan_range(
        CfKind::Subkey,
        &prefix,
        end.as_deref(),
        reverse,
        &mut |k, v| {
            let id = StreamId::decode_be(decode_subkey(k)?.payload)?;
            let ok_min = if min_excl { id > min_id } else { id >= min_id };
            let ok_max = if max_excl { id < max_id } else { id <= max_id };
            if ok_min && ok_max {
                let flat = decode_stream_fields(v)?
                    .into_iter()
                    .flat_map(|(fk, fv)| [bulk_vec(fk), bulk_vec(fv)])
                    .collect();
                out.push(RespValue::Array(Some(vec![
                    bulk_vec(id.format_id().into_bytes()),
                    RespValue::Array(Some(flat)),
                ])));
                if out.len() >= count {
                    return Ok(false);
                }
            }
            Ok(true)
        },
    )?;
    Ok(RespValue::Array(Some(out)))
}

fn cmd_xlen(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let Some(meta) = load_stream_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(RespValue::Integer(0));
    };
    Ok(RespValue::Integer(meta.length as i64))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::engine::{CommandEngine, ManualClock};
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
