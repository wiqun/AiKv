//! String 类命令实现 (19 条): `GET`/`SET`/`MGET`/`MSET`/`SETRANGE`/`APPEND`/`INCR*` 等.

use bytes::Bytes;

use crate::common::{Error, Result};
use crate::engine::context::ExecCtx;
use crate::protocol::RespValue;

mod basic;
mod numeric;
mod range;

pub(crate) fn batch_get(
    view: &dyn crate::storage::StoreView,
    metrics: Option<&crate::common::ServerMetrics>,
    keys: &[&[u8]],
    now_ms: u64,
) -> Vec<Result<RespValue>> {
    basic::batch_get(view, metrics, keys, now_ms)
}

pub(crate) fn dispatch(ctx: &mut ExecCtx<'_, '_>, cmd: &str, args: &[Bytes]) -> Result<RespValue> {
    match cmd {
        "GET" => basic::cmd_get(ctx, args),
        "SET" => basic::cmd_set(ctx, args),
        "SETNX" => basic::cmd_setnx(ctx, args),
        "SETEX" => basic::cmd_setex(ctx, args, 1000),
        "PSETEX" => basic::cmd_setex(ctx, args, 1),
        "GETSET" => basic::cmd_getset(ctx, args),
        "MGET" => basic::cmd_mget(ctx, args),
        "MSET" => basic::cmd_mset(ctx, args),
        "MSETNX" => basic::cmd_msetnx(ctx, args),
        "STRLEN" => range::cmd_strlen(ctx, args),
        "GETRANGE" | "SUBSTR" => range::cmd_getrange(ctx, args),
        "SETRANGE" => range::cmd_setrange(ctx, args),
        "APPEND" => range::cmd_append(ctx, args),
        "INCR" => numeric::cmd_incr_by(ctx, &args[0], 1),
        "DECR" => numeric::cmd_incr_by(ctx, &args[0], -1),
        "INCRBY" => numeric::cmd_incrby_arg(ctx, args, false),
        "DECRBY" => numeric::cmd_incrby_arg(ctx, args, true),
        "INCRBYFLOAT" => numeric::cmd_incrbyfloat(ctx, args),
        _ => Err(Error::UnknownCommand(cmd.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::codec::{MetaValue, encode_meta_key};
    use crate::common::{CHUNKED_STRING_SEGMENT_BYTES, INLINE_STRING_THRESHOLD_BYTES};
    use crate::engine::tests::exec_mem as exec;
    use crate::engine::{CommandEngine, ManualClock};
    use crate::storage::{CfKind, MemStoreView, StoreView, TxOverlay};

    fn new_engine() -> (CommandEngine, Arc<ManualClock>) {
        let clock = Arc::new(ManualClock::new(1_000_000));
        let engine = CommandEngine::with_clock(1, clock.clone()).expect("engine");
        (engine, clock)
    }

    #[test]
    fn eng_str_01_set_ttl_drop_vs_keepttl_and_rmw_preserve() {
        let (engine, clock) = new_engine();
        let base = MemStoreView::default();

        assert_eq!(
            exec(&engine, &base, "SET", &[b"k", b"v1", b"EX", b"30", b"NX"]).expect("nx"),
            RespValue::SimpleString("OK".into())
        );
        assert_eq!(
            exec(&engine, &base, "TTL", &[b"k"]).expect("ttl1"),
            RespValue::Integer(30)
        );
        assert_eq!(
            exec(&engine, &base, "SET", &[b"k", b"v2"]).expect("bare set"),
            RespValue::SimpleString("OK".into())
        );
        assert_eq!(
            exec(&engine, &base, "TTL", &[b"k"]).expect("ttl cleared"),
            RespValue::Integer(-1)
        );

        exec(&engine, &base, "SET", &[b"k", b"10", b"EX", b"20"]).expect("with ex");
        exec(&engine, &base, "SET", &[b"k", b"15", b"KEEPTTL"]).expect("keepttl");
        assert_eq!(
            exec(&engine, &base, "TTL", &[b"k"]).expect("ttl kept"),
            RespValue::Integer(20)
        );
        assert_eq!(
            exec(&engine, &base, "INCRBY", &[b"k", b"5"]).expect("incr"),
            RespValue::Integer(20)
        );
        assert_eq!(
            exec(&engine, &base, "APPEND", &[b"k", b"0"]).expect("append"),
            RespValue::Integer(3)
        );
        assert_eq!(
            exec(&engine, &base, "SETRANGE", &[b"k", b"1", b"9"]).expect("setrange"),
            RespValue::Integer(3)
        );
        assert_eq!(
            exec(&engine, &base, "TTL", &[b"k"]).expect("ttl preserved"),
            RespValue::Integer(20)
        );

        clock.advance_ms(20_001);
        assert_eq!(
            exec(&engine, &base, "GET", &[b"k"]).expect("expired"),
            RespValue::BulkString(None)
        );
    }

    #[test]
    fn eng_str_02_inline_and_chunked_1_5mib_partial_rw() {
        let (engine, _) = new_engine();
        let base = MemStoreView::default();

        // 16 KiB stays InlineString
        let blob16 = vec![b'A'; 16 * 1024];
        exec(&engine, &base, "SET", &[b"b16", &blob16]).expect("set 16k");
        let meta16 = MetaValue::decode(
            &base
                .get_pinned(CfKind::Meta, &encode_meta_key(b"b16"))
                .expect("pin")
                .expect("exists"),
        )
        .expect("dec");
        assert!(matches!(meta16, MetaValue::InlineString { .. }));

        // 1.5 MiB sparse SETRANGE promotes to ChunkedString and only writes touched 4 KiB chunk
        let off = 1_572_864 - 12;
        let off_s = off.to_string();
        assert!(off > INLINE_STRING_THRESHOLD_BYTES);
        let (_, batch) = engine
            .execute(
                &base,
                "SETRANGE",
                &[
                    Bytes::from_static(b"big"),
                    Bytes::from(off_s.clone()),
                    Bytes::from_static(b"123456789012"),
                ],
            )
            .expect("big setrange");
        assert_eq!(batch.len(), 2); // 1 Subkey chunk + 1 MetaCF
        exec(
            &engine,
            &base,
            "SETRANGE",
            &[b"big", off_s.as_bytes(), b"123456789012"],
        )
        .expect("apply");

        let end_s = (1_572_864 - 1).to_string();
        assert_eq!(
            exec(
                &engine,
                &base,
                "GETRANGE",
                &[b"big", off_s.as_bytes(), end_s.as_bytes()]
            )
            .expect("getrange"),
            RespValue::BulkString(Some(Bytes::from_static(b"123456789012")))
        );
        assert_eq!(
            exec(&engine, &base, "GETRANGE", &[b"big", b"0", b"3"]).expect("hole"),
            RespValue::BulkString(Some(Bytes::from_static(&[0u8; 4])))
        );
        assert_eq!(CHUNKED_STRING_SEGMENT_BYTES, 4096);
    }

    #[test]
    fn eng_str_03_binary_key_0x01_and_msetnx_atomicity() {
        let (engine, _) = new_engine();
        let base = MemStoreView::default();

        let bin_k = b"ok\x01str";
        let bin_v = b"\x00\x01\xffhello";
        exec(&engine, &base, "SET", &[bin_k, bin_v]).expect("bin set");
        assert_eq!(
            exec(&engine, &base, "GET", &[bin_k]).expect("bin get"),
            RespValue::BulkString(Some(Bytes::from_static(bin_v)))
        );

        assert_eq!(
            exec(
                &engine,
                &base,
                "MSETNX",
                &[bin_k, b"new", b"fresh_key", b"val"]
            )
            .expect("msetnx fail"),
            RespValue::Integer(0)
        );
        assert_eq!(
            exec(&engine, &base, "GET", &[b"fresh_key"]).expect("not written"),
            RespValue::BulkString(None)
        );
    }

    #[test]
    fn eng_str_04_mget_batch_inline_chunked_expired_missing_and_wrongtype() {
        let (engine, clock) = new_engine();
        let base = MemStoreView::default();

        exec(&engine, &base, "SET", &[b"s_inline", b"v1"]).expect("set inline");
        let big = vec![b'Z'; INLINE_STRING_THRESHOLD_BYTES + 128];
        exec(&engine, &base, "SET", &[b"s_chunked", &big]).expect("set chunked");
        exec(&engine, &base, "SET", &[b"s_exp", b"temp", b"PX", b"100"]).expect("set exp");
        exec(&engine, &base, "HSET", &[b"s_hash", b"f", b"v"]).expect("hset");
        clock.advance_ms(200);

        let reply = exec(
            &engine,
            &base,
            "MGET",
            &[b"s_inline", b"s_chunked", b"s_exp", b"s_missing", b"s_hash"],
        )
        .expect("mget");
        assert_eq!(
            reply,
            RespValue::Array(Some(vec![
                RespValue::BulkString(Some(Bytes::from_static(b"v1"))),
                RespValue::BulkString(Some(Bytes::from(big))),
                RespValue::BulkString(None),
                RespValue::BulkString(None),
                RespValue::BulkString(None),
            ]))
        );
    }

    #[test]
    fn eng_str_05_incr_edge_ttl_chunked_and_errors() {
        let (engine, clock) = new_engine();
        let base = MemStoreView::default();

        assert_eq!(
            exec(&engine, &base, "INCR", &[b"n"]).expect("incr missing"),
            RespValue::Integer(1)
        );
        assert_eq!(
            exec(&engine, &base, "INCRBY", &[b"n", b"41"]).expect("incrby"),
            RespValue::Integer(42)
        );
        assert_eq!(
            exec(&engine, &base, "DECR", &[b"n"]).expect("decr"),
            RespValue::Integer(41)
        );
        assert_eq!(
            exec(&engine, &base, "DECRBY", &[b"n", b"40"]).expect("decrby"),
            RespValue::Integer(1)
        );

        exec(&engine, &base, "SET", &[b"ttl", b"10", b"EX", b"50"]).expect("set ttl");
        assert_eq!(
            exec(&engine, &base, "INCR", &[b"ttl"]).expect("incr ttl"),
            RespValue::Integer(11)
        );
        assert_eq!(
            exec(&engine, &base, "TTL", &[b"ttl"]).expect("ttl"),
            RespValue::Integer(50)
        );

        exec(&engine, &base, "SET", &[b"exp", b"5", b"PX", b"10"]).expect("set exp");
        clock.advance_ms(20);
        assert_eq!(
            exec(&engine, &base, "INCR", &[b"exp"]).expect("incr expired"),
            RespValue::Integer(1)
        );

        exec(&engine, &base, "SET", &[b"notint", b"abc"]).expect("set bad");
        assert!(matches!(
            exec(&engine, &base, "INCR", &[b"notint"]),
            Err(Error::NotInteger)
        ));
        exec(&engine, &base, "SET", &[b"max", b"9223372036854775807"]).expect("set max");
        assert!(matches!(
            exec(&engine, &base, "INCR", &[b"max"]),
            Err(Error::NotInteger)
        ));
        exec(&engine, &base, "HSET", &[b"hash", b"f", b"v"]).expect("hset");
        assert!(matches!(
            exec(&engine, &base, "INCR", &[b"hash"]),
            Err(Error::WrongType)
        ));

        let big = vec![0u8; INLINE_STRING_THRESHOLD_BYTES + 64];
        exec(&engine, &base, "SET", &[b"chunked", &big]).expect("set chunked");
        assert!(matches!(
            exec(&engine, &base, "INCR", &[b"chunked"]),
            Err(Error::NotInteger)
        ));
    }

    #[test]
    fn eng_str_06_mget_overlay_uncommitted_duplicate_and_order() {
        let engine = CommandEngine::new(1).expect("engine");
        let base = MemStoreView::default();
        let mut ov = TxOverlay::new(&base);
        for (key, val) in [
            (b"a".as_slice(), b"v1".as_slice()),
            (b"b".as_slice(), b"v2".as_slice()),
        ] {
            let args = [Bytes::copy_from_slice(key), Bytes::copy_from_slice(val)];
            engine
                .execute_in_overlay(&mut ov, "SET", &args)
                .expect("overlay set");
        }
        let args = [
            Bytes::from_static(b"a"),
            Bytes::from_static(b"missing"),
            Bytes::from_static(b"b"),
            Bytes::from_static(b"a"),
        ];
        let reply = engine
            .execute_in_overlay(&mut ov, "MGET", &args)
            .expect("overlay mget");
        assert_eq!(
            reply,
            RespValue::Array(Some(vec![
                RespValue::BulkString(Some(Bytes::from_static(b"v1"))),
                RespValue::BulkString(None),
                RespValue::BulkString(Some(Bytes::from_static(b"v2"))),
                RespValue::BulkString(Some(Bytes::from_static(b"v1"))),
            ]))
        );
    }
}
