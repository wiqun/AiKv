//! JSON 写入与原地修改命令 (`JSON.SET`, `JSON.DEL`, `JSON.UPDATE`, `JSON.NUMINCRBY`, `JSON.ARRAPPEND`, `JSON.MSET`).

use bytes::Bytes;
use serde_json::{Value as JsonValue, json};

use crate::codec::{DataType, encode_meta_key};
use crate::common::{Error, Result};
use crate::engine::context::{
    ExecCtx, bulk_vec, load_typed_meta, nil_bulk, ok_resp, parse_f64_finite,
};
use crate::engine::json::{
    is_root, load_json_doc, path as jsonpath, unwrap_single_array, write_json_doc,
};
use crate::protocol::RespValue;
use crate::storage::CfKind;

#[derive(Default)]
struct JsonSetOpts {
    nx: bool,
    xx: bool,
    xe: bool,
    ttl_secs: Option<u64>,
}

fn parse_json_set_opts(args: &[Bytes]) -> Result<JsonSetOpts> {
    let mut opts = JsonSetOpts::default();
    for arg in args {
        let raw = String::from_utf8_lossy(arg);
        match raw.to_ascii_uppercase().as_str() {
            "NX" => opts.nx = true,
            "XX" | "NN" => opts.xx = true,
            "XE" => opts.xe = true,
            _ => {
                if let Ok(secs) = raw.parse::<u64>()
                    && secs > 0
                {
                    opts.ttl_secs = Some(secs);
                }
            }
        }
    }
    if opts.nx && (opts.xx || opts.xe) {
        return Err(Error::Command("NX and XX/XE are mutually exclusive".into()));
    }
    Ok(opts)
}

pub(super) fn cmd_json_set(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let key = &args[0];
    let path = String::from_utf8_lossy(&args[1]).to_string();
    let opts = parse_json_set_opts(&args[3..])?;

    // T34/T35: 根路径无条件覆盖跳过 SubkeyCF 与旧 DOM 解析, 但必须先校验 MetaCF 类型防 WRONGTYPE 漏洞.
    if is_root(&path) && !opts.nx && !opts.xx && !opts.xe {
        let existing = crate::engine::context::load_typed_meta(
            ctx.overlay,
            key,
            ctx.now_ms,
            crate::codec::DataType::Json,
        )?;
        serde_json::from_slice::<serde::de::IgnoredAny>(&args[2])
            .map_err(|e| Error::Command(format!("invalid JSON: {e}")))?;
        let trimmed = args[2].trim_ascii();
        let expire_ms = opts.ttl_secs.map_or(0, |secs| {
            ctx.now_ms.saturating_add(secs.saturating_mul(1000))
        });
        if let Some(crate::codec::MetaValue::InlineJson {
            expire_ms: cur_exp,
            data: cur_data,
        }) = existing
            && cur_exp == expire_ms
            && cur_data.as_slice() == trimmed
        {
            return Ok(ok_resp());
        }
        crate::engine::context::write_blob(
            ctx.overlay,
            ctx.engine.versions(),
            ctx.now_ms,
            key,
            crate::codec::DataType::Json,
            expire_ms,
            trimmed,
        )?;
        return Ok(ok_resp());
    }

    let existing = load_json_doc(ctx, key)?;

    if opts.xe && existing.is_some() {
        return Err(Error::Command("Key already exists (XE)".into()));
    }
    if (opts.nx && existing.is_some()) || (opts.xx && existing.is_none()) {
        return Ok(nil_bulk());
    }

    let new_val: JsonValue = serde_json::from_slice(&args[2])
        .map_err(|e| Error::Command(format!("invalid JSON: {e}")))?;

    let (old_exp, mut doc) = match existing {
        Some((exp, doc)) => {
            if path.contains("[?(@") && !is_root(&path) {
                let matched = jsonpath::extract(&doc, &path)?;
                if matches!(&matched, JsonValue::Array(a) if a.is_empty()) || matched.is_null() {
                    return Err(Error::Command(
                        "No elements match the where condition".into(),
                    ));
                }
            }
            (exp, doc)
        }
        None => (0, json!({})),
    };

    if is_root(&path) {
        doc = new_val;
    } else {
        jsonpath::set(&mut doc, &path, new_val)?;
    }

    let expire_ms = if let Some(secs) = opts.ttl_secs {
        ctx.now_ms.saturating_add(secs.saturating_mul(1000))
    } else if is_root(&path) {
        0
    } else {
        old_exp
    };
    write_json_doc(ctx, key, expire_ms, &doc)?;
    Ok(ok_resp())
}

pub(super) fn cmd_json_del(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let path = super::parse_path(args, 1);
    if is_root(&path) {
        let existed = load_typed_meta(ctx.overlay, &args[0], ctx.now_ms, DataType::Json)?.is_some();
        if existed {
            ctx.overlay.delete(CfKind::Meta, encode_meta_key(&args[0]));
        }
        return Ok(RespValue::Integer(i64::from(existed)));
    }
    let Some((expire_ms, mut doc)) = load_json_doc(ctx, &args[0])? else {
        return Ok(RespValue::Integer(0));
    };
    let count = jsonpath::delete(&mut doc, &path)?;
    if count > 0 {
        write_json_doc(ctx, &args[0], expire_ms, &doc)?;
    }
    Ok(RespValue::Integer(count as i64))
}

pub(super) fn cmd_json_update(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let key = &args[0];
    let where_path = String::from_utf8_lossy(&args[1]).to_string();
    let last_arg = String::from_utf8_lossy(&args[args.len() - 1]).to_ascii_uppercase();
    let is_nn = last_arg == "NN";

    let Some((expire_ms, mut doc)) = load_json_doc(ctx, key)? else {
        return if is_nn {
            Ok(ok_resp())
        } else {
            Err(Error::Command("Key does not exist".into()))
        };
    };

    if !where_path.is_empty() && !matches!(where_path.as_str(), "$" | "." | "$[*]") {
        let matched = jsonpath::extract(&doc, &where_path)?;
        if matches!(&matched, JsonValue::Array(a) if a.is_empty()) || matched.is_null() {
            return if is_nn {
                Ok(ok_resp())
            } else {
                Err(Error::Command(
                    "No elements match the where condition".into(),
                ))
            };
        }
    }

    let has_flag = last_arg.is_empty() || is_nn;
    let end = if has_flag { args.len() - 1 } else { args.len() };
    let mut i = 2usize;
    while i + 1 < end {
        let p = String::from_utf8_lossy(&args[i]);
        let val: JsonValue = serde_json::from_slice(&args[i + 1])
            .map_err(|e| Error::Command(format!("invalid JSON: {e}")))?;
        jsonpath::set(&mut doc, &p, val)?;
        i += 2;
    }
    write_json_doc(ctx, key, expire_ms, &doc)?;
    Ok(ok_resp())
}

pub(super) fn cmd_json_numincrby(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    if args.len() != 3 {
        return Err(Error::WrongArity("json.numincrby".into()));
    }
    let path = String::from_utf8_lossy(&args[1]).to_string();
    if is_root(&path) {
        return Err(Error::Command("Cannot increment root".into()));
    }
    let incr = parse_f64_finite(&args[2])?;
    let Some((expire_ms, mut doc)) = load_json_doc(ctx, &args[0])? else {
        return Ok(nil_bulk());
    };
    let norm = path.trim_start_matches('$').trim_start_matches('.');
    let parts = jsonpath::split_path_parts(norm);
    jsonpath::incr(&mut doc, &parts, incr)?;
    let res = jsonpath::extract(&doc, &path)?;
    write_json_doc(ctx, &args[0], expire_ms, &doc)?;
    let s =
        serde_json::to_string(&res).map_err(|e| Error::Command(format!("invalid JSON: {e}")))?;
    Ok(bulk_vec(s.into_bytes()))
}

pub(super) fn cmd_json_arrappend(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    if args.len() < 3 {
        return Err(Error::WrongArity("json.arrappend".into()));
    }
    let path = String::from_utf8_lossy(&args[1]).to_string();
    if is_root(&path) {
        return Err(Error::Command("Cannot append to root".into()));
    }
    let mut vals = Vec::with_capacity(args.len() - 2);
    for a in &args[2..] {
        vals.push(
            serde_json::from_slice(a).map_err(|e| Error::Command(format!("invalid JSON: {e}")))?,
        );
    }
    let Some((expire_ms, mut doc)) = load_json_doc(ctx, &args[0])? else {
        return Ok(nil_bulk());
    };
    let norm = path.trim_start_matches('$').trim_start_matches('.');
    let parts = jsonpath::split_path_parts(norm);
    jsonpath::append(&mut doc, &parts, &vals)?;
    let extracted = jsonpath::extract(&doc, &path)?;
    let len = unwrap_single_array(&extracted).map_or(0, |a| a.len());
    write_json_doc(ctx, &args[0], expire_ms, &doc)?;
    Ok(RespValue::Integer(len as i64))
}

pub(super) fn cmd_json_mset(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    if !args.len().is_multiple_of(3) {
        return Err(Error::WrongArity("json.mset".into()));
    }
    for chunk in args.as_chunks::<3>().0 {
        let key = &chunk[0];
        let path = String::from_utf8_lossy(&chunk[1]).to_string();
        let val: JsonValue = serde_json::from_slice(&chunk[2])
            .map_err(|e| Error::Command(format!("invalid JSON: {e}")))?;
        let existing = load_json_doc(ctx, key)?;
        let (expire_ms, mut doc) = match existing {
            Some((exp, d)) => (exp, d),
            None => (0, json!({})),
        };
        if is_root(&path) {
            doc = val;
        } else {
            jsonpath::set(&mut doc, &path, val)?;
        }
        write_json_doc(ctx, key, expire_ms, &doc)?;
    }
    Ok(ok_resp())
}
