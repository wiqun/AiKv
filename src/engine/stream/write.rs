//! Stream 写入与删除命令 (`XADD`, `XDEL`).

use bytes::Bytes;

use crate::codec::{
    StreamId, SubkeyTag, encode_subkey, encode_subkey_prefix, prefix_upper_bound,
    validate_collection_element, validate_collection_key,
};
use crate::common::{Error, Result};
use crate::engine::context::{ExecCtx, bulk_vec, parse_i64, parse_u64};
use crate::engine::stream::{StreamMeta, encode_stream_fields, load_stream_meta, save_stream_meta};
use crate::protocol::RespValue;
use crate::storage::{CfKind, StoreView};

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

pub(super) fn cmd_xadd(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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

pub(super) fn cmd_xdel(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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
