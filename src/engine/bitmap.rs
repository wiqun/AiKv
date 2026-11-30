//! Bitmap 类命令实现 (`SETBIT`/`GETBIT`/`BITCOUNT`/`BITPOS`/`BITOP`, `BITFIELD` 委托至 `bitfield.rs`).

use bytes::Bytes;

use crate::codec::{DataType, encode_meta_key};
use crate::common::{Error, Result};
use crate::engine::bitfield;
use crate::engine::context::{
    ExecCtx, MAX_PROTO_BULK_LEN, blob_byte_len, load_typed_meta, mutate_string_region, parse_i64,
    read_blob, read_string_slice, write_blob,
};
use crate::protocol::RespValue;
use crate::storage::CfKind;

const ERR_OFFSET: &str = "bit offset is not an integer or out of range";

pub(crate) fn dispatch(ctx: &mut ExecCtx<'_, '_>, cmd: &str, args: &[Bytes]) -> Result<RespValue> {
    match cmd {
        "SETBIT" => cmd_setbit(ctx, args),
        "GETBIT" => cmd_getbit(ctx, args),
        "BITCOUNT" => cmd_bitcount(ctx, args),
        "BITPOS" => cmd_bitpos(ctx, args),
        "BITOP" => cmd_bitop(ctx, args),
        "BITFIELD" => bitfield::cmd_bitfield(ctx, args, false),
        "BITFIELD_RO" => bitfield::cmd_bitfield(ctx, args, true),
        _ => Err(Error::UnknownCommand(cmd.to_string())),
    }
}

fn parse_bit_offset(raw: &[u8]) -> Result<u64> {
    let val = parse_i64(raw).map_err(|_| Error::Command(ERR_OFFSET.into()))?;
    if val < 0 || ((val as u64) >> 3) >= MAX_PROTO_BULK_LEN as u64 {
        return Err(Error::Command(ERR_OFFSET.into()));
    }
    Ok(val as u64)
}

fn cmd_getbit(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let offset = parse_bit_offset(&args[1])?;
    let Some(meta) = load_typed_meta(ctx.overlay, &args[0], ctx.now_ms, DataType::String)? else {
        return Ok(RespValue::Integer(0));
    };
    let byte_idx = (offset >> 3) as usize;
    let total = blob_byte_len(&meta)?;
    if byte_idx >= total {
        return Ok(RespValue::Integer(0));
    }
    let slice = read_string_slice(ctx.overlay, &args[0], &meta, byte_idx, 1)?;
    let bit = (slice[0] >> (7 - (offset & 7))) & 1;
    Ok(RespValue::Integer(i64::from(bit)))
}

fn cmd_setbit(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let offset = parse_bit_offset(&args[1])?;
    let bit_val = parse_i64(&args[2])
        .map_err(|_| Error::Command("bit is not an integer or out of range".into()))?;
    if bit_val != 0 && bit_val != 1 {
        return Err(Error::Command(
            "bit is not an integer or out of range".into(),
        ));
    }
    let byte_idx = (offset >> 3) as usize;
    let shift = 7 - (offset & 7);
    let existing = load_typed_meta(ctx.overlay, &args[0], ctx.now_ms, DataType::String)?;
    let old_byte = match &existing {
        Some(meta) if byte_idx < blob_byte_len(meta)? => {
            read_string_slice(ctx.overlay, &args[0], meta, byte_idx, 1)?[0]
        }
        _ => 0,
    };
    let old_bit = (old_byte >> shift) & 1;
    let new_byte = if bit_val == 1 {
        old_byte | (1u8 << shift)
    } else {
        old_byte & !(1u8 << shift)
    };
    mutate_string_region(ctx, &args[0], existing, byte_idx, &[new_byte])?;
    Ok(RespValue::Integer(i64::from(old_bit)))
}

fn parse_unit(raw: &[u8]) -> Result<bool> {
    match String::from_utf8_lossy(raw).to_ascii_uppercase().as_str() {
        "BIT" => Ok(true),
        "BYTE" => Ok(false),
        _ => Err(Error::Syntax("syntax error".into())),
    }
}

fn cmd_bitcount(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let rest = &args[1..];
    if !rest.is_empty() && rest.len() != 2 && rest.len() != 3 {
        return Err(Error::Syntax("syntax error".into()));
    }
    let Some(meta) = load_typed_meta(ctx.overlay, &args[0], ctx.now_ms, DataType::String)? else {
        return Ok(RespValue::Integer(0));
    };
    let data = read_blob(ctx.overlay, &args[0], &meta)?;
    if rest.is_empty() {
        let cnt: i64 = data.iter().map(|b| i64::from(b.count_ones())).sum();
        return Ok(RespValue::Integer(cnt));
    }
    let is_bit = if rest.len() == 3 {
        parse_unit(&rest[2])?
    } else {
        false
    };
    let s = parse_i64(&rest[0])?;
    let e = parse_i64(&rest[1])?;
    Ok(RespValue::Integer(count_bits_range(&data, s, e, is_bit)))
}

fn count_bits_range(data: &[u8], start_raw: i64, end_raw: i64, is_bit: bool) -> i64 {
    let total = if is_bit {
        (data.len() as i64).saturating_mul(8)
    } else {
        data.len() as i64
    };
    if total == 0 || (start_raw < 0 && end_raw < 0 && start_raw > end_raw) {
        return 0;
    }
    let mut start = if start_raw < 0 {
        start_raw + total
    } else {
        start_raw
    };
    let mut end = if end_raw < 0 {
        end_raw + total
    } else {
        end_raw
    };
    start = start.max(0);
    end = end.min(total - 1);
    if end < 0 || start > end {
        return 0;
    }
    if !is_bit {
        return data[start as usize..=end as usize]
            .iter()
            .map(|b| i64::from(b.count_ones()))
            .sum();
    }
    let sb = (start >> 3) as usize;
    let eb = (end >> 3) as usize;
    let mut cnt: i64 = data[sb..=eb]
        .iter()
        .map(|b| i64::from(b.count_ones()))
        .sum();
    let first_mask = !((1u32 << (8 - (start & 7))) - 1) as u8;
    let last_mask = ((1u32 << (7 - (end & 7))) - 1) as u8;
    cnt -= i64::from((data[sb] & first_mask).count_ones());
    cnt -= i64::from((data[eb] & last_mask).count_ones());
    cnt
}

fn cmd_bitpos(ctx: &ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let target = parse_i64(&args[1])?;
    if target != 0 && target != 1 {
        return Err(Error::Command("The bit argument must be 1 or 0.".into()));
    }
    let rest = &args[2..];
    if rest.len() > 3 {
        return Err(Error::Syntax("syntax error".into()));
    }
    let Some(meta) = load_typed_meta(ctx.overlay, &args[0], ctx.now_ms, DataType::String)? else {
        return Ok(RespValue::Integer(if target == 0 { 0 } else { -1 }));
    };
    let data = read_blob(ctx.overlay, &args[0], &meta)?;
    if data.is_empty() {
        return Ok(RespValue::Integer(-1));
    }
    let is_bit = if rest.len() == 3 {
        parse_unit(&rest[2])?
    } else {
        false
    };
    let start_arg = rest.first().map(|b| parse_i64(b)).transpose()?;
    let end_arg = rest.get(1).map(|b| parse_i64(b)).transpose()?;
    Ok(RespValue::Integer(find_bit_pos(
        &data,
        target as u8,
        start_arg,
        end_arg,
        is_bit,
    )))
}

fn find_bit_pos(
    data: &[u8],
    bit_target: u8,
    start_arg: Option<i64>,
    end_arg: Option<i64>,
    is_bit: bool,
) -> i64 {
    let total_bits = (data.len() as i64) * 8;
    let total = if is_bit {
        total_bits
    } else {
        data.len() as i64
    };
    let mut start = start_arg.unwrap_or(0);
    if start < 0 {
        start += total;
    }
    start = start.max(0);
    let mut end = end_arg.unwrap_or(total - 1);
    if end < 0 {
        end += total;
    }
    end = end.min(total - 1);
    if end < 0 || start > end {
        return -1;
    }
    let bit_start = if is_bit { start } else { start * 8 };
    let bit_end = if is_bit { end } else { end * 8 + 7 };
    for pos in bit_start..=bit_end {
        let b = data[(pos >> 3) as usize];
        let v = (b >> (7 - (pos & 7))) & 1;
        if v == bit_target {
            return pos;
        }
    }
    if bit_target == 0 && end_arg.is_none() {
        return total_bits;
    }
    -1
}

fn compute_bitop_bytes(op: &str, bufs: &[Vec<u8>], max_len: usize) -> Vec<u8> {
    let mut out = vec![0u8; max_len];
    for (idx, dst_byte) in out.iter_mut().enumerate() {
        *dst_byte = match op {
            "NOT" => !bufs[0].get(idx).copied().unwrap_or(0),
            "AND" => bufs
                .iter()
                .fold(0xffu8, |acc, b| acc & b.get(idx).copied().unwrap_or(0)),
            "OR" => bufs
                .iter()
                .fold(0x00u8, |acc, b| acc | b.get(idx).copied().unwrap_or(0)),
            _ => bufs
                .iter()
                .fold(0x00u8, |acc, b| acc ^ b.get(idx).copied().unwrap_or(0)),
        };
    }
    out
}

fn cmd_bitop(ctx: &mut ExecCtx<'_, '_>, args: &[Bytes]) -> Result<RespValue> {
    let op = String::from_utf8_lossy(&args[0]).to_ascii_uppercase();
    if op == "NOT" && args[2..].len() != 1 {
        return Err(Error::Command(
            "BITOP NOT must be called with a single source key.".into(),
        ));
    }
    if !matches!(op.as_str(), "AND" | "OR" | "XOR" | "NOT") {
        return Err(Error::Syntax("syntax error".into()));
    }
    let mut bufs = Vec::with_capacity(args.len() - 2);
    let mut max_len = 0usize;
    for k in &args[2..] {
        let data = match load_typed_meta(ctx.overlay, k, ctx.now_ms, DataType::String)? {
            Some(m) => read_blob(ctx.overlay, k, &m)?,
            None => Vec::new(),
        };
        max_len = max_len.max(data.len());
        bufs.push(data);
    }
    if max_len == 0 {
        ctx.overlay.delete(CfKind::Meta, encode_meta_key(&args[1]));
        return Ok(RespValue::Integer(0));
    }
    let out = compute_bitop_bytes(&op, &bufs, max_len);
    write_blob(
        ctx.overlay,
        ctx.engine.versions(),
        ctx.now_ms,
        &args[1],
        DataType::String,
        0,
        &out,
    )?;
    Ok(RespValue::Integer(max_len as i64))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::{CHUNKED_STRING_SEGMENT_BYTES, is_bitfield_lsb_first};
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
