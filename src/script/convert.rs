//! 二进制安全的 `RespValue` <-> `mlua::Value` 双向转换与防循环深度保护.

use bytes::Bytes;
use mlua::{Lua, Table, Value};

use crate::common::{Error, Result};
use crate::protocol::RespValue;

pub(crate) const MAX_RESP_DEPTH: usize = 128;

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

/// 将 `CommandEngine` 返回的 `RespValue` 转换为 Lua 值 (`resp3` 控制空值映射).
pub(crate) fn resp_to_lua(lua: &Lua, value: RespValue, resp3: bool) -> mlua::Result<Value> {
    match value {
        RespValue::SimpleString(s) => Ok(Value::Table(make_kv_table(lua, "ok", &s)?)),
        RespValue::Error(e) => Ok(Value::Table(make_kv_table(lua, "err", &e)?)),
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
                tbl.raw_set(idx + 1, resp_to_lua(lua, item, resp3)?)?;
            }
            Ok(Value::Table(tbl))
        }
        RespValue::Boolean(b) => Ok(Value::Boolean(b)),
        RespValue::Double(d) => Ok(Value::Number(d)),
        _ => Ok(Value::Nil),
    }
}

/// 将 Lua 脚本返回值转换为 `RespValue`, 带深度上限拦截循环引用表.
pub(crate) fn lua_to_resp(value: Value) -> Result<RespValue> {
    lua_to_resp_inner(value, 0)
}

fn lua_to_resp_inner(value: Value, depth: usize) -> Result<RespValue> {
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
        Value::Table(tbl) => table_to_resp(&tbl, depth),
        _ => Ok(RespValue::BulkString(None)),
    }
}

fn table_to_resp(tbl: &Table, depth: usize) -> Result<RespValue> {
    if let Ok(Value::String(err)) = tbl.raw_get::<Value>("err") {
        let clean = sanitize_resp_text(&String::from_utf8_lossy(&err.as_bytes()));
        return Ok(RespValue::Error(clean));
    }
    if let Ok(Value::String(ok)) = tbl.raw_get::<Value>("ok") {
        let clean = sanitize_resp_text(&String::from_utf8_lossy(&ok.as_bytes()));
        return Ok(RespValue::SimpleString(clean.into()));
    }
    let mut items = Vec::new();
    let mut idx = 1i64;
    loop {
        let elem: Value = tbl
            .raw_get(idx)
            .map_err(|e| Error::Script(format!("failed reading Lua array: {e}")))?;
        if matches!(elem, Value::Nil) {
            break;
        }
        items.push(lua_to_resp_inner(elem, depth + 1)?);
        idx += 1;
    }
    Ok(RespValue::Array(Some(items)))
}

pub(crate) fn make_kv_table(lua: &Lua, key: &str, msg: &str) -> mlua::Result<Table> {
    let tbl = lua.create_table_with_capacity(0, 1)?;
    tbl.raw_set(key, lua.create_string(msg)?)?;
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

        // 含 NUL 二进制参数与 53-bit 整数
        let nul = Value::String(lua.create_string(b"a\x00b").expect("nul"));
        assert_eq!(lua_arg_to_bytes(&nul).expect("bytes").as_ref(), b"a\x00b");
        let n53 = Value::Number(((1048575i64 << 32) + 1_700_000_001) as f64);
        assert_eq!(
            lua_arg_to_bytes(&n53).expect("53bit").as_ref(),
            b"4503597032403201"
        );
        assert_eq!(
            lua_to_resp(n53).expect("53bit resp"),
            RespValue::Integer(4_503_597_032_403_201)
        );

        // SimpleString / Error / Null (RESP2 vs RESP3)
        let ok_lua = resp_to_lua(&lua, RespValue::SimpleString("OK".into()), false).expect("ok");
        assert_eq!(
            lua_to_resp(ok_lua).expect("ok back"),
            RespValue::SimpleString("OK".into())
        );
        let err_lua = resp_to_lua(&lua, RespValue::Error("ERR boom".into()), false).expect("err");
        assert_eq!(
            lua_to_resp(err_lua).expect("err back"),
            RespValue::Error("ERR boom".into())
        );
        assert!(matches!(
            resp_to_lua(&lua, RespValue::BulkString(None), false).expect("r2"),
            Value::Boolean(false)
        ));
        assert!(matches!(
            resp_to_lua(&lua, RespValue::BulkString(None), true).expect("r3"),
            Value::Nil
        ));

        // 循环引用表深度保护
        let cyc = lua.create_table().expect("cyc");
        cyc.raw_set(1, cyc.clone()).expect("self ref");
        assert!(matches!(
            lua_to_resp(Value::Table(cyc)),
            Err(Error::Script(_))
        ));
    }
}
