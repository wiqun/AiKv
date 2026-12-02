//! 二进制安全 `MetaKey`, `Subkey`, ZSet 保序 `f64` 与 `StreamId` 编解码.

use crate::common::{
    COLLECTION_KEY_FORBIDDEN_BYTE, Error, MAX_COLLECTION_ELEMENT_BYTES, Result, key_slot,
};

/// `SubkeyCF` 类型标签.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubkeyTag {
    Hash = b'H',
    Set = b'S',
    ZSetMember = b'Z',
    ZSetScore = b'Y',
    List = b'L',
    Stream = b'X',
    Chunk = b'C',
}

impl SubkeyTag {
    pub fn from_byte(b: u8) -> Result<Self> {
        match b {
            b'H' => Ok(Self::Hash),
            b'S' => Ok(Self::Set),
            b'Z' => Ok(Self::ZSetMember),
            b'Y' => Ok(Self::ZSetScore),
            b'L' => Ok(Self::List),
            b'X' => Ok(Self::Stream),
            b'C' => Ok(Self::Chunk),
            _ => Err(Error::Codec("unknown subkey tag".into())),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedSubkey<'a> {
    pub slot: u16,
    pub user_key: &'a [u8],
    pub version: u64,
    pub tag: SubkeyTag,
    pub payload: &'a [u8],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StreamId {
    pub ms: u64,
    pub seq: u64,
}

impl StreamId {
    pub const MIN: Self = Self { ms: 0, seq: 0 };
    pub const MAX: Self = Self {
        ms: u64::MAX,
        seq: u64::MAX,
    };

    pub fn encode_be(self) -> [u8; 16] {
        let mut out = [0u8; 16];
        out[..8].copy_from_slice(&self.ms.to_be_bytes());
        out[8..].copy_from_slice(&self.seq.to_be_bytes());
        out
    }

    pub fn decode_be(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != 16 {
            return Err(Error::Codec("invalid StreamId length".into()));
        }
        let ms = u64::from_be_bytes(
            bytes[..8]
                .try_into()
                .map_err(|_| Error::Codec("slice".into()))?,
        );
        let seq = u64::from_be_bytes(
            bytes[8..]
                .try_into()
                .map_err(|_| Error::Codec("slice".into()))?,
        );
        Ok(Self { ms, seq })
    }

    pub fn parse_str(s: &str) -> Result<Self> {
        if s == "-" {
            return Ok(Self::MIN);
        }
        if s == "+" {
            return Ok(Self::MAX);
        }
        if let Some((ms_s, seq_s)) = s.split_once('-') {
            let ms = ms_s.parse::<u64>().map_err(|_| {
                Error::Command("Invalid stream ID specified as stream command argument".into())
            })?;
            let seq = seq_s.parse::<u64>().map_err(|_| {
                Error::Command("Invalid stream ID specified as stream command argument".into())
            })?;
            return Ok(Self { ms, seq });
        }
        let ms = s.parse::<u64>().map_err(|_| {
            Error::Command("Invalid stream ID specified as stream command argument".into())
        })?;
        Ok(Self { ms, seq: 0 })
    }

    pub fn format_id(self) -> String {
        format!("{}-{}", self.ms, self.seq)
    }
}

pub fn encode_meta_key(user_key: &[u8]) -> Vec<u8> {
    let slot = key_slot(user_key);
    let mut out = Vec::with_capacity(2 + user_key.len());
    out.extend_from_slice(&slot.to_be_bytes());
    out.extend_from_slice(user_key);
    out
}

pub fn with_meta_key<R>(user_key: &[u8], f: impl FnOnce(&[u8]) -> R) -> R {
    let total = 2 + user_key.len();
    if total <= 128 {
        let mut buf = [0u8; 128];
        let slot = key_slot(user_key).to_be_bytes();
        buf[..2].copy_from_slice(&slot);
        buf[2..total].copy_from_slice(user_key);
        return f(&buf[..total]);
    }
    let mk = encode_meta_key(user_key);
    f(&mk)
}

pub fn decode_meta_key(raw: &[u8]) -> Result<(u16, &[u8])> {
    if raw.len() < 2 {
        return Err(Error::Codec("meta key shorter than 2 bytes".into()));
    }
    let slot = u16::from_be_bytes([raw[0], raw[1]]);
    Ok((slot, &raw[2..]))
}

fn write_subkey_prefix(out: &mut Vec<u8>, user_key: &[u8], version: u64, tag: SubkeyTag) {
    let slot = key_slot(user_key);
    let key_len = user_key.len() as u32;
    out.extend_from_slice(&slot.to_be_bytes());
    out.extend_from_slice(&key_len.to_be_bytes());
    out.extend_from_slice(user_key);
    out.extend_from_slice(&version.to_be_bytes());
    out.push(tag as u8);
}

pub fn encode_subkey_prefix(user_key: &[u8], version: u64, tag: SubkeyTag) -> Vec<u8> {
    let mut out = Vec::with_capacity(15 + user_key.len());
    write_subkey_prefix(&mut out, user_key, version, tag);
    out
}

pub fn encode_subkey(user_key: &[u8], version: u64, tag: SubkeyTag, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(15 + user_key.len() + payload.len());
    write_subkey_prefix(&mut out, user_key, version, tag);
    out.extend_from_slice(payload);
    out
}

pub fn encode_subkey_parts(
    user_key: &[u8],
    version: u64,
    tag: SubkeyTag,
    p1: &[u8],
    p2: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(15 + user_key.len() + p1.len() + p2.len());
    write_subkey_prefix(&mut out, user_key, version, tag);
    out.extend_from_slice(p1);
    out.extend_from_slice(p2);
    out
}

pub fn with_subkey<R>(
    user_key: &[u8],
    version: u64,
    tag: SubkeyTag,
    payload: &[u8],
    f: impl FnOnce(&[u8]) -> R,
) -> R {
    let prefix_len = 15 + user_key.len();
    let total = prefix_len + payload.len();
    if total <= 128 {
        let mut buf = [0u8; 128];
        let slot = key_slot(user_key).to_be_bytes();
        let klen = (user_key.len() as u32).to_be_bytes();
        buf[..2].copy_from_slice(&slot);
        buf[2..6].copy_from_slice(&klen);
        buf[6..6 + user_key.len()].copy_from_slice(user_key);
        let ver_pos = 6 + user_key.len();
        buf[ver_pos..ver_pos + 8].copy_from_slice(&version.to_be_bytes());
        buf[ver_pos + 8] = tag as u8;
        buf[prefix_len..total].copy_from_slice(payload);
        return f(&buf[..total]);
    }
    let sk = encode_subkey(user_key, version, tag, payload);
    f(&sk)
}

pub fn decode_subkey(raw: &[u8]) -> Result<DecodedSubkey<'_>> {
    if raw.len() < 15 {
        return Err(Error::Codec("subkey shorter than 15 bytes".into()));
    }
    let slot = u16::from_be_bytes([raw[0], raw[1]]);
    let key_len = u32::from_be_bytes([raw[2], raw[3], raw[4], raw[5]]) as usize;
    let ver_pos = 6usize.saturating_add(key_len);
    if raw.len() < ver_pos + 9 {
        return Err(Error::Codec("truncated subkey header".into()));
    }
    let user_key = &raw[6..ver_pos];
    let version = u64::from_be_bytes(
        raw[ver_pos..ver_pos + 8]
            .try_into()
            .map_err(|_| Error::Codec("subkey version slice".into()))?,
    );
    let tag = SubkeyTag::from_byte(raw[ver_pos + 8])?;
    Ok(DecodedSubkey {
        slot,
        user_key,
        version,
        tag,
        payload: &raw[ver_pos + 9..],
    })
}

pub fn decode_slot_prefix(raw: &[u8]) -> Option<u16> {
    if raw.len() < 2 {
        return None;
    }
    Some(u16::from_be_bytes([raw[0], raw[1]]))
}

pub fn slot_range_bounds(slot: u16) -> ([u8; 2], Option<[u8; 2]>) {
    let start = slot.to_be_bytes();
    let end = slot.checked_add(1).map(u16::to_be_bytes);
    (start, end)
}

pub fn slot_span_bounds(slot_start: u16, slot_end_exclusive: u16) -> ([u8; 2], [u8; 2]) {
    (slot_start.to_be_bytes(), slot_end_exclusive.to_be_bytes())
}

pub fn prefix_upper_bound(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut end = prefix.to_vec();
    for idx in (0..end.len()).rev() {
        if end[idx] < 0xff {
            end[idx] += 1;
            end.truncate(idx + 1);
            return Some(end);
        }
    }
    None
}

pub fn encode_sortable_score(score: f64) -> Result<[u8; 8]> {
    if score.is_nan() {
        return Err(Error::NotFloat);
    }
    let normalized = if score == 0.0 { 0.0f64 } else { score };
    let mut bits = normalized.to_bits();
    if (bits & (1u64 << 63)) == 0 {
        bits ^= 1u64 << 63;
    } else {
        bits = !bits;
    }
    Ok(bits.to_be_bytes())
}

pub fn decode_sortable_score(bytes: &[u8]) -> Result<f64> {
    if bytes.len() != 8 {
        return Err(Error::Codec("invalid sortable score length".into()));
    }
    let mut bits = u64::from_be_bytes(
        bytes
            .try_into()
            .map_err(|_| Error::Codec("score slice".into()))?,
    );
    if (bits & (1u64 << 63)) == 0 {
        bits = !bits;
    } else {
        bits ^= 1u64 << 63;
    }
    Ok(f64::from_bits(bits))
}

pub fn validate_collection_key(user_key: &[u8]) -> Result<()> {
    if user_key.contains(&COLLECTION_KEY_FORBIDDEN_BYTE) {
        return Err(Error::Command(
            "collection key contains forbidden byte 0x01".into(),
        ));
    }
    Ok(())
}

pub fn validate_collection_element(elem: &[u8]) -> Result<()> {
    if elem.len() > MAX_COLLECTION_ELEMENT_BYTES {
        return Err(Error::Command(
            "collection element exceeds 65535 bytes".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::key_slot;

    #[test]
    fn binary_safe_meta_and_subkey_roundtrip() {
        let user_key = b"k\x00\x01\xffkey";
        let meta = encode_meta_key(user_key);
        let (slot, decoded_k) = decode_meta_key(&meta).expect("decode meta");
        assert_eq!(slot, key_slot(user_key));
        assert_eq!(decoded_k, user_key);

        for tag in [
            SubkeyTag::Hash,
            SubkeyTag::Set,
            SubkeyTag::ZSetMember,
            SubkeyTag::ZSetScore,
            SubkeyTag::List,
            SubkeyTag::Stream,
            SubkeyTag::Chunk,
        ] {
            let payload = b"pay\x00\x01\xffload";
            let sk = encode_subkey(user_key, 42, tag, payload);
            assert!(sk.starts_with(&encode_subkey_prefix(user_key, 42, tag)));
            let dec = decode_subkey(&sk).expect("decode subkey");
            assert_eq!(dec.slot, slot);
            assert_eq!(dec.user_key, user_key);
            assert_eq!(dec.version, 42);
            assert_eq!(dec.tag, tag);
            assert_eq!(dec.payload, payload);
        }
    }

    #[test]
    fn slot_bounds_and_collection_guards() {
        assert_eq!(slot_range_bounds(0), ([0x00, 0x00], Some([0x00, 0x01])));
        assert_eq!(
            slot_range_bounds(16_383),
            ([0x3f, 0xff], Some([0x40, 0x00]))
        );
        assert_eq!(prefix_upper_bound(&[0xff, 0xff]), None);
        assert_eq!(prefix_upper_bound(&[0x01, 0xff]), Some(vec![0x02]));

        assert!(validate_collection_key(b"normal").is_ok());
        let bad_k = validate_collection_key(b"bad\x01k").unwrap_err();
        assert!(!bad_k.to_resp_error().starts_with("ERR ERR"));
        assert!(validate_collection_element(&vec![b'a'; 65_535]).is_ok());
        let bad_e = validate_collection_element(&vec![b'a'; 65_536]).unwrap_err();
        assert!(!bad_e.to_resp_error().starts_with("ERR ERR"));
    }

    #[test]
    fn sortable_score_and_stream_id_ordering() {
        let vals = [
            f64::NEG_INFINITY,
            -10.5,
            -0.0,
            0.0,
            0.5,
            ((1u64 << 53) - 1) as f64,
            f64::INFINITY,
        ];
        let encoded: Vec<[u8; 8]> = vals
            .iter()
            .map(|&v| encode_sortable_score(v).expect("score"))
            .collect();
        assert_eq!(encoded[2], encoded[3]);
        assert!(encoded[0] < encoded[1] && encoded[1] < encoded[2]);
        assert!(encoded[3] < encoded[4] && encoded[4] < encoded[5] && encoded[5] < encoded[6]);
        assert!(matches!(
            encode_sortable_score(f64::NAN),
            Err(Error::NotFloat)
        ));
        assert_eq!(decode_sortable_score(&encoded[4]).expect("dec"), 0.5);

        let id = StreamId::parse_str("1700-2").expect("stream id");
        assert_eq!(StreamId::decode_be(&id.encode_be()).expect("be"), id);
        assert_eq!(id.format_id(), "1700-2");
        assert_eq!(StreamId::parse_str("-").expect("-"), StreamId::MIN);
        assert_eq!(StreamId::parse_str("+").expect("+"), StreamId::MAX);
        assert!(StreamId::parse_str("bad-id").is_err());
    }
}
