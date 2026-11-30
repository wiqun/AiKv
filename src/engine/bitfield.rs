//! `BITFIELD` / `BITFIELD_RO` 命令实现, 遵循编译期 `MSB-first` / `LSB-first` 开关.

use bytes::Bytes;

use crate::codec::{DataType, MetaValue, encode_meta_key};
use crate::common::{Error, Result, is_bitfield_lsb_first};
use crate::engine::context::{
    ExecCtx, MAX_PROTO_BULK_LEN, load_typed_meta, meta_expire_ms, parse_i64, read_blob, write_blob,
};
use crate::protocol::RespValue;
use crate::storage::{CfKind, SegmentCache};

const ERR_TYPE: &str =
    "Invalid bitfield type. Use something like i16 u8. Note that u64 is not supported but i64 is.";
const ERR_OFFSET: &str = "bit offset is not an integer or out of range";
const ERR_OVERFLOW: &str = "Invalid OVERFLOW type specified";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Overflow {
    Wrap,
    Sat,
    Fail,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BfOpKind {
    Get,
    Set,
    Incr,
}

struct BfOp {
    offset: u64,
    bits: u32,
    signed: bool,
    kind: BfOpKind,
    value: i64,
    overflow: Overflow,
}

struct BfPlan {
    ops: Vec<BfOp>,
    writes: bool,
    highest_write_bit: u64,
}

pub(crate) fn cmd_bitfield(
    ctx: &mut ExecCtx<'_, '_>,
    args: &[Bytes],
    readonly: bool,
) -> Result<RespValue> {
    let plan = parse_bitfield(&args[1..], readonly)?;
    let existing = load_typed_meta(ctx.overlay, &args[0], ctx.now_ms, DataType::String)?;
    if !plan.writes {
        return run_bitfield_readonly(ctx, &args[0], existing.as_ref(), &plan);
    }
    run_bitfield_write(ctx, &args[0], existing, &plan)
}

fn parse_overflow(raw: &[u8]) -> Result<Overflow> {
    match String::from_utf8_lossy(raw).to_ascii_uppercase().as_str() {
        "WRAP" => Ok(Overflow::Wrap),
        "SAT" => Ok(Overflow::Sat),
        "FAIL" => Ok(Overflow::Fail),
        _ => Err(Error::Command(ERR_OVERFLOW.into())),
    }
}

fn parse_single_bf_op(op_args: &[Bytes], i: usize, overflow: Overflow) -> Result<(BfOp, usize)> {
    let sub = String::from_utf8_lossy(&op_args[i]).to_ascii_uppercase();
    let rem = op_args.len() - i - 1;
    let kind = match (sub.as_str(), rem) {
        ("GET", r) if r >= 2 => BfOpKind::Get,
        ("SET", r) if r >= 3 => BfOpKind::Set,
        ("INCRBY", r) if r >= 3 => BfOpKind::Incr,
        _ => return Err(Error::Syntax("syntax error".into())),
    };
    let (signed, bits) = parse_bf_type(&op_args[i + 1])?;
    let offset = parse_bf_offset(&op_args[i + 2], bits)?;
    let value = if kind == BfOpKind::Get {
        0
    } else {
        parse_i64(&op_args[i + 3])?
    };
    let step = if kind == BfOpKind::Get { 3 } else { 4 };
    Ok((
        BfOp {
            offset,
            bits,
            signed,
            kind,
            value,
            overflow,
        },
        step,
    ))
}

fn parse_bitfield(op_args: &[Bytes], readonly: bool) -> Result<BfPlan> {
    let (mut ops, mut overflow, mut writes, mut highest_write_bit, mut i) =
        (Vec::new(), Overflow::Wrap, false, 0u64, 0usize);
    while i < op_args.len() {
        let sub = String::from_utf8_lossy(&op_args[i]).to_ascii_uppercase();
        if sub == "OVERFLOW" && op_args.len() - i > 1 {
            overflow = parse_overflow(&op_args[i + 1])?;
            i += 2;
            continue;
        }
        let (op, step) = parse_single_bf_op(op_args, i, overflow)?;
        if op.kind != BfOpKind::Get {
            writes = true;
            let end = op
                .offset
                .checked_add(u64::from(op.bits - 1))
                .ok_or_else(|| Error::Command(ERR_OFFSET.into()))?;
            if (end >> 3) >= MAX_PROTO_BULK_LEN as u64 {
                return Err(Error::Command(ERR_OFFSET.into()));
            }
            highest_write_bit = highest_write_bit.max(end);
        }
        ops.push(op);
        i += step;
    }
    if readonly && writes {
        return Err(Error::Command(
            "BITFIELD_RO only supports the GET subcommand".into(),
        ));
    }
    Ok(BfPlan {
        ops,
        writes,
        highest_write_bit,
    })
}

fn run_bitfield_readonly(
    ctx: &ExecCtx<'_, '_>,
    key: &[u8],
    existing: Option<&MetaValue>,
    plan: &BfPlan,
) -> Result<RespValue> {
    let mut replies = Vec::with_capacity(plan.ops.len());
    match existing {
        None => replies.resize(plan.ops.len(), RespValue::Integer(0)),
        Some(MetaValue::InlineString { data, .. }) => {
            for op in &plan.ops {
                replies.push(RespValue::Integer(bf_get_signed_or_unsigned(data, op)));
            }
        }
        Some(MetaValue::ChunkedString {
            version, byte_len, ..
        }) => {
            let mut cache = SegmentCache::new(key.to_vec(), *version, *byte_len);
            for op in &plan.ops {
                let first_b = (op.offset >> 3) as usize;
                let last_b = ((op.offset + u64::from(op.bits - 1)) >> 3) as usize;
                let seg = cache.read_range(ctx.overlay, first_b, last_b - first_b + 1)?;
                let local = BfOp {
                    offset: op.offset & 7,
                    ..*op
                };
                replies.push(RespValue::Integer(bf_get_signed_or_unsigned(&seg, &local)));
            }
        }
        Some(_) => return Err(Error::WrongType),
    }
    Ok(RespValue::Array(Some(replies)))
}

fn run_bitfield_chunked_write(
    ctx: &mut ExecCtx<'_, '_>,
    key: &[u8],
    expire_ms: u64,
    version: u64,
    byte_len: u64,
    plan: &BfPlan,
) -> Result<RespValue> {
    let mut cache = SegmentCache::new(key.to_vec(), version, byte_len);
    let mut replies = Vec::with_capacity(plan.ops.len());
    for op in &plan.ops {
        let first_b = (op.offset >> 3) as usize;
        let last_b = ((op.offset + u64::from(op.bits - 1)) >> 3) as usize;
        let mut win = cache.read_range(ctx.overlay, first_b, last_b - first_b + 1)?;
        let local_op = BfOp {
            offset: op.offset & 7,
            ..*op
        };
        let reply = if op.kind == BfOpKind::Get {
            RespValue::Integer(bf_get_signed_or_unsigned(&win, &local_op))
        } else {
            let r = bf_apply_write(&mut win, &local_op);
            cache.write_range(ctx.overlay, first_b, &win)?;
            r
        };
        replies.push(reply);
    }
    let new_len = cache.byte_len();
    cache.flush_into(ctx.overlay);
    let meta = MetaValue::ChunkedString {
        expire_ms,
        version,
        byte_len: new_len,
    };
    ctx.overlay
        .put(CfKind::Meta, encode_meta_key(key), meta.encode());
    Ok(RespValue::Array(Some(replies)))
}

fn run_bitfield_write(
    ctx: &mut ExecCtx<'_, '_>,
    key: &[u8],
    existing: Option<MetaValue>,
    plan: &BfPlan,
) -> Result<RespValue> {
    let min_bytes = ((plan.highest_write_bit >> 3) as usize) + 1;
    let expire_ms = existing.as_ref().map_or(0, meta_expire_ms);
    if let Some(MetaValue::ChunkedString {
        version, byte_len, ..
    }) = existing
    {
        return run_bitfield_chunked_write(
            ctx,
            key,
            expire_ms,
            version,
            byte_len.max(min_bytes as u64),
            plan,
        );
    }
    let mut data = match existing {
        Some(ref m) => read_blob(ctx.overlay, key, m)?,
        None => Vec::new(),
    };
    if data.len() < min_bytes {
        data.resize(min_bytes, 0);
    }
    let mut replies = Vec::with_capacity(plan.ops.len());
    for op in &plan.ops {
        let r = match op.kind {
            BfOpKind::Get => RespValue::Integer(bf_get_signed_or_unsigned(&data, op)),
            BfOpKind::Set | BfOpKind::Incr => bf_apply_write(&mut data, op),
        };
        replies.push(r);
    }
    write_blob(
        ctx.overlay,
        ctx.engine.versions(),
        ctx.now_ms,
        key,
        DataType::String,
        expire_ms,
        &data,
    )?;
    Ok(RespValue::Array(Some(replies)))
}

fn bf_get_signed_or_unsigned(data: &[u8], op: &BfOp) -> i64 {
    let raw = bf_get_unsigned(data, op.offset, op.bits);
    if op.signed {
        sign_extend(raw, op.bits)
    } else {
        raw as i64
    }
}

fn bf_apply_write(data: &mut [u8], op: &BfOp) -> RespValue {
    if op.signed {
        return bf_apply_signed(data, op);
    }
    let old = bf_get_unsigned(data, op.offset, op.bits);
    let (stored, reply) = if op.kind == BfOpKind::Incr {
        let (ov, wrapped) = check_unsigned(old, op.value, op.bits, op.overflow);
        if ov != 0 && op.overflow == Overflow::Fail {
            return RespValue::BulkString(None);
        }
        let nv = if ov != 0 {
            wrapped
        } else {
            old.wrapping_add(op.value as u64)
        };
        (nv, nv as i64)
    } else {
        let raw = op.value as u64;
        let (ov, wrapped) = check_unsigned(raw, 0, op.bits, op.overflow);
        if ov != 0 && op.overflow == Overflow::Fail {
            return RespValue::BulkString(None);
        }
        let st = if ov != 0 { wrapped } else { raw };
        (st, old as i64)
    };
    bf_set_unsigned(data, op.offset, op.bits, stored);
    RespValue::Integer(reply)
}

fn bf_apply_signed(data: &mut [u8], op: &BfOp) -> RespValue {
    let old = sign_extend(bf_get_unsigned(data, op.offset, op.bits), op.bits);
    let (newval, reply) = if op.kind == BfOpKind::Incr {
        let (ov, wrapped) = check_signed(old, op.value, op.bits, op.overflow);
        if ov != 0 && op.overflow == Overflow::Fail {
            return RespValue::BulkString(None);
        }
        let nv = if ov != 0 {
            wrapped
        } else {
            old.wrapping_add(op.value)
        };
        (nv, nv)
    } else {
        let (ov, wrapped) = check_signed(op.value, 0, op.bits, op.overflow);
        if ov != 0 && op.overflow == Overflow::Fail {
            return RespValue::BulkString(None);
        }
        let nv = if ov != 0 { wrapped } else { op.value };
        (nv, old)
    };
    bf_set_unsigned(data, op.offset, op.bits, newval as u64);
    RespValue::Integer(reply)
}

fn bf_get_unsigned(data: &[u8], offset: u64, bits: u32) -> u64 {
    let lsb = is_bitfield_lsb_first();
    let mut v = 0u64;
    for i in 0..bits {
        let bit_off = offset + u64::from(i);
        let byte = data.get((bit_off >> 3) as usize).copied().unwrap_or(0);
        let shift = if lsb { bit_off & 7 } else { 7 - (bit_off & 7) };
        let bit = (byte >> shift) & 1;
        v = (v << 1) | u64::from(bit);
    }
    v
}

fn bf_set_unsigned(data: &mut [u8], offset: u64, bits: u32, value: u64) {
    let lsb = is_bitfield_lsb_first();
    for i in 0..bits {
        let bit_off = offset + u64::from(i);
        let byte_idx = (bit_off >> 3) as usize;
        let shift = if lsb { bit_off & 7 } else { 7 - (bit_off & 7) };
        let bit = ((value >> (bits - 1 - i)) & 1) as u8;
        let mask = 1u8 << shift;
        if bit == 1 {
            data[byte_idx] |= mask;
        } else {
            data[byte_idx] &= !mask;
        }
    }
}

fn sign_extend(raw: u64, bits: u32) -> i64 {
    if bits == 64 {
        raw as i64
    } else {
        let shift = 64 - bits;
        ((raw << shift) as i64) >> shift
    }
}

fn check_unsigned(value: u64, incr: i64, bits: u32, ow: Overflow) -> (i32, u64) {
    let max = if bits == 64 {
        u64::MAX
    } else {
        (1u64 << bits) - 1
    };
    let maxincr = max.wrapping_sub(value) as i64;
    let minincr = value.wrapping_neg() as i64;
    if value > max || (incr > 0 && incr > maxincr) {
        let limit = match ow {
            Overflow::Wrap => value.wrapping_add(incr as u64) & !(u64::MAX << bits),
            Overflow::Sat => max,
            Overflow::Fail => 0,
        };
        (1, limit)
    } else if incr < 0 && incr < minincr {
        let limit = match ow {
            Overflow::Wrap => value.wrapping_add(incr as u64) & !(u64::MAX << bits),
            Overflow::Sat => 0,
            Overflow::Fail => 0,
        };
        (-1, limit)
    } else {
        (0, 0)
    }
}

fn check_signed(value: i64, incr: i64, bits: u32, ow: Overflow) -> (i32, i64) {
    let max = if bits == 64 {
        i64::MAX
    } else {
        (1i64 << (bits - 1)) - 1
    };
    let min = max.wrapping_neg().wrapping_sub(1);
    let maxincr = (max as u64).wrapping_sub(value as u64) as i64;
    let minincr = (min as u64).wrapping_sub(value as u64) as i64;
    let high =
        value > max || (bits != 64 && incr > maxincr) || (value >= 0 && incr > 0 && incr > maxincr);
    let low =
        value < min || (bits != 64 && incr < minincr) || (value < 0 && incr < 0 && incr < minincr);
    if high {
        let limit = match ow {
            Overflow::Wrap => wrap_signed(value, incr, bits),
            Overflow::Sat => max,
            Overflow::Fail => 0,
        };
        (1, limit)
    } else if low {
        let limit = match ow {
            Overflow::Wrap => wrap_signed(value, incr, bits),
            Overflow::Sat => min,
            Overflow::Fail => 0,
        };
        (-1, limit)
    } else {
        (0, 0)
    }
}

fn wrap_signed(value: i64, incr: i64, bits: u32) -> i64 {
    let mut c = (value as u64).wrapping_add(incr as u64);
    if bits < 64 {
        let msb = 1u64 << (bits - 1);
        let mask = u64::MAX << bits;
        if c & msb != 0 {
            c |= mask;
        } else {
            c &= !mask;
        }
    }
    c as i64
}

fn parse_bf_type(raw: &[u8]) -> Result<(bool, u32)> {
    let Some((first, rest)) = raw.split_first() else {
        return Err(Error::Command(ERR_TYPE.into()));
    };
    let signed = match first.to_ascii_lowercase() {
        b'i' => true,
        b'u' => false,
        _ => return Err(Error::Command(ERR_TYPE.into())),
    };
    let s = std::str::from_utf8(rest).map_err(|_| Error::Command(ERR_TYPE.into()))?;
    let bits: i64 = s.parse().map_err(|_| Error::Command(ERR_TYPE.into()))?;
    if bits < 1 || (signed && bits > 64) || (!signed && bits > 63) {
        return Err(Error::Command(ERR_TYPE.into()));
    }
    Ok((signed, bits as u32))
}

fn parse_bf_offset(raw: &[u8], bits: u32) -> Result<u64> {
    let s = std::str::from_utf8(raw).map_err(|_| Error::Command(ERR_OFFSET.into()))?;
    let (rest, hashed) = if let Some(r) = s.strip_prefix('#') {
        (r, true)
    } else {
        (s, false)
    };
    if rest.is_empty() {
        return Err(Error::Command(ERR_OFFSET.into()));
    }
    let mut n: i64 = rest
        .parse()
        .map_err(|_| Error::Command(ERR_OFFSET.into()))?;
    if hashed {
        n = n
            .checked_mul(i64::from(bits))
            .ok_or_else(|| Error::Command(ERR_OFFSET.into()))?;
    }
    if n < 0 {
        return Err(Error::Command(ERR_OFFSET.into()));
    }
    let off = n as u64;
    if (off >> 3) >= MAX_PROTO_BULK_LEN as u64 {
        return Err(Error::Command(ERR_OFFSET.into()));
    }
    Ok(off)
}
