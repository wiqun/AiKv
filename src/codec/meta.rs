//! `9 B` 定长 `MetaValue` 头编解码, 原地 TTL 改写与 Snowflake `VersionGenerator`.

use parking_lot::Mutex;

use crate::codec::key::StreamId;
use crate::common::{CHUNKED_STRING_SEGMENT_BYTES, Error, INLINE_STRING_THRESHOLD_BYTES, Result};

pub const META_HEADER_SIZE: usize = 9;
const FLAG_CHUNKED: u8 = 0x10;
const TYPE_MASK: u8 = 0x0f;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataType {
    String = 1,
    Hash = 2,
    Set = 3,
    ZSet = 4,
    List = 5,
    Stream = 6,
    Json = 7,
}

impl DataType {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            1 => Ok(Self::String),
            2 => Ok(Self::Hash),
            3 => Ok(Self::Set),
            4 => Ok(Self::ZSet),
            5 => Ok(Self::List),
            6 => Ok(Self::Stream),
            7 => Ok(Self::Json),
            _ => Err(Error::Codec("unknown MetaValue DataType".into())),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetaHeader {
    pub data_type: DataType,
    pub is_chunked: bool,
    pub expire_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MetaValue {
    InlineString {
        expire_ms: u64,
        data: Vec<u8>,
    },
    ChunkedString {
        expire_ms: u64,
        version: u64,
        byte_len: u64,
    },
    InlineJson {
        expire_ms: u64,
        data: Vec<u8>,
    },
    ChunkedJson {
        expire_ms: u64,
        version: u64,
        byte_len: u64,
    },
    Hash {
        expire_ms: u64,
        version: u64,
        size: u64,
    },
    Set {
        expire_ms: u64,
        version: u64,
        size: u64,
    },
    ZSet {
        expire_ms: u64,
        version: u64,
        size: u64,
    },
    List {
        expire_ms: u64,
        version: u64,
        size: u64,
        head: u64,
        tail: u64,
    },
    Stream {
        expire_ms: u64,
        version: u64,
        length: u64,
        last_id: StreamId,
        entries_added: u64,
        max_deleted_id: StreamId,
    },
}

impl MetaValue {
    pub fn encode(&self) -> Vec<u8> {
        let cap = match self {
            Self::InlineString { data, .. } | Self::InlineJson { data, .. } => {
                META_HEADER_SIZE + data.len()
            }
            Self::Stream { .. } => META_HEADER_SIZE + 56,
            Self::List { .. } => META_HEADER_SIZE + 32,
            _ => META_HEADER_SIZE + 16,
        };
        let mut out = Vec::with_capacity(cap);
        match self {
            Self::InlineString { expire_ms, data } => {
                encode_inline(&mut out, DataType::String, *expire_ms, data);
            }
            Self::InlineJson { expire_ms, data } => {
                encode_inline(&mut out, DataType::Json, *expire_ms, data);
            }
            Self::Stream { .. } => encode_stream_meta(&mut out, self),
            _ => encode_fixed_words_meta(&mut out, self),
        }
        out
    }

    pub fn decode(raw: &[u8]) -> Result<Self> {
        let hdr = decode_meta_header(raw)?;
        let body = &raw[META_HEADER_SIZE..];
        match (hdr.data_type, hdr.is_chunked) {
            (DataType::String, false) => Ok(Self::InlineString {
                expire_ms: hdr.expire_ms,
                data: body.to_vec(),
            }),
            (DataType::String, true) => Ok(Self::ChunkedString {
                expire_ms: hdr.expire_ms,
                version: read_u64(body, 0)?,
                byte_len: read_u64(body, 8)?,
            }),
            (DataType::Json, false) => Ok(Self::InlineJson {
                expire_ms: hdr.expire_ms,
                data: body.to_vec(),
            }),
            (DataType::Json, true) => Ok(Self::ChunkedJson {
                expire_ms: hdr.expire_ms,
                version: read_u64(body, 0)?,
                byte_len: read_u64(body, 8)?,
            }),
            (DataType::Hash, false) => Ok(Self::Hash {
                expire_ms: hdr.expire_ms,
                version: read_u64(body, 0)?,
                size: read_u64(body, 8)?,
            }),
            (DataType::Set, false) => Ok(Self::Set {
                expire_ms: hdr.expire_ms,
                version: read_u64(body, 0)?,
                size: read_u64(body, 8)?,
            }),
            (DataType::ZSet, false) => Ok(Self::ZSet {
                expire_ms: hdr.expire_ms,
                version: read_u64(body, 0)?,
                size: read_u64(body, 8)?,
            }),
            (DataType::List, false) => Ok(Self::List {
                expire_ms: hdr.expire_ms,
                version: read_u64(body, 0)?,
                size: read_u64(body, 8)?,
                head: read_u64(body, 16)?,
                tail: read_u64(body, 24)?,
            }),
            (DataType::Stream, false) => decode_stream_meta(hdr.expire_ms, body),
            _ => Err(Error::Codec("invalid MetaValue flags combination".into())),
        }
    }
}

pub fn encode_inline_meta(dt: DataType, expire_ms: u64, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(META_HEADER_SIZE + data.len());
    encode_inline(&mut out, dt, expire_ms, data);
    out
}

fn encode_inline(out: &mut Vec<u8>, dt: DataType, expire_ms: u64, data: &[u8]) {
    push_header(out, dt, false, expire_ms);
    out.extend_from_slice(data);
}

fn encode_fixed_words_meta(out: &mut Vec<u8>, meta: &MetaValue) {
    let mut b = [0u64; 4];
    let (dt, chunked, exp, n) = match meta {
        MetaValue::ChunkedString {
            expire_ms,
            version,
            byte_len,
        } => (DataType::String, true, *expire_ms, {
            b[..2].copy_from_slice(&[*version, *byte_len]);
            2
        }),
        MetaValue::ChunkedJson {
            expire_ms,
            version,
            byte_len,
        } => (DataType::Json, true, *expire_ms, {
            b[..2].copy_from_slice(&[*version, *byte_len]);
            2
        }),
        MetaValue::Hash {
            expire_ms,
            version,
            size,
        } => (DataType::Hash, false, *expire_ms, {
            b[..2].copy_from_slice(&[*version, *size]);
            2
        }),
        MetaValue::Set {
            expire_ms,
            version,
            size,
        } => (DataType::Set, false, *expire_ms, {
            b[..2].copy_from_slice(&[*version, *size]);
            2
        }),
        MetaValue::ZSet {
            expire_ms,
            version,
            size,
        } => (DataType::ZSet, false, *expire_ms, {
            b[..2].copy_from_slice(&[*version, *size]);
            2
        }),
        MetaValue::List {
            expire_ms,
            version,
            size,
            head,
            tail,
        } => (DataType::List, false, *expire_ms, {
            b.copy_from_slice(&[*version, *size, *head, *tail]);
            4
        }),
        _ => return,
    };
    encode_words(out, dt, chunked, exp, &b[..n]);
}

fn encode_words(out: &mut Vec<u8>, dt: DataType, chunked: bool, expire_ms: u64, words: &[u64]) {
    push_header(out, dt, chunked, expire_ms);
    push_u64s(out, words);
}

fn encode_stream_meta(out: &mut Vec<u8>, meta: &MetaValue) {
    if let MetaValue::Stream {
        expire_ms,
        version,
        length,
        last_id,
        entries_added,
        max_deleted_id,
    } = meta
    {
        push_header(out, DataType::Stream, false, *expire_ms);
        push_u64s(out, &[*version, *length]);
        out.extend_from_slice(&last_id.encode_be());
        push_u64s(out, &[*entries_added]);
        out.extend_from_slice(&max_deleted_id.encode_be());
    }
}

fn push_header(out: &mut Vec<u8>, dt: DataType, chunked: bool, expire_ms: u64) {
    let flags = (dt as u8) | if chunked { FLAG_CHUNKED } else { 0 };
    out.push(flags);
    out.extend_from_slice(&expire_ms.to_be_bytes());
}

fn push_u64s(out: &mut Vec<u8>, vals: &[u64]) {
    for v in vals {
        out.extend_from_slice(&v.to_be_bytes());
    }
}

fn read_u64(buf: &[u8], offset: usize) -> Result<u64> {
    let end = offset.saturating_add(8);
    if buf.len() < end {
        return Err(Error::Codec("truncated MetaValue body".into()));
    }
    let arr: [u8; 8] = buf[offset..end]
        .try_into()
        .map_err(|_| Error::Codec("u64 slice".into()))?;
    Ok(u64::from_be_bytes(arr))
}

fn decode_stream_meta(expire_ms: u64, body: &[u8]) -> Result<MetaValue> {
    if body.len() != 56 {
        return Err(Error::Codec("invalid Stream MetaValue length".into()));
    }
    Ok(MetaValue::Stream {
        expire_ms,
        version: read_u64(body, 0)?,
        length: read_u64(body, 8)?,
        last_id: StreamId::decode_be(&body[16..32])?,
        entries_added: read_u64(body, 32)?,
        max_deleted_id: StreamId::decode_be(&body[40..56])?,
    })
}

pub fn decode_meta_header(raw: &[u8]) -> Result<MetaHeader> {
    if raw.len() < META_HEADER_SIZE {
        return Err(Error::Codec("MetaValue shorter than 9-byte header".into()));
    }
    let flags = raw[0];
    let data_type = DataType::from_u8(flags & TYPE_MASK)?;
    let is_chunked = (flags & FLAG_CHUNKED) != 0;
    let expire_ms = read_u64(raw, 1)?;
    Ok(MetaHeader {
        data_type,
        is_chunked,
        expire_ms,
    })
}

pub fn patch_expire_ms(raw: &mut [u8], expire_ms: u64) -> Result<()> {
    if raw.len() < META_HEADER_SIZE {
        return Err(Error::Codec("MetaValue shorter than 9-byte header".into()));
    }
    raw[1..9].copy_from_slice(&expire_ms.to_be_bytes());
    Ok(())
}

pub fn decode_meta_version(raw: &[u8]) -> Result<Option<u64>> {
    let hdr = decode_meta_header(raw)?;
    let has_version = hdr.is_chunked || !matches!(hdr.data_type, DataType::String | DataType::Json);
    if !has_version {
        return Ok(None);
    }
    Ok(Some(read_u64(raw, META_HEADER_SIZE)?))
}

#[derive(Debug)]
struct VersionState {
    last_ts: u64,
    seq: u16,
}

/// Snowflake 风格 64-bit `CollectionVersion` 生成器 (`[ts_ms: 42b][node_id: 10b][seq: 12b]`).
#[derive(Debug)]
pub struct VersionGenerator {
    node_id: u16,
    state: Mutex<VersionState>,
}

impl VersionGenerator {
    pub fn new(node_id: u16) -> Result<Self> {
        if node_id > 1023 {
            return Err(Error::Config("node_id must be <= 1023".into()));
        }
        Ok(Self {
            node_id,
            state: Mutex::new(VersionState { last_ts: 0, seq: 0 }),
        })
    }

    pub fn next_version_at(&self, now_ms: u64) -> u64 {
        const TS_MASK: u64 = (1u64 << 42) - 1;
        let mut guard = self.state.lock();
        if now_ms > guard.last_ts {
            guard.last_ts = now_ms;
            guard.seq = 0;
        } else {
            guard.seq = (guard.seq + 1) & 0x0fff;
            if guard.seq == 0 {
                guard.last_ts = guard.last_ts.saturating_add(1);
            }
        }
        let ts_bits = (guard.last_ts & TS_MASK) << 22;
        let node_bits = u64::from(self.node_id) << 12;
        let seq_bits = u64::from(guard.seq);
        let packed = ts_bits | node_bits | seq_bits;
        if packed == 0 { 1 } else { packed }
    }
}

pub const fn should_promote_chunked(total_len: usize) -> bool {
    total_len > INLINE_STRING_THRESHOLD_BYTES
}

pub const fn chunk_index_and_offset(byte_offset: usize) -> (u64, usize) {
    let idx = (byte_offset / CHUNKED_STRING_SEGMENT_BYTES) as u64;
    let off = byte_offset % CHUNKED_STRING_SEGMENT_BYTES;
    (idx, off)
}

pub fn normalize_slice_bounds(
    total_len: usize,
    start: isize,
    end: isize,
) -> Option<(usize, usize)> {
    if total_len == 0 {
        return None;
    }
    let len = total_len as isize;
    let mut s = if start < 0 { len + start } else { start };
    let mut e = if end < 0 { len + end } else { end };
    if s < 0 {
        s = 0;
    }
    if e < 0 || s >= len || s > e {
        return None;
    }
    if e >= len {
        e = len - 1;
    }
    Some((s as usize, e as usize))
}

#[cfg(test)]
mod tests {
    use rustc_hash::FxHashSet;

    use super::*;

    fn sample_meta_values() -> Vec<MetaValue> {
        vec![
            MetaValue::InlineString {
                expire_ms: 12_345,
                data: b"hello".to_vec(),
            },
            MetaValue::ChunkedString {
                expire_ms: 0,
                version: 101,
                byte_len: 1_572_864,
            },
            MetaValue::InlineJson {
                expire_ms: 999,
                data: br#"[{"a":1}]"#.to_vec(),
            },
            MetaValue::ChunkedJson {
                expire_ms: 0,
                version: 102,
                byte_len: 65_536,
            },
            MetaValue::Hash {
                expire_ms: 500,
                version: 103,
                size: 12,
            },
            MetaValue::Set {
                expire_ms: 0,
                version: 104,
                size: 20,
            },
            MetaValue::ZSet {
                expire_ms: 700,
                version: 105,
                size: 30,
            },
            MetaValue::List {
                expire_ms: 0,
                version: 106,
                size: 5,
                head: 10,
                tail: 15,
            },
            MetaValue::Stream {
                expire_ms: 888,
                version: 107,
                length: 3,
                last_id: StreamId { ms: 100, seq: 1 },
                entries_added: 9,
                max_deleted_id: StreamId { ms: 50, seq: 0 },
            },
        ]
    }

    #[test]
    fn meta_value_all_types_roundtrip_and_zero_copy_header_ops() {
        for sample in sample_meta_values() {
            let mut bytes = sample.encode();
            assert_eq!(MetaValue::decode(&bytes).expect("decode"), sample);
            let hdr = decode_meta_header(&bytes).expect("hdr");
            patch_expire_ms(&mut bytes, 77_777).expect("patch");
            assert_eq!(decode_meta_header(&bytes).expect("hdr2").expire_ms, 77_777);
            let is_inline =
                !hdr.is_chunked && matches!(hdr.data_type, DataType::String | DataType::Json);
            assert_eq!(
                decode_meta_version(&bytes).expect("ver").is_none(),
                is_inline
            );
        }
    }

    #[test]
    fn version_generator_monotonic_and_cross_node_unique() {
        assert!(VersionGenerator::new(1024).is_err());
        let g1 = VersionGenerator::new(1).expect("g1");
        let g2 = VersionGenerator::new(2).expect("g2");

        let mut prev = 0;
        let mut seen = FxHashSet::default();
        for _ in 0..5000 {
            let v = g1.next_version_at(1_700_000_000_100);
            assert!(v > prev);
            assert!(seen.insert(v));
            prev = v;
        }
        let backward = g1.next_version_at(1_700_000_000_000);
        assert!(backward > prev);

        let v2 = g2.next_version_at(1_700_000_000_100);
        assert!(!seen.contains(&v2));
    }

    #[test]
    fn chunk_thresholds_and_slice_bounds() {
        assert!(!should_promote_chunked(INLINE_STRING_THRESHOLD_BYTES));
        assert!(should_promote_chunked(INLINE_STRING_THRESHOLD_BYTES + 1));

        assert_eq!(chunk_index_and_offset(0), (0, 0));
        assert_eq!(
            chunk_index_and_offset(CHUNKED_STRING_SEGMENT_BYTES + 12),
            (1, 12)
        );

        assert_eq!(normalize_slice_bounds(0, 0, -1), None);
        assert_eq!(normalize_slice_bounds(10, -3, -1), Some((7, 9)));
        assert_eq!(normalize_slice_bounds(10, -100, 2), Some((0, 2)));
        assert_eq!(normalize_slice_bounds(10, 5, 3), None);
        assert_eq!(normalize_slice_bounds(10, 0, 99), Some((0, 9)));
    }
}
