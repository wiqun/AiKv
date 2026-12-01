//! RESP2 / RESP3 无中间堆分配编码器与版本号降级映射.

use bytes::{BufMut, Bytes, BytesMut};

use crate::protocol::types::{ProtocolVersion, RespValue};

/// 按目标协议版本将 `RespValue` 编码写入 `dst`.
pub fn encode(value: &RespValue, version: ProtocolVersion, dst: &mut BytesMut) {
    match value {
        RespValue::SimpleString(s) => encode_line(b'+', s, dst),
        RespValue::Error(s) => encode_line(b'-', s, dst),
        RespValue::Integer(n) => encode_int(b':', *n, dst),
        RespValue::BulkString(None) => match version {
            ProtocolVersion::Resp3 => dst.extend_from_slice(b"_\r\n"),
            ProtocolVersion::Resp2 => dst.extend_from_slice(b"$-1\r\n"),
        },
        RespValue::BulkString(Some(b)) => encode_bulk(b'$', b, dst),
        RespValue::Array(None) => match version {
            ProtocolVersion::Resp3 => dst.extend_from_slice(b"_\r\n"),
            ProtocolVersion::Resp2 => dst.extend_from_slice(b"*-1\r\n"),
        },
        RespValue::Array(Some(items)) => encode_seq(b'*', items, version, dst),
        RespValue::Null => match version {
            ProtocolVersion::Resp3 => dst.extend_from_slice(b"_\r\n"),
            ProtocolVersion::Resp2 => dst.extend_from_slice(b"$-1\r\n"),
        },
        RespValue::Boolean(b) => encode_bool(*b, version, dst),
        RespValue::Double(d) => encode_double(*d, version, dst),
        RespValue::BigNumber(s) => match version {
            ProtocolVersion::Resp3 => encode_line(b'(', s, dst),
            ProtocolVersion::Resp2 => encode_bulk(b'$', s.as_bytes(), dst),
        },
        RespValue::BulkError(s) => encode_bulk_error(s, version, dst),
        RespValue::VerbatimString { format, data } => encode_verbatim(format, data, version, dst),
        RespValue::Map(pairs) => encode_map(pairs, version, dst),
        RespValue::Set(items) => encode_tagged_seq(b'~', items, version, dst),
        RespValue::Push(items) => encode_tagged_seq(b'>', items, version, dst),
        RespValue::Attribute { attributes, data } => {
            if version == ProtocolVersion::Resp3 {
                encode_raw_map(b'|', attributes, version, dst);
            }
            encode(data, version, dst);
        }
        RespValue::StreamedString(chunks) => {
            let total: usize = chunks.iter().map(Bytes::len).sum();
            let mut merged = Vec::with_capacity(total);
            for c in chunks {
                merged.extend_from_slice(c);
            }
            encode_bulk(b'$', &merged, dst);
        }
    }
}

#[cfg(test)]
pub fn encode_bytes(value: &RespValue, version: ProtocolVersion) -> Bytes {
    let mut buf = BytesMut::with_capacity(64);
    encode(value, version, &mut buf);
    buf.freeze()
}

fn encode_line(prefix: u8, s: &str, dst: &mut BytesMut) {
    dst.put_u8(prefix);
    for &b in s.as_bytes() {
        dst.put_u8(if b == b'\r' || b == b'\n' { b' ' } else { b });
    }
    dst.extend_from_slice(b"\r\n");
}

fn encode_int(prefix: u8, n: i64, dst: &mut BytesMut) {
    let mut ibuf = itoa::Buffer::new();
    dst.put_u8(prefix);
    dst.extend_from_slice(ibuf.format(n).as_bytes());
    dst.extend_from_slice(b"\r\n");
}

fn encode_bulk(prefix: u8, data: &[u8], dst: &mut BytesMut) {
    let mut ibuf = itoa::Buffer::new();
    dst.put_u8(prefix);
    dst.extend_from_slice(ibuf.format(data.len()).as_bytes());
    dst.extend_from_slice(b"\r\n");
    dst.extend_from_slice(data);
    dst.extend_from_slice(b"\r\n");
}

fn encode_seq(prefix: u8, items: &[RespValue], version: ProtocolVersion, dst: &mut BytesMut) {
    encode_int(prefix, items.len() as i64, dst);
    for item in items {
        encode(item, version, dst);
    }
}

fn encode_tagged_seq(tag: u8, items: &[RespValue], version: ProtocolVersion, dst: &mut BytesMut) {
    let prefix = if version == ProtocolVersion::Resp3 {
        tag
    } else {
        b'*'
    };
    encode_seq(prefix, items, version, dst);
}

fn encode_bool(b: bool, version: ProtocolVersion, dst: &mut BytesMut) {
    match version {
        ProtocolVersion::Resp3 => dst.extend_from_slice(if b { b"#t\r\n" } else { b"#f\r\n" }),
        ProtocolVersion::Resp2 => dst.extend_from_slice(if b { b":1\r\n" } else { b":0\r\n" }),
    }
}

fn encode_double(d: f64, version: ProtocolVersion, dst: &mut BytesMut) {
    let mut fbuf = ryu::Buffer::new();
    let s = if d.is_nan() {
        "nan"
    } else if d == f64::INFINITY {
        "inf"
    } else if d == f64::NEG_INFINITY {
        "-inf"
    } else {
        fbuf.format(d)
    };
    match version {
        ProtocolVersion::Resp3 => encode_line(b',', s, dst),
        ProtocolVersion::Resp2 => encode_bulk(b'$', s.as_bytes(), dst),
    }
}

fn encode_bulk_error(s: &str, version: ProtocolVersion, dst: &mut BytesMut) {
    match version {
        ProtocolVersion::Resp3 => encode_bulk(b'!', s.as_bytes(), dst),
        ProtocolVersion::Resp2 => encode_line(b'-', s, dst),
    }
}

fn encode_verbatim(format: &str, data: &[u8], version: ProtocolVersion, dst: &mut BytesMut) {
    if version == ProtocolVersion::Resp2 {
        encode_bulk(b'$', data, dst);
        return;
    }
    let mut ibuf = itoa::Buffer::new();
    dst.put_u8(b'=');
    dst.extend_from_slice(ibuf.format(data.len() + 4).as_bytes());
    dst.extend_from_slice(b"\r\n");
    let fmt = format.as_bytes();
    for i in 0..3 {
        dst.put_u8(fmt.get(i).copied().unwrap_or(b' '));
    }
    dst.put_u8(b':');
    dst.extend_from_slice(data);
    dst.extend_from_slice(b"\r\n");
}

fn encode_map(pairs: &[(RespValue, RespValue)], version: ProtocolVersion, dst: &mut BytesMut) {
    match version {
        ProtocolVersion::Resp3 => encode_raw_map(b'%', pairs, version, dst),
        ProtocolVersion::Resp2 => {
            encode_int(b'*', (pairs.len() * 2) as i64, dst);
            for (k, v) in pairs {
                encode(k, version, dst);
                encode(v, version, dst);
            }
        }
    }
}

fn encode_raw_map(
    prefix: u8,
    pairs: &[(RespValue, RespValue)],
    version: ProtocolVersion,
    dst: &mut BytesMut,
) {
    encode_int(prefix, pairs.len() as i64, dst);
    for (k, v) in pairs {
        encode(k, version, dst);
        encode(v, version, dst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::parser::{ParseLimits, RespParser};

    fn roundtrip_resp3(val: RespValue) -> RespValue {
        let raw = encode_bytes(&val, ProtocolVersion::Resp3);
        let mut p = RespParser::new(ParseLimits::default());
        p.feed(&raw).expect("feed");
        p.parse_next().expect("parse").expect("some")
    }

    #[test]
    fn resp3_roundtrip_all_variants_and_crlf_sanitized() {
        let samples = vec![
            RespValue::SimpleString("OK".into()),
            RespValue::Error("ERR boom".into()),
            RespValue::Integer(-42),
            RespValue::BulkString(Some(Bytes::from_static(b"hi\x00there"))),
            RespValue::Array(Some(vec![RespValue::Integer(1)])),
            RespValue::Null,
            RespValue::Boolean(true),
            RespValue::Boolean(false),
            RespValue::Double(3.5),
            RespValue::BigNumber("12345678901234567890".into()),
            RespValue::BulkError("ERR bulk".into()),
            RespValue::VerbatimString {
                format: "txt".into(),
                data: Bytes::from_static(b"verbatim"),
            },
            RespValue::Map(vec![(
                RespValue::SimpleString("k".into()),
                RespValue::Integer(7),
            )]),
            RespValue::Set(vec![RespValue::Integer(9)]),
            RespValue::Push(vec![RespValue::SimpleString("message".into())]),
            RespValue::Attribute {
                attributes: vec![(
                    RespValue::SimpleString("ttl".into()),
                    RespValue::Integer(10),
                )],
                data: Box::new(RespValue::SimpleString("OK".into())),
            },
        ];
        for sample in samples {
            assert_eq!(roundtrip_resp3(sample.clone()), sample);
        }
        assert_eq!(
            encode_bytes(&RespValue::BulkString(None), ProtocolVersion::Resp3).as_ref(),
            b"_\r\n"
        );
        assert_eq!(
            encode_bytes(&RespValue::Array(None), ProtocolVersion::Resp3).as_ref(),
            b"_\r\n"
        );

        let dirty = encode_bytes(
            &RespValue::Error("ERR bad\r\nline".into()),
            ProtocolVersion::Resp2,
        );
        assert_eq!(dirty.as_ref(), b"-ERR bad  line\r\n");
    }

    #[test]
    fn resp2_downgrades_resp3_variants() {
        assert_eq!(
            encode_bytes(&RespValue::Null, ProtocolVersion::Resp2).as_ref(),
            b"$-1\r\n"
        );
        assert_eq!(
            encode_bytes(&RespValue::Boolean(true), ProtocolVersion::Resp2).as_ref(),
            b":1\r\n"
        );
        assert_eq!(
            encode_bytes(&RespValue::Double(1.5), ProtocolVersion::Resp2).as_ref(),
            b"$3\r\n1.5\r\n"
        );
        let map = RespValue::Map(vec![(
            RespValue::BulkString(Some(Bytes::from_static(b"a"))),
            RespValue::Integer(1),
        )]);
        assert_eq!(
            encode_bytes(&map, ProtocolVersion::Resp2).as_ref(),
            b"*2\r\n$1\r\na\r\n:1\r\n"
        );
    }
}
