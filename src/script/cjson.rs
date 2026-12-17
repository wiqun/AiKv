//! Redis `cjson` 与 `cjson.safe`: 原生 UTF-8 直出, 数字字符串键保对象, 深度限制 `128` 与 UTF-16 代理对.

use std::borrow::Cow;
use std::cell::RefCell;
use std::rc::Rc;

use mlua::{LightUserData, Lua, MultiValue, Table, Value};

use crate::common::{Error, Result};

pub(crate) const MAX_JSON_DEPTH: usize = 128;
const SPARSE_SAFE: i64 = 10;
const SPARSE_RATIO: i64 = 2;
const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

pub(crate) fn cjson_null() -> LightUserData {
    LightUserData(std::ptr::null_mut())
}

pub(crate) fn is_cjson_null(value: &Value) -> bool {
    matches!(value, Value::LightUserData(lud) if lud.0.is_null())
}

fn setup_err(e: mlua::Error) -> Error {
    Error::Script(format!("failed to install cjson library: {e}"))
}

/// 将只读冻结的 `cjson` 与 `cjson.safe` 注入全局表.
pub(crate) fn install(lua: &Lua) -> Result<()> {
    let enc_buf = Rc::new(RefCell::new(String::with_capacity(256)));
    let cjson = lua.create_table().map_err(setup_err)?;
    let safe = lua.create_table().map_err(setup_err)?;
    populate_cjson_fast(lua, &cjson, Rc::clone(&enc_buf))?;
    populate_cjson_safe(lua, &safe, enc_buf)?;
    let safe_proxy = crate::script::sandbox::freeze_table(lua, safe)?;
    cjson.set("safe", safe_proxy).map_err(setup_err)?;
    let cjson_proxy = crate::script::sandbox::freeze_table(lua, cjson)?;
    lua.globals().set("cjson", cjson_proxy).map_err(setup_err)?;
    Ok(())
}

fn populate_cjson_fast(lua: &Lua, tbl: &Table, buf: Rc<RefCell<String>>) -> Result<()> {
    tbl.set("null", Value::LightUserData(cjson_null()))
        .map_err(setup_err)?;
    tbl.set(
        "encode",
        lua.create_function(move |lua, val: Value| encode_root_buffered(lua, &val, &buf))
            .map_err(setup_err)?,
    )
    .map_err(setup_err)?;
    tbl.set(
        "decode",
        lua.create_function(|lua, raw: mlua::LuaString| decode_root(lua, &raw.as_bytes()))
            .map_err(setup_err)?,
    )
    .map_err(setup_err)?;
    Ok(())
}

fn populate_cjson_safe(lua: &Lua, tbl: &Table, buf: Rc<RefCell<String>>) -> Result<()> {
    tbl.set("null", Value::LightUserData(cjson_null()))
        .map_err(setup_err)?;
    tbl.set(
        "encode",
        lua.create_function(move |lua, val: Value| {
            wrap_safe_mode(
                lua,
                encode_root_buffered(lua, &val, &buf).map(Value::String),
            )
        })
        .map_err(setup_err)?,
    )
    .map_err(setup_err)?;
    tbl.set(
        "decode",
        lua.create_function(|lua, raw: mlua::LuaString| {
            wrap_safe_mode(lua, decode_root(lua, &raw.as_bytes()))
        })
        .map_err(setup_err)?,
    )
    .map_err(setup_err)?;
    Ok(())
}

fn wrap_safe_mode(lua: &Lua, res: mlua::Result<Value>) -> mlua::Result<MultiValue> {
    match res {
        Ok(val) => Ok(MultiValue::from_vec(vec![val])),
        Err(err) => {
            let msg = lua.create_string(err.to_string())?;
            Ok(MultiValue::from_vec(vec![Value::Nil, Value::String(msg)]))
        }
    }
}

fn encode_root_buffered(
    lua: &Lua,
    val: &Value,
    buf: &Rc<RefCell<String>>,
) -> mlua::Result<mlua::LuaString> {
    if let Ok(mut out) = buf.try_borrow_mut() {
        out.clear();
        let res = encode_value(lua, val, 0, &mut out).and_then(|()| lua.create_string(&*out));
        out.clear();
        if out.capacity() > 64 * 1024 {
            out.shrink_to(4096);
        }
        return res;
    }
    let mut out = String::with_capacity(128);
    encode_value(lua, val, 0, &mut out)?;
    lua.create_string(&out)
}

fn encode_value(lua: &Lua, val: &Value, depth: usize, out: &mut String) -> mlua::Result<()> {
    if depth >= MAX_JSON_DEPTH {
        return Err(mlua::Error::runtime("Cannot serialise, excessive nesting"));
    }
    if is_cjson_null(val) || matches!(val, Value::Nil) {
        out.push_str("null");
        return Ok(());
    }
    match val {
        Value::Boolean(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Integer(i) => out.push_str(itoa::Buffer::new().format(*i)),
        Value::Number(n) => encode_number(*n, out)?,
        Value::String(s) => encode_lua_string(&s.as_bytes(), out),
        Value::Table(t) => encode_table(lua, t, depth, out)?,
        _ => return Err(mlua::Error::runtime("Cannot serialise unsupported type")),
    }
    Ok(())
}

fn encode_number(n: f64, out: &mut String) -> mlua::Result<()> {
    if !n.is_finite() {
        return Err(mlua::Error::runtime(
            "Cannot serialise number: must not be NaN or Infinity",
        ));
    }
    if n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_992.0 {
        out.push_str(itoa::Buffer::new().format(n as i64));
    } else {
        out.push_str(ryu::Buffer::new().format(n));
    }
    Ok(())
}

fn encode_lua_string(bytes: &[u8], out: &mut String) {
    out.push('"');
    if let Ok(text) = std::str::from_utf8(bytes) {
        let raw = text.as_bytes();
        let mut chunk_start = 0usize;
        let mut i = 0usize;
        while i < raw.len() {
            let b = raw[i];
            if b < 0x20 || b == b'"' || b == b'\\' || b == 0x7f {
                if i > chunk_start {
                    out.push_str(&text[chunk_start..i]);
                }
                push_json_escaped_byte(b, out);
                chunk_start = i + 1;
            }
            i += 1;
        }
        if chunk_start < raw.len() {
            out.push_str(&text[chunk_start..]);
        }
    } else {
        let mut chunk_start = 0usize;
        let mut i = 0usize;
        while i < bytes.len() {
            let b = bytes[i];
            if !(0x20..=0x7e).contains(&b) || b == b'"' || b == b'\\' {
                if i > chunk_start
                    && let Ok(ascii) = std::str::from_utf8(&bytes[chunk_start..i])
                {
                    out.push_str(ascii);
                }
                push_json_escaped_byte(b, out);
                chunk_start = i + 1;
            }
            i += 1;
        }
        if chunk_start < bytes.len()
            && let Ok(ascii) = std::str::from_utf8(&bytes[chunk_start..])
        {
            out.push_str(ascii);
        }
    }
    out.push('"');
}

#[inline]
fn push_json_escaped_byte(b: u8, out: &mut String) {
    match b {
        b'"' => out.push_str("\\\""),
        b'\\' => out.push_str("\\\\"),
        0x08 => out.push_str("\\b"),
        0x0c => out.push_str("\\f"),
        b'\n' => out.push_str("\\n"),
        b'\r' => out.push_str("\\r"),
        b'\t' => out.push_str("\\t"),
        _ => push_unicode_hex_u8(b, out),
    }
}

#[inline]
fn push_unicode_hex_u8(b: u8, out: &mut String) {
    let buf = [
        b'\\',
        b'u',
        b'0',
        b'0',
        HEX_LOWER[(b >> 4) as usize],
        HEX_LOWER[(b & 0x0f) as usize],
    ];
    if let Ok(s) = std::str::from_utf8(&buf) {
        out.push_str(s);
    }
}

fn numeric_array_index(key: &Value) -> Option<i64> {
    match key {
        Value::Integer(i) if *i >= 1 => Some(*i),
        Value::Number(n) if n.fract() == 0.0 && *n >= 1.0 && *n <= i64::MAX as f64 => {
            Some(*n as i64)
        }
        _ => None,
    }
}

fn encode_table(lua: &Lua, table: &Table, depth: usize, out: &mut String) -> mlua::Result<()> {
    let mut int_entries: Vec<(i64, Value)> = Vec::new();
    let mut obj_keys: Vec<(Value, Value)> = Vec::new();
    let mut max_index = 0i64;
    let mut prev_index = 0i64;
    let mut int_sorted = true;
    for pair in table.pairs::<Value, Value>() {
        let (k, v) = pair?;
        if matches!(v, Value::Nil) {
            continue;
        }
        if let Some(idx) = numeric_array_index(&k) {
            if idx < prev_index {
                int_sorted = false;
            }
            prev_index = idx;
            max_index = max_index.max(idx);
            int_entries.push((idx, v));
        } else {
            obj_keys.push((k, v));
        }
    }
    if !int_sorted {
        int_entries.sort_unstable_by_key(|(idx, _)| *idx);
    }
    if obj_keys.is_empty() && !int_entries.is_empty() {
        return encode_array_entries(lua, &int_entries, max_index, depth, out);
    }
    encode_object_entries(lua, &int_entries, &obj_keys, depth, out)
}

fn encode_array_entries(
    lua: &Lua,
    entries: &[(i64, Value)],
    max_index: i64,
    depth: usize,
    out: &mut String,
) -> mlua::Result<()> {
    let count = entries.len() as i64;
    if max_index > SPARSE_SAFE && max_index > count * SPARSE_RATIO {
        return Err(mlua::Error::runtime(
            "Cannot serialise table: excessively sparse array",
        ));
    }
    out.push('[');
    if max_index == count {
        for (i, (_, val)) in entries.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            encode_value(lua, val, depth + 1, out)?;
        }
    } else {
        let mut expected = 1i64;
        for (idx, val) in entries {
            while expected < *idx {
                if expected > 1 {
                    out.push(',');
                }
                out.push_str("null");
                expected += 1;
            }
            if expected > 1 {
                out.push(',');
            }
            encode_value(lua, val, depth + 1, out)?;
            expected = *idx + 1;
        }
    }
    out.push(']');
    Ok(())
}

fn encode_object_entries(
    lua: &Lua,
    int_entries: &[(i64, Value)],
    obj_keys: &[(Value, Value)],
    depth: usize,
    out: &mut String,
) -> mlua::Result<()> {
    out.push('{');
    let mut first = true;
    for (idx, val) in int_entries {
        if !first {
            out.push(',');
        }
        first = false;
        out.push('"');
        out.push_str(itoa::Buffer::new().format(*idx));
        out.push_str("\":");
        encode_value(lua, val, depth + 1, out)?;
    }
    for (k, v) in obj_keys {
        if !first {
            out.push(',');
        }
        first = false;
        encode_object_key(k, out)?;
        out.push(':');
        encode_value(lua, v, depth + 1, out)?;
    }
    out.push('}');
    Ok(())
}

fn encode_object_key(key: &Value, out: &mut String) -> mlua::Result<()> {
    match key {
        Value::String(s) => encode_lua_string(&s.as_bytes(), out),
        Value::Integer(i) => {
            out.push('"');
            out.push_str(itoa::Buffer::new().format(*i));
            out.push('"');
        }
        Value::Number(n) => {
            if !n.is_finite() {
                return Err(mlua::Error::runtime("Cannot serialise table key"));
            }
            out.push('"');
            out.push_str(ryu::Buffer::new().format(*n));
            out.push('"');
        }
        _ => return Err(mlua::Error::runtime("Cannot serialise table key")),
    }
    Ok(())
}

fn decode_root(lua: &Lua, bytes: &[u8]) -> mlua::Result<Value> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| mlua::Error::runtime("Expected value but found invalid UTF-8"))?;
    let mut parser = JsonParser { text, idx: 0 };
    let val = parser.parse_value(lua, 0)?;
    parser.skip_ws();
    if parser.idx != parser.text.len() {
        return Err(mlua::Error::runtime("Trailing data after JSON value"));
    }
    Ok(val)
}

struct JsonParser<'a> {
    text: &'a str,
    idx: usize,
}

impl<'a> JsonParser<'a> {
    fn parse_value(&mut self, lua: &Lua, depth: usize) -> mlua::Result<Value> {
        self.skip_ws();
        let Some(ch) = self.peek() else {
            return Err(mlua::Error::runtime("Expected value but found T_END"));
        };
        match ch {
            b'n' => self.consume_lit("null", Value::LightUserData(cjson_null())),
            b't' => self.consume_lit("true", Value::Boolean(true)),
            b'f' => self.consume_lit("false", Value::Boolean(false)),
            b'"' => {
                let s = self.parse_string()?;
                Ok(Value::String(lua.create_string(s.as_bytes())?))
            }
            b'[' => self.parse_array(lua, depth),
            b'{' => self.parse_object(lua, depth),
            b'-' | b'0'..=b'9' => self.parse_number(),
            _ => Err(mlua::Error::runtime("Expected JSON value")),
        }
    }

    fn consume_lit(&mut self, lit: &str, val: Value) -> mlua::Result<Value> {
        if self.text[self.idx..].starts_with(lit) {
            self.idx += lit.len();
            Ok(val)
        } else {
            Err(mlua::Error::runtime("Invalid JSON literal"))
        }
    }

    fn parse_array(&mut self, lua: &Lua, depth: usize) -> mlua::Result<Value> {
        if depth >= MAX_JSON_DEPTH {
            return Err(mlua::Error::runtime(
                "Found too many nested data structures",
            ));
        }
        self.idx += 1;
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.idx += 1;
            return Ok(Value::Table(lua.create_table()?));
        }
        let table = lua.create_table_with_capacity(4, 0)?;
        let mut arr_idx = 1i64;
        loop {
            let elem = self.parse_value(lua, depth + 1)?;
            table.raw_set(arr_idx, elem)?;
            arr_idx += 1;
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.idx += 1,
                Some(b']') => {
                    self.idx += 1;
                    break;
                }
                _ => return Err(mlua::Error::runtime("Expected ',' or ']' in array")),
            }
        }
        Ok(Value::Table(table))
    }

    fn parse_object(&mut self, lua: &Lua, depth: usize) -> mlua::Result<Value> {
        if depth >= MAX_JSON_DEPTH {
            return Err(mlua::Error::runtime(
                "Found too many nested data structures",
            ));
        }
        self.idx += 1;
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.idx += 1;
            return Ok(Value::Table(lua.create_table()?));
        }
        let table = lua.create_table_with_capacity(0, 4)?;
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(mlua::Error::runtime("Expected string object key"));
            }
            let key = lua.create_string(self.parse_string()?.as_bytes())?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(mlua::Error::runtime("Expected ':' after object key"));
            }
            self.idx += 1;
            let val = self.parse_value(lua, depth + 1)?;
            // 字符串键始终以 Lua String 存入, 绝不转整数索引.
            table.raw_set(key, val)?;
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.idx += 1,
                Some(b'}') => {
                    self.idx += 1;
                    break;
                }
                _ => return Err(mlua::Error::runtime("Expected ',' or '}' in object")),
            }
        }
        Ok(Value::Table(table))
    }

    fn parse_string(&mut self) -> mlua::Result<Cow<'_, str>> {
        self.idx += 1;
        let start = self.idx;
        let bytes = self.text.as_bytes();
        while self.idx < bytes.len() {
            let b = bytes[self.idx];
            if b == b'"' {
                let borrowed = &self.text[start..self.idx];
                self.idx += 1;
                return Ok(Cow::Borrowed(borrowed));
            }
            if b < 0x20 {
                return Err(mlua::Error::runtime(
                    "Unescaped control character in string",
                ));
            }
            if b == b'\\' {
                let mut out = String::with_capacity(self.idx - start + 16);
                out.push_str(&self.text[start..self.idx]);
                self.idx += 1;
                self.parse_escape(&mut out)?;
                return self.parse_string_tail(out).map(Cow::Owned);
            }
            self.idx += 1;
        }
        Err(mlua::Error::runtime("Unterminated JSON string"))
    }

    fn parse_string_tail(&mut self, mut out: String) -> mlua::Result<String> {
        let bytes = self.text.as_bytes();
        let mut chunk_start = self.idx;
        while self.idx < bytes.len() {
            let b = bytes[self.idx];
            if b == b'"' {
                if self.idx > chunk_start {
                    out.push_str(&self.text[chunk_start..self.idx]);
                }
                self.idx += 1;
                return Ok(out);
            }
            if b < 0x20 {
                return Err(mlua::Error::runtime(
                    "Unescaped control character in string",
                ));
            }
            if b == b'\\' {
                if self.idx > chunk_start {
                    out.push_str(&self.text[chunk_start..self.idx]);
                }
                self.idx += 1;
                self.parse_escape(&mut out)?;
                chunk_start = self.idx;
                continue;
            }
            self.idx += 1;
        }
        Err(mlua::Error::runtime("Unterminated JSON string"))
    }

    fn parse_escape(&mut self, out: &mut String) -> mlua::Result<()> {
        let Some(esc) = self.peek() else {
            return Err(mlua::Error::runtime("Unterminated escape sequence"));
        };
        self.idx += 1;
        match esc {
            b'"' => out.push('"'),
            b'\\' => out.push('\\'),
            b'/' => out.push('/'),
            b'b' => out.push('\u{0008}'),
            b'f' => out.push('\u{000C}'),
            b'n' => out.push('\n'),
            b'r' => out.push('\r'),
            b't' => out.push('\t'),
            b'u' => out.push(self.parse_unicode_escape()?),
            _ => return Err(mlua::Error::runtime("Invalid escape sequence")),
        }
        Ok(())
    }

    fn parse_unicode_escape(&mut self) -> mlua::Result<char> {
        let hi = self.read_hex4()?;
        if (0xD800..=0xDBFF).contains(&hi) {
            if !self.text[self.idx..].starts_with("\\u") {
                return Err(mlua::Error::runtime("Lone UTF-16 high surrogate"));
            }
            self.idx += 2;
            let lo = self.read_hex4()?;
            if !(0xDC00..=0xDFFF).contains(&lo) {
                return Err(mlua::Error::runtime("Invalid UTF-16 low surrogate"));
            }
            let cp = 0x1_0000 + (((hi - 0xD800) << 10) | (lo - 0xDC00));
            return char::from_u32(cp)
                .ok_or_else(|| mlua::Error::runtime("Invalid surrogate code point"));
        }
        if (0xDC00..=0xDFFF).contains(&hi) {
            return Err(mlua::Error::runtime("Lone UTF-16 low surrogate"));
        }
        char::from_u32(hi).ok_or_else(|| mlua::Error::runtime("Invalid Unicode code point"))
    }

    fn read_hex4(&mut self) -> mlua::Result<u32> {
        let hex = self
            .text
            .get(self.idx..self.idx + 4)
            .ok_or_else(|| mlua::Error::runtime("Truncated \\uXXXX escape"))?;
        let code = u32::from_str_radix(hex, 16)
            .map_err(|_| mlua::Error::runtime("Invalid \\uXXXX hex"))?;
        self.idx += 4;
        Ok(code)
    }

    fn parse_number(&mut self) -> mlua::Result<Value> {
        let start = self.idx;
        let neg = if self.peek() == Some(b'-') {
            self.idx += 1;
            true
        } else {
            false
        };
        let (acc, overflowed) = self.consume_digits_rfc()?;
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.idx += 1;
            self.require_digit_run()?;
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.idx += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.idx += 1;
            }
            self.require_digit_run()?;
        }
        if !is_float && !overflowed {
            if !neg {
                if acc <= i64::MAX as u64 {
                    return Ok(Value::Integer(acc as i64));
                }
            } else if acc == 0 {
                return Ok(Value::Integer(0));
            } else if acc <= (i64::MAX as u64) + 1 {
                return Ok(Value::Integer(acc.wrapping_neg() as i64));
            }
        }
        let raw = &self.text[start..self.idx];
        let f: f64 = raw
            .parse()
            .map_err(|_| mlua::Error::runtime("Invalid JSON number"))?;
        if !f.is_finite() {
            return Err(mlua::Error::runtime("JSON number overflow"));
        }
        Ok(Value::Number(f))
    }

    fn consume_digits_rfc(&mut self) -> mlua::Result<(u64, bool)> {
        match self.peek() {
            Some(b'0') => {
                self.idx += 1;
                if matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err(mlua::Error::runtime("Leading zero not allowed"));
                }
                Ok((0, false))
            }
            Some(b'1'..=b'9') => {
                let mut acc = 0u64;
                let mut overflowed = false;
                while let Some(b @ b'0'..=b'9') = self.peek() {
                    self.idx += 1;
                    if !overflowed {
                        if let Some(next) = acc
                            .checked_mul(10)
                            .and_then(|v| v.checked_add(u64::from(b - b'0')))
                        {
                            acc = next;
                        } else {
                            overflowed = true;
                        }
                    }
                }
                Ok((acc, overflowed))
            }
            _ => Err(mlua::Error::runtime("Expected JSON digit")),
        }
    }

    fn require_digit_run(&mut self) -> mlua::Result<()> {
        if !matches!(self.peek(), Some(b'0'..=b'9')) {
            return Err(mlua::Error::runtime("Expected digits in number"));
        }
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.idx += 1;
        }
        Ok(())
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\n' | b'\r' | b'\t')) {
            self.idx += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.text.as_bytes().get(self.idx).copied()
    }
}

#[cfg(test)]
#[path = "cjson_tests.rs"]
mod tests;
