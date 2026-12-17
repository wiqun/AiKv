//! 二进制安全的 `RespValue` <-> `mlua::Value` 双向转换与防循环深度保护.

use bytes::Bytes;
use mlua::{Lua, LuaString, Table, Value};

use crate::common::{Error, Result};
use crate::protocol::RespValue;

pub(crate) const MAX_RESP_DEPTH: usize = 128;

/// 每虚拟机预驻留高频 Lua 字符串键/值, 消除热路径重复 `lua_pushlstring` 哈希分配.
#[derive(Clone)]
pub(crate) struct InternedStrings {
    pub(crate) keys: LuaString,
    pub(crate) argv: LuaString,
    pub(crate) ok: LuaString,
    pub(crate) err: LuaString,
    pub(crate) ok_val: LuaString,
}

impl InternedStrings {
    pub(crate) fn new(lua: &Lua) -> mlua::Result<Self> {
        Ok(Self {
            keys: lua.create_string("KEYS")?,
            argv: lua.create_string("ARGV")?,
            ok: lua.create_string("ok")?,
            err: lua.create_string("err")?,
            ok_val: lua.create_string("OK")?,
        })
    }
}

/// 将 Lua 脚本传入 `redis.call` / `redis.pcall` 的参数无损转为 `Bytes`.
pub(crate) fn lua_arg_to_bytes(val: &Value) -> mlua::Result<Bytes> {
    match val {
        Value::String(s) => Ok(Bytes::copy_from_slice(&s.as_bytes())),
        Value::Integer(i) => Ok(Bytes::copy_from_slice(
            itoa::Buffer::new().format(*i).as_bytes(),
        )),
        Value::Number(n) => {
            if !n.is_finite() {
                return Err(mlua::Error::runtime(
                    "Lua redis() command arguments must be strings or integers",
                ));
            }
            if n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_992.0 {
                let i = *n as i64;
                return Ok(Bytes::copy_from_slice(
                    itoa::Buffer::new().format(i).as_bytes(),
                ));
            }
            Ok(Bytes::copy_from_slice(
                ryu::Buffer::new().format(*n).as_bytes(),
            ))
        }
        _ => Err(mlua::Error::runtime(
            "Lua redis() command arguments must be strings or integers",
        )),
    }
}

/// 将 `CommandEngine` 返回的 `RespValue` 转换为 Lua 值 (复用预驻留 `ok`/`err`/`OK` 键).
pub(crate) fn resp_to_lua_interned(
    lua: &Lua,
    interned: &InternedStrings,
    value: RespValue,
    resp3: bool,
) -> mlua::Result<Value> {
    match value {
        RespValue::SimpleString(s) => {
            if &*s == "OK" {
                let tbl = lua.create_table_with_capacity(0, 1)?;
                tbl.raw_set(interned.ok.clone(), interned.ok_val.clone())?;
                Ok(Value::Table(tbl))
            } else {
                Ok(Value::Table(make_kv_table_interned(lua, &interned.ok, &s)?))
            }
        }
        RespValue::Error(e) => Ok(Value::Table(make_kv_table_interned(
            lua,
            &interned.err,
            &e,
        )?)),
        RespValue::Integer(i) => Ok(Value::Integer(i)),
        RespValue::BulkString(Some(b)) => Ok(Value::String(lua.create_string(&b)?)),
        RespValue::BulkString(None) | RespValue::Null | RespValue::Array(None) => Ok(if resp3 {
            Value::Nil
        } else {
            Value::Boolean(false)
        }),
        RespValue::Array(Some(items)) => {
            let tbl = lua.create_table_with_capacity(items.len(), 0)?;
            for (idx, item) in items.into_iter().enumerate() {
                tbl.raw_set(idx + 1, resp_to_lua_interned(lua, interned, item, resp3)?)?;
            }
            Ok(Value::Table(tbl))
        }
        RespValue::Boolean(b) => Ok(Value::Boolean(b)),
        RespValue::Double(d) => Ok(Value::Number(d)),
        _ => Ok(Value::Nil),
    }
}

/// 将 Lua 脚本返回值转换为 `RespValue` (复用预驻留 `ok`/`err` 键查表).
pub(crate) fn lua_to_resp_interned(interned: &InternedStrings, value: Value) -> Result<RespValue> {
    lua_to_resp_inner(interned, value, 0)
}

fn lua_to_resp_inner(interned: &InternedStrings, value: Value, depth: usize) -> Result<RespValue> {
    if depth >= MAX_RESP_DEPTH {
        return Err(Error::Script(
            "Lua return table exceeds maximum nesting depth".into(),
        ));
    }
    match value {
        Value::Nil | Value::Boolean(false) => Ok(RespValue::BulkString(None)),
        Value::Boolean(true) => Ok(RespValue::Integer(1)),
        Value::Integer(i) => Ok(RespValue::Integer(i)),
        Value::Number(n) => {
            if !n.is_finite() {
                return Ok(RespValue::BulkString(None));
            }
            let trunc = n.trunc();
            if trunc >= i64::MIN as f64 && trunc <= i64::MAX as f64 {
                Ok(RespValue::Integer(trunc as i64))
            } else {
                Ok(RespValue::BulkString(Some(Bytes::from(
                    ryu::Buffer::new().format(n).to_string(),
                ))))
            }
        }
        Value::String(s) => Ok(RespValue::BulkString(Some(Bytes::copy_from_slice(
            &s.as_bytes(),
        )))),
        Value::Table(tbl) => table_to_resp(interned, &tbl, depth),
        _ => Ok(RespValue::BulkString(None)),
    }
}

fn table_to_resp(interned: &InternedStrings, tbl: &Table, depth: usize) -> Result<RespValue> {
    if let Ok(Value::String(err)) = tbl.raw_get::<Value>(interned.err.clone()) {
        let clean = sanitize_resp_text(&String::from_utf8_lossy(&err.as_bytes()));
        return Ok(RespValue::Error(clean));
    }
    if let Ok(Value::String(ok)) = tbl.raw_get::<Value>(interned.ok.clone()) {
        let clean = sanitize_resp_text(&String::from_utf8_lossy(&ok.as_bytes()));
        return Ok(RespValue::SimpleString(clean.into()));
    }
    let first: Value = tbl
        .raw_get(1i64)
        .map_err(|e| Error::Script(format!("failed reading Lua array: {e}")))?;
    if matches!(first, Value::Nil) {
        return Ok(RespValue::Array(Some(Vec::new())));
    }
    let mut items = Vec::with_capacity(4);
    items.push(lua_to_resp_inner(interned, first, depth + 1)?);
    let mut idx = 2i64;
    loop {
        let elem: Value = tbl
            .raw_get(idx)
            .map_err(|e| Error::Script(format!("failed reading Lua array: {e}")))?;
        if matches!(elem, Value::Nil) {
            break;
        }
        items.push(lua_to_resp_inner(interned, elem, depth + 1)?);
        idx += 1;
    }
    Ok(RespValue::Array(Some(items)))
}

pub(crate) fn make_kv_table_interned(lua: &Lua, key: &LuaString, msg: &str) -> mlua::Result<Table> {
    let tbl = lua.create_table_with_capacity(0, 1)?;
    tbl.raw_set(key.clone(), lua.create_string(msg)?)?;
    Ok(tbl)
}

fn sanitize_resp_text(s: &str) -> String {
    if !s.contains(['\r', '\n']) {
        return s.to_string();
    }
    s.replace(['\r', '\n'], " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scr_cvt_01_binary_53bit_status_err_and_cycle_guard() {
        let lua = Lua::new();
        let interned = InternedStrings::new(&lua).expect("interned");

        // 含 NUL 二进制参数与 53-bit 整数
        let nul = Value::String(lua.create_string(b"a\x00b").expect("nul"));
        assert_eq!(lua_arg_to_bytes(&nul).expect("bytes").as_ref(), b"a\x00b");
        let n53 = Value::Number(((1048575i64 << 32) + 1_700_000_001) as f64);
        assert_eq!(
            lua_arg_to_bytes(&n53).expect("53bit").as_ref(),
            b"4503597032403201"
        );
        assert_eq!(
            lua_to_resp_interned(&interned, n53).expect("53bit resp"),
            RespValue::Integer(4_503_597_032_403_201)
        );

        // SimpleString / Error / Null (RESP2 vs RESP3)
        let ok_lua =
            resp_to_lua_interned(&lua, &interned, RespValue::SimpleString("OK".into()), false)
                .expect("ok");
        assert_eq!(
            lua_to_resp_interned(&interned, ok_lua).expect("ok back"),
            RespValue::SimpleString("OK".into())
        );
        let err_lua =
            resp_to_lua_interned(&lua, &interned, RespValue::Error("ERR boom".into()), false)
                .expect("err");
        assert_eq!(
            lua_to_resp_interned(&interned, err_lua).expect("err back"),
            RespValue::Error("ERR boom".into())
        );
        assert!(matches!(
            resp_to_lua_interned(&lua, &interned, RespValue::BulkString(None), false).expect("r2"),
            Value::Boolean(false)
        ));
        assert!(matches!(
            resp_to_lua_interned(&lua, &interned, RespValue::BulkString(None), true).expect("r3"),
            Value::Nil
        ));

        // 循环引用表深度保护
        let cyc = lua.create_table().expect("cyc");
        cyc.raw_set(1, cyc.clone()).expect("self ref");
        assert!(matches!(
            lua_to_resp_interned(&interned, Value::Table(cyc)),
            Err(Error::Script(_))
        ));
    }
}
