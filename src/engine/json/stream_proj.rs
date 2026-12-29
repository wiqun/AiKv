//! 高频 JSONPath 流式零 DOM 投影快路径 (`stream_proj`).
//!
//! 在不改变存储格式前提下, 对 `$[*]['f1','f2',...]` 数组对象多字段投影与 `$.a.b` 简单路径
//! 直接扫描原始 JSON 字节并按**选择器固定槽位顺序**写出紧凑 JSON, 彻底消除 `BTreeMap`/`JsonValue` 堆分配:
//! - 严禁边扫边直出: 每对象按选择器下标填槽, 重复键末值覆盖, 缺失字段补 `""`, 最后按选择器顺序输出;
//! - 遇复杂表达式, 转义键名, 嵌套未压缩结构或任何异常语法立即返回 `None`, 透明回退既有 `extract`.

/// 尝试对 `raw` JSON 字节执行流式零 DOM 投影; 不适用快路径时返回 `None` 由调用方回退 `extract`.
pub(super) fn try_project_json(raw: &[u8], path: &str) -> Option<Vec<u8>> {
    let trimmed = path.trim_start_matches('$').trim_start_matches('.');
    if let Some(fields) = parse_array_field_selector(trimmed) {
        return project_array_fields(raw, &fields);
    }
    if let Some(segments) = parse_simple_dot_path(trimmed) {
        return project_dot_path(raw, &segments);
    }
    None
}

/// 仅匹配 `$[*]['f1','f2',...]` (字段名不含引号/反斜杠/逗号).
fn parse_array_field_selector(trimmed: &str) -> Option<Vec<&str>> {
    let rest = trimmed.strip_prefix("[*]['")?;
    let inner = rest.strip_suffix("']")?;
    if inner.is_empty() {
        return None;
    }
    let fields: Vec<&str> = inner.split("','").collect();
    if fields
        .iter()
        .any(|f| f.is_empty() || f.contains(['\'', '\\', ',']))
    {
        return None;
    }
    Some(fields)
}

/// 仅匹配 `a.b.c` 纯字段路径 (无 `[`, `*`, `?`, 引号).
fn parse_simple_dot_path(trimmed: &str) -> Option<Vec<&str>> {
    if trimmed.is_empty() {
        return None;
    }
    let segs: Vec<&str> = trimmed.split('.').collect();
    if segs
        .iter()
        .any(|s| s.is_empty() || s.contains(['[', ']', '*', '?', '\'', '"', '\\']))
    {
        return None;
    }
    Some(segs)
}

struct Scanner<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Scanner<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    #[inline]
    fn skip_ws(&mut self) {
        while self.pos < self.buf.len() {
            match self.buf[self.pos] {
                b' ' | b'\t' | b'\r' | b'\n' => self.pos += 1,
                _ => break,
            }
        }
    }

    #[inline]
    fn peek(&self) -> Option<u8> {
        self.buf.get(self.pos).copied()
    }

    #[inline]
    fn consume(&mut self, b: u8) -> bool {
        if self.peek() == Some(b) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    /// 扫描 JSON 字符串字面量, 返回 `(含引号原切片, 无引号内容, 是否含反斜杠转义)`.
    fn scan_string(&mut self) -> Option<(&'a [u8], &'a [u8], bool)> {
        if !self.consume(b'"') {
            return None;
        }
        let start = self.pos - 1;
        let content_start = self.pos;
        let mut has_escape = false;
        while self.pos < self.buf.len() {
            match self.buf[self.pos] {
                b'"' => {
                    let content_end = self.pos;
                    self.pos += 1;
                    return Some((
                        &self.buf[start..self.pos],
                        &self.buf[content_start..content_end],
                        has_escape,
                    ));
                }
                b'\\' => {
                    has_escape = true;
                    self.pos += 1;
                    let esc = *self.buf.get(self.pos)?;
                    if esc == b'u' {
                        // 拒绝直接透传 \uXXXX, 交由 serde_json 精确解码与归一化.
                        return None;
                    }
                    self.pos += 1;
                }
                b if b < 0x20 => return None,
                _ => self.pos += 1,
            }
        }
        None
    }

    /// 扫描单个 JSON 值并返回一个与 `serde_json::to_string` 逐字节一致的原切片;
    /// 若遇嵌套对象/数组/转义 `\u`/非紧凑空白则返回 `None` 触发安全回退.
    fn scan_scalar_or_skip_value(&mut self, want_slice: bool) -> Option<&'a [u8]> {
        self.skip_ws();
        let start = self.pos;
        match self.peek()? {
            b'"' => {
                let (full, _, has_esc) = self.scan_string()?;
                // 含转义字符时交由 serde_json 处理以确保输出与 Value 序列化逐字节一致.
                if want_slice && has_esc {
                    return None;
                }
                Some(full)
            }
            b't' => {
                if self.buf.get(self.pos..self.pos + 4) == Some(b"true") {
                    self.pos += 4;
                    Some(&self.buf[start..self.pos])
                } else {
                    None
                }
            }
            b'f' => {
                if self.buf.get(self.pos..self.pos + 5) == Some(b"false") {
                    self.pos += 5;
                    Some(&self.buf[start..self.pos])
                } else {
                    None
                }
            }
            b'n' => {
                if self.buf.get(self.pos..self.pos + 4) == Some(b"null") {
                    self.pos += 4;
                    Some(&self.buf[start..self.pos])
                } else {
                    None
                }
            }
            // 含小数点, 指数或 -0 的数值交由 serde_json 归一化.
            b'-' | b'0'..=b'9' => {
                let slice = self.scan_number()?;
                if want_slice
                    && (slice == b"-0"
                        || slice.iter().any(|&b| b == b'.' || b == b'e' || b == b'E'))
                {
                    return None;
                }
                Some(slice)
            }
            b'{' => {
                if want_slice {
                    return None;
                }
                self.skip_composite(b'{', b'}')?;
                Some(&self.buf[start..self.pos])
            }
            b'[' => {
                if want_slice {
                    return None;
                }
                self.skip_composite(b'[', b']')?;
                Some(&self.buf[start..self.pos])
            }
            _ => None,
        }
    }

    fn scan_number(&mut self) -> Option<&'a [u8]> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        let d0 = *self.buf.get(self.pos)?;
        if !d0.is_ascii_digit() {
            return None;
        }
        if d0 == b'0' {
            self.pos += 1;
            if self.peek().is_some_and(|b| b.is_ascii_digit()) {
                return None;
            }
        } else {
            while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        if self.consume(b'.') {
            let mut digits = 0usize;
            while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                self.pos += 1;
                digits += 1;
            }
            if digits == 0 {
                return None;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            let mut digits = 0usize;
            while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                self.pos += 1;
                digits += 1;
            }
            if digits == 0 {
                return None;
            }
        }
        Some(&self.buf[start..self.pos])
    }

    fn skip_composite(&mut self, open: u8, close: u8) -> Option<()> {
        if !self.consume(open) {
            return None;
        }
        let mut depth = 1usize;
        while self.pos < self.buf.len() {
            let b = self.buf[self.pos];
            match b {
                b'"' => {
                    let _ = self.scan_string()?;
                }
                c if c == open => {
                    depth += 1;
                    self.pos += 1;
                }
                c if c == close => {
                    depth -= 1;
                    self.pos += 1;
                    if depth == 0 {
                        return Some(());
                    }
                }
                _ => self.pos += 1,
            }
        }
        None
    }
}

fn project_array_fields(raw: &[u8], fields: &[&str]) -> Option<Vec<u8>> {
    let mut sc = Scanner::new(raw);
    sc.skip_ws();
    if !sc.consume(b'[') {
        return None;
    }
    let mut out = Vec::with_capacity(64);
    out.push(b'[');
    let mut first_out = true;
    let mut slots: Vec<Option<&[u8]>> = vec![None; fields.len()];

    sc.skip_ws();
    if sc.consume(b']') {
        sc.skip_ws();
        return (sc.pos == raw.len()).then(|| {
            out.push(b']');
            out
        });
    }
    loop {
        sc.skip_ws();
        if sc.peek() == Some(b'{') {
            sc.pos += 1;
            slots.fill(None);
            sc.skip_ws();
            if !sc.consume(b'}') {
                loop {
                    sc.skip_ws();
                    let (_, key_bytes, key_esc) = sc.scan_string()?;
                    if key_esc {
                        return None;
                    }
                    sc.skip_ws();
                    if !sc.consume(b':') {
                        return None;
                    }
                    // 仅对命中的选择器字段取切片 (重复键与重复选择器均严格对齐 extract).
                    let hit = fields.iter().any(|f| f.as_bytes() == key_bytes);
                    let val = sc.scan_scalar_or_skip_value(hit)?;
                    if hit {
                        for (i, f) in fields.iter().enumerate() {
                            if f.as_bytes() == key_bytes {
                                slots[i] = Some(val);
                            }
                        }
                    }
                    sc.skip_ws();
                    if sc.consume(b',') {
                        continue;
                    }
                    if sc.consume(b'}') {
                        break;
                    }
                    return None;
                }
            }
            // 严格按选择器顺序输出固定槽位, 缺失字段补 "".
            for slot in &slots {
                if !first_out {
                    out.push(b',');
                }
                first_out = false;
                match slot {
                    Some(v) => out.extend_from_slice(v),
                    None => out.extend_from_slice(br#""""#),
                }
            }
        } else {
            // 与 extract_field_selector 一致: 数组内非对象元素跳过.
            let _ = sc.scan_scalar_or_skip_value(false)?;
        }
        sc.skip_ws();
        if sc.consume(b',') {
            continue;
        }
        if sc.consume(b']') {
            break;
        }
        return None;
    }
    sc.skip_ws();
    if sc.pos != raw.len() {
        return None;
    }
    out.push(b']');
    Some(out)
}

fn project_dot_path(raw: &[u8], segments: &[&str]) -> Option<Vec<u8>> {
    let mut cur = raw;
    for (idx, &seg) in segments.iter().enumerate() {
        let is_last = idx + 1 == segments.len();
        let mut sc = Scanner::new(cur);
        sc.skip_ws();
        if !sc.consume(b'{') {
            return None;
        }
        let mut found: Option<&[u8]> = None;
        sc.skip_ws();
        if !sc.consume(b'}') {
            loop {
                sc.skip_ws();
                let (_, key_bytes, key_esc) = sc.scan_string()?;
                if key_esc {
                    return None;
                }
                sc.skip_ws();
                if !sc.consume(b':') {
                    return None;
                }
                let matched = key_bytes == seg.as_bytes();
                let val = sc.scan_scalar_or_skip_value(matched && is_last)?;
                if matched {
                    found = Some(val);
                }
                sc.skip_ws();
                if sc.consume(b',') {
                    continue;
                }
                if sc.consume(b'}') {
                    break;
                }
                return None;
            }
        }
        sc.skip_ws();
        if sc.pos != cur.len() {
            return None;
        }
        cur = found?;
    }
    Some(cur.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::json::path::extract;
    use serde_json::Value as JsonValue;

    fn assert_matches_extract(raw: &[u8], path: &str, expect_fast: bool) {
        let doc: JsonValue = serde_json::from_slice(raw).expect("valid json");
        let fallback = serde_json::to_string(&extract(&doc, path).expect("extract"))
            .expect("ser")
            .into_bytes();
        let fast = try_project_json(raw, path);
        if expect_fast {
            assert_eq!(
                fast.as_deref(),
                Some(fallback.as_slice()),
                "mismatch for path={path} raw={}",
                String::from_utf8_lossy(raw)
            );
        } else if let Some(got) = fast {
            assert_eq!(got, fallback, "fast path diverged for path={path}");
        }
    }

    #[test]
    fn stream_proj_matches_extract_out_of_order_duplicates_missing_and_empty() {
        let cases = [
            (
                br#"[{"Val":10,"Version":1,"Tag":"t"}]"#.as_slice(),
                "$[*]['Version','Val']",
                true,
            ),
            (
                br#"[{"Version":1,"Version":9,"Extra":"x"},{"Val":20}]"#.as_slice(),
                "$[*]['Version','Val']",
                true,
            ),
            (
                br#"[42,{"Val":7,"Version":2},"skip",{"Version":3,"Tag":"a"}]"#.as_slice(),
                "$[*]['Version','Val','Tag']",
                true,
            ),
            (br#"[]"#.as_slice(), "$[*]['Version','Val']", true),
            (
                br#"[{"Name":"a","Nested":{"k":1},"Score":-5,"Ok":true,"N":null}]"#.as_slice(),
                "$[*]['Name','Score','Ok','N']",
                true,
            ),
            // 含 \u 转义或浮点或嵌套对象值必须安全回退 extract (结果仍完全一致).
            (
                br#"[{"Version":1,"Val":"\u0041"}]"#.as_slice(),
                "$[*]['Version','Val']",
                false,
            ),
            (
                br#"[{"Version":1.00,"Val":2}]"#.as_slice(),
                "$[*]['Version','Val']",
                false,
            ),
            (
                br#"{"a":{"b":42,"b":99,"c":"ok"}}"#.as_slice(),
                "$.a.b",
                true,
            ),
            (br#"{"a":{"b":"hello"}}"#.as_slice(), "$.a.b", true),
        ];
        for (raw, path, expect_fast) in cases {
            assert_matches_extract(raw, path, expect_fast);
        }
        // 非数组根对象走 fallback, 绝不误判.
        assert!(try_project_json(br#"{"Version":1,"Val":10}"#, "$[*]['Version','Val']").is_none());
        // 复杂过滤表达式回退 extract.
        assert!(try_project_json(br#"[{"Version":1}]"#, "$[*][?(@.Version==1)]").is_none());
    }

    #[test]
    fn stream_proj_fuzz_random_order_duplicates_and_missing() {
        let mut seed: u64 = 0x5EED_CAFE_1234_5678;
        let mut next_u64 = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let key_pool = ["Version", "Val", "Tag", "Extra"];
        let val_pool = ["1", "42", "-7", "true", "false", "null", "\"abc\"", "\"\""];
        for _ in 0..200 {
            let elem_cnt = (next_u64() % 5) as usize;
            let mut raw = String::from("[");
            for i in 0..elem_cnt {
                if i > 0 {
                    raw.push(',');
                }
                if next_u64() % 6 == 0 {
                    raw.push_str(val_pool[(next_u64() as usize) % val_pool.len()]);
                    continue;
                }
                raw.push('{');
                let kv_cnt = (next_u64() % 6) as usize;
                for j in 0..kv_cnt {
                    if j > 0 {
                        raw.push(',');
                    }
                    let k = key_pool[(next_u64() as usize) % key_pool.len()];
                    let v = val_pool[(next_u64() as usize) % val_pool.len()];
                    raw.push('"');
                    raw.push_str(k);
                    raw.push_str("\":");
                    raw.push_str(v);
                }
                raw.push('}');
            }
            raw.push(']');
            assert_matches_extract(raw.as_bytes(), "$[*]['Version','Val']", true);
            assert_matches_extract(raw.as_bytes(), "$[*]['Tag','Version','Version']", true);
        }
    }
}
