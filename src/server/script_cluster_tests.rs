//! 集群 Lua 严格 key 校验与跨连接脚本合批白盒测试.

use bytes::Bytes;

use super::tests_cluster::RespClient;
use super::tests_cluster_support::{
    find_slot_leader_idx, make_3node_specs, make_3node_specs_with_validation, start_cluster,
};
use crate::protocol::RespValue;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn srv_clu_08_strict_script_key_validation_rejects_fatal_and_rolls_back() {
    let specs = make_3node_specs_with_validation(4, crate::common::ScriptKeyValidation::Reject);
    let nodes = start_cluster(&specs).await;
    let key = "{strictlua}:counter";
    let slot = crate::common::key_slot(key.as_bytes());
    let l_idx = find_slot_leader_idx(&nodes, slot);
    let mut client = RespClient::connect(nodes[l_idx].local_addr()).await;

    let bad = b"local v = tonumber(redis.call('GET', '{strictlua}:counter') or '0'); redis.call('SET', '{strictlua}:counter', tostring(v + 1)); return v";
    assert!(matches!(
        client.cmd(&[b"EVAL", bad, b"1", b"{strictlua}:dummy"]).await,
        RespValue::Error(ref msg) if msg.contains("undeclared key")
    ));
    assert_eq!(
        client.cmd(&[b"GET", key.as_bytes()]).await,
        RespValue::BulkString(None)
    );

    let pcall_bad = b"redis.call('SET', KEYS[1], 'dirty'); redis.pcall('SET', '{strictlua}:bad', 'x'); return 1";
    assert!(matches!(
        client.cmd(&[b"EVAL", pcall_bad, b"1", b"{strictlua}:clean"]).await,
        RespValue::Error(ref msg) if msg.contains("undeclared key")
    ));
    assert_eq!(
        client.cmd(&[b"GET", b"{strictlua}:clean"]).await,
        RespValue::BulkString(None)
    );

    assert!(matches!(
        client.cmd(&[b"EVAL", b"return redis.call('GET', 'undeclared_ro')", b"0"]).await,
        RespValue::Error(ref msg) if msg.contains("undeclared key")
    ));
    assert!(matches!(
        client.cmd(&[b"EVAL", b"return redis.call('KEYS', '*')", b"0"]).await,
        RespValue::Error(ref msg) if msg.contains("not allowed from script")
    ));

    let ok = b"local v = tonumber(redis.call('GET', KEYS[1]) or '0'); redis.call('SET', KEYS[1], tostring(v + 1)); return v";
    assert_eq!(
        client.cmd(&[b"EVAL", ok, b"1", key.as_bytes()]).await,
        RespValue::Integer(0)
    );
    for s in nodes {
        s.shutdown().await.expect("shutdown");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn srv_clu_09_script_coalescer_hot_rmw_and_batch_error_isolation() {
    let specs = make_3node_specs(4);
    let nodes = start_cluster(&specs).await;
    let key = "{clua}:counter";
    let slot = crate::common::key_slot(key.as_bytes());
    let l_idx = find_slot_leader_idx(&nodes, slot);
    let addr = nodes[l_idx].local_addr();
    let good_script = b"local v = tonumber(redis.call('GET', KEYS[1]) or '0'); local n = v + 1; redis.call('SET', KEYS[1], tostring(n)); return n";

    let mut tasks = Vec::new();
    for _ in 0..12 {
        tasks.push(tokio::spawn(async move {
            let mut c = RespClient::connect(addr).await;
            for _ in 0..20 {
                let resp = c.cmd(&[b"EVAL", good_script, b"1", key.as_bytes()]).await;
                assert!(matches!(resp, RespValue::Integer(_)), "unexpected {resp:?}");
            }
        }));
    }
    for t in tasks {
        t.await.expect("hot script task");
    }
    let mut lc = RespClient::connect(addr).await;
    assert_eq!(
        lc.cmd(&[b"GET", key.as_bytes()]).await,
        RespValue::BulkString(Some(Bytes::from_static(b"240")))
    );

    let mix_key = b"{clua}:mix";
    let bad_script = b"redis.call('SET', KEYS[1], 'bad'); error('boom')";
    let mut mix_tasks = Vec::new();
    for idx in 0..16 {
        mix_tasks.push(tokio::spawn(async move {
            let mut c = RespClient::connect(addr).await;
            for _ in 0..10 {
                if idx % 2 == 0 {
                    let resp = c.cmd(&[b"EVAL", good_script, b"1", mix_key]).await;
                    assert!(matches!(resp, RespValue::Integer(_)));
                } else {
                    let resp = c.cmd(&[b"EVAL", bad_script, b"1", mix_key]).await;
                    assert!(matches!(resp, RespValue::Error(_)));
                }
            }
        }));
    }
    for t in mix_tasks {
        t.await.expect("mixed script task");
    }
    assert_eq!(
        lc.cmd(&[b"GET", mix_key]).await,
        RespValue::BulkString(Some(Bytes::from_static(b"80")))
    );

    for s in nodes {
        s.shutdown().await.expect("shutdown");
    }
}
