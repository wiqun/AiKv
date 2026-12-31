//! 命令执行上下文, 时钟抽象, 惰性过期检查, 自适应 Blob 读写与数字格式化辅助.

#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;

use crate::codec::{
    DataType, META_HEADER_SIZE, MetaHeader, MetaValue, VersionGenerator, decode_meta_header,
    encode_inline_meta, encode_meta_key, should_promote_chunked, with_meta_key,
};
use crate::common::{Error, Result};
use crate::engine::CommandEngine;
use crate::protocol::RespValue;
use crate::storage::{CfKind, SegmentCache, StorageBatch, StorageOp, StoreView, TxOverlay};

pub const MAX_PROTO_BULK_LEN: usize = 512 * 1024 * 1024;

/// 引擎时钟抽象, 生产默认 `SystemClock`, 单测可注入 `ManualClock`.
pub trait Clock: Send + Sync {
    fn now_ms(&self) -> u64;

    fn now_sec_usec(&self) -> (u64, u32) {
        let ms = self.now_ms();
        (ms / 1000, ((ms % 1000) * 1000) as u32)
    }
}

/// 基于系统墙钟的默认时钟实现.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64)
    }

    fn now_sec_usec(&self) -> (u64, u32) {
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(d) => (d.as_secs(), d.subsec_micros()),
            Err(_) => (0, 0),
        }
    }
}

/// 可手动推进的确定性测试时钟.
#[cfg(test)]
#[derive(Debug)]
pub struct ManualClock {
    now_ms: AtomicU64,
}

#[cfg(test)]
impl ManualClock {
    pub fn new(now_ms: u64) -> Self {
        Self {
            now_ms: AtomicU64::new(now_ms),
        }
    }

    pub fn advance_ms(&self, delta: u64) {
        self.now_ms.fetch_add(delta, Ordering::Relaxed);
    }
}

#[cfg(test)]
impl Clock for ManualClock {
    fn now_ms(&self) -> u64 {
        self.now_ms.load(Ordering::Relaxed)
    }
}

pub(crate) struct ExecCtx<'a, 'b> {
    pub engine: &'a CommandEngine,
    pub overlay: &'a mut TxOverlay<'b>,
    pub now_ms: u64,
}

pub(crate) fn ok_resp() -> RespValue {
    RespValue::SimpleString("OK".into())
}

pub(crate) fn nil_bulk() -> RespValue {
    RespValue::BulkString(None)
}

pub(crate) fn bulk_vec(data: Vec<u8>) -> RespValue {
    RespValue::BulkString(Some(Bytes::from(data)))
}

pub(crate) fn meta_expire_ms(meta: &MetaValue) -> u64 {
    match meta {
        MetaValue::InlineString { expire_ms, .. }
        | MetaValue::ChunkedString { expire_ms, .. }
        | MetaValue::InlineJson { expire_ms, .. }
        | MetaValue::ChunkedJson { expire_ms, .. }
        | MetaValue::Hash { expire_ms, .. }
        | MetaValue::Set { expire_ms, .. }
        | MetaValue::ZSet { expire_ms, .. }
        | MetaValue::List { expire_ms, .. }
        | MetaValue::Stream { expire_ms, .. } => *expire_ms,
    }
}

pub(crate) fn meta_data_type(meta: &MetaValue) -> DataType {
    match meta {
        MetaValue::InlineString { .. } | MetaValue::ChunkedString { .. } => DataType::String,
        MetaValue::InlineJson { .. } | MetaValue::ChunkedJson { .. } => DataType::Json,
        MetaValue::Hash { .. } => DataType::Hash,
        MetaValue::Set { .. } => DataType::Set,
        MetaValue::ZSet { .. } => DataType::ZSet,
        MetaValue::List { .. } => DataType::List,
        MetaValue::Stream { .. } => DataType::Stream,
    }
}

pub(crate) fn is_expired(expire_ms: u64, now_ms: u64) -> bool {
    expire_ms > 0 && expire_ms <= now_ms
}

/// 读取未过期的 `MetaValue`, 惰性过期直接视同不存在且不写墓碑.
pub(crate) fn load_live_meta(
    view: &dyn StoreView,
    key: &[u8],
    now_ms: u64,
) -> Result<Option<MetaValue>> {
    let Some(raw) = with_meta_key(key, |mk| view.get_pinned(CfKind::Meta, mk))? else {
        return Ok(None);
    };
    let meta = MetaValue::decode(&raw)?;
    if is_expired(meta_expire_ms(&meta), now_ms) {
        return Ok(None);
    }
    Ok(Some(meta))
}

/// 只解析 `MetaCF` 9B 定长头并检查惰性过期, 避免元信息命令复制 32 KiB Inline 载荷.
pub(crate) fn load_live_meta_raw(
    view: &dyn StoreView,
    key: &[u8],
    now_ms: u64,
) -> Result<Option<(Bytes, MetaHeader)>> {
    let Some(raw) = with_meta_key(key, |mk| view.get_pinned(CfKind::Meta, mk))? else {
        return Ok(None);
    };
    let hdr = decode_meta_header(&raw)?;
    if is_expired(hdr.expire_ms, now_ms) {
        return Ok(None);
    }
    Ok(Some((raw, hdr)))
}

/// 从已读取的 `MetaCF` 原始字节零拷贝解码 String 内容.
pub(crate) fn decode_string_bytes_from_raw(
    view: &dyn StoreView,
    key: &[u8],
    raw: Bytes,
    now_ms: u64,
    wrong_type_as_nil: bool,
) -> Result<Option<Bytes>> {
    let hdr = decode_meta_header(&raw)?;
    if is_expired(hdr.expire_ms, now_ms) {
        return Ok(None);
    }
    if hdr.data_type != DataType::String {
        return if wrong_type_as_nil {
            Ok(None)
        } else {
            Err(Error::WrongType)
        };
    }
    if !hdr.is_chunked {
        return Ok(Some(raw.slice(META_HEADER_SIZE..)));
    }
    let meta = MetaValue::decode(&raw)?;
    Ok(Some(Bytes::from(read_blob(view, key, &meta)?)))
}

/// 零拷贝读取未过期 String 字节 (`InlineString` 直接切片 `Bytes`, `ChunkedString` 回退段读).
pub(crate) fn read_string_bytes(
    view: &dyn StoreView,
    key: &[u8],
    now_ms: u64,
    wrong_type_as_nil: bool,
) -> Result<Option<Bytes>> {
    let Some(raw) = with_meta_key(key, |mk| view.get_pinned(CfKind::Meta, mk))? else {
        return Ok(None);
    };
    decode_string_bytes_from_raw(view, key, raw, now_ms, wrong_type_as_nil)
}

pub(crate) fn load_typed_meta(
    view: &dyn StoreView,
    key: &[u8],
    now_ms: u64,
    expected: DataType,
) -> Result<Option<MetaValue>> {
    let Some(meta) = load_live_meta(view, key, now_ms)? else {
        return Ok(None);
    };
    if meta_data_type(&meta) != expected {
        return Err(Error::WrongType);
    }
    Ok(Some(meta))
}

pub(crate) fn read_blob(view: &dyn StoreView, key: &[u8], meta: &MetaValue) -> Result<Vec<u8>> {
    match meta {
        MetaValue::InlineString { data, .. } | MetaValue::InlineJson { data, .. } => {
            Ok(data.clone())
        }
        MetaValue::ChunkedString {
            version, byte_len, ..
        }
        | MetaValue::ChunkedJson {
            version, byte_len, ..
        } => {
            let len = usize::try_from(*byte_len)
                .map_err(|_| Error::Command("blob length overflows usize".into()))?;
            let mut cache = SegmentCache::new(key.to_vec(), *version, *byte_len);
            cache.read_range(view, 0, len)
        }
        _ => Err(Error::WrongType),
    }
}

pub(crate) fn write_blob(
    overlay: &mut TxOverlay<'_>,
    versions: &VersionGenerator,
    now_ms: u64,
    key: &[u8],
    data_type: DataType,
    expire_ms: u64,
    data: &[u8],
) -> Result<()> {
    let mk = encode_meta_key(key);
    if !should_promote_chunked(data.len()) {
        if !matches!(data_type, DataType::String | DataType::Json) {
            return Err(Error::Codec("write_blob expects String or Json".into()));
        }
        overlay.put(
            CfKind::Meta,
            mk,
            encode_inline_meta(data_type, expire_ms, data),
        );
        return Ok(());
    }

    let version = versions.next_version_at(now_ms);
    let mut cache = SegmentCache::new(key.to_vec(), version, 0);
    cache.write_range(overlay, 0, data)?;
    cache.flush_into(overlay);
    let byte_len = data.len() as u64;
    let meta = match data_type {
        DataType::String => MetaValue::ChunkedString {
            expire_ms,
            version,
            byte_len,
        },
        DataType::Json => MetaValue::ChunkedJson {
            expire_ms,
            version,
            byte_len,
        },
        _ => return Err(Error::Codec("write_blob expects String or Json".into())),
    };
    overlay.put(CfKind::Meta, mk, meta.encode());
    Ok(())
}

pub(crate) fn blob_byte_len(meta: &MetaValue) -> Result<usize> {
    match meta {
        MetaValue::InlineString { data, .. } | MetaValue::InlineJson { data, .. } => Ok(data.len()),
        MetaValue::ChunkedString { byte_len, .. } | MetaValue::ChunkedJson { byte_len, .. } => {
            usize::try_from(*byte_len)
                .map_err(|_| Error::Command("string length overflows usize".into()))
        }
        _ => Err(Error::WrongType),
    }
}

pub(crate) fn read_string_slice(
    view: &dyn StoreView,
    key: &[u8],
    meta: &MetaValue,
    start: usize,
    len: usize,
) -> Result<Vec<u8>> {
    match meta {
        MetaValue::InlineString { data, .. } => {
            let end = start.saturating_add(len).min(data.len());
            if start >= end {
                return Ok(Vec::new());
            }
            Ok(data[start..end].to_vec())
        }
        MetaValue::ChunkedString {
            version, byte_len, ..
        } => {
            let total = usize::try_from(*byte_len).unwrap_or(usize::MAX);
            let end = start.saturating_add(len).min(total);
            if start >= end {
                return Ok(Vec::new());
            }
            let mut cache = SegmentCache::new(key.to_vec(), *version, *byte_len);
            cache.read_range(view, start, end - start)
        }
        _ => Err(Error::WrongType),
    }
}

/// 在保留原 TTL 的前提下局部覆写 String 区间, 大于阈值时自动晋升 `ChunkedString`.
pub(crate) fn mutate_string_region(
    ctx: &mut ExecCtx<'_, '_>,
    key: &[u8],
    existing: Option<MetaValue>,
    offset: usize,
    patch: &[u8],
) -> Result<usize> {
    let end = offset
        .checked_add(patch.len())
        .ok_or_else(|| Error::Command("string exceeds maximum allowed size (512MB)".into()))?;
    if end > MAX_PROTO_BULK_LEN {
        return Err(Error::Command(
            "string exceeds maximum allowed size (512MB)".into(),
        ));
    }
    match existing {
        None => mutate_empty_string(ctx, key, offset, patch, end),
        Some(MetaValue::InlineString { expire_ms, data }) => {
            mutate_inline_string(ctx, key, expire_ms, data, offset, patch, end)
        }
        Some(MetaValue::ChunkedString {
            expire_ms,
            version,
            byte_len,
        }) => {
            let mut cache = SegmentCache::new(key.to_vec(), version, byte_len);
            cache.write_range(ctx.overlay, offset, patch)?;
            let new_len = cache.byte_len();
            cache.flush_into(ctx.overlay);
            let meta = MetaValue::ChunkedString {
                expire_ms,
                version,
                byte_len: new_len,
            };
            ctx.overlay
                .put(CfKind::Meta, encode_meta_key(key), meta.encode());
            Ok(new_len as usize)
        }
        Some(_) => Err(Error::WrongType),
    }
}

fn mutate_empty_string(
    ctx: &mut ExecCtx<'_, '_>,
    key: &[u8],
    offset: usize,
    patch: &[u8],
    end: usize,
) -> Result<usize> {
    if !should_promote_chunked(end) {
        let mut buf = vec![0u8; end];
        buf[offset..end].copy_from_slice(patch);
        let meta = MetaValue::InlineString {
            expire_ms: 0,
            data: buf,
        };
        ctx.overlay
            .put(CfKind::Meta, encode_meta_key(key), meta.encode());
        return Ok(end);
    }
    write_chunked_patch(ctx, key, 0, None, offset, patch, end)
}

fn mutate_inline_string(
    ctx: &mut ExecCtx<'_, '_>,
    key: &[u8],
    expire_ms: u64,
    mut data: Vec<u8>,
    offset: usize,
    patch: &[u8],
    end: usize,
) -> Result<usize> {
    let new_len = data.len().max(end);
    if !should_promote_chunked(new_len) {
        if data.len() < new_len {
            data.resize(new_len, 0);
        }
        data[offset..end].copy_from_slice(patch);
        let meta = MetaValue::InlineString { expire_ms, data };
        ctx.overlay
            .put(CfKind::Meta, encode_meta_key(key), meta.encode());
        return Ok(new_len);
    }
    write_chunked_patch(ctx, key, expire_ms, Some(&data), offset, patch, new_len)
}

fn write_chunked_patch(
    ctx: &mut ExecCtx<'_, '_>,
    key: &[u8],
    expire_ms: u64,
    seed: Option<&[u8]>,
    offset: usize,
    patch: &[u8],
    new_len: usize,
) -> Result<usize> {
    let version = ctx.engine.versions().next_version_at(ctx.now_ms);
    let mut cache = SegmentCache::new(key.to_vec(), version, new_len as u64);
    if let Some(prev) = seed {
        cache.write_range(ctx.overlay, 0, prev)?;
    }
    cache.write_range(ctx.overlay, offset, patch)?;
    cache.flush_into(ctx.overlay);
    let mk = encode_meta_key(key);
    let meta = MetaValue::ChunkedString {
        expire_ms,
        version,
        byte_len: new_len as u64,
    };
    ctx.overlay.put(CfKind::Meta, mk, meta.encode());
    Ok(new_len)
}

pub(crate) fn apply_batch_to_overlay(
    overlay: &mut TxOverlay<'_>,
    batch: StorageBatch,
) -> Result<()> {
    for op in batch.ops() {
        match op {
            StorageOp::Put { cf, key, value } => overlay.put(*cf, key.clone(), value.clone()),
            StorageOp::Delete { cf, key } => overlay.delete(*cf, key.clone()),
            StorageOp::DeleteRange { .. } => {
                return Err(Error::Command(
                    "DeleteRange not allowed inside overlay".into(),
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn parse_i64(raw: &[u8]) -> Result<i64> {
    let s = std::str::from_utf8(raw).map_err(|_| Error::NotInteger)?;
    if s.is_empty() || s.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err(Error::NotInteger);
    }
    s.parse::<i64>().map_err(|_| Error::NotInteger)
}

pub(crate) fn parse_u64(raw: &[u8]) -> Result<u64> {
    let s = std::str::from_utf8(raw).map_err(|_| Error::NotInteger)?;
    if s.is_empty() || s.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err(Error::NotInteger);
    }
    s.parse::<u64>().map_err(|_| Error::NotInteger)
}

pub(crate) fn parse_f64_finite(raw: &[u8]) -> Result<f64> {
    let s = std::str::from_utf8(raw).map_err(|_| Error::NotFloat)?;
    if s.is_empty() || s.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err(Error::NotFloat);
    }
    let val: f64 = s.parse().map_err(|_| Error::NotFloat)?;
    if !val.is_finite() {
        return Err(Error::NotFloat);
    }
    Ok(val)
}

pub(crate) fn parse_f64_allow_inf(raw: &[u8]) -> Result<f64> {
    let s = std::str::from_utf8(raw).map_err(|_| Error::NotFloat)?;
    if s.is_empty() || s.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err(Error::NotFloat);
    }
    if s.eq_ignore_ascii_case("inf")
        || s.eq_ignore_ascii_case("+inf")
        || s.eq_ignore_ascii_case("infinity")
        || s.eq_ignore_ascii_case("+infinity")
    {
        return Ok(f64::INFINITY);
    }
    if s.eq_ignore_ascii_case("-inf") || s.eq_ignore_ascii_case("-infinity") {
        return Ok(f64::NEG_INFINITY);
    }
    if s.eq_ignore_ascii_case("nan") {
        return Err(Error::NotFloat);
    }
    let val: f64 = s.parse().map_err(|_| Error::NotFloat)?;
    if val.is_nan() {
        Err(Error::NotFloat)
    } else {
        Ok(val)
    }
}

pub(crate) fn format_f64_bytes(val: f64) -> Bytes {
    if val == 0.0 {
        return Bytes::from_static(b"0");
    }
    if val.is_infinite() {
        return if val.is_sign_positive() {
            Bytes::from_static(b"inf")
        } else {
            Bytes::from_static(b"-inf")
        };
    }
    if val.fract() == 0.0 && val.abs() <= ((1u64 << 53) as f64) {
        let mut buf = itoa::Buffer::new();
        return Bytes::copy_from_slice(buf.format(val as i64).as_bytes());
    }
    let mut buf = ryu::Buffer::new();
    let s = buf.format_finite(val);
    Bytes::copy_from_slice(s.strip_suffix(".0").unwrap_or(s).as_bytes())
}

pub(crate) fn format_f64(val: f64) -> String {
    if val == 0.0 {
        return "0".into();
    }
    if val.is_infinite() {
        return if val.is_sign_positive() {
            "inf".into()
        } else {
            "-inf".into()
        };
    }
    if val.fract() == 0.0 && val.abs() <= ((1u64 << 53) as f64) {
        return format!("{}", val as i64);
    }
    let mut buf = ryu::Buffer::new();
    let s = buf.format_finite(val);
    s.strip_suffix(".0").unwrap_or(s).to_string()
}
