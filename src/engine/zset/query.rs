//! ZSet 单点查询命令 (`ZSCORE`, `ZMSCORE`, `ZRANK`, `ZREVRANK`, `ZCARD`).

use bytes::Bytes;

use crate::codec::{SubkeyTag, encode_subkey_prefix, prefix_upper_bound};
use crate::common::{Error, Result};
use crate::engine::context::{ExecCtx, bulk_vec, format_f64, nil_bulk};
use crate::engine::zset::{load_zset_meta, read_member_score, zscore_subkey};
use crate::protocol::RespValue;
use crate::storage::{CfKind, StoreView};

pub(super) fn cmd_zscore(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let Some((_, version, _)) = load_zset_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(nil_bulk());
    };
    Ok(
        match read_member_score(ctx.overlay, &args[0], version, &args[1])? {
            Some(s) => bulk_vec(format_f64(s).into_bytes()),
            None => nil_bulk(),
        },
    )
}

pub(super) fn cmd_zmscore(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let meta = load_zset_meta(ctx.overlay, &args[0], ctx.now_ms)?;
    let members = &args[1..];
    let mut out = Vec::with_capacity(members.len());
    match meta {
        None => out.resize(members.len(), nil_bulk()),
        Some((_, version, _)) => {
            let prefix = encode_subkey_prefix(&args[0], version, SubkeyTag::ZSetMember);
            let total_len: usize = members.iter().map(|m| prefix.len() + m.len()).sum();
            let mut buf = Vec::with_capacity(total_len);
            let mut ranges = Vec::with_capacity(members.len());
            for member in members {
                let start = buf.len();
                buf.extend_from_slice(&prefix);
                buf.extend_from_slice(member);
                ranges.push((start, buf.len()));
            }
            let key_refs: Vec<&[u8]> = ranges.iter().map(|&(s, e)| &buf[s..e]).collect();
            let raws = ctx.overlay.multi_get_pinned(CfKind::Subkey, &key_refs)?;
            for raw in raws {
                match raw {
                    Some(raw) => {
                        let arr: [u8; 8] = raw
                            .as_ref()
                            .try_into()
                            .map_err(|_| Error::Codec("invalid ZSetMember score".into()))?;
                        let score = f64::from_be_bytes(arr);
                        out.push(bulk_vec(format_f64(score).into_bytes()));
                    }
                    None => out.push(nil_bulk()),
                }
            }
        }
    }
    Ok(RespValue::Array(Some(out)))
}

pub(super) fn cmd_zrank(ctx: &ExecCtx<'_, '_>, args: &[Bytes], reverse: bool) -> Result<RespValue> {
    let Some((_, version, _)) = load_zset_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(nil_bulk());
    };
    let Some(target_score) = read_member_score(ctx.overlay, &args[0], version, &args[1])? else {
        return Ok(nil_bulk());
    };
    let target_sk = zscore_subkey(&args[0], version, target_score, &args[1])?;
    let prefix = encode_subkey_prefix(&args[0], version, SubkeyTag::ZSetScore);
    let end = prefix_upper_bound(&prefix);
    let mut rank = 0i64;
    let mut found = false;
    ctx.overlay.scan_range(
        CfKind::Subkey,
        &prefix,
        end.as_deref(),
        reverse,
        &mut |k, _| {
            if k == target_sk.as_slice() {
                found = true;
                return Ok(false);
            }
            rank += 1;
            Ok(true)
        },
    )?;
    Ok(if found {
        RespValue::Integer(rank)
    } else {
        nil_bulk()
    })
}

pub(super) fn cmd_zcard(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let Some((_, _, size)) = load_zset_meta(ctx.overlay, &args[0], ctx.now_ms)? else {
        return Ok(RespValue::Integer(0));
    };
    Ok(RespValue::Integer(size as i64))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use bytes::Bytes;

    use super::*;
    use crate::engine::tests::exec_mem as exec;
    use crate::engine::{CommandEngine, ManualClock};
    use crate::storage::{MemStoreView, TxOverlay};

    #[test]
    fn eng_zset_03_zmscore_batch_expired_wrongtype_and_overlay() {
        let clock = Arc::new(ManualClock::new(1_000));
        let engine = CommandEngine::with_clock(1, clock.clone()).expect("engine");
        let base = MemStoreView::default();

        exec(
            &engine,
            &base,
            "ZADD",
            &[b"z", b"1.5", b"m1", b"2", b"m2", b"3", b"m3"],
        )
        .expect("zadd");
        assert_eq!(
            exec(
                &engine,
                &base,
                "ZMSCORE",
                &[b"z", b"m1", b"missing", b"m2", b"m1"]
            )
            .expect("zmscore"),
            RespValue::Array(Some(vec![
                bulk_vec(b"1.5".to_vec()),
                nil_bulk(),
                bulk_vec(b"2".to_vec()),
                bulk_vec(b"1.5".to_vec()),
            ]))
        );
        assert_eq!(
            exec(&engine, &base, "ZMSCORE", &[b"missing", b"m1", b"m2"]).expect("zmscore missing"),
            RespValue::Array(Some(vec![nil_bulk(), nil_bulk()]))
        );
        exec(&engine, &base, "SET", &[b"str", b"v"]).expect("set str");
        assert!(matches!(
            exec(&engine, &base, "ZMSCORE", &[b"str", b"m1"]),
            Err(Error::WrongType)
        ));
        exec(&engine, &base, "ZADD", &[b"ze", b"1", b"m"]).expect("zadd ze");
        exec(&engine, &base, "EXPIRE", &[b"ze", b"1"]).expect("expire ze");
        clock.advance_ms(2_000);
        assert_eq!(
            exec(&engine, &base, "ZMSCORE", &[b"ze", b"m"]).expect("zmscore expired"),
            RespValue::Array(Some(vec![nil_bulk()]))
        );

        let mut ov = TxOverlay::new(&base);
        let zadd = [
            Bytes::from_static(b"ov"),
            Bytes::from_static(b"4"),
            Bytes::from_static(b"m4"),
        ];
        engine
            .execute_in_overlay(&mut ov, "ZADD", &zadd)
            .expect("overlay zadd");
        let query = [
            Bytes::from_static(b"ov"),
            Bytes::from_static(b"m4"),
            Bytes::from_static(b"missing"),
        ];
        assert_eq!(
            engine
                .execute_in_overlay(&mut ov, "ZMSCORE", &query)
                .expect("overlay zmscore"),
            RespValue::Array(Some(vec![bulk_vec(b"4".to_vec()), nil_bulk(),]))
        );
    }
}
