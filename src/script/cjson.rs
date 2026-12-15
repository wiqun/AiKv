//! Redis `cjson` 与 `cjson.safe`: 原生 UTF-8 直出, 数字字符串键保对象, 深度限制 `128` 与 UTF-16 代理对.

use std::borrow::Cow;

use mlua::{LightUserData, Lua, MultiValue, Table, Value};

use crate::common::{Error, Result};

pub(crate) const MAX_JSON_DEPTH: usize = 128;
const SPARSE_SAFE: i64 = 10;
const SPARSE_RATIO: i64 = 2;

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
    let cjson = lua.create_table().map_err(setup_err)?;
    let safe = lua.create_table().map_err(setup_err)?;
    populate_cjson_table(lua, &cjson, false)?;
    populate_cjson_table(lua, &safe, true)?;
    let safe_proxy = crate::script::sandbox::freeze_table(lua, safe)?;
    cjson.set("safe", safe_proxy).map_err(setup_err)?;
    let cjson_proxy = crate::script::sandbox::freeze_table(lua, cjson)?;
    lua.globals().set("cjson", cjson_proxy).map_err(setup_err)?;
    Ok(())
}

fn populate_cjson_table(lua: &Lua, tbl: &Table, safe_mode: bool) -> Result<()> {
    tbl.set("null", Value::LightUserData(cjson_null()))
        .map_err(setup_err)?;
    tbl.set(
        "encode",
        lua.create_function(move |lua, val: Value| {
            let res = encode_root(lua, &val);
            wrap_mode(lua, res.map(Value::String), safe_mode)
        })
        .map_err(setup_err)?,
    )
    .map_err(setup_err)?;
    tbl.set(
        "decode",
        lua.create_function(move |lua, raw: mlua::LuaString| {
            let res = decode_root(lua, &raw.as_bytes());
            wrap_mode(lua, res, safe_mode)
        })
        .map_err(setup_err)?,
    )
    .map_err(setup_err)?;
    Ok(())
}

fn wrap_mode(lua: &Lua, res: mlua::Result<Value>, safe_mode: bool) -> mlua::Result<MultiValue> {
    if !safe_mode {
        return Ok(MultiValue::from_vec(vec![res?]));
    }
    match res {
        Ok(val) => Ok(MultiValue::from_vec(vec![val])),
        Err(err) => {
            let msg = lua.create_string(err.to_string())?;
            Ok(MultiValue::from_vec(vec![Value::Nil, Value::String(msg)]))
        }
    }
}

fn encode_root(lua: &Lua, val: &Value) -> mlua::Result<mlua::LuaString> {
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
    match std::str::from_utf8(bytes) {
        Ok(text) => {
            for ch in text.chars() {
                push_json_char(ch, out);
            }
        }
        Err(_) => {
            for &b in bytes {
                push_json_byte(b, out);
            }
        }
    }
    out.push('"');
}

fn push_json_char(ch: char, out: &mut String) {
    match ch {
        '"' => out.push_str("\\\""),
        '\\' => out.push_str("\\\\"),
        '\u{0008}' => out.push_str("\\b"),
        '\u{000C}' => out.push_str("\\f"),
        '\n' => out.push_str("\\n"),
        '\r' => out.push_str("\\r"),
        '\t' => out.push_str("\\t"),
        c if (c as u32) < 0x20 || c as u32 == 0x7f => {
            out.push_str(&format!("\\u{:04x}", c as u32));
        }
        c => out.push(c),
    }
}

fn push_json_byte(b: u8, out: &mut String) {
    match b {
        b'"' => out.push_str("\\\""),
        b'\\' => out.push_str("\\\\"),
        0x08 => out.push_str("\\b"),
        0x0c => out.push_str("\\f"),
        b'\n' => out.push_str("\\n"),
        b'\r' => out.push_str("\\r"),
        b'\t' => out.push_str("\\t"),
        0x20..=0x7e => out.push(b as char),
        _ => out.push_str(&format!("\\u{b:04x}")),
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
    let mut obj_keys = Vec::new();
    let mut max_index = 0i64;
    let mut count = 0i64;
    for pair in table.pairs::<Value, Value>() {
        let (k, v) = pair?;
        if matches!(v, Value::Nil) {
            continue;
        }
        if let Some(idx) = numeric_array_index(&k) {
            max_index = max_index.max(idx);
            count += 1;
        } else {
            obj_keys.push((k, v));
        }
    }
    if obj_keys.is_empty() && count > 0 {
        return encode_array_table(lua, table, max_index, count, depth, out);
    }
    encode_object_table(lua, table, max_index, obj_keys, depth, out)
}

fn encode_array_table(
    lua: &Lua,
    table: &Table,
    max_index: i64,
    count: i64,
    depth: usize,
    out: &mut String,
) -> mlua::Result<()> {
    if max_index > SPARSE_SAFE && max_index > count * SPARSE_RATIO {
        return Err(mlua::Error::runtime(
            "Cannot serialise table: excessively sparse array",
        ));
    }
    out.push('[');
    for idx in 1..=max_index {
        if idx > 1 {
            out.push(',');
        }
        let elem: Value = table.raw_get(idx)?;
        encode_value(lua, &elem, depth + 1, out)?;
    }
    out.push(']');
    Ok(())
}

fn encode_object_table(
    lua: &Lua,
    table: &Table,
    max_index: i64,
    obj_keys: Vec<(Value, Value)>,
    depth: usize,
    out: &mut String,
) -> mlua::Result<()> {
    out.push('{');
    let mut first = true;
    for idx in 1..=max_index {
        let val: Value = table.raw_get(idx)?;
        if matches!(val, Value::Nil) {
            continue;
        }
        if !first {
            out.push(',');
        }
        first = false;
        encode_lua_string(itoa::Buffer::new().format(idx).as_bytes(), out);
        out.push(':');
        encode_value(lua, &val, depth + 1, out)?;
    }
    for (k, v) in obj_keys {
        if !first {
            out.push(',');
        }
        first = false;
        encode_object_key(&k, out)?;
        out.push(':');
        encode_value(lua, &v, depth + 1, out)?;
    }
    out.push('}');
    Ok(())
}

fn encode_object_key(key: &Value, out: &mut String) -> mlua::Result<()> {
    match key {
        Value::String(s) => encode_lua_string(&s.as_bytes(), out),
        Value::Integer(i) => encode_lua_string(itoa::Buffer::new().format(*i).as_bytes(), out),
        Value::Number(n) => {
            if !n.is_finite() {
                return Err(mlua::Error::runtime("Cannot serialise table key"));
            }
            encode_lua_string(ryu::Buffer::new().format(*n).as_bytes(), out);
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
        let table = lua.create_table()?;
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.idx += 1;
            return Ok(Value::Table(table));
        }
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
        let table = lua.create_table()?;
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.idx += 1;
            return Ok(Value::Table(table));
        }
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
        while let Some(ch) = self.text[self.idx..].chars().next() {
            self.idx += ch.len_utf8();
            if ch == '"' {
                return Ok(out);
            }
            if (ch as u32) < 0x20 {
                return Err(mlua::Error::runtime(
                    "Unescaped control character in string",
                ));
            }
            if ch == '\\' {
                self.parse_escape(&mut out)?;
            } else {
                out.push(ch);
            }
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
        if self.peek() == Some(b'-') {
            self.idx += 1;
        }
        self.consume_digits_rfc()?;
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
        let raw = &self.text[start..self.idx];
        if !is_float && let Ok(i) = raw.parse::<i64>() {
            return Ok(Value::Integer(i));
        }
        let f: f64 = raw
            .parse()
            .map_err(|_| mlua::Error::runtime("Invalid JSON number"))?;
        if !f.is_finite() {
            return Err(mlua::Error::runtime("JSON number overflow"));
        }
        Ok(Value::Number(f))
    }

    fn consume_digits_rfc(&mut self) -> mlua::Result<()> {
        match self.peek() {
            Some(b'0') => {
                self.idx += 1;
                if matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err(mlua::Error::runtime("Leading zero not allowed"));
                }
                Ok(())
            }
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.idx += 1;
                }
                Ok(())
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
mod tests {
    use super::*;

    fn test_vm() -> Lua {
        let lua = Lua::new();
        install(&lua).expect("install cjson");
        lua
    }

    #[test]
    fn scr_json_01_utf8_passthrough_controls_and_invalid_bytes() {
        let lua = test_vm();
        let out: String = lua
            .load(r#"return cjson.encode({name='测试用户', emoji='😀', esc="a\"b\\c\n"})"#)
            .eval()
            .expect("encode utf8");
        assert!(out.contains("测试用户"));
        assert!(out.contains("😀"));
        assert!(!out.contains("\\u00e6"));
        assert!(out.contains(r#"a\"b\\c\n"#));

        let bad_tbl = lua.create_table().expect("tbl");
        bad_tbl
            .set("bad", lua.create_string([0xff, 0xfe]).expect("bad"))
            .expect("set");
        let cjson: Table = lua.globals().get("cjson").expect("cjson");
        let encode: mlua::Function = cjson.get("encode").expect("encode");
        let bad_out: String = encode.call(bad_tbl).expect("encode bad");
        assert_eq!(bad_out, r#"{"bad":"\u00ff\u00fe"}"#);
    }

    #[test]
    fn scr_json_02_numeric_string_keys_stay_object_sparse_and_depth_limit() {
        let lua = test_vm();
        let obj: String = lua
            .load(r#"local t = cjson.decode('{"1":"a","2":"b"}'); return cjson.encode(t)"#)
            .eval()
            .expect("num string key");
        assert!(obj.starts_with('{') && obj.ends_with('}'));
        assert!(obj.contains(r#""1":"a""#) && obj.contains(r#""2":"b""#));

        // 128 层嵌套合法, 129 层拒绝
        let ok_nested = "[".repeat(127) + "1" + &"]".repeat(127);
        let bad_nested = "[".repeat(129) + "1" + &"]".repeat(129);
        let cjson: Table = lua.globals().get("cjson").expect("cjson");
        let decode: mlua::Function = cjson.get("decode").expect("decode");
        assert!(decode.call::<Value>(ok_nested).is_ok());
        assert!(decode.call::<Value>(bad_nested).is_err());

        // 稀疏数组拒绝
        let sparse_res = lua
            .load(r#"local t = {}; t[1] = 1; t[50] = 2; return cjson.encode(t)"#)
            .eval::<String>();
        assert!(sparse_res.is_err());
    }

    #[test]
    fn scr_json_03_surrogate_pairs_null_and_safe_mode() {
        let lua = test_vm();
        let emoji: String = lua
            .load(r#"return cjson.decode([[{"e":"\uD83D\uDE00"}]]).e"#)
            .eval()
            .expect("surrogate");
        assert_eq!(emoji, "😀");

        assert!(
            lua.load(r#"return cjson.decode([["\uD83D"]])"#)
                .eval::<Value>()
                .is_err()
        );
        assert!(
            lua.load(r#"return cjson.decode([["\uDE00"]])"#)
                .eval::<Value>()
                .is_err()
        );

        let null_eq: bool = lua
            .load(r#"return cjson.decode('{"x":null}').x == cjson.null and cjson.encode(cjson.null) == 'null'"#)
            .eval()
            .expect("null");
        assert!(null_eq);
        assert!(lua.load(r#"cjson.null.x = 1"#).exec().is_err());

        let (val, err): (Value, Option<String>) = lua
            .load(r#"return cjson.safe.decode('{bad')"#)
            .eval()
            .expect("safe");
        assert!(matches!(val, Value::Nil));
        assert!(err.is_some());
    }
}
