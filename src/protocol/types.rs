//! RESP2 + RESP3 协议值与协议版本定义.

use std::borrow::Cow;

use bytes::Bytes;

use crate::common::{Error, Result};

/// 协议版本, 默认 RESP2, 可经 `HELLO 3` 协商升级为 RESP3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProtocolVersion {
    #[default]
    Resp2,
    Resp3,
}

impl ProtocolVersion {
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Resp2 => 2,
            Self::Resp3 => 3,
        }
    }
}

/// RESP2 + RESP3 协议值.
#[derive(Debug, Clone, PartialEq)]
pub enum RespValue {
    SimpleString(Cow<'static, str>),
    Error(String),
    Integer(i64),
    BulkString(Option<Bytes>),
    Array(Option<Vec<RespValue>>),
    Null,
    Boolean(bool),
    Double(f64),
    BigNumber(String),
    BulkError(String),
    VerbatimString {
        format: String,
        data: Bytes,
    },
    Map(Vec<(RespValue, RespValue)>),
    Set(Vec<RespValue>),
    Push(Vec<RespValue>),
    Attribute {
        attributes: Vec<(RespValue, RespValue)>,
        data: Box<RespValue>,
    },
    #[allow(dead_code)]
    StreamedString(Vec<Bytes>),
}

impl RespValue {
    /// 将客户端请求拆解为 `(cmd_name, args)`.
    pub fn into_command_args(self) -> Result<(Bytes, Vec<Bytes>)> {
        let items = match self {
            Self::Array(Some(items)) => items,
            _ => return Err(Error::Protocol("expected RESP array command".into())),
        };
        let mut iter = items.into_iter();
        let Some(first) = iter.next() else {
            return Err(Error::Protocol("empty command array".into()));
        };
        let cmd = extract_arg_bytes(first)?;
        let mut args = Vec::with_capacity(iter.len());
        for item in iter {
            args.push(extract_arg_bytes(item)?);
        }
        Ok((cmd, args))
    }
}

fn extract_arg_bytes(val: RespValue) -> Result<Bytes> {
    match val {
        RespValue::BulkString(Some(b)) => Ok(b),
        RespValue::SimpleString(s) => Ok(match s {
            Cow::Borrowed(b) => Bytes::from_static(b.as_bytes()),
            Cow::Owned(o) => Bytes::from(o),
        }),
        _ => Err(Error::Protocol(
            "command argument must be bulk or simple string".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn into_command_args_extracts_and_validates() {
        let req = RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"SET"))),
            RespValue::BulkString(Some(Bytes::from_static(b"k1"))),
            RespValue::BulkString(Some(Bytes::from_static(b"v1"))),
        ]));
        let (cmd, args) = req.into_command_args().expect("valid request");
        assert_eq!(cmd.as_ref(), b"SET");
        assert_eq!(
            args,
            vec![Bytes::from_static(b"k1"), Bytes::from_static(b"v1")]
        );

        let empty = RespValue::Array(Some(Vec::new()));
        assert!(matches!(empty.into_command_args(), Err(Error::Protocol(_))));

        let bad_elem = RespValue::Array(Some(vec![RespValue::Integer(1)]));
        assert!(matches!(
            bad_elem.into_command_args(),
            Err(Error::Protocol(_))
        ));
    }
}
