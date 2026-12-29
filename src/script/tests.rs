//! `script` 组件白盒集成测试: 沙箱隔离, 并发 `SCRIPT KILL`, 全业务 Lua 剧本与 `DataDB` 端到端.

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use bytes::Bytes;
use tempfile::tempdir;

use super::*;
use crate::common::{AiKvConfig, ScriptConfig, ServerMetrics};
use crate::engine::{CommandEngine, ManualClock};
use crate::protocol::RespValue;
use crate::storage::DataDB;
use crate::storage::MemStoreView;

fn apply_mem(base: &MemStoreView, batch: &crate::storage::StorageBatch) {
    base.apply_batch(batch);
}

fn eval_mem(
    rt: &ScriptRuntime,
    base: &Arc<MemStoreView>,
    script: &[u8],
    keys: &[&[u8]],
    argv: &[&[u8]],
) -> Result<RespValue> {
    let ks = keys.iter().map(|k| Bytes::copy_from_slice(k)).collect();
    let av = argv.iter().map(|a| Bytes::copy_from_slice(a)).collect();
    let out = rt.eval(Arc::clone(base) as Arc<dyn StoreView>, script, ks, av)?;
    apply_mem(base, &out.batch);
    Ok(out.value)
}

fn engine_exec_mem(
    engine: &CommandEngine,
    base: &MemStoreView,
    cmd: &str,
    args: &[&[u8]],
) -> Result<RespValue> {
    let av: Vec<Bytes> = args.iter().map(|a| Bytes::copy_from_slice(a)).collect();
    let (resp, batch) = engine.execute(base, cmd, &av)?;
    apply_mem(base, &batch);
    Ok(resp)
}

fn make_runtime(threads: usize) -> (Arc<CommandEngine>, ScriptRuntime) {
    let cfg = AiKvConfig::for_testing().script;
    let engine = Arc::new(CommandEngine::new(1).expect("engine"));
    let rt = ScriptRuntime::new(Arc::clone(&engine), &cfg, threads).expect("runtime");
    (engine, rt)
}

#[test]
fn scr_sbx_01_02_sandbox_hardening_and_zero_cross_call_pollution() {
    let (_, rt) = make_runtime(1);
    let base = Arc::new(MemStoreView::default());

    for dangerous in [
        b"return os.clock()" as &[u8],
        b"return io.open('/etc/passwd')",
        b"return require('os')",
        b"return dofile('x')",
        b"return string.dump(function() return 1 end)",
        b"_G.evil = 1; return _G.evil",
        b"_G._G.evil = 1; return _G._G.evil",
        b"cjson.encode = 1",
        b"bit.bor = 1",
        b"string.sub = 1",
        b"redis.call = 1",
        b"redis.status_reply = 1",
    ] {
        assert!(
            eval_mem(&rt, &base, dangerous, &[], &[]).is_err(),
            "must block: {}",
            String::from_utf8_lossy(dangerous)
        );
    }

    // 预建 redis 辅助函数在连续调用中持续有效
    assert_eq!(
        eval_mem(&rt, &base, b"return redis.status_reply('OK')", &[], &[]).expect("status"),
        RespValue::SimpleString("OK".into())
    );
    assert_eq!(
        eval_mem(&rt, &base, b"return redis.sha1hex('abc')", &[], &[]).expect("sha1"),
        RespValue::BulkString(Some(Bytes::from_static(
            b"a9993e364706816aba3e25717850c26c9cd0d89d"
        )))
    );

    // 同一 SHA1 两次调用隔离裸全局变量
    let script = b"local prev = g_tmp; g_tmp = ARGV[1]; return prev";
    let r1 = eval_mem(&rt, &base, script, &[], &[b"first"]).expect("r1");
    let r2 = eval_mem(&rt, &base, script, &[], &[b"second"]).expect("r2");
    assert_eq!(r1, RespValue::BulkString(None));
    assert_eq!(r2, RespValue::BulkString(None));
}

#[test]
fn scr_sbx_03_04_readonly_noscript_and_error_rollback() {
    let clock = Arc::new(ManualClock::new(123_456));
    let engine = Arc::new(CommandEngine::with_clock(1, clock).expect("engine"));
    let cfg = AiKvConfig::for_testing().script;
    let rt = ScriptRuntime::new(Arc::clone(&engine), &cfg, 1).expect("rt");
    let base = Arc::new(MemStoreView::default());

    // EVAL_RO 允许 TIME / PING / GET, 拒绝 SET
    let ro_ok = rt
        .eval_ro(
            Arc::clone(&base) as Arc<dyn StoreView>,
            b"local t = redis.call('TIME'); local p = redis.call('PING'); return {t[1], p.ok}",
            vec![],
            vec![],
        )
        .expect("eval_ro");
    assert_eq!(
        ro_ok.value,
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"123"))),
            RespValue::BulkString(Some(Bytes::from_static(b"PONG"))),
        ]))
    );
    let ro_err = rt.eval_ro(
        Arc::clone(&base) as Arc<dyn StoreView>,
        b"return redis.call('SET', KEYS[1], ARGV[1])",
        vec![Bytes::from_static(b"k")],
        vec![Bytes::from_static(b"v")],
    );
    assert!(matches!(ro_err, Err(Error::ReadOnly(_))));

    // NOSCRIPT 命令禁止在脚本中调用
    for forbidden in [
        b"return redis.call('EVAL', 'return 1', 0)" as &[u8],
        b"return redis.call('SCRIPT', 'FLUSH')",
        b"return redis.call('SUBSCRIBE', 'ch')",
    ] {
        assert!(eval_mem(&rt, &base, forbidden, &[], &[]).is_err());
    }

    // 脚本失败时 TxOverlay 丢弃回滚, 且正常 SET 后再出错不产生任何持久化变更
    let fail_script = b"redis.call('SET', KEYS[1], 'dirty'); error('boom')";
    assert!(eval_mem(&rt, &base, fail_script, &[b"rb_k"], &[]).is_err());
    assert_eq!(
        engine_exec_mem(&engine, &base, "GET", &[b"rb_k"]).expect("get"),
        RespValue::BulkString(None)
    );
}

#[test]
fn scr_sbx_05_script_flush_epoch_and_load_validation() {
    let (_, rt) = make_runtime(1);
    let base = Arc::new(MemStoreView::default());

    assert!(rt.script_load(b"invalid lua @@@").is_err());
    let sha = rt
        .script_load(b"return tonumber(ARGV[1]) + 1")
        .expect("load");
    assert_eq!(rt.script_exists(&[&sha, "0000"]), vec![true, false]);

    let res = rt
        .evalsha(
            Arc::clone(&base) as Arc<dyn StoreView>,
            &sha,
            vec![],
            vec![Bytes::from_static(b"41")],
        )
        .expect("evalsha");
    assert_eq!(res.value, RespValue::Integer(42));

    let e0 = rt.cache_epoch();
    let e1 = rt.script_flush();
    assert_eq!(e1, e0 + 1);
    assert_eq!(rt.script_exists(&[&sha]), vec![false]);
    assert!(matches!(
        rt.evalsha(
            Arc::clone(&base) as Arc<dyn StoreView>,
            &sha,
            vec![],
            vec![]
        ),
        Err(Error::NoScript(_))
    ));
}

#[test]
fn scr_sbx_06_timeout_oom_recovery_and_concurrent_script_kill() {
    let engine = Arc::new(CommandEngine::new(1).expect("engine"));
    let cfg = ScriptConfig {
        timeout_ms: 80,
        memory_limit_bytes: 2 * 1024 * 1024,
        cache_max_scripts: 64,
        key_validation: crate::common::ScriptKeyValidation::Warn,
    };
    let rt = Arc::new(ScriptRuntime::new(Arc::clone(&engine), &cfg, 2).expect("rt"));
    let base = Arc::new(MemStoreView::default());

    // 空闲时 NOTBUSY
    assert!(matches!(
        rt.dispatch_script_command(&[Bytes::from_static(b"KILL")]),
        Ok(RespValue::Error(ref m)) if m.starts_with("NOTBUSY ")
    ));

    // 超时终止
    assert!(eval_mem(&rt, &base, b"while true do end", &[], &[]).is_err());

    // 内存超限后 VM 仍可正常执行后续脚本, 且常驻超时钩子继续生效
    assert!(
        eval_mem(
            &rt,
            &base,
            b"local t = {}; for i = 1, 200000 do t[i] = string.rep('x', 64) end; return #t",
            &[],
            &[]
        )
        .is_err()
    );
    assert_eq!(
        eval_mem(&rt, &base, b"return 7", &[], &[]).expect("recover"),
        RespValue::Integer(7)
    );
    assert!(eval_mem(&rt, &base, b"while true do end", &[], &[]).is_err());

    // 并发两线程: 死循环只读脚本可被精确 kill, 同时另一条正常脚本不受影响
    let cfg_long = ScriptConfig {
        timeout_ms: 5_000,
        memory_limit_bytes: 4 * 1024 * 1024,
        cache_max_scripts: 64,
        key_validation: crate::common::ScriptKeyValidation::Warn,
    };
    let rt2 = Arc::new(
        ScriptRuntime::new(Arc::new(CommandEngine::new(1).expect("e")), &cfg_long, 2).expect("rt2"),
    );
    let rt_bg = Arc::clone(&rt2);
    let base_bg = Arc::clone(&base);
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let req_id = rt_bg
        .submit_eval(
            b"while true do end",
            EvalRequest {
                view: base_bg,
                keys: vec![],
                argv: vec![],
                read_only: false,
            },
            move |res| {
                let _ = done_tx.send(res);
            },
        )
        .expect("submit spin");

    thread::sleep(Duration::from_millis(20));
    let normal = eval_mem(&rt2, &base, b"return 99", &[], &[]).expect("concurrent normal");
    assert_eq!(normal, RespValue::Integer(99));
    rt2.kill_request(req_id).expect("kill spin");
    let killed = done_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("spin finished");
    assert!(killed.is_err());
}

#[test]
fn scr_biz_01_all_business_lua_scripts_pass() {
    let clock = Arc::new(ManualClock::new(100_000));
    let engine = Arc::new(CommandEngine::with_clock(1, clock).expect("engine"));
    let cfg = AiKvConfig::for_testing().script;
    let rt = ScriptRuntime::new(Arc::clone(&engine), &cfg, 2).expect("rt");
    let base = Arc::new(MemStoreView::default());

    // BIZ-LUA-01: 5 Key 级联淘汰
    let cascade = br#"
        local main_z, detail_h, meta_h, idx_z, stat_h = KEYS[1], KEYS[2], KEYS[3], KEYS[4], KEYS[5]
        local member, score, detail, cap = ARGV[1], tonumber(ARGV[2]), ARGV[3], tonumber(ARGV[4])
        redis.call('ZADD', main_z, score, member)
        redis.call('ZADD', idx_z, score, member)
        redis.call('HSET', detail_h, member, detail)
        redis.call('HSET', meta_h, 'last', member)
        local cnt = redis.call('ZCARD', main_z)
        if cnt > cap then
            local evicted = redis.call('ZRANGE', main_z, 0, cnt - cap - 1)
            redis.call('ZREMRANGEBYRANK', main_z, 0, cnt - cap - 1)
            for _, m in ipairs(evicted) do
                redis.call('ZREM', idx_z, m)
                redis.call('HDEL', detail_h, m)
            end
        end
        local final_cnt = redis.call('ZCARD', main_z)
        redis.call('HSET', stat_h, 'count', tostring(final_cnt))
        return final_cnt
    "#;
    for i in 1..=8 {
        let u = format!("u{i}");
        let s = (i * 10).to_string();
        let d = format!("d{i}");
        let res = eval_mem(
            &rt,
            &base,
            cascade,
            &[b"mz", b"dh", b"mh", b"iz", b"sh"],
            &[u.as_bytes(), s.as_bytes(), d.as_bytes(), b"5"],
        )
        .expect("biz-lua-01");
        assert_eq!(res, RespValue::Integer(i.min(5)));
    }

    // BIZ-LUA-02: 52-bit 位打包 + 自毁
    let pack = br#"
        local score = tonumber(ARGV[2]) * 4294967296 + tonumber(ARGV[3])
        redis.call('ZADD', KEYS[1], score, ARGV[1])
        redis.call('HSET', KEYS[2], ARGV[1], ARGV[2])
        local total = redis.call('INCR', KEYS[3])
        if total >= tonumber(ARGV[4]) then
            redis.call('DEL', KEYS[1], KEYS[2], KEYS[3])
            return 0
        end
        return score
    "#;
    let s1 = eval_mem(
        &rt,
        &base,
        pack,
        &[b"pz", b"ph", b"pc"],
        &[b"m1", b"1048575", b"1700000001", b"2"],
    )
    .expect("s1");
    assert_eq!(
        s1,
        RespValue::Integer(1_048_575 * (1i64 << 32) + 1_700_000_001)
    );
    assert_eq!(
        eval_mem(
            &rt,
            &base,
            pack,
            &[b"pz", b"ph", b"pc"],
            &[b"m2", b"1", b"1700000002", b"2"]
        )
        .expect("s2"),
        RespValue::Integer(0)
    );
    assert_eq!(
        engine_exec_mem(&engine, &base, "EXISTS", &[b"pz", b"ph", b"pc"]).expect("gone"),
        RespValue::Integer(0)
    );

    // BIZ-LUA-03: cjson UTF-8 中文/Emoji 往返
    let cjson_rt = br#"
        local obj = cjson.decode(ARGV[1])
        obj.status = 'reviewed'
        obj.reply = ARGV[2]
        return cjson.encode(obj)
    "#;
    let out = eval_mem(
        &rt,
        &base,
        cjson_rt,
        &[],
        &[
            "{\"author\":\"测试用户\",\"text\":\"第一行\\n第二行\"}".as_bytes(),
            "回复😀成功".as_bytes(),
        ],
    )
    .expect("cjson");
    let RespValue::BulkString(Some(raw)) = out else {
        panic!("expected bulk");
    };
    let text = String::from_utf8(raw.to_vec()).expect("utf8");
    assert!(text.contains("测试用户") && text.contains("回复😀成功") && !text.contains("\\u00e6"));

    // BIZ-LUA-04: TIME + ZRANGEBYSCORE + ZRANGEBYLEX + 动态 #KEYS
    engine_exec_mem(
        &engine,
        &base,
        "ZADD",
        &[b"lexz", b"0", b"lease_a", b"0", b"lease_b"],
    )
    .expect("zadd");
    let lex_out = eval_mem(
        &rt,
        &base,
        b"local t = redis.call('TIME'); return redis.call('ZRANGEBYLEX', KEYS[1], '-', '+', 'LIMIT', 0, 1)",
        &[b"lexz"],
        &[],
    )
    .expect("lex");
    assert_eq!(
        lex_out,
        RespValue::Array(Some(vec![RespValue::BulkString(Some(Bytes::from_static(
            b"lease_a"
        )))]))
    );

    // BIZ-BIT-02: bit.bor + 含 \0 字节字符串
    let mut rec = vec![0x01u8, 0, 0, 0, 0, 0, 0, 0, 0x07, 0xd0, 1, 0];
    let merged = eval_mem(
        &rt,
        &base,
        br#"
            redis.call('SETRANGE', KEYS[1], 0, ARGV[1])
            local old = redis.call('GETRANGE', KEYS[1], 0, 11)
            local m = bit.bor(string.byte(old, 1), 0x02)
            redis.call('SETRANGE', KEYS[1], 0, string.char(m) .. string.sub(old, 2))
            return string.byte(redis.call('GETRANGE', KEYS[1], 0, 11), 1)
        "#,
        &[b"bit_k"],
        &[&rec],
    )
    .expect("bit.bor");
    assert_eq!(merged, RespValue::Integer(0x03));
    rec.clear();

    // BIZ-TS-03: 递归 tValues 32 参数展开 + BIZ-CHAT-02 unpack
    let tvalues = br#"
        local function tValues(t, idx)
            idx = idx or 1
            if idx > #t then return end
            return t[idx], tValues(t, idx + 1)
        end
        return redis.call('HSET', KEYS[1], tValues(ARGV))
    "#;
    let mut args_32 = Vec::new();
    let pairs: Vec<String> = (0..32).map(|i| format!("k{i}")).collect();
    for p in &pairs {
        args_32.push(p.as_bytes());
    }
    assert_eq!(
        eval_mem(&rt, &base, tvalues, &[b"tv_h"], &args_32).expect("tvalues"),
        RespValue::Integer(16)
    );
    let unpack_res = eval_mem(
        &rt,
        &base,
        b"redis.call('MSET', unpack(ARGV)); return redis.call('GET', ARGV[1])",
        &[b"uk1", b"uk2"],
        &[b"uk1", b"uv1", b"uk2", b"uv2"],
    )
    .expect("unpack");
    assert_eq!(
        unpack_res,
        RespValue::BulkString(Some(Bytes::from_static(b"uv1")))
    );

    // BIZ-EXT-03: Streams XREVRANGE -> XDEL -> XADD
    engine_exec_mem(
        &engine,
        &base,
        "XADD",
        &[b"s1", b"1-0", b"id", b"101", b"ver", b"1"],
    )
    .expect("xadd");
    let new_id = eval_mem(
        &rt,
        &base,
        br#"
            local last = redis.call('XREVRANGE', KEYS[1], '+', '-', 'COUNT', 1)
            local old_id = last[1][1]
            local fields = last[1][2]
            redis.call('XDEL', KEYS[1], old_id)
            return redis.call('XADD', KEYS[1], '*', 'id', fields[2], 'ver', ARGV[1])
        "#,
        &[b"s1"],
        &[b"2"],
    )
    .expect("stream lua");
    assert!(matches!(new_id, RespValue::BulkString(Some(_))));
}

#[test]
fn scr_e2e_01_datadb_owned_snapshot_persistence_and_metrics() {
    let dir = tempdir().expect("tmp");
    let cfg = AiKvConfig::for_testing();
    let db = Arc::new(DataDB::open(dir.path(), &cfg.storage).expect("open db"));
    let engine = Arc::new(CommandEngine::new(1).expect("engine"));
    let metrics = Arc::new(ServerMetrics::new());
    let rt = ScriptRuntime::with_metrics(
        Arc::clone(&engine),
        &cfg.script,
        2,
        Some(Arc::clone(&metrics)),
    )
    .expect("rt");

    let script = b"redis.call('INCRBY', KEYS[1], ARGV[1]); return redis.call('GET', KEYS[1])";
    let out1 = rt
        .eval(
            Arc::new(db.owned_snapshot()),
            script,
            vec![Bytes::from_static(b"e2e_cnt")],
            vec![Bytes::from_static(b"10")],
        )
        .expect("e2e eval1");
    assert_eq!(
        out1.value,
        RespValue::BulkString(Some(Bytes::from_static(b"10")))
    );
    db.apply_batch(&out1.batch, false).expect("apply1");

    let sha = sha1_hex(script);
    assert!(matches!(
        rt.evalsha(
            Arc::new(db.owned_snapshot()),
            "0000000000000000000000000000000000000000",
            vec![],
            vec![]
        ),
        Err(Error::NoScript(_))
    ));
    let out2 = rt
        .evalsha(
            Arc::new(db.owned_snapshot()),
            &sha,
            vec![Bytes::from_static(b"e2e_cnt")],
            vec![Bytes::from_static(b"5")],
        )
        .expect("e2e evalsha");
    assert_eq!(
        out2.value,
        RespValue::BulkString(Some(Bytes::from_static(b"15")))
    );
    db.apply_batch(&out2.batch, true).expect("apply2");

    let snap = metrics.snapshot();
    assert_eq!(snap.eval_cache_hits, 1);
    assert_eq!(snap.eval_cache_misses, 1);
}

#[test]
fn scr_sbx_07_batch_execution_rollback_and_dirty_unkillable() {
    use std::sync::mpsc;

    let engine = Arc::new(CommandEngine::new(1).expect("engine"));
    let cfg = ScriptConfig {
        timeout_ms: 120,
        memory_limit_bytes: 4 * 1024 * 1024,
        cache_max_scripts: 64,
        key_validation: crate::common::ScriptKeyValidation::Warn,
    };
    let rt = Arc::new(ScriptRuntime::new(Arc::clone(&engine), &cfg, 2).expect("rt"));
    let base = Arc::new(MemStoreView::default());

    let e_write = rt
        .resolve_script(
            "EVAL",
            &Bytes::from_static(b"redis.call('INCR', KEYS[1]); return redis.call('GET', KEYS[1])"),
        )
        .expect("e_write");
    let e_fail = rt
        .resolve_script(
            "EVAL",
            &Bytes::from_static(b"redis.call('SET', KEYS[1], 'bad'); error('abort')"),
        )
        .expect("e_fail");
    let e_ro = rt
        .resolve_script(
            "EVAL_RO",
            &Bytes::from_static(b"return redis.call('GET', KEYS[1])"),
        )
        .expect("e_ro");
    let e_dirty_env = rt
        .resolve_script(
            "EVAL",
            &Bytes::from_static(b"g_leak = ARGV[1]; KEYS = 'shadow'; return KEYS"),
        )
        .expect("e_dirty_env");
    let e_clean_env = rt
        .resolve_script(
            "EVAL",
            &Bytes::from_static(b"return { tostring(g_leak), KEYS[1] }"),
        )
        .expect("e_clean_env");

    let items = vec![
        BatchEvalItem {
            entry: Arc::clone(&e_write),
            keys: vec![Bytes::from_static(b"bk")],
            argv: vec![],
            read_only: false,
            deadline: None,
            cancel: None,
        },
        BatchEvalItem {
            entry: Arc::clone(&e_fail),
            keys: vec![Bytes::from_static(b"bk")],
            argv: vec![],
            read_only: false,
            deadline: None,
            cancel: None,
        },
        BatchEvalItem {
            entry: Arc::clone(&e_ro),
            keys: vec![Bytes::from_static(b"bk")],
            argv: vec![],
            read_only: true,
            deadline: None,
            cancel: None,
        },
        BatchEvalItem {
            entry: Arc::clone(&e_write),
            keys: vec![Bytes::from_static(b"bk")],
            argv: vec![],
            read_only: false,
            deadline: None,
            cancel: None,
        },
        BatchEvalItem {
            entry: Arc::clone(&e_dirty_env),
            keys: vec![Bytes::from_static(b"k_keep")],
            argv: vec![Bytes::from_static(b"secret")],
            read_only: true,
            deadline: None,
            cancel: None,
        },
        BatchEvalItem {
            entry: Arc::clone(&e_clean_env),
            keys: vec![Bytes::from_static(b"k_next")],
            argv: vec![],
            read_only: true,
            deadline: None,
            cancel: None,
        },
    ];

    let (tx, rx) = mpsc::sync_channel(1);
    rt.submit_eval_batch(Arc::clone(&base) as Arc<dyn StoreView>, items, move |res| {
        let _ = tx.send(res);
    })
    .expect("submit batch");
    let batch_out = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("batch recv")
        .expect("batch ok");
    assert_eq!(batch_out.results.len(), 6);
    assert_eq!(
        batch_out.results[0].as_ref().expect("r0"),
        &RespValue::BulkString(Some(Bytes::from_static(b"1")))
    );
    assert!(batch_out.results[1].is_err());
    assert_eq!(
        batch_out.results[2].as_ref().expect("r2"),
        &RespValue::BulkString(Some(Bytes::from_static(b"1")))
    );
    assert_eq!(
        batch_out.results[3].as_ref().expect("r3"),
        &RespValue::BulkString(Some(Bytes::from_static(b"2")))
    );
    assert_eq!(
        batch_out.results[4].as_ref().expect("r4"),
        &RespValue::BulkString(Some(Bytes::from_static(b"shadow")))
    );
    assert_eq!(
        batch_out.results[5].as_ref().expect("r5"),
        &RespValue::Array(Some(vec![
            RespValue::BulkString(Some(Bytes::from_static(b"nil"))),
            RespValue::BulkString(Some(Bytes::from_static(b"k_next"))),
        ]))
    );
    base.apply_batch(&batch_out.batch);
    assert_eq!(
        engine_exec_mem(&engine, &base, "GET", &[b"bk"]).expect("persisted"),
        RespValue::BulkString(Some(Bytes::from_static(b"2")))
    );

    // 写脏脚本执行死循环时 SCRIPT KILL 返回 UNKILLABLE, 超时退场后恢复 NOTBUSY
    let cfg_spin = ScriptConfig {
        timeout_ms: 150,
        memory_limit_bytes: 4 * 1024 * 1024,
        cache_max_scripts: 64,
        key_validation: crate::common::ScriptKeyValidation::Warn,
    };
    let rt_spin = Arc::new(
        ScriptRuntime::new(Arc::new(CommandEngine::new(1).expect("e")), &cfg_spin, 1)
            .expect("rt_spin"),
    );
    let (s_tx, s_rx) = mpsc::sync_channel(1);
    rt_spin
        .submit_eval(
            b"redis.call('SET', 'dk', '1'); while true do end",
            EvalRequest {
                view: base,
                keys: vec![],
                argv: vec![],
                read_only: false,
            },
            move |res| {
                let _ = s_tx.send(res);
            },
        )
        .expect("submit dirty spin");
    thread::sleep(Duration::from_millis(25));
    assert!(matches!(
        rt_spin.dispatch_script_command(&[Bytes::from_static(b"KILL")]),
        Ok(RespValue::Error(ref m)) if m.starts_with("UNKILLABLE ")
    ));
    let spin_res = s_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("spin timed out");
    assert!(spin_res.is_err());
    assert!(matches!(
        rt_spin.dispatch_script_command(&[Bytes::from_static(b"KILL")]),
        Ok(RespValue::Error(ref m)) if m.starts_with("NOTBUSY ")
    ));
}

#[test]
fn scr_sbx_08_key_validation_modes_and_fatal_pcall_rollback() {
    let engine = Arc::new(CommandEngine::new(1).expect("engine"));
    let base = Arc::new(MemStoreView::default());
    let metrics = Arc::new(ServerMetrics::new());
    let cfg = ScriptConfig {
        timeout_ms: 500,
        memory_limit_bytes: 2 * 1024 * 1024,
        cache_max_scripts: 64,
        key_validation: crate::common::ScriptKeyValidation::Reject,
    };
    let strict =
        ScriptRuntime::with_metrics(Arc::clone(&engine), &cfg, 1, Some(Arc::clone(&metrics)))
            .expect("strict rt");

    // 声明 key 正常执行
    assert_eq!(
        eval_mem(
            &strict,
            &base,
            b"return redis.call('SET', KEYS[1], 'v')",
            &[b"k_ok"],
            &[]
        )
        .expect("declared"),
        RespValue::SimpleString("OK".into())
    );

    // redis.pcall 也不能吞掉未声明 key 错误, 且整个脚本覆盖层回滚
    let undeclared_pcall =
        b"redis.call('SET', KEYS[1], 'dirty'); redis.pcall('SET', 'k_bad', 'x'); return 1";
    assert!(eval_mem(&strict, &base, undeclared_pcall, &[b"k_clean"], &[]).is_err());
    assert_eq!(
        engine_exec_mem(&engine, &base, "GET", &[b"k_clean"]).expect("get clean"),
        RespValue::BulkString(None)
    );
    assert_eq!(
        engine_exec_mem(&engine, &base, "GET", &[b"k_bad"]).expect("get bad"),
        RespValue::BulkString(None)
    );
    assert!(metrics.snapshot().script_key_rejects >= 1);

    // Lua 原生 pcall 捕获后仍然由 sticky fatal 中止并回滚
    let caught = b"redis.call('SET', KEYS[1], 'dirty2'); local ok = pcall(function() return redis.pcall('SET', 'k_bad2', 'x') end); return ok";
    assert!(eval_mem(&strict, &base, caught, &[b"k_clean2"], &[]).is_err());
    assert_eq!(
        engine_exec_mem(&engine, &base, "GET", &[b"k_clean2"]).expect("get clean2"),
        RespValue::BulkString(None)
    );

    // 只读脚本同样校验未声明 key
    assert!(
        strict
            .eval_ro(
                Arc::clone(&base) as Arc<dyn StoreView>,
                b"return redis.call('GET', 'undeclared_ro')",
                vec![],
                vec![],
            )
            .is_err()
    );

    // 无 key 全局命令与动态 key 命令禁止; 无状态命令放行
    for script in [
        b"return redis.call('TIME')" as &[u8],
        b"return redis.call('PING')",
    ] {
        assert!(eval_mem(&strict, &base, script, &[], &[]).is_ok());
    }
    for script in [
        b"return redis.call('KEYS', '*')" as &[u8],
        b"return redis.call('SCAN', '0')",
        b"return redis.call('DBSIZE')",
        b"return redis.call('FLUSHDB')",
        b"return redis.call('ATOM.EXEC', 'SET k v')",
    ] {
        assert!(eval_mem(&strict, &base, script, &[], &[]).is_err());
    }

    // Warn 模式放行并记录指标, Reject 才拒绝
    let warn_cfg = ScriptConfig {
        timeout_ms: 500,
        memory_limit_bytes: 2 * 1024 * 1024,
        cache_max_scripts: 64,
        key_validation: crate::common::ScriptKeyValidation::Warn,
    };
    let warn_rt = ScriptRuntime::new(Arc::clone(&engine), &warn_cfg, 1).expect("warn rt");
    assert!(
        eval_mem(
            &warn_rt,
            &base,
            b"return redis.call('SET', 'k_warn', '1')",
            &[],
            &[]
        )
        .is_ok()
    );

    // 批内 fatal 只回滚当前脚本, 后续合法脚本继续执行
    let e_bad = strict
        .resolve_script("EVAL", &Bytes::from_static(caught))
        .expect("e_bad");
    let e_ok = strict
        .resolve_script(
            "EVAL",
            &Bytes::from_static(b"return redis.call('SET', KEYS[1], 'ok2')"),
        )
        .expect("e_ok");
    let items = vec![
        BatchEvalItem {
            entry: e_bad,
            keys: vec![Bytes::from_static(b"k_batch_bad")],
            argv: vec![],
            read_only: false,
            deadline: None,
            cancel: None,
        },
        BatchEvalItem {
            entry: e_ok,
            keys: vec![Bytes::from_static(b"k_batch_ok")],
            argv: vec![],
            read_only: false,
            deadline: None,
            cancel: None,
        },
    ];
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    strict
        .submit_eval_batch(Arc::clone(&base) as Arc<dyn StoreView>, items, move |res| {
            let _ = tx.send(res);
        })
        .expect("submit batch");
    let out = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("recv")
        .expect("batch out");
    assert!(out.results[0].is_err());
    assert!(out.results[1].is_ok());
    base.apply_batch(&out.batch);
    assert_eq!(
        engine_exec_mem(&engine, &base, "GET", &[b"k_batch_bad"]).expect("bad absent"),
        RespValue::BulkString(None)
    );
    assert_eq!(
        engine_exec_mem(&engine, &base, "GET", &[b"k_batch_ok"]).expect("ok present"),
        RespValue::BulkString(Some(Bytes::from_static(b"ok2")))
    );
}

#[test]
fn scr_t21_batch_isolation_cancel_deadline_and_write_limit() {
    use std::sync::atomic::AtomicBool;
    assert_eq!(
        ScriptConfig::default().key_validation,
        crate::common::ScriptKeyValidation::Warn
    );
    let cfg = ScriptConfig {
        timeout_ms: 500,
        memory_limit_bytes: 32 * 1024 * 1024,
        cache_max_scripts: 64,
        key_validation: crate::common::ScriptKeyValidation::Reject,
    };
    let rt =
        ScriptRuntime::new(Arc::new(CommandEngine::new(1).expect("eng")), &cfg, 1).expect("rt");
    let base = Arc::new(MemStoreView::default());
    let e_ok = rt
        .resolve_script(
            "EVAL",
            &Bytes::from_static(b"redis.call('SET', KEYS[1], 'ok'); return 1"),
        )
        .expect("ok");
    let e_big = rt
        .resolve_script(
            "EVAL",
            &Bytes::from_static(b"local v = string.rep('x', 500000); for i=1,10 do redis.call('SET', KEYS[1], v .. i) end; return 1"),
        )
        .expect("big");
    let cancel = Arc::new(AtomicBool::new(true));
    let items = vec![
        BatchEvalItem {
            entry: Arc::clone(&e_ok),
            keys: vec![Bytes::from_static(b"k_cancel")],
            argv: vec![],
            read_only: false,
            deadline: None,
            cancel: Some(cancel),
        },
        BatchEvalItem {
            entry: Arc::clone(&e_ok),
            keys: vec![Bytes::from_static(b"k_expired")],
            argv: vec![],
            read_only: false,
            deadline: Some(std::time::Instant::now() - Duration::from_secs(1)),
            cancel: None,
        },
        BatchEvalItem {
            entry: e_big,
            keys: vec![Bytes::from_static(b"k_big")],
            argv: vec![],
            read_only: false,
            deadline: None,
            cancel: None,
        },
        BatchEvalItem {
            entry: e_ok,
            keys: vec![Bytes::from_static(b"k_good")],
            argv: vec![],
            read_only: false,
            deadline: None,
            cancel: None,
        },
    ];
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    rt.submit_eval_batch(Arc::clone(&base) as Arc<dyn StoreView>, items, move |res| {
        let _ = tx.send(res);
    })
    .expect("submit");
    let out = rx
        .recv_timeout(Duration::from_secs(3))
        .expect("recv")
        .expect("out");
    assert!(out.results[0].is_err(), "cancelled item must fail");
    assert!(out.results[1].is_err(), "expired item must fail");
    assert!(
        matches!(&out.results[2], Err(Error::Script(m)) if m.contains("write set exceeded")),
        "oversized write-set item must fail cleanly: {:?}",
        out.results[2]
    );
    assert_eq!(out.results[3].as_ref().ok(), Some(&RespValue::Integer(1)));
    assert_eq!(out.batch.len(), 1, "only healthy k_good may commit");
}

#[test]
fn scr_t21_batch_cumulative_write_limit_returns_tryagain() {
    let cfg = ScriptConfig {
        timeout_ms: 500,
        memory_limit_bytes: 64 * 1024 * 1024,
        cache_max_scripts: 64,
        key_validation: crate::common::ScriptKeyValidation::Reject,
    };
    let rt =
        ScriptRuntime::new(Arc::new(CommandEngine::new(1).expect("eng")), &cfg, 1).expect("rt");
    let base = Arc::new(MemStoreView::default());
    // 每条写 3.5 MiB (< 单脚本 4 MiB 上限), 2 条合计 7 MiB <= 8 MiB, 第 3 条超限返 TRYAGAIN 并回滚.
    let e_3m5 = rt
        .resolve_script(
            "EVAL",
            &Bytes::from_static(b"redis.call('SET', KEYS[1], string.rep('a', 3670016)); return 1"),
        )
        .expect("3.5m");
    let items: Vec<BatchEvalItem> = [b"kb1".as_slice(), b"kb2", b"kb3"]
        .into_iter()
        .map(|k| BatchEvalItem {
            entry: Arc::clone(&e_3m5),
            keys: vec![Bytes::copy_from_slice(k)],
            argv: vec![],
            read_only: false,
            deadline: None,
            cancel: None,
        })
        .collect();
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    rt.submit_eval_batch(Arc::clone(&base) as Arc<dyn StoreView>, items, move |res| {
        let _ = tx.send(res);
    })
    .expect("submit");
    let out = rx
        .recv_timeout(Duration::from_secs(3))
        .expect("recv")
        .expect("out");
    assert_eq!(out.results[0].as_ref().ok(), Some(&RespValue::Integer(1)));
    assert_eq!(out.results[1].as_ref().ok(), Some(&RespValue::Integer(1)));
    assert!(
        matches!(&out.results[2], Err(Error::TryAgain(m)) if m.contains("batch write limit")),
        "3rd item must hit cumulative 8 MiB TRYAGAIN guard: {:?}",
        out.results[2]
    );
    base.apply_batch(&out.batch);
    let eng = CommandEngine::new(1).expect("eng");
    assert!(matches!(
        engine_exec_mem(&eng, &base, "GET", &[b"kb1"]),
        Ok(RespValue::BulkString(Some(_)))
    ));
    assert!(matches!(
        engine_exec_mem(&eng, &base, "GET", &[b"kb2"]),
        Ok(RespValue::BulkString(Some(_)))
    ));
    assert_eq!(
        engine_exec_mem(&eng, &base, "GET", &[b"kb3"]).expect("kb3 absent"),
        RespValue::BulkString(None)
    );
}
