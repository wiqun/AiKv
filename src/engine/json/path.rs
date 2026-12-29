//! 轻量 JSONPath 解析, 投影提取, 过滤求值与原地变更引擎.

use std::cmp::Ordering;

use serde_json::{Value as JsonValue, json};

use crate::common::{Error, Result};

fn jp_err(msg: impl Into<String>) -> Error {
    Error::Command(format!("JSONPath error: {}", msg.into()))
}

pub(crate) fn split_path_parts(path: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut depth = 0i32;
    for ch in path.chars() {
        match ch {
            '[' => {
                if depth == 0 && !cur.is_empty() {
                    parts.push(std::mem::take(&mut cur));
                }
                depth += 1;
                cur.push(ch);
            }
            ']' => {
                cur.push(ch);
                depth -= 1;
                if depth == 0 {
                    parts.push(std::mem::take(&mut cur));
                }
            }
            '.' if depth == 0 => {
                if !cur.is_empty() {
                    parts.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        parts.push(cur);
    }
    parts
}

pub(super) fn split_path_parts_borrowed(path: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let bytes = path.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut depth = 0i32;
    while i < bytes.len() {
        match bytes[i] {
            b'[' => {
                if depth == 0 && i > start {
                    parts.push(&path[start..i]);
                    start = i;
                }
                depth += 1;
            }
            b']' => {
                depth -= 1;
                if depth == 0 {
                    parts.push(&path[start..=i]);
                    start = i + 1;
                }
            }
            b'.' if depth == 0 => {
                if i > start {
                    parts.push(&path[start..i]);
                }
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if start < bytes.len() {
        parts.push(&path[start..]);
    }
    parts
}

pub(crate) fn extract(doc: &JsonValue, path: &str) -> Result<JsonValue> {
    let trimmed = path.trim_start_matches('$').trim_start_matches('.');
    if trimmed.is_empty() {
        return Ok(doc.clone());
    }
    if trimmed == "[*]" {
        return Ok(match doc {
            JsonValue::Array(arr) => JsonValue::Array(arr.clone()),
            _ => doc.clone(),
        });
    }
    // T34: 用 Cow 借用遍历整棵 JSON 树, 仅在投影/过滤构造新数组时分配, 消除无谓 doc.clone().
    let parts = split_path_parts_borrowed(trimmed);
    let mut cur = std::borrow::Cow::Borrowed(doc);
    for part in &parts {
        cur = match cur {
            std::borrow::Cow::Borrowed(r) => step_extract_borrowed(r, part)?,
            std::borrow::Cow::Owned(v) => std::borrow::Cow::Owned(step_extract(v, part)?),
        };
    }
    Ok(cur.into_owned())
}

fn step_extract_borrowed<'a>(
    cur: &'a JsonValue,
    part: &str,
) -> Result<std::borrow::Cow<'a, JsonValue>> {
    use std::borrow::Cow;
    if part == "*" {
        return Ok(match cur {
            JsonValue::Array(_) => Cow::Borrowed(cur),
            other => Cow::Owned(JsonValue::Array(vec![other.clone()])),
        });
    }
    if part.starts_with('[') && part.ends_with(']') {
        let inner = &part[1..part.len() - 1];
        if inner.starts_with('\'') {
            return extract_field_selector(cur, inner, part).map(Cow::Owned);
        }
        if inner.starts_with("?(") {
            return extract_filter(cur, inner, part).map(Cow::Owned);
        }
        if inner == "*" {
            return Ok(match cur {
                JsonValue::Array(_) => Cow::Borrowed(cur),
                other => Cow::Owned(JsonValue::Array(vec![other.clone()])),
            });
        }
        if inner.starts_with('-') || inner.parse::<i64>().is_ok_and(|n| n < 0) {
            return Err(jp_err(format!(
                "Array index must be non-negative: [{inner}]"
            )));
        }
        if let Ok(idx) = inner.parse::<usize>() {
            return match cur {
                JsonValue::Array(arr) => arr
                    .get(idx)
                    .map(Cow::Borrowed)
                    .ok_or_else(|| jp_err(format!("Array index out of bounds: {idx}"))),
                _ => Err(jp_err(format!("Cannot index non-array: {part}"))),
            };
        }
        return Err(jp_err(format!("Invalid bracket selector: {part}")));
    }
    match cur {
        JsonValue::Object(obj) => obj
            .get(part)
            .map(Cow::Borrowed)
            .ok_or_else(|| jp_err(format!("Path not found: {part}"))),
        JsonValue::Array(arr) => Ok(Cow::Owned(JsonValue::Array(
            arr.iter()
                .filter_map(|item| match item {
                    JsonValue::Object(obj) => obj.get(part).cloned(),
                    _ => None,
                })
                .collect(),
        ))),
        _ => Err(jp_err(format!("Cannot traverse non-object at: {part}"))),
    }
}

fn step_extract(cur: JsonValue, part: &str) -> Result<JsonValue> {
    if part == "*" {
        return Ok(match cur {
            JsonValue::Array(_) => cur,
            other => JsonValue::Array(vec![other]),
        });
    }
    if part.starts_with('[') && part.ends_with(']') {
        return step_extract_bracket(cur, &part[1..part.len() - 1], part);
    }
    match cur {
        JsonValue::Object(obj) => obj
            .get(part)
            .cloned()
            .ok_or_else(|| jp_err(format!("Path not found: {part}"))),
        JsonValue::Array(arr) => Ok(JsonValue::Array(
            arr.into_iter()
                .filter_map(|item| match item {
                    JsonValue::Object(obj) => obj.get(part).cloned(),
                    _ => None,
                })
                .collect(),
        )),
        _ => Err(jp_err(format!("Cannot traverse non-object at: {part}"))),
    }
}

fn step_extract_bracket(cur: JsonValue, inner: &str, part: &str) -> Result<JsonValue> {
    if inner.starts_with('\'') {
        return extract_field_selector(&cur, inner, part);
    }
    if inner.starts_with("?(") {
        return extract_filter(&cur, inner, part);
    }
    if inner == "*" {
        return Ok(match cur {
            JsonValue::Array(_) => cur,
            other => JsonValue::Array(vec![other]),
        });
    }
    if inner.starts_with('-') || inner.parse::<i64>().is_ok_and(|n| n < 0) {
        return Err(jp_err(format!(
            "Array index must be non-negative: [{inner}]"
        )));
    }
    if let Ok(idx) = inner.parse::<usize>() {
        return match cur {
            JsonValue::Array(arr) => arr
                .get(idx)
                .cloned()
                .ok_or_else(|| jp_err(format!("Array index out of bounds: {idx}"))),
            _ => Err(jp_err(format!("Cannot index non-array: {part}"))),
        };
    }
    Err(jp_err(format!("Invalid bracket selector: {part}")))
}

fn extract_field_selector(cur: &JsonValue, inner: &str, part: &str) -> Result<JsonValue> {
    let fields: Vec<&str> = inner
        .trim_start_matches('\'')
        .trim_end_matches('\'')
        .split("','")
        .collect();
    match cur {
        JsonValue::Array(arr) => {
            let mut out = Vec::new();
            for item in arr {
                if let JsonValue::Object(obj) = item {
                    for f in &fields {
                        out.push(
                            obj.get(*f)
                                .cloned()
                                .unwrap_or_else(|| JsonValue::String(String::new())),
                        );
                    }
                }
            }
            Ok(JsonValue::Array(out))
        }
        JsonValue::Object(obj) => Ok(JsonValue::Array(
            fields
                .iter()
                .map(|f| {
                    obj.get(*f)
                        .cloned()
                        .unwrap_or_else(|| JsonValue::String(String::new()))
                })
                .collect(),
        )),
        _ => Err(jp_err(format!("Cannot traverse non-object at: {part}"))),
    }
}

fn extract_filter(cur: &JsonValue, inner: &str, part: &str) -> Result<JsonValue> {
    let JsonValue::Array(arr) = cur else {
        return Err(jp_err(format!("Cannot apply filter on non-array: {part}")));
    };
    let target = if arr.len() == 1 {
        match arr.first() {
            Some(JsonValue::Array(inner_arr)) => inner_arr.as_slice(),
            _ => arr.as_slice(),
        }
    } else {
        arr.as_slice()
    };
    Ok(JsonValue::Array(filter_slice(target, inner)?))
}

pub(crate) fn filter_slice(arr: &[JsonValue], expr: &str) -> Result<Vec<JsonValue>> {
    let inner = expr.trim_start_matches("?(").trim_end_matches(')').trim();
    if inner.is_empty() {
        return Ok(arr.to_vec());
    }
    Ok(arr
        .iter()
        .filter(|item| eval_filter_expr(item, inner).unwrap_or(false))
        .cloned()
        .collect())
}

fn eval_filter_expr(item: &JsonValue, expr: &str) -> Result<bool> {
    let expr = expr.trim();
    if expr.is_empty() {
        return Ok(true);
    }
    if let Some(rest) = expr.strip_prefix('!') {
        let inner = rest.trim();
        if inner.starts_with('(') && inner.ends_with(')') {
            return Ok(!eval_filter_expr(item, &inner[1..inner.len() - 1])?);
        }
        return Ok(!eval_single_cond(item, inner)?);
    }
    for or_part in split_top_level(expr, "||") {
        let or_part = or_part.trim();
        if or_part.is_empty() {
            continue;
        }
        let all_true = split_top_level(or_part, "&&").iter().all(|p| {
            let p = p.trim();
            p.is_empty() || eval_single_cond(item, p).unwrap_or(false)
        });
        if all_true {
            return Ok(true);
        }
    }
    Ok(false)
}

fn eval_single_cond(item: &JsonValue, expr: &str) -> Result<bool> {
    let expr = expr.trim();
    if let Some(rest) = expr.strip_prefix('!') {
        let inner = rest.trim();
        if inner.starts_with('(') && inner.ends_with(')') {
            return Ok(!eval_single_cond(item, &inner[1..inner.len() - 1])?);
        }
        return Ok(!eval_single_cond(item, inner)?);
    }
    if let Some(pos) = expr.find("[?(") {
        let field = subject_field(&expr[..pos]);
        let arr_val = if field.is_empty() {
            item.clone()
        } else {
            traverse_path(item, field)
        };
        let JsonValue::Array(arr) = &arr_val else {
            return Ok(false);
        };
        let sub = expr[pos..].trim_start_matches('[').trim_end_matches(']');
        return Ok(!filter_slice(arr, sub)?.is_empty());
    }
    if let Some(pos) = expr.find("=~") {
        return eval_regex_cond(item, &expr[..pos], &expr[pos + 2..]);
    }
    if let Some(pos) = expr.find(['=', '!', '>', '<']) {
        return eval_cmp_cond(item, &expr[..pos], &expr[pos..]);
    }
    let field = subject_field(expr);
    let val = if field.is_empty() {
        item.clone()
    } else {
        traverse_path(item, field)
    };
    Ok(val != JsonValue::Null && val != JsonValue::Bool(false))
}

fn eval_regex_cond(item: &JsonValue, left: &str, right_raw: &str) -> Result<bool> {
    let right = right_raw.trim();
    let Some(stripped) = right.strip_prefix('/') else {
        return Ok(false);
    };
    let Some(end) = stripped.rfind('/') else {
        return Ok(false);
    };
    let pat = &stripped[..end];
    let ci = stripped[end + 1..].contains('i');
    let term = pat.trim_start_matches(".*").trim_end_matches(".*");
    let field = subject_field(left);
    let val = if field.is_empty() {
        Some(item.to_string())
    } else {
        match traverse_path(item, field) {
            JsonValue::String(s) => Some(s),
            JsonValue::Number(n) => Some(n.to_string()),
            _ => None,
        }
    };
    Ok(val.is_some_and(|s| {
        if ci {
            s.to_lowercase().contains(&term.to_lowercase())
        } else {
            s.contains(term)
        }
    }))
}

fn parse_cmp_literal(right: &str) -> JsonValue {
    if right.starts_with('\'') {
        JsonValue::String(
            right
                .trim_start_matches('\'')
                .trim_end_matches('\'')
                .to_string(),
        )
    } else if let Ok(n) = right.parse::<f64>() {
        json!(n)
    } else if right == "true" {
        JsonValue::Bool(true)
    } else if right == "false" {
        JsonValue::Bool(false)
    } else {
        JsonValue::String(right.to_string())
    }
}

fn eval_cmp_cond(item: &JsonValue, left_raw: &str, rest_raw: &str) -> Result<bool> {
    let rest = rest_raw.trim();
    let op_len = if rest.starts_with("==")
        || rest.starts_with("!=")
        || rest.starts_with(">=")
        || rest.starts_with("<=")
    {
        2
    } else {
        1
    };
    let op = &rest[..op_len];
    let cmp_val = parse_cmp_literal(rest[op_len..].trim());
    let field = subject_field(left_raw);
    let val = if field.is_empty() {
        item.clone()
    } else {
        traverse_path(item, field)
    };
    Ok(match op {
        "==" => json_equal(&val, &cmp_val),
        "!=" => !json_equal(&val, &cmp_val),
        ">" => json_compare(&val, &cmp_val) == Some(Ordering::Greater),
        "<" => json_compare(&val, &cmp_val) == Some(Ordering::Less),
        ">=" => matches!(
            json_compare(&val, &cmp_val),
            Some(Ordering::Greater | Ordering::Equal)
        ),
        "<=" => matches!(
            json_compare(&val, &cmp_val),
            Some(Ordering::Less | Ordering::Equal)
        ),
        _ => false,
    })
}

fn subject_field(raw: &str) -> &str {
    let t = raw.trim();
    if t == "@" {
        ""
    } else {
        t.trim_start_matches("@.")
    }
}

fn traverse_path(item: &JsonValue, field: &str) -> JsonValue {
    if field.is_empty() {
        return item.clone();
    }
    let mut cur = item;
    for part in split_path_parts(field) {
        if part.starts_with('[') && part.ends_with(']') {
            let inner = &part[1..part.len() - 1];
            let Ok(idx) = inner.parse::<usize>() else {
                return JsonValue::Null;
            };
            cur = cur
                .as_array()
                .and_then(|a| a.get(idx))
                .unwrap_or(&JsonValue::Null);
        } else {
            cur = cur
                .as_object()
                .and_then(|o| o.get(part.as_str()))
                .unwrap_or(&JsonValue::Null);
        }
    }
    cur.clone()
}

fn split_top_level<'a>(expr: &'a str, delim: &str) -> Vec<&'a str> {
    let (mut parts, mut start, mut sq, mut dq, mut depth, mut i) =
        (Vec::new(), 0usize, false, false, 0i32, 0usize);
    let bytes = expr.as_bytes();
    while i < bytes.len() {
        match bytes[i] {
            b'\'' if !dq => sq = !sq,
            b'"' if !sq => dq = !dq,
            b'[' | b'{' | b'(' if !sq && !dq => depth += 1,
            b']' | b'}' | b')' if !sq && !dq => depth -= 1,
            _ => {}
        }
        if !sq && !dq && depth == 0 && bytes[i..].starts_with(delim.as_bytes()) {
            parts.push(&expr[start..i]);
            i += delim.len();
            start = i;
            continue;
        }
        i += 1;
    }
    parts.push(&expr[start..]);
    parts
}

fn json_equal(a: &JsonValue, b: &JsonValue) -> bool {
    match (a, b) {
        (JsonValue::Number(na), JsonValue::Number(nb)) => na
            .as_f64()
            .zip(nb.as_f64())
            .is_some_and(|(x, y)| (x - y).abs() < f64::EPSILON),
        (JsonValue::Number(n), JsonValue::String(s))
        | (JsonValue::String(s), JsonValue::Number(n)) => s
            .parse::<f64>()
            .ok()
            .zip(n.as_f64())
            .is_some_and(|(x, y)| (x - y).abs() < f64::EPSILON),
        _ => a == b,
    }
}

fn json_compare(a: &JsonValue, b: &JsonValue) -> Option<Ordering> {
    match (a, b) {
        (JsonValue::Number(na), JsonValue::Number(nb)) => na.as_f64()?.partial_cmp(&nb.as_f64()?),
        (JsonValue::String(sa), JsonValue::String(sb)) => {
            if let (Ok(x), Ok(y)) = (sa.parse::<f64>(), sb.parse::<f64>()) {
                x.partial_cmp(&y)
            } else {
                Some(sa.cmp(sb))
            }
        }
        (JsonValue::Number(n), JsonValue::String(s)) => {
            n.as_f64()?.partial_cmp(&s.parse::<f64>().ok()?)
        }
        (JsonValue::String(s), JsonValue::Number(n)) => {
            s.parse::<f64>().ok()?.partial_cmp(&n.as_f64()?)
        }
        _ => None,
    }
}

pub(crate) fn set(doc: &mut JsonValue, path: &str, value: JsonValue) -> Result<()> {
    let trimmed = path.trim_start_matches('$').trim_start_matches('.');
    if trimmed.is_empty() {
        *doc = value;
        return Ok(());
    }
    let parts = split_path_parts(trimmed);
    set_parts(doc, &parts, value)
}

fn set_parts(doc: &mut JsonValue, parts: &[String], value: JsonValue) -> Result<()> {
    let Some((first, rest)) = parts.split_first() else {
        *doc = value;
        return Ok(());
    };
    if let JsonValue::Array(arr) = doc {
        return set_in_array(arr, first, rest, value);
    }
    if !doc.is_object() {
        *doc = json!({});
    }
    if let JsonValue::Object(obj) = doc {
        if rest.is_empty() {
            obj.insert(first.clone(), value);
        } else {
            let next = obj.entry(first.clone()).or_insert_with(|| json!({}));
            set_parts(next, rest, value)?;
        }
    }
    Ok(())
}

fn set_in_array(
    arr: &mut [JsonValue],
    first: &str,
    rest: &[String],
    value: JsonValue,
) -> Result<()> {
    if first == "[*]" || first == "*" {
        if rest.is_empty() {
            return Ok(());
        }
        for item in arr.iter_mut() {
            set_parts(item, rest, value.clone())?;
        }
        return Ok(());
    }
    if first.starts_with("[?(") && first.ends_with(']') {
        let expr = &first[1..first.len() - 1];
        for item in arr.iter_mut() {
            if !filter_slice(std::slice::from_ref(item), expr)?.is_empty() {
                set_parts(item, rest, value.clone())?;
            }
        }
        return Ok(());
    }
    if first.starts_with('[') && first.ends_with(']') {
        let idx: usize = first[1..first.len() - 1]
            .parse()
            .map_err(|_| jp_err(format!("Invalid index: {first}")))?;
        let elem = arr
            .get_mut(idx)
            .ok_or_else(|| jp_err(format!("Array index out of bounds: {idx}")))?;
        return set_parts(elem, rest, value);
    }
    for item in arr.iter_mut() {
        if let JsonValue::Object(obj) = item {
            if rest.is_empty() {
                obj.insert(first.to_string(), value.clone());
            } else {
                let next = obj.entry(first.to_string()).or_insert_with(|| json!({}));
                set_parts(next, rest, value.clone())?;
            }
        }
    }
    Ok(())
}

pub(crate) fn delete(doc: &mut JsonValue, path: &str) -> Result<u64> {
    let trimmed = path.trim_start_matches('$').trim_start_matches('.');
    if trimmed.is_empty() {
        return Ok(0);
    }
    let parts = split_path_parts(trimmed);
    delete_parts(doc, &parts)
}

fn delete_parts(doc: &mut JsonValue, parts: &[String]) -> Result<u64> {
    let Some((first, rest)) = parts.split_first() else {
        return Ok(0);
    };
    match doc {
        JsonValue::Array(arr) => delete_in_array(arr, first, rest),
        JsonValue::Object(obj) => {
            let key = first.trim_start_matches('[').trim_end_matches(']');
            if rest.is_empty() {
                return Ok(u64::from(obj.remove(key).is_some()));
            }
            match obj.get_mut(key) {
                Some(next) => delete_parts(next, rest),
                None => Ok(0),
            }
        }
        _ => Ok(0),
    }
}

fn delete_in_array(arr: &mut Vec<JsonValue>, first: &str, rest: &[String]) -> Result<u64> {
    if first == "[*]" || first == "*" {
        if rest.is_empty() {
            return Ok(0);
        }
        let mut count = 0u64;
        for item in arr.iter_mut() {
            count += delete_parts(item, rest)?;
        }
        return Ok(count);
    }
    if first.starts_with("[?(") && first.ends_with(']') {
        let expr = &first[1..first.len() - 1];
        if rest.is_empty() {
            let before = arr.len();
            arr.retain(|item| {
                filter_slice(std::slice::from_ref(item), expr).is_ok_and(|r| r.is_empty())
            });
            return Ok((before - arr.len()) as u64);
        }
        let mut count = 0u64;
        for item in arr.iter_mut() {
            if !filter_slice(std::slice::from_ref(item), expr)?.is_empty() {
                count += delete_parts(item, rest)?;
            }
        }
        return Ok(count);
    }
    if first.starts_with('[')
        && first.ends_with(']')
        && let Ok(idx) = first[1..first.len() - 1].parse::<usize>()
        && idx < arr.len()
    {
        if rest.is_empty() {
            arr.remove(idx);
            return Ok(1);
        }
        return delete_parts(&mut arr[idx], rest);
    }
    Ok(0)
}

fn bump_number(val: &mut JsonValue, incr: f64) -> Result<()> {
    let JsonValue::Number(n) = val else {
        return Err(jp_err("Path value is not a number"));
    };
    let cur = n.as_f64().ok_or_else(|| jp_err("Not a number"))?;
    let next = cur + incr;
    *val = if next.fract() == 0.0
        && let Some(i) = n.as_i64()
    {
        json!((i as f64 + incr) as i64)
    } else {
        json!(next)
    };
    Ok(())
}

pub(crate) fn incr(doc: &mut JsonValue, parts: &[String], delta: f64) -> Result<()> {
    let Some((first, rest)) = parts.split_first() else {
        return bump_number(doc, delta);
    };
    if let JsonValue::Array(arr) = doc {
        if first == "[*]" || first == "*" {
            for item in arr.iter_mut() {
                incr(item, rest, delta)?;
            }
            return Ok(());
        }
        if first.starts_with("[?(") && first.ends_with(']') {
            let expr = &first[1..first.len() - 1];
            for item in arr.iter_mut() {
                if !filter_slice(std::slice::from_ref(item), expr)?.is_empty() {
                    incr(item, rest, delta)?;
                }
            }
            return Ok(());
        }
        return Err(jp_err(format!("Cannot index array with: {first}")));
    }
    let JsonValue::Object(obj) = doc else {
        return Err(jp_err(format!("Cannot traverse non-object at: {first}")));
    };
    if rest.is_empty() {
        let target = obj
            .get_mut(first.as_str())
            .ok_or_else(|| jp_err(format!("Path not found: {first}")))?;
        return bump_number(target, delta);
    }
    let next = obj.entry(first.clone()).or_insert_with(|| json!({}));
    incr(next, rest, delta)
}

pub(crate) fn append(doc: &mut JsonValue, parts: &[String], values: &[JsonValue]) -> Result<()> {
    let Some((first, rest)) = parts.split_first() else {
        let JsonValue::Array(arr) = doc else {
            return Err(jp_err("Path value is not an array"));
        };
        arr.extend(values.iter().cloned());
        return Ok(());
    };
    if first == "[*]" || first == "*" {
        let JsonValue::Array(arr) = doc else {
            return Err(jp_err("Cannot apply [*] on non-array"));
        };
        let first_elem = arr
            .first_mut()
            .ok_or_else(|| jp_err("Cannot access [*] on empty array"))?;
        if rest.is_empty() {
            return Err(jp_err("Cannot append to [*] directly"));
        }
        return append(first_elem, rest, values);
    }
    let JsonValue::Object(obj) = doc else {
        return Err(jp_err(format!("Cannot traverse non-object at: {first}")));
    };
    let clean = first.trim_start_matches('[').trim_end_matches(']');
    if rest.is_empty() {
        let Some(JsonValue::Array(arr)) = obj.get_mut(clean) else {
            return Err(jp_err("Path value is not an array"));
        };
        arr.extend(values.iter().cloned());
        return Ok(());
    }
    let next = obj.entry(clean.to_string()).or_insert_with(|| json!({}));
    append(next, rest, values)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jsonpath_projection_filter_and_mutations() {
        let mut doc = json!([{"Name": "item", "Score": 10, "Tags": ["a"], "Version": 1}]);
        assert!(extract(&doc, "$[-1]").is_err());

        let matched = extract(&doc, "$[*][?(@.Version==1)]").expect("filter");
        assert_eq!(matched.as_array().expect("arr").len(), 1);

        let proj = extract(&doc, "$[*]['Name','Score','Tags']").expect("proj");
        assert_eq!(proj, json!(["item", 10, ["a"]]));

        let score_parts = split_path_parts("[*].Score");
        incr(&mut doc, &score_parts, 3.0).expect("incr");
        assert_eq!(doc[0]["Score"], 13);

        let tag_parts = split_path_parts("[*].Tags");
        append(&mut doc, &tag_parts, &[json!("b")]).expect("append");
        assert_eq!(doc[0]["Tags"], json!(["a", "b"]));

        set(&mut doc, "$[*].Version", json!(2)).expect("set");
        assert_eq!(doc[0]["Version"], 2);

        assert_eq!(delete(&mut doc, "$[*].Tags").expect("del"), 1);
        assert!(doc[0].get("Tags").is_none());
    }
}
