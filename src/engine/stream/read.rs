//! Stream 读取与区间查询命令 (`XRANGE`, `XREVRANGE`, `XLEN`).

use bytes::Bytes;

use crate::codec::{StreamId, SubkeyTag, decode_subkey, encode_subkey_prefix, prefix_upper_bound};
use crate::common::{Error, Result};
use crate::engine::context::{ExecCtx, bulk_vec, parse_i64, parse_u64};
use crate::engine::stream::{decode_stream_fields, load_stream_meta};
use crate::protocol::RespValue;
use crate::storage::{CfKind, StoreView};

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

pub(super) fn cmd_xrange(
    ctx: &ExecCtx<'_, '_>,
    args: &[Bytes],
    reverse: bool,
) -> Result<RespValue> {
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

pub(super) fn cmd_xlen(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let Some(meta) = load_stream_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(RespValue::Integer(0));
    };
    Ok(RespValue::Integer(meta.length as i64))
}
