//! JSON.* 命令实现 (12 条), 使用独立 `DataType::Json` 与自适应 `4 KiB` 分块存储.

use bytes::Bytes;
use serde_json::{Value as JsonValue, json};

use crate::codec::{DataType, encode_meta_key};
use crate::common::{Error, Result};
use crate::engine::context::{
    ExecCtx, bulk_vec, load_typed_meta, meta_expire_ms, nil_bulk, ok_resp, parse_f64_finite,
    read_blob, write_blob,
};
use crate::engine::jsonpath;
use crate::protocol::RespValue;
use crate::storage::CfKind;

pub(crate) fn dispatch(ctx: &mut ExecCtx<'_, '_>, cmd: &str, args: &[Bytes]) -> Result<RespValue> {
    match cmd {
        "JSON.GET" => cmd_json_get(ctx, args),
        "JSON.MGET" => cmd_json_mget(ctx, args),
        "JSON.SET" => cmd_json_set(ctx, args),
        "JSON.DEL" => cmd_json_del(ctx, args),
        "JSON.UPDATE" => cmd_json_update(ctx, args),
        "JSON.NUMINCRBY" => cmd_json_numincrby(ctx, args),
        "JSON.ARRAPPEND" => cmd_json_arrappend(ctx, args),
        "JSON.MSET" => cmd_json_mset(ctx, args),
        "JSON.TYPE" => cmd_json_type(ctx, args),
        "JSON.STRLEN" => cmd_json_strlen(ctx, args),
        "JSON.ARRLEN" => cmd_json_arrlen(ctx, args),
        "JSON.OBJLEN" => cmd_json_objlen(ctx, args),
        _ => Err(Error::UnknownCommand(cmd.to_string())),
    }
}

fn parse_path(args: &[Bytes], idx: usize) -> String {
    args.get(idx).map_or_else(
        || "$".to_string(),
        |b| String::from_utf8_lossy(b).to_string(),
    )
}

fn load_json_doc(ctx: &ExecCtx<'_, '_>, key: &[u8]) -> Result<Option<(u64, JsonValue)>> {
    let Some(meta) = load_typed_meta(ctx.overlay, key, ctx.now_ms, DataType::Json)? else {
        return Ok(None);
    };
    let expire_ms = meta_expire_ms(&meta);
    let raw = read_blob(ctx.overlay, key, &meta)?;
    let doc: JsonValue =
        serde_json::from_slice(&raw).map_err(|e| Error::Command(format!("invalid JSON: {e}")))?;
    Ok(Some((expire_ms, doc)))
}

fn write_json_doc(
    ctx: &mut ExecCtx<'_, '_>,
    key: &[u8],
    expire_ms: u64,
    doc: &JsonValue,
) -> Result<()> {
    let bytes =
        serde_json::to_vec(doc).map_err(|e| Error::Command(format!("invalid JSON: {e}")))?;
    write_blob(
        ctx.overlay,
        ctx.engine.versions(),
        ctx.now_ms,
        key,
        DataType::Json,
        expire_ms,
        &bytes,
    )
}

fn is_root(path: &str) -> bool {
    path == "$" || path == "."
}

fn extract_or_root(doc: &JsonValue, path: &str) -> Result<JsonValue> {
    if is_root(path) {
        Ok(doc.clone())
    } else {
        jsonpath::extract(doc, path)
    }
}

fn cmd_json_get(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let path = parse_path(args, 1);
    let Some((_, doc)) = load_json_doc(ctx, &args[0])? else {
        return Ok(nil_bulk());
    };
    let extracted = extract_or_root(&doc, &path)?;
    let s = serde_json::to_string(&extracted)
        .map_err(|e| Error::Command(format!("invalid JSON: {e}")))?;
    Ok(bulk_vec(s.into_bytes()))
}

fn cmd_json_mget(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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

fn cmd_json_set(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let key = &args[0];
    let path = String::from_utf8_lossy(&args[1]).to_string();
    let opts = parse_json_set_opts(&args[3..])?;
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

fn cmd_json_del(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let path = parse_path(args, 1);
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

fn cmd_json_update(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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

fn cmd_json_numincrby(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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

fn cmd_json_arrappend(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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

fn cmd_json_mset(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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

fn cmd_json_type(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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

fn cmd_json_strlen(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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

fn cmd_json_arrlen(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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

fn cmd_json_objlen(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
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

fn unwrap_single_array(val: &JsonValue) -> Option<&Vec<JsonValue>> {
    let JsonValue::Array(arr) = val else {
        return None;
    };
    if arr.len() == 1
        && let JsonValue::Array(inner) = &arr[0]
    {
        return Some(inner);
    }
    Some(arr)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::engine::{CommandEngine, ManualClock};
    use crate::storage::StorageOp;
    use crate::storage::view::tests::MemStoreView;

    fn exec(
        engine: &CommandEngine,
        base: &MemStoreView,
        cmd: &str,
        args: &[&[u8]],
    ) -> Result<RespValue> {
        let b_args: Vec<Bytes> = args.iter().map(|a| Bytes::copy_from_slice(a)).collect();
        let (resp, batch) = engine.execute(base, cmd, &b_args)?;
        for op in batch.ops() {
            match op {
                StorageOp::Put { cf, key, value } => base.insert(*cf, key, value),
                StorageOp::Delete { cf, key } => {
                    base.cfs[*cf as usize].write().remove(key);
                }
                StorageOp::DeleteRange { .. } => {}
            }
        }
        Ok(resp)
    }

    #[test]
    fn eng_json_01_to_04_crud_xe_nn_ttl_update_and_isolation() {
        let clock = Arc::new(ManualClock::new(100_000));
        let engine = CommandEngine::with_clock(1, clock.clone()).expect("engine");
        let base = MemStoreView::default();

        let d1 = br#"[{"Id":1,"Name":"alpha","Score":10,"Tags":["a"],"Version":1}]"#;
        let d2 = br#"[{"Id":1,"Name":"beta","Score":10,"Tags":["a"],"Version":2}]"#;
        exec(&engine, &base, "JSON.SET", &[b"doc", b"$", d1, b"0", b"XE"]).expect("xe ok");
        assert!(exec(&engine, &base, "JSON.SET", &[b"doc", b"$", d2, b"0", b"XE"]).is_err());
        assert_eq!(
            exec(
                &engine,
                &base,
                "JSON.SET",
                &[b"missing", b"$", d1, b"0", b"NN"]
            )
            .expect("nn miss"),
            nil_bulk()
        );

        exec(&engine, &base, "JSON.SET", &[b"doc", b"$", d2, b"2", b"NN"]).expect("nn ttl");
        assert!(matches!(
            exec(&engine, &base, "GET", &[b"doc"]),
            Err(Error::WrongType)
        ));

        exec(
            &engine,
            &base,
            "JSON.NUMINCRBY",
            &[b"doc", b"$[*].Score", b"5"],
        )
        .expect("incr");
        exec(
            &engine,
            &base,
            "JSON.ARRAPPEND",
            &[b"doc", b"$[*].Tags", br#""b""#],
        )
        .expect("arr");
        assert_eq!(
            exec(&engine, &base, "JSON.ARRLEN", &[b"doc", b"$[*].Tags"]).expect("arrlen"),
            RespValue::Integer(2)
        );

        // Optimistic lock update
        assert!(
            exec(
                &engine,
                &base,
                "JSON.UPDATE",
                &[
                    b"doc",
                    b"$[*][?(@.Version==1)]",
                    b"$[*].Name",
                    br#""stale""#,
                    b""
                ]
            )
            .is_err()
        );
        exec(
            &engine,
            &base,
            "JSON.UPDATE",
            &[
                b"doc",
                b"$[*][?(@.Version==1)]",
                b"$[*].Name",
                br#""stale""#,
                b"NN",
            ],
        )
        .expect("nn noop");
        exec(
            &engine,
            &base,
            "JSON.UPDATE",
            &[
                b"doc",
                b"$[*][?(@.Version==2)]",
                b"$[*].Name",
                br#""gamma""#,
                b"",
            ],
        )
        .expect("upd ok");
        assert!(
            matches!(exec(&engine, &base, "TTL", &[b"doc"]).expect("ttl"), RespValue::Integer(t) if t > 0)
        );

        clock.advance_ms(2_001);
        assert_eq!(
            exec(&engine, &base, "JSON.GET", &[b"doc", b"$[*]"]).expect("expired"),
            nil_bulk()
        );

        // > 32 KiB ChunkedJson
        let big_str = "x".repeat(40_000);
        let big_doc = format!(r#"{{"payload":"{big_str}"}}"#);
        exec(
            &engine,
            &base,
            "JSON.SET",
            &[b"bigj", b"$", big_doc.as_bytes()],
        )
        .expect("big json");
        assert_eq!(
            exec(&engine, &base, "JSON.STRLEN", &[b"bigj", b"$.payload"]).expect("slen"),
            RespValue::Integer(40_000)
        );
    }
}
