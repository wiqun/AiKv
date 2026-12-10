//! Key 空间遍历命令 (`KEYS`, `SCAN`).

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};

use bytes::Bytes;

use crate::codec::{decode_meta_header, decode_meta_key};
use crate::common::{Error, Result};
use crate::engine::context::{ExecCtx, bulk_vec, is_expired, parse_i64, parse_u64};
use crate::engine::key::basic::type_str;
use crate::protocol::RespValue;
use crate::pubsub::glob_match;
use crate::storage::{CfKind, StoreView};

const MAX_SCAN_CURSORS: usize = 4096;
const MIN_SCAN_STEPS: usize = 256;
const MAX_SCAN_STEPS: usize = 4096;

fn scan_step_budget(count: usize) -> usize {
    count
        .saturating_mul(10)
        .clamp(MIN_SCAN_STEPS, MAX_SCAN_STEPS)
}

fn extract_literal_prefix(pattern: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < pattern.len() {
        match pattern[i] {
            b'*' | b'?' | b'[' => break,
            b'\\' => {
                if i + 1 >= pattern.len() {
                    break;
                }
                out.push(pattern[i + 1]);
                i += 2;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    out
}

fn meta_scan_bounds(pattern: Option<&[u8]>) -> Option<(Vec<u8>, Option<Vec<u8>>)> {
    let lit = extract_literal_prefix(pattern?);
    let open = lit.iter().position(|&b| b == b'{')?;
    let rel_close = lit[open + 1..].iter().position(|&b| b == b'}')?;
    if rel_close == 0 {
        return None;
    }
    let slot = crate::common::key_slot(&lit);
    let mut prefix = Vec::with_capacity(2 + lit.len());
    prefix.extend_from_slice(&slot.to_be_bytes());
    prefix.extend_from_slice(&lit);
    let end = crate::codec::prefix_upper_bound(&prefix);
    Some((prefix, end))
}

#[derive(Default)]
struct ScanCursorCache {
    next_id: u64,
    order: VecDeque<u64>,
    entries: HashMap<u64, Vec<u8>>,
}

impl ScanCursorCache {
    fn get(&self, cursor: u64) -> Option<Vec<u8>> {
        self.entries.get(&cursor).cloned()
    }

    fn insert(&mut self, last_meta_key: Vec<u8>) -> u64 {
        loop {
            self.next_id = self.next_id.wrapping_add(1);
            if self.next_id != 0 && !self.entries.contains_key(&self.next_id) {
                break;
            }
        }
        let token = self.next_id;
        if self.order.len() >= MAX_SCAN_CURSORS
            && let Some(evicted) = self.order.pop_front()
        {
            self.entries.remove(&evicted);
        }
        self.order.push_back(token);
        self.entries.insert(token, last_meta_key);
        token
    }
}

fn cursor_cache() -> &'static Mutex<ScanCursorCache> {
    static CACHE: OnceLock<Mutex<ScanCursorCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(ScanCursorCache::default()))
}

pub(crate) fn parse_scan_options(
    args: &[Bytes],
    allow_type: bool,
) -> Result<(Option<Bytes>, usize, Option<String>)> {
    let mut pattern: Option<Bytes> = None;
    let mut count = 10usize;
    let mut type_filter: Option<String> = None;
    let mut i = 0usize;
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
            "TYPE" if allow_type => {
                type_filter = Some(String::from_utf8_lossy(&args[i + 1]).to_string());
            }
            _ => return Err(Error::Syntax("syntax error".into())),
        }
        i += 2;
    }
    Ok((pattern, count, type_filter))
}

fn match_live_meta_key(
    k: &[u8],
    v: &[u8],
    now_ms: u64,
    pattern: Option<&[u8]>,
    type_filter: Option<&str>,
) -> Option<Vec<u8>> {
    let hdr = decode_meta_header(v).ok()?;
    if is_expired(hdr.expire_ms, now_ms) {
        return None;
    }
    if let Some(tf) = type_filter
        && !type_str(hdr.data_type).eq_ignore_ascii_case(tf)
    {
        return None;
    }
    let (_, user_key) = decode_meta_key(k).ok()?;
    if pattern.is_some_and(|pat| !glob_match(pat, user_key)) {
        return None;
    }
    Some(user_key.to_vec())
}

pub(crate) fn scan_keyspace_stats(
    view: &dyn StoreView,
    now_ms: u64,
) -> Result<crate::engine::KeyspaceScanSnapshot> {
    let mut keys = 0u64;
    let mut expires = 0u64;
    let mut ttl_sum_ms = 0u128;
    view.scan_range_uncached(CfKind::Meta, &[], None, false, &mut |_, v| {
        if let Ok(hdr) = decode_meta_header(v)
            && !is_expired(hdr.expire_ms, now_ms)
        {
            keys += 1;
            if hdr.expire_ms > 0 {
                expires += 1;
                ttl_sum_ms += u128::from(hdr.expire_ms.saturating_sub(now_ms));
            }
        }
        Ok(true)
    })?;
    let avg_ttl_ms = if expires > 0 {
        (ttl_sum_ms / u128::from(expires)) as u64
    } else {
        0
    };
    Ok(crate::engine::KeyspaceScanSnapshot {
        keys,
        expires,
        avg_ttl_ms,
        scanned_at_sec: now_ms / 1000,
    })
}

pub(super) fn collect_live_keys(
    view: &dyn StoreView,
    now_ms: u64,
    pattern: Option<&[u8]>,
    type_filter: Option<&str>,
) -> Result<Vec<Vec<u8>>> {
    let bounds = meta_scan_bounds(pattern);
    let start = bounds.as_ref().map_or(&[][..], |(s, _)| s.as_slice());
    let end = bounds.as_ref().and_then(|(_, e)| e.as_deref());
    let mut out = Vec::new();
    view.scan_range_uncached(CfKind::Meta, start, end, false, &mut |k, v| {
        if let Some(user_key) = match_live_meta_key(k, v, now_ms, pattern, type_filter) {
            out.push(user_key);
        }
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
    let cursor = parse_u64(&args[0])?;
    let (pattern, count, type_filter) = parse_scan_options(&args[1..], true)?;
    let cursor_start = if cursor == 0 {
        Vec::new()
    } else {
        let mut s = cursor_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(cursor)
            .unwrap_or_default();
        if !s.is_empty() {
            s.push(0x00);
        }
        s
    };

    let bounds = meta_scan_bounds(pattern.as_deref());
    let start = match (&bounds, cursor_start.is_empty()) {
        (Some((pref, _)), true) => pref.clone(),
        (Some((pref, _)), false) if cursor_start.as_slice() < pref.as_slice() => pref.clone(),
        _ => cursor_start,
    };
    let end = bounds.as_ref().and_then(|(_, e)| e.as_deref());
    if end.is_some_and(|e| start.as_slice() >= e) {
        return Ok(RespValue::Array(Some(vec![
            bulk_vec(b"0".to_vec()),
            RespValue::Array(Some(Vec::new())),
        ])));
    }

    let step_budget = scan_step_budget(count);
    let mut batch = Vec::with_capacity(count);
    let mut last_seen_key: Option<Vec<u8>> = None;
    let mut scanned = 0usize;
    let mut has_more = false;
    ctx.overlay
        .scan_range_uncached(CfKind::Meta, &start, end, false, &mut |k, v| {
            if scanned >= step_budget || batch.len() >= count {
                has_more = true;
                return Ok(false);
            }
            scanned += 1;
            last_seen_key = Some(k.to_vec());
            if let Some(user_key) =
                match_live_meta_key(k, v, ctx.now_ms, pattern.as_deref(), type_filter.as_deref())
            {
                batch.push(bulk_vec(user_key));
            }
            Ok(true)
        })?;

    let next_cursor = match (has_more, last_seen_key) {
        (true, Some(mk)) => cursor_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(mk),
        _ => 0,
    };
    Ok(RespValue::Array(Some(vec![
        bulk_vec(next_cursor.to_string().into_bytes()),
        RespValue::Array(Some(batch)),
    ])))
}
