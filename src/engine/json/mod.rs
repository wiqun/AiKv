//! JSON.* 命令实现 (12 条), 使用独立 `DataType::Json` 与自适应 `4 KiB` 分块存储.

use bytes::Bytes;
use serde_json::Value as JsonValue;

use crate::codec::DataType;
use crate::common::{Error, Result};
use crate::engine::context::{ExecCtx, load_typed_meta, meta_expire_ms, read_blob, write_blob};
use crate::protocol::RespValue;

mod path;
mod read;
mod stream_proj;
mod write;

pub(crate) fn dispatch(ctx: &mut ExecCtx<'_, '_>, cmd: &str, args: &[Bytes]) -> Result<RespValue> {
    match cmd {
        "JSON.GET" => read::cmd_json_get(ctx, args),
        "JSON.MGET" => read::cmd_json_mget(ctx, args),
        "JSON.SET" => write::cmd_json_set(ctx, args),
        "JSON.DEL" => write::cmd_json_del(ctx, args),
        "JSON.UPDATE" => write::cmd_json_update(ctx, args),
        "JSON.NUMINCRBY" => write::cmd_json_numincrby(ctx, args),
        "JSON.ARRAPPEND" => write::cmd_json_arrappend(ctx, args),
        "JSON.MSET" => write::cmd_json_mset(ctx, args),
        "JSON.TYPE" => read::cmd_json_type(ctx, args),
        "JSON.STRLEN" => read::cmd_json_strlen(ctx, args),
        "JSON.ARRLEN" => read::cmd_json_arrlen(ctx, args),
        "JSON.OBJLEN" => read::cmd_json_objlen(ctx, args),
        _ => Err(Error::UnknownCommand(cmd.to_string())),
    }
}

pub(super) fn parse_path(args: &[Bytes], idx: usize) -> String {
    args.get(idx).map_or_else(
        || "$".to_string(),
        |b| String::from_utf8_lossy(b).to_string(),
    )
}

pub(super) fn load_json_doc(ctx: &ExecCtx<'_, '_>, key: &[u8]) -> Result<Option<(u64, JsonValue)>> {
    let Some(meta) = load_typed_meta(ctx.overlay, key, ctx.now_ms, DataType::Json)? else {
        return Ok(None);
    };
    let expire_ms = meta_expire_ms(&meta);
    let raw = read_blob(ctx.overlay, key, &meta)?;
    let doc: JsonValue =
        serde_json::from_slice(&raw).map_err(|e| Error::Command(format!("invalid JSON: {e}")))?;
    Ok(Some((expire_ms, doc)))
}

pub(super) fn write_json_doc(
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

pub(super) fn is_root(path: &str) -> bool {
    path == "$" || path == "."
}

pub(super) fn extract_or_root(doc: &JsonValue, path: &str) -> Result<JsonValue> {
    if is_root(path) {
        Ok(doc.clone())
    } else {
        path::extract(doc, path)
    }
}

pub(super) fn unwrap_single_array(val: &JsonValue) -> Option<&Vec<JsonValue>> {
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
    use crate::engine::context::nil_bulk;
    use crate::engine::tests::exec_mem as exec;
    use crate::engine::{CommandEngine, ManualClock};
    use crate::storage::MemStoreView;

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

    #[test]
    fn json_set_root_rejects_wrongtype_and_preserves_existing_key() {
        let clock = Arc::new(ManualClock::new(100_000));
        let engine = CommandEngine::with_clock(1, clock).expect("engine");
        let base = MemStoreView::default();
        exec(&engine, &base, "SET", &[b"skey", b"hello"]).expect("set");
        assert!(matches!(
            exec(&engine, &base, "JSON.SET", &[b"skey", b"$", br#"{"a":1}"#]),
            Err(Error::WrongType)
        ));
        assert_eq!(
            exec(&engine, &base, "GET", &[b"skey"]).expect("get"),
            RespValue::BulkString(Some(Bytes::from_static(b"hello")))
        );

        exec(&engine, &base, "HSET", &[b"hkey", b"f1", b"v1"]).expect("hset");
        assert!(matches!(
            exec(&engine, &base, "JSON.SET", &[b"hkey", b"$", br#"{"a":1}"#]),
            Err(Error::WrongType)
        ));
        assert_eq!(
            exec(&engine, &base, "HGET", &[b"hkey", b"f1"]).expect("hget"),
            RespValue::BulkString(Some(Bytes::from_static(b"v1")))
        );
    }

    #[test]
    fn json_set_root_noop_skip_and_ttl_change() {
        let clock = Arc::new(ManualClock::new(100_000));
        let engine = CommandEngine::with_clock(1, clock).expect("engine");
        let base = MemStoreView::default();
        let raw_args = [
            Bytes::from_static(b"jk"),
            Bytes::from_static(b"$"),
            Bytes::from_static(br#"{"v":1}"#),
        ];
        let (r1, b1) = engine.execute(&base, "JSON.SET", &raw_args).expect("first");
        assert_eq!(r1, RespValue::SimpleString("OK".into()));
        assert!(!b1.is_empty());
        base.apply_batch(&b1);

        let (r2, b2) = engine.execute(&base, "JSON.SET", &raw_args).expect("noop");
        assert_eq!(r2, RespValue::SimpleString("OK".into()));
        assert!(
            b2.is_empty(),
            "identical InlineJson overwrite must skip write"
        );

        let ttl_args = [
            Bytes::from_static(b"jk"),
            Bytes::from_static(b"$"),
            Bytes::from_static(br#"{"v":1}"#),
            Bytes::from_static(b"EX"),
            Bytes::from_static(b"60"),
        ];
        let (_, b3) = engine.execute(&base, "JSON.SET", &ttl_args).expect("ttl");
        assert!(!b3.is_empty(), "TTL change must persist");
    }
}
