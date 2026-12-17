use super::*;

fn test_vm() -> Lua {
    let lua = Lua::new();
    install(&lua).expect("install cjson");
    lua
}

#[test]
fn scr_json_01_utf8_passthrough_controls_and_invalid_bytes() {
    let lua = test_vm();
    let out: String = lua
        .load(r#"return cjson.encode({name='测试用户', emoji='😀', esc="a\"b\\c\n"})"#)
        .eval()
        .expect("encode utf8");
    assert!(out.contains("测试用户"));
    assert!(out.contains("😀"));
    assert!(!out.contains("\\u00e6"));
    assert!(out.contains(r#"a\"b\\c\n"#));

    let bad_tbl = lua.create_table().expect("tbl");
    bad_tbl
        .set("bad", lua.create_string([0xff, 0xfe]).expect("bad"))
        .expect("set");
    let cjson: Table = lua.globals().get("cjson").expect("cjson");
    let encode: mlua::Function = cjson.get("encode").expect("encode");
    let bad_out: String = encode.call(bad_tbl).expect("encode bad");
    assert_eq!(bad_out, r#"{"bad":"\u00ff\u00fe"}"#);
}

#[test]
fn scr_json_02_numeric_string_keys_stay_object_sparse_and_depth_limit() {
    let lua = test_vm();
    let obj: String = lua
        .load(r#"local t = cjson.decode('{"1":"a","2":"b"}'); return cjson.encode(t)"#)
        .eval()
        .expect("num string key");
    assert!(obj.starts_with('{') && obj.ends_with('}'));
    assert!(obj.contains(r#""1":"a""#) && obj.contains(r#""2":"b""#));

    // 128 层嵌套合法, 129 层拒绝
    let ok_nested = "[".repeat(127) + "1" + &"]".repeat(127);
    let bad_nested = "[".repeat(129) + "1" + &"]".repeat(129);
    let cjson: Table = lua.globals().get("cjson").expect("cjson");
    let decode: mlua::Function = cjson.get("decode").expect("decode");
    assert!(decode.call::<Value>(ok_nested).is_ok());
    assert!(decode.call::<Value>(bad_nested).is_err());

    // 稀疏数组拒绝
    let sparse_res = lua
        .load(r#"local t = {}; t[1] = 1; t[50] = 2; return cjson.encode(t)"#)
        .eval::<String>();
    assert!(sparse_res.is_err());
}

#[test]
fn scr_json_03_surrogate_pairs_null_and_safe_mode() {
    let lua = test_vm();
    let emoji: String = lua
        .load(r#"return cjson.decode([[{"e":"\uD83D\uDE00"}]]).e"#)
        .eval()
        .expect("surrogate");
    assert_eq!(emoji, "😀");

    assert!(
        lua.load(r#"return cjson.decode([["\uD83D"]])"#)
            .eval::<Value>()
            .is_err()
    );
    assert!(
        lua.load(r#"return cjson.decode([["\uDE00"]])"#)
            .eval::<Value>()
            .is_err()
    );

    let null_eq: bool = lua
        .load(r#"return cjson.decode('{"x":null}').x == cjson.null and cjson.encode(cjson.null) == 'null'"#)
        .eval()
        .expect("null");
    assert!(null_eq);
    assert!(lua.load(r#"cjson.null.x = 1"#).exec().is_err());

    let (val, err): (Value, Option<String>) = lua
        .load(r#"return cjson.safe.decode('{bad')"#)
        .eval()
        .expect("safe");
    assert!(matches!(val, Value::Nil));
    assert!(err.is_some());
}

#[test]
fn scr_json_04_sparse_mixed_objects_bulk_escape_buffer_reuse_and_int_bounds() {
    let lua = test_vm();

    // 带高下标整数键的混合对象必须按单遍收集输出, 不得触发 1..=max_index 稀疏扫描
    let mixed: String = lua
        .load(r#"local t = {k = "v"}; t[1] = "a"; t[1000000] = "b"; return cjson.encode(t)"#)
        .eval()
        .expect("mixed large int key");
    assert!(mixed.contains(r#""1":"a""#));
    assert!(mixed.contains(r#""1000000":"b""#));
    assert!(mixed.contains(r#""k":"v""#));

    // 低稀疏比数组补 null
    let gap_arr: String = lua
        .load(r#"local t = {}; t[1] = "a"; t[3] = "c"; return cjson.encode(t)"#)
        .eval()
        .expect("gap arr");
    assert_eq!(gap_arr, r#"["a",null,"c"]"#);

    // 复用编码缓冲在报错后不串台, 且控制字符 + 多字节 UTF-8 混合转义准确
    let err_ok: bool = lua
        .load(
            r#"
            local a = cjson.encode({x = "\000\127测\n试"})
            local ok, err = cjson.safe.encode(function() end)
            local b = cjson.encode({y = "clean"})
            return a == '{"x":"\\u0000\\u007f测\\n试"}' and ok == nil and err ~= nil and b == '{"y":"clean"}'
            "#,
        )
        .eval()
        .expect("buf reuse");
    assert!(err_ok);

    // 整数快速路径边界: decode_root 原生 64 位整数与 -0 / 浮点溢出校验 (规避 Lua 5.1 字节码双精度常量舍入)
    assert!(matches!(
        decode_root(&lua, b"9223372036854775807").expect("i64 max"),
        Value::Integer(i64::MAX)
    ));
    assert!(matches!(
        decode_root(&lua, b"-9223372036854775808").expect("i64 min"),
        Value::Integer(i64::MIN)
    ));
    assert!(matches!(
        decode_root(&lua, b"-0").expect("neg zero"),
        Value::Integer(0)
    ));
    assert!(matches!(
        decode_root(&lua, b"9223372036854775808").expect("overflow to float"),
        Value::Number(v) if v > 9e18
    ));
    let lua_int_ok: bool = lua
        .load(
            r#"
            local t = cjson.decode('{"p53":9007199254740992,"n53":-9007199254740992,"negz":-0}')
            return t.p53 == 9007199254740992 and t.n53 == -9007199254740992 and t.negz == 0
            "#,
        )
        .eval()
        .expect("lua 53bit bounds");
    assert!(lua_int_ok);
}
