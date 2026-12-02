//! 零 `$O(N^2)$` 拷贝的 RESP2 / RESP3 流式增量解析器.

use bytes::{Buf, Bytes, BytesMut};
use memchr::memchr;

use crate::common::{Error, Result};
use crate::protocol::types::RespValue;

/// 解析器 DoS 限制参数.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseLimits {
    pub max_bulk_len: usize,
    pub max_buffer_size: usize,
    pub max_parse_depth: usize,
}

impl Default for ParseLimits {
    fn default() -> Self {
        Self {
            max_bulk_len: 512 * 1024 * 1024,
            max_buffer_size: 64 * 1024 * 1024,
            max_parse_depth: 64,
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum BulkScan {
    Incomplete(usize),
    Fallback,
    Ready { first_pos: usize, count: usize },
}

#[derive(Debug, Clone, Copy)]
enum FrameSpan {
    Simple(u8, usize, usize, usize),
    Bulk(Option<(usize, usize)>, usize),
    BulkError(usize, usize),
    Verbatim(usize, usize),
    Aggregate(u8, isize),
    Null(usize),
    Boolean(bool, usize),
}

/// 流式增量 RESP 解析器.
#[derive(Debug)]
pub struct RespParser {
    buf: BytesMut,
    limits: ParseLimits,
    needed_hint: usize,
}

impl Default for RespParser {
    fn default() -> Self {
        Self::new(ParseLimits::default())
    }
}

impl RespParser {
    pub fn new(limits: ParseLimits) -> Self {
        Self {
            buf: BytesMut::with_capacity(8 * 1024),
            limits,
            needed_hint: 0,
        }
    }

    #[cfg(test)]
    pub fn buffered_len(&self) -> usize {
        self.buf.len()
    }

    #[cfg(test)]
    pub fn clear(&mut self) {
        self.buf.clear();
        self.needed_hint = 0;
    }

    /// 暴露内部读缓冲与 `max_buffer_size` 上限, 供网络层零拷贝直读.
    pub fn read_buf_parts(&mut self) -> (&mut BytesMut, usize) {
        (&mut self.buf, self.limits.max_buffer_size)
    }

    /// 追加分片字节到内部读缓冲; 超过 `max_buffer_size` 时返回协议错误.
    #[cfg(test)]
    pub fn feed(&mut self, chunk: &[u8]) -> Result<()> {
        let next_len = self.buf.len().saturating_add(chunk.len());
        if next_len > self.limits.max_buffer_size {
            return Err(Error::Protocol(
                "input buffer exceeds max_buffer_size".into(),
            ));
        }
        self.buf.extend_from_slice(chunk);
        Ok(())
    }

    /// 尝试从缓冲解析下一条完整帧 (`Ok(None)` 表示需要更多字节).
    pub fn parse_next(&mut self) -> Result<Option<RespValue>> {
        self.skip_leading_empty_crlf();
        if self.buf.is_empty() || self.buf.len() < self.needed_hint {
            return Ok(None);
        }
        if is_resp_prefix(self.buf[0]) {
            match self.scan_value(0, 0)? {
                Some((_, span)) => {
                    let val = self.materialize(span)?;
                    self.needed_hint = 0;
                    Ok(Some(val))
                }
                None => Ok(None),
            }
        } else {
            self.parse_inline()
        }
    }

    /// 单遍快速解析 `*N` BulkString 命令数组为 `(cmd_name, args)`, 避免中间 `RespValue` 分配.
    pub fn parse_command_fast(&mut self) -> Result<Option<(Bytes, Vec<Bytes>)>> {
        self.skip_leading_empty_crlf();
        if self.buf.is_empty() || self.buf.len() < self.needed_hint {
            return Ok(None);
        }
        if self.buf[0] == b'*' {
            match self.scan_bulk_command()? {
                BulkScan::Incomplete(hint) => {
                    self.needed_hint = hint;
                    return Ok(None);
                }
                BulkScan::Ready { first_pos, count } => {
                    self.buf.advance(first_pos);
                    let cmd = self.take_bulk_bytes()?;
                    let mut args = Vec::with_capacity(count - 1);
                    for _ in 1..count {
                        args.push(self.take_bulk_bytes()?);
                    }
                    self.needed_hint = 0;
                    return Ok(Some((cmd, args)));
                }
                BulkScan::Fallback => {}
            }
        }
        self.parse_next()?
            .map(RespValue::into_command_args)
            .transpose()
    }

    fn scan_bulk_command(&self) -> Result<BulkScan> {
        let Some((line_end, mut cur)) = find_crlf(&self.buf, 0) else {
            return Ok(BulkScan::Incomplete(self.buf.len() + 1));
        };
        let count = parse_len(&self.buf[1..line_end], true)?;
        if count <= 0 {
            return Ok(BulkScan::Fallback);
        }
        let first_pos = cur;
        for _ in 0..count {
            let Some((arg_end, body_pos)) = find_crlf(&self.buf, cur) else {
                return Ok(BulkScan::Incomplete(self.buf.len() + 1));
            };
            if self.buf[cur] != b'$' {
                return Ok(BulkScan::Fallback);
            }
            let len = parse_len(&self.buf[cur + 1..arg_end], true)?;
            if len < 0 {
                return Ok(BulkScan::Fallback);
            }
            let len = len as usize;
            if len > self.limits.max_bulk_len {
                return Err(Error::Protocol("bulk string exceeds max_bulk_len".into()));
            }
            let end = body_pos + len + 2;
            if end > self.buf.len() {
                return Ok(BulkScan::Incomplete(end));
            }
            if &self.buf[body_pos + len..end] != b"\r\n" {
                return Err(Error::Protocol("bulk string missing CRLF".into()));
            }
            cur = end;
        }
        Ok(BulkScan::Ready {
            first_pos,
            count: count as usize,
        })
    }

    fn take_bulk_bytes(&mut self) -> Result<Bytes> {
        let (_, body_pos) = find_crlf(&self.buf, 0)
            .ok_or_else(|| Error::Protocol("unexpected incomplete bulk header".into()))?;
        let len = parse_len(&self.buf[1..body_pos - 2], false)? as usize;
        self.buf.advance(body_pos);
        let data = self.buf.split_to(len).freeze();
        self.buf.advance(2);
        Ok(data)
    }

    fn skip_leading_empty_crlf(&mut self) {
        while self.buf.starts_with(b"\r\n") {
            self.buf.advance(2);
            self.needed_hint = 0;
        }
    }

    fn parse_inline(&mut self) -> Result<Option<RespValue>> {
        let Some((line_end, next_pos)) = find_crlf(&self.buf, 0) else {
            self.needed_hint = self.buf.len() + 1;
            return Ok(None);
        };
        let line = &self.buf[..line_end];
        let args = split_inline_args(line)?;
        self.buf.advance(next_pos);
        self.needed_hint = 0;
        let items = args
            .into_iter()
            .map(|b| RespValue::BulkString(Some(b)))
            .collect();
        Ok(Some(RespValue::Array(Some(items))))
    }

    fn scan_value(&mut self, pos: usize, depth: usize) -> Result<Option<(usize, FrameSpan)>> {
        if depth > self.limits.max_parse_depth {
            return Err(Error::Protocol("RESP nesting depth exceeds limit".into()));
        }
        let Some((line_end, next_pos)) = find_crlf(&self.buf, pos) else {
            self.needed_hint = self.buf.len() + 1;
            return Ok(None);
        };
        let tag = self.buf[pos];
        let head_range = pos + 1..line_end;
        match tag {
            b'+' | b'-' | b':' | b',' | b'(' => Ok(Some((
                next_pos,
                FrameSpan::Simple(tag, pos + 1, line_end, next_pos),
            ))),
            b'_' => ensure_empty_line(&self.buf[head_range], next_pos),
            b'#' => parse_bool_span(&self.buf[head_range], next_pos),
            b'$' | b'!' => {
                let len = parse_len(&self.buf[head_range], tag == b'$')?;
                self.scan_bulk(len, next_pos, tag == b'!')
            }
            b'=' => {
                let len = parse_len(&self.buf[head_range], false)?;
                self.scan_verbatim(len, next_pos)
            }
            b'*' | b'%' | b'~' | b'>' | b'|' => {
                let count = parse_len(&self.buf[head_range], tag == b'*')?;
                self.scan_aggregate(tag, count, next_pos, depth)
            }
            _ => Err(Error::Protocol(format!(
                "unexpected RESP prefix: {}",
                tag as char
            ))),
        }
    }

    fn scan_bulk(
        &mut self,
        len: isize,
        body_pos: usize,
        is_error: bool,
    ) -> Result<Option<(usize, FrameSpan)>> {
        if len < 0 {
            return Ok(Some((body_pos, FrameSpan::Bulk(None, body_pos))));
        }
        let ulen = len as usize;
        if ulen > self.limits.max_bulk_len {
            return Err(Error::Protocol("bulk string exceeds max_bulk_len".into()));
        }
        let need = body_pos.saturating_add(ulen).saturating_add(2);
        if self.buf.len() < need {
            self.needed_hint = need;
            return Ok(None);
        }
        if &self.buf[body_pos + ulen..need] != b"\r\n" {
            return Err(Error::Protocol("missing CRLF after bulk payload".into()));
        }
        let span = if is_error {
            FrameSpan::BulkError(body_pos, ulen)
        } else {
            FrameSpan::Bulk(Some((body_pos, ulen)), need)
        };
        Ok(Some((need, span)))
    }

    fn scan_verbatim(&mut self, len: isize, body_pos: usize) -> Result<Option<(usize, FrameSpan)>> {
        let ulen = len as usize;
        if ulen < 4 || ulen > self.limits.max_bulk_len {
            return Err(Error::Protocol("invalid verbatim string length".into()));
        }
        let need = body_pos.saturating_add(ulen).saturating_add(2);
        if self.buf.len() < need {
            self.needed_hint = need;
            return Ok(None);
        }
        if self.buf[body_pos + 3] != b':' || &self.buf[body_pos + ulen..need] != b"\r\n" {
            return Err(Error::Protocol("malformed verbatim string frame".into()));
        }
        Ok(Some((need, FrameSpan::Verbatim(body_pos, ulen))))
    }

    fn scan_aggregate(
        &mut self,
        tag: u8,
        count: isize,
        mut cur: usize,
        depth: usize,
    ) -> Result<Option<(usize, FrameSpan)>> {
        if count < 0 {
            return Ok(Some((cur, FrameSpan::Aggregate(tag, -1))));
        }
        let items = if matches!(tag, b'%' | b'|') {
            (count as usize).saturating_mul(2)
        } else {
            count as usize
        };
        for _ in 0..items {
            let Some((next, _)) = self.scan_value(cur, depth + 1)? else {
                return Ok(None);
            };
            cur = next;
        }
        if tag == b'|' {
            let Some((next, _)) = self.scan_value(cur, depth + 1)? else {
                return Ok(None);
            };
            cur = next;
        }
        Ok(Some((cur, FrameSpan::Aggregate(tag, count))))
    }

    fn materialize(&mut self, span: FrameSpan) -> Result<RespValue> {
        match span {
            FrameSpan::Simple(tag, s, e, end) => {
                let val = decode_simple(tag, &self.buf[s..e])?;
                self.buf.advance(end);
                Ok(val)
            }
            FrameSpan::Null(end) => {
                self.buf.advance(end);
                Ok(RespValue::Null)
            }
            FrameSpan::Boolean(b, end) => {
                self.buf.advance(end);
                Ok(RespValue::Boolean(b))
            }
            FrameSpan::Bulk(None, end) => {
                self.buf.advance(end);
                Ok(RespValue::BulkString(None))
            }
            FrameSpan::Bulk(Some((body_pos, len)), _) => {
                self.buf.advance(body_pos);
                let data = self.buf.split_to(len).freeze();
                self.buf.advance(2);
                Ok(RespValue::BulkString(Some(data)))
            }
            FrameSpan::BulkError(body_pos, len) => {
                self.buf.advance(body_pos);
                let msg = String::from_utf8_lossy(&self.buf[..len]).into_owned();
                self.buf.advance(len + 2);
                Ok(RespValue::BulkError(msg))
            }
            FrameSpan::Verbatim(body_pos, len) => {
                self.buf.advance(body_pos);
                let fmt = String::from_utf8_lossy(&self.buf[..3]).into_owned();
                self.buf.advance(4);
                let data = self.buf.split_to(len - 4).freeze();
                self.buf.advance(2);
                Ok(RespValue::VerbatimString { format: fmt, data })
            }
            FrameSpan::Aggregate(tag, count) => self.materialize_agg(tag, count),
        }
    }

    fn materialize_agg(&mut self, tag: u8, count: isize) -> Result<RespValue> {
        let line_end = find_crlf(&self.buf, 0).map_or(0, |(_, next)| next);
        self.buf.advance(line_end);
        if count < 0 {
            return Ok(RespValue::Array(None));
        }
        let n = count as usize;
        let values = self.take_children(if matches!(tag, b'%' | b'|') { n * 2 } else { n })?;
        match tag {
            b'*' => Ok(RespValue::Array(Some(values))),
            b'~' => Ok(RespValue::Set(values)),
            b'>' => Ok(RespValue::Push(values)),
            b'%' => Ok(RespValue::Map(into_pairs(values))),
            b'|' => {
                let data = self.take_one()?;
                Ok(RespValue::Attribute {
                    attributes: into_pairs(values),
                    data: Box::new(data),
                })
            }
            _ => Err(Error::Protocol("invalid aggregate tag".into())),
        }
    }

    fn take_children(&mut self, count: usize) -> Result<Vec<RespValue>> {
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            out.push(self.take_one()?);
        }
        Ok(out)
    }

    fn take_one(&mut self) -> Result<RespValue> {
        let (_, span) = self
            .scan_value(0, 0)?
            .ok_or_else(|| Error::Protocol("unexpected incomplete child frame".into()))?;
        self.materialize(span)
    }
}

fn is_resp_prefix(b: u8) -> bool {
    matches!(
        b,
        b'+' | b'-'
            | b':'
            | b'$'
            | b'*'
            | b'_'
            | b'#'
            | b','
            | b'('
            | b'!'
            | b'='
            | b'%'
            | b'~'
            | b'>'
            | b'|'
    )
}

fn find_crlf(buf: &[u8], start: usize) -> Option<(usize, usize)> {
    let mut pos = start;
    while let Some(rel) = memchr(b'\r', &buf[pos..]) {
        let cr = pos + rel;
        if cr + 1 >= buf.len() {
            return None;
        }
        if buf[cr + 1] == b'\n' {
            return Some((cr, cr + 2));
        }
        pos = cr + 1;
    }
    None
}

fn parse_len(head: &[u8], allow_neg_one: bool) -> Result<isize> {
    let s = std::str::from_utf8(head).map_err(|_| Error::Protocol("non-utf8 length".into()))?;
    let n: isize = s
        .parse()
        .map_err(|_| Error::Protocol("invalid integer length".into()))?;
    if n < -1 || (n == -1 && !allow_neg_one) {
        return Err(Error::Protocol("negative length not allowed".into()));
    }
    Ok(n)
}

fn ensure_empty_line(head: &[u8], next_pos: usize) -> Result<Option<(usize, FrameSpan)>> {
    if !head.is_empty() {
        return Err(Error::Protocol("expected empty null line".into()));
    }
    Ok(Some((next_pos, FrameSpan::Null(next_pos))))
}

fn parse_bool_span(head: &[u8], next_pos: usize) -> Result<Option<(usize, FrameSpan)>> {
    match head {
        b"t" => Ok(Some((next_pos, FrameSpan::Boolean(true, next_pos)))),
        b"f" => Ok(Some((next_pos, FrameSpan::Boolean(false, next_pos)))),
        _ => Err(Error::Protocol("invalid RESP3 boolean".into())),
    }
}

fn decode_simple(tag: u8, payload: &[u8]) -> Result<RespValue> {
    let s =
        std::str::from_utf8(payload).map_err(|_| Error::Protocol("invalid UTF-8 string".into()))?;
    match tag {
        b'+' => Ok(RespValue::SimpleString(s.to_owned().into())),
        b'-' => Ok(RespValue::Error(s.to_owned())),
        b':' => Ok(RespValue::Integer(
            s.parse()
                .map_err(|_| Error::Protocol("invalid integer".into()))?,
        )),
        b',' => Ok(RespValue::Double(parse_resp3_double(s)?)),
        b'(' => Ok(RespValue::BigNumber(s.to_owned())),
        _ => Err(Error::Protocol("unexpected simple tag".into())),
    }
}

fn parse_resp3_double(s: &str) -> Result<f64> {
    match s {
        "inf" => Ok(f64::INFINITY),
        "-inf" => Ok(f64::NEG_INFINITY),
        "nan" => Ok(f64::NAN),
        _ => s
            .parse()
            .map_err(|_| Error::Protocol("invalid RESP3 double".into())),
    }
}

fn into_pairs(values: Vec<RespValue>) -> Vec<(RespValue, RespValue)> {
    let mut pairs = Vec::with_capacity(values.len() / 2);
    let mut iter = values.into_iter();
    while let (Some(k), Some(v)) = (iter.next(), iter.next()) {
        pairs.push((k, v));
    }
    pairs
}

fn split_inline_args(line: &[u8]) -> Result<Vec<Bytes>> {
    let mut args = Vec::new();
    let mut idx = 0;
    while idx < line.len() {
        while idx < line.len() && line[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if idx >= line.len() {
            break;
        }
        if matches!(line[idx], b'"' | b'\'') {
            let quote = line[idx];
            idx += 1;
            let start = idx;
            let Some(rel) = memchr(quote, &line[start..]) else {
                return Err(Error::Protocol("unclosed quote in inline command".into()));
            };
            args.push(Bytes::copy_from_slice(&line[start..start + rel]));
            idx = start + rel + 1;
        } else {
            let start = idx;
            while idx < line.len() && !line[idx].is_ascii_whitespace() {
                idx += 1;
            }
            args.push(Bytes::copy_from_slice(&line[start..idx]));
        }
    }
    Ok(args)
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::*;
    use crate::common::Error;

    #[test]
    fn fragmented_large_bulk_and_pipeline_parse_ok() {
        let payload = vec![b'x'; 1_572_864];
        let mut frame = format!("*2\r\n$3\r\nSET\r\n${}\r\n", payload.len()).into_bytes();
        frame.extend_from_slice(&payload);
        frame.extend_from_slice(b"\r\n");

        let mut parser = RespParser::default();
        for chunk in frame[..frame.len() - 1].chunks(65_536) {
            parser.feed(chunk).expect("feed");
            assert_eq!(parser.parse_next().expect("partial"), None);
        }
        parser.feed(&frame[frame.len() - 1..]).expect("feed last");
        let parsed = parser.parse_next().expect("full").expect("some");
        assert_eq!(
            parsed,
            RespValue::Array(Some(vec![
                RespValue::BulkString(Some(Bytes::from_static(b"SET"))),
                RespValue::BulkString(Some(Bytes::from(payload))),
            ]))
        );
        assert_eq!(parser.buffered_len(), 0);

        let mut pipe = Vec::new();
        for i in 0..100usize {
            pipe.extend_from_slice(format!("*2\r\n$3\r\nGET\r\n$4\r\nk{i:03}\r\n").as_bytes());
        }
        parser.feed(&pipe).expect("feed pipe");
        for i in 0..100usize {
            let v = parser.parse_next().expect("ok").expect("item");
            assert_eq!(
                v,
                RespValue::Array(Some(vec![
                    RespValue::BulkString(Some(Bytes::from_static(b"GET"))),
                    RespValue::BulkString(Some(Bytes::from(format!("k{i:03}")))),
                ]))
            );
        }
        assert_eq!(parser.parse_next().expect("eof"), None);
    }

    #[test]
    fn inline_commands_and_quotes_parsed() {
        let mut parser = RespParser::default();
        parser
            .feed(b"\r\nPING\r\nECHO \"hello world\" 'ok'\r\n")
            .expect("feed");
        assert_eq!(
            parser.parse_next().expect("ping"),
            Some(RespValue::Array(Some(vec![RespValue::BulkString(Some(
                Bytes::from_static(b"PING"),
            ))])))
        );
        assert_eq!(
            parser.parse_next().expect("echo"),
            Some(RespValue::Array(Some(vec![
                RespValue::BulkString(Some(Bytes::from_static(b"ECHO"))),
                RespValue::BulkString(Some(Bytes::from_static(b"hello world"))),
                RespValue::BulkString(Some(Bytes::from_static(b"ok"))),
            ])))
        );

        parser.feed(b"ECHO \"unclosed\r\n").expect("feed bad");
        assert!(matches!(parser.parse_next(), Err(Error::Protocol(_))));
    }

    #[test]
    fn parser_rejects_dos_limits_and_malformed_frames() {
        let mut small = RespParser::new(ParseLimits {
            max_bulk_len: 16,
            max_buffer_size: 32,
            max_parse_depth: 2,
        });
        small.feed(b"$17\r\n").expect("feed len");
        assert!(matches!(small.parse_next(), Err(Error::Protocol(_))));

        small.clear();
        assert!(matches!(small.feed(&[b'a'; 33]), Err(Error::Protocol(_))));

        small.clear();
        small.feed(b"*1\r\n*1\r\n*1\r\n:1\r\n").expect("feed deep");
        assert!(matches!(small.parse_next(), Err(Error::Protocol(_))));

        small.clear();
        small.feed(b"$-2\r\n").expect("feed neg");
        assert!(matches!(small.parse_next(), Err(Error::Protocol(_))));
    }

    #[test]
    fn resp3_attribute_partial_data_waits_for_more_bytes() {
        let mut parser = RespParser::default();
        let frame = b"|1\r\n+k\r\n:1\r\n+OK\r\n";
        parser
            .feed(&frame[..frame.len() - 2])
            .expect("feed partial");
        assert_eq!(parser.parse_next().expect("partial attribute"), None);
        parser.feed(&frame[frame.len() - 2..]).expect("feed tail");
        assert_eq!(
            parser.parse_next().expect("full attribute"),
            Some(RespValue::Attribute {
                attributes: vec![(RespValue::SimpleString("k".into()), RespValue::Integer(1))],
                data: Box::new(RespValue::SimpleString("OK".into())),
            })
        );
    }
}
