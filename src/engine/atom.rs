//! `ATOM.EXEC` 同槽多键原子批执行与动态键提取.

use bytes::Bytes;
use rustc_hash::FxHashSet;

use crate::common::{Error, Result, check_arity, extract_keys, lookup_bytes};
use crate::engine::context::{ExecCtx, apply_batch_to_overlay};
use crate::protocol::RespValue;
use crate::storage::TxOverlay;

type ParsedBatch = Vec<(String, Vec<Bytes>)>;

fn parse_json_batch(json_batch: &[u8]) -> Result<ParsedBatch> {
    let value: serde_json::Value = serde_json::from_slice(json_batch)
        .map_err(|e| Error::Command(format!("invalid JSON batch: {e}")))?;
    let rows = value
        .as_array()
        .ok_or_else(|| Error::Command("invalid JSON batch: expected array of arrays".into()))?;
    let mut cmds = Vec::with_capacity(rows.len());
    for row in rows {
        let items = row
            .as_array()
            .ok_or_else(|| Error::Command("invalid JSON batch: expected array of arrays".into()))?;
        if items.len() < 2 {
            return Err(Error::Command("invalid command in batch".into()));
        }
        let cmd_name = scalar_to_string(&items[0])?;
        let mut args = Vec::with_capacity(items.len() - 1);
        for item in &items[1..] {
            args.push(Bytes::from(scalar_to_string(item)?));
        }
        cmds.push((cmd_name, args));
    }
    Ok(cmds)
}

fn scalar_to_string(val: &serde_json::Value) -> Result<String> {
    match val {
        serde_json::Value::String(s) => Ok(s.clone()),
        serde_json::Value::Number(n) => Ok(n.to_string()),
        serde_json::Value::Bool(b) => Ok(b.to_string()),
        serde_json::Value::Null => Ok(String::new()),
        _ => Err(Error::Command(
            "invalid JSON batch: command arguments must be scalars".into(),
        )),
    }
}

/// 解析 `ATOM.EXEC` JSON 批命令并提取全部目标键 (供编排层锁与槽校验).
pub fn extract_atom_exec_keys(json_batch: &[u8]) -> Result<Vec<Vec<u8>>> {
    let cmds = parse_json_batch(json_batch)?;
    let mut all_keys = Vec::new();
    for (cmd_name, args) in &cmds {
        let meta = lookup_bytes(cmd_name.as_bytes())
            .ok_or_else(|| Error::UnknownCommand(cmd_name.clone()))?;
        if meta.name == "ATOM.EXEC" {
            return Err(Error::Command("nested ATOM.EXEC is not allowed".into()));
        }
        check_arity(meta, args.len() + 1)?;
        let arg_slices: Vec<&[u8]> = args.iter().map(Bytes::as_ref).collect();
        for k in extract_keys(meta, &arg_slices)? {
            all_keys.push(k.to_vec());
        }
    }
    Ok(all_keys)
}

fn ensure_no_duplicate_keys(cmds: &ParsedBatch) -> Result<()> {
    let mut seen: FxHashSet<Vec<u8>> = FxHashSet::default();
    for (cmd_name, args) in cmds {
        let meta = lookup_bytes(cmd_name.as_bytes())
            .ok_or_else(|| Error::UnknownCommand(cmd_name.clone()))?;
        if meta.name == "ATOM.EXEC" {
            return Err(Error::Command("nested ATOM.EXEC is not allowed".into()));
        }
        check_arity(meta, args.len() + 1)?;
        let arg_slices: Vec<&[u8]> = args.iter().map(Bytes::as_ref).collect();
        for k in extract_keys(meta, &arg_slices)? {
            if !seen.insert(k.to_vec()) {
                return Err(Error::Command("duplicate key in batch".into()));
            }
        }
    }
    Ok(())
}

pub(crate) fn dispatch(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let cmds = parse_json_batch(&args[0])?;
    if cmds.is_empty() {
        return Ok(RespValue::Array(Some(Vec::new())));
    }
    ensure_no_duplicate_keys(&cmds)?;

    let mut child = TxOverlay::new(&*ctx.overlay);
    let mut results = Vec::with_capacity(cmds.len());
    for (cmd_name, cmd_args) in cmds {
        let resp = ctx
            .engine
            .execute_in_overlay(&mut child, &cmd_name, &cmd_args)?;
        if let RespValue::Error(msg) = resp {
            return Err(Error::Command(msg));
        }
        results.push(resp);
    }
    let batch = child.into_batch();
    apply_batch_to_overlay(ctx.overlay, batch)?;
    Ok(RespValue::Array(Some(results)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::CommandEngine;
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
    fn eng_atom_01_02_commit_rollback_dup_and_extract() {
        let engine = CommandEngine::new(1).expect("engine");
        let base = MemStoreView::default();

        exec(
            &engine,
            &base,
            "JSON.SET",
            &[b"k1", b"$", br#"[{"Version":1,"Val":10}]"#, b"30"],
        )
        .expect("s1");
        exec(
            &engine,
            &base,
            "JSON.SET",
            &[b"k2", b"$", br#"[{"Version":1,"Val":20}]"#, b"30"],
        )
        .expect("s2");

        let ok_batch = br#"[
            ["JSON.UPDATE","k1","$[*][?(@.Version==1)]","$[*].Val","11","$[*].Version","2",""],
            ["JSON.UPDATE","k2","$[*][?(@.Version==1)]","$[*].Val","21","$[*].Version","2",""]
        ]"#;
        let keys = extract_atom_exec_keys(ok_batch).expect("extract");
        assert_eq!(keys, vec![b"k1".to_vec(), b"k2".to_vec()]);
        exec(&engine, &base, "ATOM.EXEC", &[ok_batch]).expect("commit");
        assert!(
            matches!(exec(&engine, &base, "TTL", &[b"k1"]).expect("ttl"), RespValue::Integer(t) if t > 0)
        );

        // Second subcommand fails -> first subcommand rolled back cleanly
        let fail_batch = br#"[
            ["JSON.UPDATE","k1","$[*][?(@.Version==2)]","$[*].Val","99","$[*].Version","3",""],
            ["JSON.UPDATE","k2","$[*][?(@.Version==99)]","$[*].Val","99","$[*].Version","3",""]
        ]"#;
        assert!(exec(&engine, &base, "ATOM.EXEC", &[fail_batch]).is_err());
        let RespValue::BulkString(Some(k1_now)) =
            exec(&engine, &base, "JSON.GET", &[b"k1", b"$[*]"]).expect("get")
        else {
            panic!("bulk");
        };
        assert!(String::from_utf8_lossy(&k1_now).contains("\"Val\":11"));

        // Duplicate key rejected
        let dup_batch = br#"[["JSON.NUMINCRBY","k1","$[*].Version","1"],["JSON.NUMINCRBY","k1","$[*].Version","2"]]"#;
        assert!(exec(&engine, &base, "ATOM.EXEC", &[dup_batch]).is_err());

        // Nested ATOM.EXEC rejected
        let nested = br#"[["ATOM.EXEC","[]"]]"#;
        assert!(extract_atom_exec_keys(nested).is_err());
    }
}
