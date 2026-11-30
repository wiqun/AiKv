//! Redis RDB 子集 + CRC64-Jones `DUMP` / `RESTORE` 编解码.

use crate::codec::key::StreamId;
use crate::common::{Error, Result};

const RDB_VERSION: u16 = 9;
const RDB_TYPE_STRING: u8 = 0;
const RDB_TYPE_LIST: u8 = 1;
const RDB_TYPE_SET: u8 = 2;
const RDB_TYPE_ZSET_2: u8 = 5;
const RDB_TYPE_HASH: u8 = 4;
const RDB_TYPE_JSON_EXT: u8 = 0xfa;
const RDB_TYPE_STREAM_EXT: u8 = 0xfb;

pub type DumpFieldPair = (Vec<u8>, Vec<u8>);
pub type DumpStreamEntry = (StreamId, Vec<DumpFieldPair>);

#[derive(Debug, Clone, PartialEq)]
pub enum DumpValue {
    String(Vec<u8>),
    List(Vec<Vec<u8>>),
    Set(Vec<Vec<u8>>),
    ZSet(Vec<(Vec<u8>, f64)>),
    Hash(Vec<DumpFieldPair>),
    Json(Vec<u8>),
    Stream(Vec<DumpStreamEntry>),
}

const fn build_crc64_table() -> [u64; 256] {
    const POLY: u64 = 0x95ac_9329_ac4b_c9b5;
    let mut table = [0u64; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u64;
        let mut bit = 0;
        while bit < 8 {
            crc = if (crc & 1) != 0 {
                (crc >> 1) ^ POLY
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

const CRC64_TABLE: [u64; 256] = build_crc64_table();

/// 计算 Redis 标准 CRC64-Jones 校验和.
pub fn crc64_jones(data: &[u8]) -> u64 {
    let mut crc = 0u64;
    for &b in data {
        let idx = ((crc as u8) ^ b) as usize;
        crc = CRC64_TABLE[idx] ^ (crc >> 8);
    }
    crc
}

fn dump_err() -> Error {
    Error::Command("DUMP payload version or checksum error".into())
}

pub fn encode_dump(value: &DumpValue) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(64);
    match value {
        DumpValue::String(s) => {
            out.push(RDB_TYPE_STRING);
            write_rdb_str(&mut out, s)?;
        }
        DumpValue::List(items) => encode_str_seq(&mut out, RDB_TYPE_LIST, items)?,
        DumpValue::Set(items) => encode_str_seq(&mut out, RDB_TYPE_SET, items)?,
        DumpValue::ZSet(items) => {
            out.push(RDB_TYPE_ZSET_2);
            write_rdb_len(&mut out, items.len() as u64)?;
            for (member, score) in items {
                if score.is_nan() {
                    return Err(Error::NotFloat);
                }
                write_rdb_str(&mut out, member)?;
                out.extend_from_slice(&score.to_le_bytes());
            }
        }
        DumpValue::Hash(pairs) => {
            out.push(RDB_TYPE_HASH);
            write_rdb_len(&mut out, pairs.len() as u64)?;
            for (k, v) in pairs {
                write_rdb_str(&mut out, k)?;
                write_rdb_str(&mut out, v)?;
            }
        }
        DumpValue::Json(doc) => {
            out.push(RDB_TYPE_JSON_EXT);
            write_rdb_str(&mut out, doc)?;
        }
        DumpValue::Stream(entries) => {
            out.push(RDB_TYPE_STREAM_EXT);
            write_rdb_len(&mut out, entries.len() as u64)?;
            for (id, fields) in entries {
                out.extend_from_slice(&id.encode_be());
                write_rdb_len(&mut out, fields.len() as u64)?;
                for (k, v) in fields {
                    write_rdb_str(&mut out, k)?;
                    write_rdb_str(&mut out, v)?;
                }
            }
        }
    }
    out.extend_from_slice(&RDB_VERSION.to_le_bytes());
    let crc = crc64_jones(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    Ok(out)
}

pub fn decode_dump(payload: &[u8]) -> Result<DumpValue> {
    if payload.len() < 11 {
        return Err(dump_err());
    }
    let split = payload.len() - 8;
    let body_with_ver = &payload[..split];
    let expected_crc = u64::from_le_bytes(payload[split..].try_into().map_err(|_| dump_err())?);
    if crc64_jones(body_with_ver) != expected_crc {
        return Err(dump_err());
    }
    let ver = u16::from_le_bytes(
        body_with_ver[body_with_ver.len() - 2..]
            .try_into()
            .map_err(|_| dump_err())?,
    );
    if ver == 0 || ver > RDB_VERSION {
        return Err(dump_err());
    }
    let data = &body_with_ver[..body_with_ver.len() - 2];
    let mut cur = 1usize;
    let val = match data[0] {
        RDB_TYPE_STRING => DumpValue::String(read_rdb_str(data, &mut cur)?),
        RDB_TYPE_LIST => DumpValue::List(read_str_seq(data, &mut cur)?),
        RDB_TYPE_SET => DumpValue::Set(read_str_seq(data, &mut cur)?),
        RDB_TYPE_ZSET_2 => read_zset_entries(data, &mut cur)?,
        RDB_TYPE_HASH => read_hash_entries(data, &mut cur)?,
        RDB_TYPE_JSON_EXT => DumpValue::Json(read_rdb_str(data, &mut cur)?),
        RDB_TYPE_STREAM_EXT => read_stream_entries(data, &mut cur)?,
        _ => return Err(dump_err()),
    };
    if cur != data.len() {
        return Err(dump_err());
    }
    Ok(val)
}

fn encode_str_seq(out: &mut Vec<u8>, tag: u8, items: &[Vec<u8>]) -> Result<()> {
    out.push(tag);
    write_rdb_len(out, items.len() as u64)?;
    for item in items {
        write_rdb_str(out, item)?;
    }
    Ok(())
}

fn write_rdb_len(out: &mut Vec<u8>, len: u64) -> Result<()> {
    if len < (1 << 6) {
        out.push(len as u8);
    } else if len < (1 << 14) {
        out.push(0x40 | ((len >> 8) as u8));
        out.push(len as u8);
    } else if len <= u64::from(u32::MAX) {
        out.push(0x80);
        out.extend_from_slice(&(len as u32).to_be_bytes());
    } else {
        out.push(0x81);
        out.extend_from_slice(&len.to_be_bytes());
    }
    Ok(())
}

fn write_rdb_str(out: &mut Vec<u8>, s: &[u8]) -> Result<()> {
    write_rdb_len(out, s.len() as u64)?;
    out.extend_from_slice(s);
    Ok(())
}

fn read_byte(data: &[u8], cur: &mut usize) -> Result<u8> {
    let b = *data.get(*cur).ok_or_else(dump_err)?;
    *cur += 1;
    Ok(b)
}

fn read_bytes<'a>(data: &'a [u8], cur: &mut usize, n: usize) -> Result<&'a [u8]> {
    let end = cur.checked_add(n).ok_or_else(dump_err)?;
    let slice = data.get(*cur..end).ok_or_else(dump_err)?;
    *cur = end;
    Ok(slice)
}

fn read_rdb_len_or_enc(data: &[u8], cur: &mut usize) -> Result<(u64, bool)> {
    let first = read_byte(data, cur)?;
    match first >> 6 {
        0 => Ok((u64::from(first & 0x3f), false)),
        1 => {
            let next = read_byte(data, cur)?;
            Ok((((u64::from(first & 0x3f)) << 8) | u64::from(next), false))
        }
        2 => {
            if first == 0x80 {
                let raw: [u8; 4] = read_bytes(data, cur, 4)?
                    .try_into()
                    .map_err(|_| dump_err())?;
                Ok((u64::from(u32::from_be_bytes(raw)), false))
            } else {
                let raw: [u8; 8] = read_bytes(data, cur, 8)?
                    .try_into()
                    .map_err(|_| dump_err())?;
                Ok((u64::from_be_bytes(raw), false))
            }
        }
        _ => Ok((u64::from(first & 0x3f), true)),
    }
}

fn read_rdb_str(data: &[u8], cur: &mut usize) -> Result<Vec<u8>> {
    let (val, is_enc) = read_rdb_len_or_enc(data, cur)?;
    if !is_enc {
        return Ok(read_bytes(data, cur, val as usize)?.to_vec());
    }
    let num: i64 = match val {
        0 => i64::from(read_byte(data, cur)? as i8),
        1 => {
            let b: [u8; 2] = read_bytes(data, cur, 2)?
                .try_into()
                .map_err(|_| dump_err())?;
            i64::from(i16::from_le_bytes(b))
        }
        2 => {
            let b: [u8; 4] = read_bytes(data, cur, 4)?
                .try_into()
                .map_err(|_| dump_err())?;
            i64::from(i32::from_le_bytes(b))
        }
        _ => return Err(dump_err()),
    };
    Ok(num.to_string().into_bytes())
}

fn read_str_seq(data: &[u8], cur: &mut usize) -> Result<Vec<Vec<u8>>> {
    let (len, is_enc) = read_rdb_len_or_enc(data, cur)?;
    if is_enc {
        return Err(dump_err());
    }
    let mut out = Vec::with_capacity(len as usize);
    for _ in 0..len {
        out.push(read_rdb_str(data, cur)?);
    }
    Ok(out)
}

fn read_hash_entries(data: &[u8], cur: &mut usize) -> Result<DumpValue> {
    let (len, is_enc) = read_rdb_len_or_enc(data, cur)?;
    if is_enc {
        return Err(dump_err());
    }
    let mut out = Vec::with_capacity(len as usize);
    for _ in 0..len {
        let k = read_rdb_str(data, cur)?;
        let v = read_rdb_str(data, cur)?;
        out.push((k, v));
    }
    Ok(DumpValue::Hash(out))
}

fn read_zset_entries(data: &[u8], cur: &mut usize) -> Result<DumpValue> {
    let (len, is_enc) = read_rdb_len_or_enc(data, cur)?;
    if is_enc {
        return Err(dump_err());
    }
    let mut out = Vec::with_capacity(len as usize);
    for _ in 0..len {
        let m = read_rdb_str(data, cur)?;
        let sb: [u8; 8] = read_bytes(data, cur, 8)?
            .try_into()
            .map_err(|_| dump_err())?;
        let score = f64::from_le_bytes(sb);
        out.push((m, score));
    }
    Ok(DumpValue::ZSet(out))
}

fn read_stream_entries(data: &[u8], cur: &mut usize) -> Result<DumpValue> {
    let (len, is_enc) = read_rdb_len_or_enc(data, cur)?;
    if is_enc {
        return Err(dump_err());
    }
    let mut out = Vec::with_capacity(len as usize);
    for _ in 0..len {
        let id = StreamId::decode_be(read_bytes(data, cur, 16)?).map_err(|_| dump_err())?;
        let (flen, fenc) = read_rdb_len_or_enc(data, cur)?;
        if fenc {
            return Err(dump_err());
        }
        let mut fields = Vec::with_capacity(flen as usize);
        for _ in 0..flen {
            let k = read_rdb_str(data, cur)?;
            let v = read_rdb_str(data, cur)?;
            fields.push((k, v));
        }
        out.push((id, fields));
    }
    Ok(DumpValue::Stream(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc64_jones_standard_vector() {
        assert_eq!(crc64_jones(b"123456789"), 0xe9c6_d914_c4b8_d9ca);
    }

    #[test]
    fn dump_roundtrip_all_types_and_tamper_rejected() {
        let samples = vec![
            DumpValue::String(b"hello\x00world".to_vec()),
            DumpValue::List(vec![b"a".to_vec(), b"b".to_vec()]),
            DumpValue::Set(vec![b"m1".to_vec(), b"m2".to_vec()]),
            DumpValue::ZSet(vec![(b"z1".to_vec(), -1.5), (b"z2".to_vec(), 42.25)]),
            DumpValue::Hash(vec![(b"f1".to_vec(), b"v1".to_vec())]),
            DumpValue::Json(br#"[{"k":1}]"#.to_vec()),
            DumpValue::Stream(vec![(
                StreamId { ms: 100, seq: 2 },
                vec![(b"field".to_vec(), b"val".to_vec())],
            )]),
        ];
        for sample in samples {
            let mut raw = encode_dump(&sample).expect("encode");
            assert_eq!(decode_dump(&raw).expect("decode"), sample);

            raw[1] ^= 0xff;
            let err = decode_dump(&raw).unwrap_err();
            assert!(!err.to_resp_error().starts_with("ERR ERR"));
        }
        assert!(decode_dump(&[]).is_err());

        let z_raw = encode_dump(&DumpValue::ZSet(vec![(b"m".to_vec(), -1.5)])).expect("zset");
        assert!(z_raw.windows(8).any(|w| w == (-1.5f64).to_le_bytes()));
    }

    #[test]
    fn decode_dump_supports_rdb_int_strings() {
        // RDB string type (0x00) + int8 encoding (0xC0) with value -5, RDB v9, CRC64
        let mut body = vec![0x00, 0xC0, 0xFB, 0x09, 0x00];
        let crc = crc64_jones(&body);
        body.extend_from_slice(&crc.to_le_bytes());
        assert_eq!(
            decode_dump(&body).expect("int8"),
            DumpValue::String(b"-5".to_vec())
        );
    }
}
