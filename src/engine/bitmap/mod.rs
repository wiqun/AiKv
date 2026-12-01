//! Bitmap 类命令实现 (`SETBIT`/`GETBIT`/`BITCOUNT`/`BITPOS`/`BITOP`, `BITFIELD` 委托至 `bitfield.rs`).

use bytes::Bytes;

use crate::common::{Error, Result};
use crate::engine::context::ExecCtx;
use crate::protocol::RespValue;

mod bitfield;
mod ops;

pub(crate) fn dispatch(ctx: &mut ExecCtx<'_, '_>, cmd: &str, args: &[Bytes]) -> Result<RespValue> {
    match cmd {
        "SETBIT" => ops::cmd_setbit(ctx, args),
        "GETBIT" => ops::cmd_getbit(ctx, args),
        "BITCOUNT" => ops::cmd_bitcount(ctx, args),
        "BITPOS" => ops::cmd_bitpos(ctx, args),
        "BITOP" => ops::cmd_bitop(ctx, args),
        "BITFIELD" => bitfield::cmd_bitfield(ctx, args, false),
        "BITFIELD_RO" => bitfield::cmd_bitfield(ctx, args, true),
        _ => Err(Error::UnknownCommand(cmd.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::{CHUNKED_STRING_SEGMENT_BYTES, is_bitfield_lsb_first};
    use crate::engine::CommandEngine;
    use crate::engine::tests::exec_mem as exec;
    use crate::storage::MemStoreView;

    #[test]
    fn eng_bit_01_spacetime_bitmap_and_msb_lsb_switch() {
        let engine = CommandEngine::new(1).expect("engine");
        let base = MemStoreView::default();

        let l2_bit = 5u64;
        let l1_bit = 32 * 8 + l2_bit * (768 * 8) + 17;
        exec(
            &engine,
            &base,
            "SETBIT",
            &[b"sp", l2_bit.to_string().as_bytes(), b"1"],
        )
        .expect("l2");
        exec(
            &engine,
            &base,
            "SETBIT",
            &[b"sp", l1_bit.to_string().as_bytes(), b"1"],
        )
        .expect("l1");

        let RespValue::Array(Some(got)) =
            exec(&engine, &base, "BITFIELD", &[b"sp", b"GET", b"u8", b"0"]).expect("bf")
        else {
            panic!("expected array");
        };
        let RespValue::Integer(byte0) = got[0] else {
            panic!("expected int");
        };
        if is_bitfield_lsb_first() {
            assert_eq!((byte0 as u8).reverse_bits(), 0x04);
        } else {
            assert_eq!(byte0, 0x04);
        }

        let seg_start = (32 * 8 + l2_bit * (768 * 8)).to_string();
        let seg_end = (32 * 8 + l2_bit * (768 * 8) + 768 * 8 - 1).to_string();
        assert_eq!(
            exec(
                &engine,
                &base,
                "BITPOS",
                &[
                    b"sp",
                    b"1",
                    seg_start.as_bytes(),
                    seg_end.as_bytes(),
                    b"BIT"
                ]
            )
            .expect("bitpos"),
            RespValue::Integer(l1_bit as i64)
        );
        exec(
            &engine,
            &base,
            "SETBIT",
            &[b"sp", l1_bit.to_string().as_bytes(), b"0"],
        )
        .expect("clear");
        assert_eq!(
            exec(
                &engine,
                &base,
                "BITPOS",
                &[
                    b"sp",
                    b"1",
                    seg_start.as_bytes(),
                    seg_end.as_bytes(),
                    b"BIT"
                ]
            )
            .expect("bitpos -1"),
            RespValue::Integer(-1)
        );
    }

    #[test]
    fn eng_bit_02_overflow_modes_ro_and_ttl_preserve() {
        let engine = CommandEngine::new(1).expect("engine");
        let base = MemStoreView::default();

        exec(&engine, &base, "SET", &[b"bf", b"\x00\x00", b"EX", b"60"]).expect("set");
        let res = exec(
            &engine,
            &base,
            "BITFIELD",
            &[
                b"bf",
                b"OVERFLOW",
                b"SAT",
                b"SET",
                b"u8",
                b"0",
                b"300",
                b"OVERFLOW",
                b"FAIL",
                b"INCRBY",
                b"u8",
                b"0",
                b"1",
                b"OVERFLOW",
                b"WRAP",
                b"INCRBY",
                b"u8",
                b"0",
                b"1",
            ],
        )
        .expect("bf ops");
        assert_eq!(
            res,
            RespValue::Array(Some(vec![
                RespValue::Integer(0),
                RespValue::BulkString(None),
                RespValue::Integer(0),
            ]))
        );
        assert!(matches!(
            exec(
                &engine,
                &base,
                "BITFIELD_RO",
                &[b"bf", b"SET", b"u8", b"0", b"1"]
            ),
            Err(Error::Command(_))
        ));
        assert!(matches!(
            exec(&engine, &base, "TTL", &[b"bf"]).expect("ttl"),
            RespValue::Integer(t) if t > 0
        ));
    }

    #[test]
    fn eng_bit_03_chunked_bitfield_and_bitop() {
        let engine = CommandEngine::new(1).expect("engine");
        let base = MemStoreView::default();
        let big_bit = ((CHUNKED_STRING_SEGMENT_BYTES * 10) * 8).to_string();
        exec(
            &engine,
            &base,
            "BITFIELD",
            &[b"bigbf", b"SET", b"u32", big_bit.as_bytes(), b"987654321"],
        )
        .expect("big set");
        assert_eq!(
            exec(
                &engine,
                &base,
                "BITFIELD_RO",
                &[b"bigbf", b"GET", b"u32", big_bit.as_bytes()]
            )
            .expect("big get"),
            RespValue::Array(Some(vec![RespValue::Integer(987654321)]))
        );

        exec(&engine, &base, "SET", &[b"a", b"\xf0"]).expect("a");
        exec(&engine, &base, "SET", &[b"b", b"\x0f"]).expect("b");
        assert_eq!(
            exec(&engine, &base, "BITOP", &[b"OR", b"c", b"a", b"b"]).expect("or"),
            RespValue::Integer(1)
        );
        assert_eq!(
            exec(&engine, &base, "GET", &[b"c"]).expect("getc"),
            RespValue::BulkString(Some(Bytes::from_static(b"\xff")))
        );
    }
}
