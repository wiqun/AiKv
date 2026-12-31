//! Set 类命令实现 (8 条), 基于统一 `MetaKey + CollectionVersion + SubkeyTag::Set`.

use bytes::Bytes;

use crate::codec::{
    DataType, MetaValue, SubkeyTag, decode_subkey, encode_meta_key, encode_subkey_prefix,
    prefix_upper_bound,
};
use crate::common::{Error, Result};
use crate::engine::context::{ExecCtx, bulk_vec, load_typed_meta, parse_u64};
use crate::engine::key::scan::parse_scan_options;
use crate::protocol::RespValue;
use crate::pubsub::glob_match;
use crate::storage::{CfKind, StoreView};

mod basic;
mod sample;

pub(crate) fn dispatch(ctx: &mut ExecCtx<'_, '_>, cmd: &str, args: &[Bytes]) -> Result<RespValue> {
    match cmd {
        "SADD" => basic::cmd_sadd(ctx, args),
        "SREM" => basic::cmd_srem(ctx, args),
        "SISMEMBER" => basic::cmd_sismember(ctx, args),
        "SMISMEMBER" => basic::cmd_smismember(ctx, args),
        "SMEMBERS" => basic::cmd_smembers(ctx, args),
        "SCARD" => basic::cmd_scard(ctx, args),
        "SPOP" => sample::cmd_spop(ctx, args),
        "SRANDMEMBER" => sample::cmd_srandmember(ctx, args),
        "SSCAN" => cmd_sscan(ctx, args),
        _ => Err(Error::UnknownCommand(cmd.to_string())),
    }
}

fn cmd_sscan(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let cursor = parse_u64(&args[1])? as usize;
    let (pattern, count, _) = parse_scan_options(&args[2..], false)?;
    let Some((_, version, _)) = load_set_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(RespValue::Array(Some(vec![
            bulk_vec(b"0".to_vec()),
            RespValue::Array(Some(Vec::new())),
        ])));
    };
    let members: Vec<Vec<u8>> = scan_members(ctx.overlay, &args[0], version)?
        .into_iter()
        .filter(|m| {
            pattern
                .as_deref()
                .is_none_or(|pat| glob_match(pat, m.as_slice()))
        })
        .collect();
    if cursor >= members.len() {
        return Ok(RespValue::Array(Some(vec![
            bulk_vec(b"0".to_vec()),
            RespValue::Array(Some(Vec::new())),
        ])));
    }
    let end = cursor.saturating_add(count).min(members.len());
    let next_cursor = if end >= members.len() { 0 } else { end };
    let batch = members[cursor..end].iter().cloned().map(bulk_vec).collect();
    Ok(RespValue::Array(Some(vec![
        bulk_vec(next_cursor.to_string().into_bytes()),
        RespValue::Array(Some(batch)),
    ])))
}

pub(super) fn load_set_meta(
    view: &dyn StoreView,
    key: &[u8],
    now_ms: u64,
) -> Result<Option<(u64, u64, u64)>> {
    let Some(meta) = load_typed_meta(view, key, now_ms, DataType::Set)? else {
        return Ok(None);
    };
    match meta {
        MetaValue::Set {
            expire_ms,
            version,
            size,
        } => Ok(Some((expire_ms, version, size))),
        _ => Err(Error::WrongType),
    }
}

pub(super) fn save_set_meta(
    ctx: &mut ExecCtx<'_, '_>,
    key: &[u8],
    expire_ms: u64,
    version: u64,
    size: u64,
) {
    let mk = encode_meta_key(key);
    if size == 0 {
        ctx.overlay.delete(CfKind::Meta, mk);
    } else {
        let meta = MetaValue::Set {
            expire_ms,
            version,
            size,
        };
        ctx.overlay.put(CfKind::Meta, mk, meta.encode());
    }
}

pub(super) fn scan_members(view: &dyn StoreView, key: &[u8], version: u64) -> Result<Vec<Vec<u8>>> {
    let prefix = encode_subkey_prefix(key, version, SubkeyTag::Set);
    let end = prefix_upper_bound(&prefix);
    let mut members = Vec::new();
    view.scan_range(
        CfKind::Subkey,
        &prefix,
        end.as_deref(),
        false,
        &mut |k, _| {
            let dec = decode_subkey(k)?;
            members.push(dec.payload.to_vec());
            Ok(true)
        },
    )?;
    Ok(members)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use bytes::Bytes;

    use super::*;
    use crate::engine::tests::exec_mem as exec;
    use crate::engine::{CommandEngine, ManualClock};
    use crate::storage::{MemStoreView, StoreView, TxOverlay};

    #[test]
    fn eng_set_01_all_cmds_and_empty_cleanup() {
        let engine = CommandEngine::new(1).expect("engine");
        let base = MemStoreView::default();

        assert_eq!(
            exec(&engine, &base, "SADD", &[b"s", b"a", b"b", b"c", b"a"]).expect("sadd"),
            RespValue::Integer(3)
        );
        assert_eq!(
            exec(&engine, &base, "SCARD", &[b"s"]).expect("scard"),
            RespValue::Integer(3)
        );
        assert_eq!(
            exec(&engine, &base, "SISMEMBER", &[b"s", b"b"]).expect("ism"),
            RespValue::Integer(1)
        );
        assert_eq!(
            exec(&engine, &base, "SMISMEMBER", &[b"s", b"a", b"z"]).expect("mism"),
            RespValue::Array(Some(vec![RespValue::Integer(1), RespValue::Integer(0)]))
        );
        let RespValue::Array(Some(rand_neg)) =
            exec(&engine, &base, "SRANDMEMBER", &[b"s", b"-5"]).expect("rand")
        else {
            panic!("array");
        };
        assert_eq!(rand_neg.len(), 5);
        assert!(
            matches!(exec(&engine, &base, "SPOP", &[b"s", b"2"]).expect("spop"), RespValue::Array(Some(v)) if v.len() == 2)
        );
        assert_eq!(
            exec(&engine, &base, "SCARD", &[b"s"]).expect("scard1"),
            RespValue::Integer(1)
        );
        let _ = exec(&engine, &base, "SPOP", &[b"s"]).expect("spop1");
        assert!(
            base.get_pinned(CfKind::Meta, &encode_meta_key(b"s"))
                .expect("get")
                .is_none()
        );
    }

    #[test]
    fn eng_set_02_sscan_pagination_and_match() {
        let engine = CommandEngine::new(1).expect("engine");
        let base = MemStoreView::default();

        for i in 0..35 {
            let m = format!("m:{i:02}");
            exec(&engine, &base, "SADD", &[b"ss", m.as_bytes()]).expect("sadd");
        }

        let mut cursor = b"0".to_vec();
        let mut collected = std::collections::HashSet::new();
        loop {
            let RespValue::Array(Some(parts)) = exec(
                &engine,
                &base,
                "SSCAN",
                &[b"ss", &cursor, b"MATCH", b"m:*", b"COUNT", b"10"],
            )
            .expect("sscan") else {
                panic!("sscan array");
            };
            let RespValue::BulkString(Some(next_cur)) = &parts[0] else {
                panic!("cursor");
            };
            let RespValue::Array(Some(items)) = &parts[1] else {
                panic!("items");
            };
            for item in items {
                let RespValue::BulkString(Some(m)) = item else {
                    panic!("member");
                };
                collected.insert(m.to_vec());
            }
            if next_cur.as_ref() == b"0" {
                break;
            }
            cursor = next_cur.to_vec();
        }
        assert_eq!(collected.len(), 35);
    }

    #[test]
    fn eng_set_02_smismember_batch_expired_wrongtype_and_overlay() {
        let clock = Arc::new(ManualClock::new(1_000));
        let engine = CommandEngine::with_clock(1, clock.clone()).expect("engine");
        let base = MemStoreView::default();

        exec(&engine, &base, "SADD", &[b"s", b"a", b"b", b"c"]).expect("sadd");
        assert_eq!(
            exec(
                &engine,
                &base,
                "SMISMEMBER",
                &[b"s", b"a", b"z", b"b", b"a"]
            )
            .expect("smismember"),
            RespValue::Array(Some(vec![
                RespValue::Integer(1),
                RespValue::Integer(0),
                RespValue::Integer(1),
                RespValue::Integer(1),
            ]))
        );
        assert_eq!(
            exec(&engine, &base, "SMISMEMBER", &[b"missing", b"a", b"b"])
                .expect("smismember missing"),
            RespValue::Array(Some(vec![RespValue::Integer(0), RespValue::Integer(0),]))
        );
        exec(&engine, &base, "SET", &[b"str", b"v"]).expect("set str");
        assert!(matches!(
            exec(&engine, &base, "SMISMEMBER", &[b"str", b"a"]),
            Err(Error::WrongType)
        ));
        exec(&engine, &base, "SADD", &[b"se", b"a"]).expect("sadd se");
        exec(&engine, &base, "EXPIRE", &[b"se", b"1"]).expect("expire se");
        clock.advance_ms(2_000);
        assert_eq!(
            exec(&engine, &base, "SMISMEMBER", &[b"se", b"a"]).expect("smismember expired"),
            RespValue::Array(Some(vec![RespValue::Integer(0)]))
        );

        let mut ov = TxOverlay::new(&base);
        let sadd = [
            Bytes::from_static(b"ovs"),
            Bytes::from_static(b"x"),
            Bytes::from_static(b"y"),
        ];
        engine
            .execute_in_overlay(&mut ov, "SADD", &sadd)
            .expect("overlay sadd");
        let query = [
            Bytes::from_static(b"ovs"),
            Bytes::from_static(b"y"),
            Bytes::from_static(b"z"),
        ];
        assert_eq!(
            engine
                .execute_in_overlay(&mut ov, "SMISMEMBER", &query)
                .expect("overlay smismember"),
            RespValue::Array(Some(vec![RespValue::Integer(1), RespValue::Integer(0),]))
        );
    }
}
