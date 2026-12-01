//! Key 空间遍历命令 (`KEYS`, `SCAN`).

use bytes::Bytes;

use crate::codec::{decode_meta_header, decode_meta_key};
use crate::common::{Error, Result};
use crate::engine::context::{ExecCtx, bulk_vec, is_expired, parse_i64, parse_u64};
use crate::engine::key::basic::type_str;
use crate::protocol::RespValue;
use crate::pubsub::glob_match;
use crate::storage::{CfKind, StoreView};

pub(super) fn collect_live_keys(
    view: &dyn StoreView,
    now_ms: u64,
    pattern: Option<&[u8]>,
    type_filter: Option<&str>,
) -> Result<Vec<Vec<u8>>> {
    let mut out = Vec::new();
    view.scan_range(CfKind::Meta, &[], None, false, &mut |k, v| {
        let Ok(hdr) = decode_meta_header(v) else {
            return Ok(true);
        };
        if is_expired(hdr.expire_ms, now_ms) {
            return Ok(true);
        }
        if let Some(tf) = type_filter
            && !type_str(hdr.data_type).eq_ignore_ascii_case(tf)
        {
            return Ok(true);
        }
        let Ok((_, user_key)) = decode_meta_key(k) else {
            return Ok(true);
        };
        if pattern.is_some_and(|pat| !glob_match(pat, user_key)) {
            return Ok(true);
        }
        out.push(user_key.to_vec());
        Ok(true)
    })?;
    Ok(out)
}

pub(super) fn cmd_keys(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let keys = collect_live_keys(ctx.overlay, ctx.now_ms, Some(&args[0]), None)?;
    Ok(RespValue::Array(Some(
        keys.into_iter().map(bulk_vec).collect(),
    )))
}

pub(super) fn cmd_scan(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let cursor = parse_u64(&args[0])? as usize;
    let mut pattern: Option<Bytes> = None;
    let mut count = 10usize;
    let mut type_filter: Option<String> = None;
    let mut i = 1usize;
    while i < args.len() {
        let opt = String::from_utf8_lossy(&args[i]).to_ascii_uppercase();
        if i + 1 >= args.len() {
            return Err(Error::Syntax("syntax error".into()));
        }
        match opt.as_str() {
            "MATCH" => pattern = Some(args[i + 1].clone()),
            "COUNT" => {
                let c = parse_i64(&args[i + 1])?;
                if c <= 0 {
                    return Err(Error::Syntax("syntax error".into()));
                }
                count = c as usize;
            }
            "TYPE" => type_filter = Some(String::from_utf8_lossy(&args[i + 1]).to_string()),
            _ => return Err(Error::Syntax("syntax error".into())),
        }
        i += 2;
    }
    let keys = collect_live_keys(
        ctx.overlay,
        ctx.now_ms,
        pattern.as_deref(),
        type_filter.as_deref(),
    )?;
    if cursor >= keys.len() {
        return Ok(RespValue::Array(Some(vec![
            bulk_vec(b"0".to_vec()),
            RespValue::Array(Some(Vec::new())),
        ])));
    }
    let end = cursor.saturating_add(count).min(keys.len());
    let next_cursor = if end >= keys.len() { 0 } else { end };
    let batch: Vec<RespValue> = keys[cursor..end].iter().cloned().map(bulk_vec).collect();
    Ok(RespValue::Array(Some(vec![
        bulk_vec(next_cursor.to_string().into_bytes()),
        RespValue::Array(Some(batch)),
    ])))
}
