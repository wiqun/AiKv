//! JSON 只读查询命令 (`JSON.GET`, `JSON.MGET`, `JSON.TYPE`, `JSON.STRLEN`, `JSON.ARRLEN`, `JSON.OBJLEN`).

use bytes::Bytes;
use serde_json::Value as JsonValue;

use crate::common::{Error, Result};
use crate::engine::context::{ExecCtx, bulk_vec, nil_bulk};
use crate::engine::json::{extract_or_root, load_json_doc, parse_path, unwrap_single_array};
use crate::protocol::RespValue;

pub(super) fn cmd_json_get(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let path = parse_path(args, 1);
    let Some(meta) = crate::engine::context::load_typed_meta(
        ctx.overlay,
        &args[0],
        ctx.now_ms,
        crate::codec::DataType::Json,
    )?
    else {
        return Ok(nil_bulk());
    };
    let raw = crate::engine::context::read_blob(ctx.overlay, &args[0], &meta)?;
    // T34/T36: 根路径零拷贝直返; 高频投影/简单路径走流式零 DOM 快路径, 复杂表达式回退 extract.
    if super::is_root(&path) {
        return Ok(bulk_vec(raw));
    }
    if let Some(projected) = super::stream_proj::try_project_json(&raw, &path) {
        return Ok(bulk_vec(projected));
    }
    let doc: JsonValue =
        serde_json::from_slice(&raw).map_err(|e| Error::Command(format!("invalid JSON: {e}")))?;
    let extracted = extract_or_root(&doc, &path)?;
    let s = serde_json::to_string(&extracted)
        .map_err(|e| Error::Command(format!("invalid JSON: {e}")))?;
    Ok(bulk_vec(s.into_bytes()))
}

pub(super) fn cmd_json_mget(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let path = String::from_utf8_lossy(&args[args.len() - 1]).to_string();
    let keys = &args[..args.len() - 1];
    let mut out = Vec::with_capacity(keys.len());
    for key in keys {
        let Some((_, doc)) = load_json_doc(ctx, key)? else {
            out.push(nil_bulk());
            continue;
        };
        let Ok(extracted) = extract_or_root(&doc, &path) else {
            out.push(nil_bulk());
            continue;
        };
        let s = serde_json::to_string(&extracted)
            .map_err(|e| Error::Command(format!("invalid JSON: {e}")))?;
        out.push(bulk_vec(s.into_bytes()));
    }
    Ok(RespValue::Array(Some(out)))
}

pub(super) fn cmd_json_type(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let path = parse_path(args, 1);
    let Some((_, doc)) = load_json_doc(ctx, &args[0])? else {
        return Ok(nil_bulk());
    };
    let Ok(target) = extract_or_root(&doc, &path) else {
        return Ok(nil_bulk());
    };
    let label = match target {
        JsonValue::Null => "null",
        JsonValue::Bool(_) => "boolean",
        JsonValue::Number(_) => "number",
        JsonValue::String(_) => "string",
        JsonValue::Array(_) => "array",
        JsonValue::Object(_) => "object",
    };
    Ok(RespValue::SimpleString(label.into()))
}

pub(super) fn cmd_json_strlen(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let path = parse_path(args, 1);
    let Some((_, doc)) = load_json_doc(ctx, &args[0])? else {
        return Ok(nil_bulk());
    };
    let Ok(target) = extract_or_root(&doc, &path) else {
        return Ok(nil_bulk());
    };
    Ok(match target {
        JsonValue::String(s) => RespValue::Integer(s.len() as i64),
        _ => nil_bulk(),
    })
}

pub(super) fn cmd_json_arrlen(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let path = parse_path(args, 1);
    let Some((_, doc)) = load_json_doc(ctx, &args[0])? else {
        return Ok(nil_bulk());
    };
    let Ok(target) = extract_or_root(&doc, &path) else {
        return Ok(nil_bulk());
    };
    Ok(match unwrap_single_array(&target) {
        Some(a) => RespValue::Integer(a.len() as i64),
        None => nil_bulk(),
    })
}

pub(super) fn cmd_json_objlen(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let path = parse_path(args, 1);
    let Some((_, doc)) = load_json_doc(ctx, &args[0])? else {
        return Ok(nil_bulk());
    };
    let Ok(target) = extract_or_root(&doc, &path) else {
        return Ok(nil_bulk());
    };
    match &target {
        JsonValue::Object(o) => Ok(RespValue::Integer(o.len() as i64)),
        JsonValue::Array(a) if a.len() == 1 => match &a[0] {
            JsonValue::Object(o) => Ok(RespValue::Integer(o.len() as i64)),
            _ => Ok(nil_bulk()),
        },
        _ => Ok(nil_bulk()),
    }
}
