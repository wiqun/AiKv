//! Redis Lua `bit` 32 位位运算库 (`shift & 31` 与 32 位取模回绕).

use mlua::{Lua, MultiValue, Table, Value};

use crate::common::{Error, Result};

fn setup_err(e: mlua::Error) -> Error {
    Error::Script(format!("failed to install bit library: {e}"))
}

/// 将只读冻结的 `bit` 库注入全局表.
pub(crate) fn install(lua: &Lua) -> Result<()> {
    let bit = lua.create_table().map_err(setup_err)?;
    register_unary(&bit, lua)?;
    register_folds(&bit, lua)?;
    register_shifts(&bit, lua)?;
    let proxy = crate::script::sandbox::freeze_table(lua, bit)?;
    lua.globals().set("bit", proxy).map_err(setup_err)?;
    Ok(())
}

fn register_unary(bit: &Table, lua: &Lua) -> Result<()> {
    bit.set(
        "tobit",
        lua.create_function(|_, v: Value| Ok(signed(bits_of(&v)?)))
            .map_err(setup_err)?,
    )
    .map_err(setup_err)?;
    bit.set(
        "bnot",
        lua.create_function(|_, v: Value| Ok(signed(!bits_of(&v)?)))
            .map_err(setup_err)?,
    )
    .map_err(setup_err)?;
    bit.set(
        "bswap",
        lua.create_function(|_, v: Value| Ok(signed(bits_of(&v)?.swap_bytes())))
            .map_err(setup_err)?,
    )
    .map_err(setup_err)?;
    bit.set(
        "tohex",
        lua.create_function(|_, args: MultiValue| tohex(args))
            .map_err(setup_err)?,
    )
    .map_err(setup_err)?;
    Ok(())
}

fn register_folds(bit: &Table, lua: &Lua) -> Result<()> {
    bit.set(
        "band",
        lua.create_function(|_, args: MultiValue| fold_bits(args, |a, b| a & b))
            .map_err(setup_err)?,
    )
    .map_err(setup_err)?;
    bit.set(
        "bor",
        lua.create_function(|_, args: MultiValue| fold_bits(args, |a, b| a | b))
            .map_err(setup_err)?,
    )
    .map_err(setup_err)?;
    bit.set(
        "bxor",
        lua.create_function(|_, args: MultiValue| fold_bits(args, |a, b| a ^ b))
            .map_err(setup_err)?,
    )
    .map_err(setup_err)?;
    Ok(())
}

fn register_shifts(bit: &Table, lua: &Lua) -> Result<()> {
    bit.set(
        "lshift",
        lua.create_function(|_, (v, n): (Value, Value)| {
            Ok(signed(bits_of(&v)?.wrapping_shl(bits_of(&n)? & 31)))
        })
        .map_err(setup_err)?,
    )
    .map_err(setup_err)?;
    bit.set(
        "rshift",
        lua.create_function(|_, (v, n): (Value, Value)| {
            Ok(signed(bits_of(&v)?.wrapping_shr(bits_of(&n)? & 31)))
        })
        .map_err(setup_err)?,
    )
    .map_err(setup_err)?;
    bit.set(
        "arshift",
        lua.create_function(|_, (v, n): (Value, Value)| {
            let val = bits_of(&v)? as i32;
            let shift = bits_of(&n)? & 31;
            Ok(signed(val.wrapping_shr(shift) as u32))
        })
        .map_err(setup_err)?,
    )
    .map_err(setup_err)?;
    bit.set(
        "rol",
        lua.create_function(|_, (v, n): (Value, Value)| {
            Ok(signed(bits_of(&v)?.rotate_left(bits_of(&n)? & 31)))
        })
        .map_err(setup_err)?,
    )
    .map_err(setup_err)?;
    bit.set(
        "ror",
        lua.create_function(|_, (v, n): (Value, Value)| {
            Ok(signed(bits_of(&v)?.rotate_right(bits_of(&n)? & 31)))
        })
        .map_err(setup_err)?,
    )
    .map_err(setup_err)?;
    Ok(())
}

fn bits_of(value: &Value) -> mlua::Result<u32> {
    match value {
        Value::Integer(i) => Ok(*i as u32),
        Value::Number(n) => Ok(f64_to_u32(*n)),
        Value::String(s) => {
            let raw = s.as_bytes();
            let text = std::str::from_utf8(&raw)
                .map_err(|_| mlua::Error::runtime("bad argument (number expected)"))?
                .trim();
            parse_numeric_str(text)
        }
        _ => Err(mlua::Error::runtime("bad argument (number expected)")),
    }
}

fn parse_numeric_str(text: &str) -> mlua::Result<u32> {
    if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        let v = i64::from_str_radix(hex, 16)
            .map_err(|_| mlua::Error::runtime("bad argument (number expected)"))?;
        return Ok(v as u32);
    }
    let n: f64 = text
        .parse()
        .map_err(|_| mlua::Error::runtime("bad argument (number expected)"))?;
    Ok(f64_to_u32(n))
}

fn f64_to_u32(n: f64) -> u32 {
    if !n.is_finite() {
        return 0;
    }
    n.trunc().rem_euclid(4_294_967_296.0) as u32
}

fn signed(bits: u32) -> i64 {
    (bits as i32) as i64
}

fn fold_bits(args: MultiValue, op: fn(u32, u32) -> u32) -> mlua::Result<i64> {
    let mut iter = args.into_iter();
    let Some(first) = iter.next() else {
        return Err(mlua::Error::runtime("wrong number of arguments"));
    };
    let mut acc = bits_of(&first)?;
    for arg in iter {
        acc = op(acc, bits_of(&arg)?);
    }
    Ok(signed(acc))
}

fn tohex(args: MultiValue) -> mlua::Result<String> {
    let mut iter = args.into_iter();
    let Some(first) = iter.next() else {
        return Err(mlua::Error::runtime("wrong number of arguments"));
    };
    let value = bits_of(&first)?;
    let n = match iter.next() {
        Some(v) => bits_of(&v)? as i32,
        None => 8,
    };
    let (digits, count) = if n < 0 {
        (b"0123456789ABCDEF", (n.unsigned_abs() as usize).min(8))
    } else {
        (b"0123456789abcdef", (n as usize).min(8))
    };
    let mut out = String::with_capacity(count);
    for i in (0..count).rev() {
        let nib = ((value >> (i * 4)) & 0x0f) as usize;
        out.push(digits[nib] as char);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_vm() -> Lua {
        let lua = Lua::new();
        install(&lua).expect("install bit");
        lua
    }

    #[test]
    fn scr_bit_01_bitops_and_shift_mask_31() {
        let lua = test_vm();
        let res: (i64, i64, i64, i64, i64) = lua
            .load(
                r#"
                return bit.bor(1, 2, 4),
                       bit.band(0xff, 0x0f),
                       bit.bxor(0xaa, 0xff),
                       bit.bnot(0),
                       bit.tobit(0xffffffff)
                "#,
            )
            .eval()
            .expect("basic");
        assert_eq!(res, (7, 15, 0x55, -1, -1));

        // shift & 31 掩码验证: 32 -> 0, 33 -> 1, -1 -> 31
        let shifts: (i64, i64, i64, i64, i64) = lua
            .load(
                r#"
                return bit.lshift(1, 32),
                       bit.lshift(1, 33),
                       bit.rshift(0x80000000, 31),
                       bit.arshift(-4, 1),
                       bit.lshift(1, -1)
                "#,
            )
            .eval()
            .expect("shifts");
        assert_eq!(shifts, (1, 2, 1, -2, i32::MIN as i64));

        let hex_rot: (i64, i64, i64, String, String) = lua
            .load(
                r#"
                return bit.rol(0x12345678, 8),
                       bit.ror(0x12345678, 8),
                       bit.bswap(0x12345678),
                       bit.tohex(0x1234, 4),
                       bit.tohex(0xdeadbeef, -8)
                "#,
            )
            .eval()
            .expect("rot/hex");
        assert_eq!(
            hex_rot,
            (
                0x3456_7812,
                0x7812_3456,
                0x7856_3412,
                "1234".to_string(),
                "DEADBEEF".to_string()
            )
        );
    }
}
