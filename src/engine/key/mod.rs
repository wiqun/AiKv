//! Key 生命周期, `KEYS`/`SCAN` 与通用服务器信息命令实现 (`DUMP`/`RESTORE` 委托至 `dump.rs`).

use bytes::Bytes;

use crate::common::{Error, Result};
use crate::engine::context::{ExecCtx, bulk_vec};
use crate::protocol::RespValue;

mod basic;
mod dump;
pub(crate) mod scan;
mod ttl;

pub(crate) use scan::scan_keyspace_stats;

pub(crate) fn dispatch(ctx: &mut ExecCtx<'_, '_>, cmd: &str, args: &[Bytes]) -> Result<RespValue> {
    match cmd {
        "DEL" | "UNLINK" => basic::cmd_del(ctx, args),
        "EXISTS" => basic::cmd_exists(ctx, args),
        "TYPE" => basic::cmd_type(ctx, args),
        "EXPIRE" => ttl::cmd_expire(ctx, args, false, false),
        "PEXPIRE" => ttl::cmd_expire(ctx, args, false, true),
        "EXPIREAT" => ttl::cmd_expire(ctx, args, true, false),
        "PEXPIREAT" => ttl::cmd_expire(ctx, args, true, true),
        "TTL" => ttl::cmd_ttl(ctx, args, false),
        "PTTL" => ttl::cmd_ttl(ctx, args, true),
        "PERSIST" => ttl::cmd_persist(ctx, args),
        "KEYS" => scan::cmd_keys(ctx, args),
        "SCAN" => scan::cmd_scan(ctx, args),
        "DUMP" => dump::cmd_dump(ctx, args),
        "RESTORE" => dump::cmd_restore(ctx, args),
        "PING" => basic::cmd_ping(args),
        "ECHO" => Ok(bulk_vec(args[0].to_vec())),
        "TIME" => basic::cmd_time(ctx),
        "DBSIZE" => basic::cmd_dbsize(ctx, args),
        "FLUSHDB" | "FLUSHALL" => basic::cmd_flush(ctx),
        "OBJECT" => basic::cmd_object(ctx, args),
        _ => Err(Error::UnknownCommand(cmd.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::engine::tests::exec_mem as exec;
    use crate::engine::{CommandEngine, ManualClock};
    use crate::storage::MemStoreView;

    #[test]
    fn eng_key_01_expire_flags_and_manual_clock() {
        let clock = Arc::new(ManualClock::new(10_000));
        let engine = CommandEngine::with_clock(1, clock.clone()).expect("engine");
        let base = MemStoreView::default();

        exec(&engine, &base, "SET", &[b"k", b"v"]).expect("set");
        assert_eq!(
            exec(&engine, &base, "EXPIRE", &[b"k", b"10", b"XX"]).expect("xx0"),
            RespValue::Integer(0)
        );
        assert_eq!(
            exec(&engine, &base, "EXPIRE", &[b"k", b"10", b"NX"]).expect("nx1"),
            RespValue::Integer(1)
        );
        assert_eq!(
            exec(&engine, &base, "EXPIRE", &[b"k", b"5", b"GT"]).expect("gt0"),
            RespValue::Integer(0)
        );
        assert_eq!(
            exec(&engine, &base, "EXPIRE", &[b"k", b"20", b"GT"]).expect("gt1"),
            RespValue::Integer(1)
        );
        assert_eq!(
            exec(&engine, &base, "PERSIST", &[b"k"]).expect("persist"),
            RespValue::Integer(1)
        );
        assert_eq!(
            exec(&engine, &base, "TTL", &[b"k"]).expect("ttl-1"),
            RespValue::Integer(-1)
        );

        exec(&engine, &base, "EXPIRE", &[b"k", b"5"]).expect("exp5");
        clock.advance_ms(5_001);
        assert_eq!(
            exec(&engine, &base, "EXISTS", &[b"k"]).expect("ex0"),
            RespValue::Integer(0)
        );
    }

    #[test]
    fn eng_key_02_dump_restore_and_scan_time_flush() {
        let clock = Arc::new(ManualClock::new(50_000));
        let engine = CommandEngine::with_clock(1, clock).expect("engine");
        let base = MemStoreView::default();

        exec(
            &engine,
            &base,
            "HSET",
            &[b"src", b"f1", b"v1", b"f2", b"\x00\x01"],
        )
        .expect("hset");
        exec(&engine, &base, "EXPIRE", &[b"src", b"60"]).expect("exp");
        let RespValue::BulkString(Some(dumped)) =
            exec(&engine, &base, "DUMP", &[b"src"]).expect("dump")
        else {
            panic!("dump bulk");
        };

        exec(&engine, &base, "RESTORE", &[b"dst", b"60000", &dumped]).expect("restore");
        assert!(matches!(
            exec(&engine, &base, "RESTORE", &[b"dst", b"60000", &dumped]),
            Err(Error::BusyKey)
        ));
        assert_eq!(
            exec(&engine, &base, "HGET", &[b"dst", b"f2"]).expect("hget"),
            bulk_vec(b"\x00\x01".to_vec())
        );
        assert_eq!(
            exec(&engine, &base, "DBSIZE", &[]).expect("dbsize"),
            RespValue::Integer(2)
        );
        assert_eq!(
            exec(&engine, &base, "TIME", &[]).expect("time"),
            RespValue::Array(Some(vec![
                bulk_vec(b"50".to_vec()),
                bulk_vec(b"0".to_vec())
            ]))
        );
        let _ = exec(
            &engine,
            &base,
            "SCAN",
            &[b"0", b"MATCH", b"d*", b"COUNT", b"10"],
        )
        .expect("scan");
        exec(&engine, &base, "FLUSHDB", &[]).expect("flush");
        assert_eq!(
            exec(&engine, &base, "DBSIZE", &[]).expect("db0"),
            RespValue::Integer(0)
        );
    }

    #[test]
    fn object_subcommands_and_lazy_expiry_with_manual_clock() {
        let clock = Arc::new(ManualClock::new(20_000));
        let engine = CommandEngine::with_clock(1, clock.clone()).expect("engine");
        let base = MemStoreView::default();

        exec(&engine, &base, "SET", &[b"ok", b"v", b"EX", b"5"]).expect("set");
        assert_eq!(
            exec(&engine, &base, "OBJECT", &[b"ENCODING", b"ok"]).expect("enc"),
            bulk_vec(b"String".to_vec())
        );
        assert_eq!(
            exec(&engine, &base, "OBJECT", &[b"REFCOUNT", b"ok"]).expect("ref"),
            RespValue::Integer(1)
        );
        assert_eq!(
            exec(&engine, &base, "OBJECT", &[b"IDLETIME", b"ok"]).expect("idle"),
            RespValue::Integer(0)
        );
        assert_eq!(
            exec(&engine, &base, "OBJECT", &[b"FREQ", b"ok"]).expect("freq"),
            RespValue::Integer(0)
        );

        clock.advance_ms(5_001);
        assert_eq!(
            exec(&engine, &base, "OBJECT", &[b"ENCODING", b"ok"]).expect("exp enc"),
            RespValue::BulkString(None)
        );
        assert_eq!(
            exec(&engine, &base, "OBJECT", &[b"REFCOUNT", b"ok"]).expect("exp ref"),
            RespValue::BulkString(None)
        );
        assert!(exec(&engine, &base, "OBJECT", &[b"BOGUS", b"ok"]).is_err());
        assert!(exec(&engine, &base, "OBJECT", &[b"ENCODING"]).is_err());
    }

    #[test]
    fn eng_key_02_scan_delete_during_iteration_and_pexpire() {
        let clock = Arc::new(ManualClock::new(10_000));
        let engine = CommandEngine::with_clock(1, clock.clone()).expect("engine");
        let base = MemStoreView::default();

        for i in 0..120 {
            let k = format!("k:{i:03}");
            exec(&engine, &base, "SET", &[k.as_bytes(), b"v"]).expect("set");
        }

        let mut cursor = b"0".to_vec();
        let mut deleted = 0usize;
        loop {
            let RespValue::Array(Some(parts)) = exec(
                &engine,
                &base,
                "SCAN",
                &[&cursor, b"MATCH", b"k:*", b"COUNT", b"25"],
            )
            .expect("scan") else {
                panic!("scan array");
            };
            let RespValue::BulkString(Some(next_cur)) = &parts[0] else {
                panic!("cursor");
            };
            let RespValue::Array(Some(items)) = &parts[1] else {
                panic!("items");
            };
            for item in items {
                let RespValue::BulkString(Some(k)) = item else {
                    panic!("key");
                };
                exec(&engine, &base, "DEL", &[k]).expect("del");
                deleted += 1;
            }
            if next_cur.as_ref() == b"0" {
                break;
            }
            cursor = next_cur.to_vec();
        }
        assert_eq!(deleted, 120);
        assert_eq!(
            exec(&engine, &base, "DBSIZE", &[]).expect("dbsize"),
            RespValue::Integer(0)
        );

        exec(&engine, &base, "SET", &[b"pk", b"v"]).expect("set pk");
        assert_eq!(
            exec(&engine, &base, "PEXPIRE", &[b"pk", b"500"]).expect("pexpire"),
            RespValue::Integer(1)
        );
        clock.advance_ms(400);
        assert_eq!(
            exec(&engine, &base, "EXISTS", &[b"pk"]).expect("exists"),
            RespValue::Integer(1)
        );
        clock.advance_ms(101);
        assert_eq!(
            exec(&engine, &base, "EXISTS", &[b"pk"]).expect("expired"),
            RespValue::Integer(0)
        );
        assert_eq!(
            exec(&engine, &base, "DBSIZE", &[]).expect("dbsize after expire"),
            RespValue::Integer(0)
        );
    }

    #[test]
    fn eng_key_03_dbsize_refreshes_keyspace_cache_and_get_tracks_hits() {
        let clock = Arc::new(ManualClock::new(100_000));
        let metrics = Arc::new(crate::common::ServerMetrics::new());
        let engine = CommandEngine::with_clock_and_metrics(1, clock.clone(), Some(metrics.clone()))
            .expect("engine");
        let base = MemStoreView::default();

        exec(&engine, &base, "SET", &[b"k_perm", b"v1"]).expect("set perm");
        exec(&engine, &base, "SET", &[b"k_ttl", b"v2", b"EX", b"10"]).expect("set ttl");
        assert_eq!(
            exec(&engine, &base, "DBSIZE", &[]).expect("dbsize"),
            RespValue::Integer(2)
        );
        let ks = engine.keyspace_scan_snapshot();
        assert_eq!(ks.keys, 2);
        assert_eq!(ks.expires, 1);
        assert_eq!(ks.avg_ttl_ms, 10_000);
        assert_eq!(ks.scanned_at_sec, 100);

        assert_eq!(
            exec(&engine, &base, "GET", &[b"k_perm"]).expect("get hit"),
            RespValue::BulkString(Some(Bytes::from_static(b"v1")))
        );
        assert_eq!(
            exec(&engine, &base, "GET", &[b"missing"]).expect("get miss"),
            RespValue::BulkString(None)
        );
        let snap = metrics.snapshot();
        assert_eq!(snap.keyspace_hits, 1);
        assert_eq!(snap.keyspace_misses, 1);

        exec(&engine, &base, "HSET", &[b"h1", b"f1", b"v1"]).expect("hset");
        assert_eq!(
            exec(&engine, &base, "HGET", &[b"h1", b"f1"]).expect("hget hit"),
            RespValue::BulkString(Some(Bytes::from_static(b"v1")))
        );
        assert_eq!(
            exec(&engine, &base, "HGET", &[b"h_missing", b"f1"]).expect("hget miss"),
            RespValue::BulkString(None)
        );
        let snap2 = metrics.snapshot();
        assert_eq!(snap2.keyspace_hits, 2);
        assert_eq!(snap2.keyspace_misses, 2);
    }

    fn seed_cold_engine(db: &crate::storage::DataDB, engine: &CommandEngine) {
        let val = vec![b's'; 2048];
        for i in 0..64u32 {
            let k = format!("{{scan}}:k{i:02}");
            let (_, batch) = engine
                .execute(db, "SET", &[Bytes::from(k), Bytes::from(val.clone())])
                .expect("set");
            db.apply_batch(&batch, false).expect("apply");
        }
        let hval = vec![b'h'; 1024];
        for i in 0..32u32 {
            let f = format!("f{i:02}");
            let (_, batch) = engine
                .execute(
                    db,
                    "HSET",
                    &[
                        Bytes::from("{scan}:h"),
                        Bytes::from(f),
                        Bytes::from(hval.clone()),
                    ],
                )
                .expect("hset");
            db.apply_batch(&batch, false).expect("apply h");
        }
        db.flush_all().expect("flush");
    }

    #[test]
    fn eng_key_04_full_scans_bypass_block_cache_fill() {
        let dir = tempfile::tempdir().expect("tmp");
        let db = crate::storage::DataDB::open(dir.path(), &crate::common::StorageConfig::default())
            .expect("open");
        let engine = CommandEngine::new(1).expect("engine");
        seed_cold_engine(&db, &engine);

        // 预热 MetaCF / SubkeyCF SST 打开与 Index/Filter HighPri 块
        let snap_warm = db.snapshot();
        engine
            .execute_readonly_meta(
                &snap_warm,
                crate::common::lookup_bytes(b"GET").unwrap(),
                &[Bytes::from("{scan}:k00")],
            )
            .expect("warm get");
        engine
            .execute_readonly_meta(
                &snap_warm,
                crate::common::lookup_bytes(b"HGET").unwrap(),
                &[Bytes::from("{scan}:h"), Bytes::from("f00")],
            )
            .expect("warm hget");
        let ins_before = db.block_cache_stats().insertions;

        let snap = db.snapshot();
        assert_eq!(
            engine
                .execute_readonly_meta(&snap, crate::common::lookup_bytes(b"DBSIZE").unwrap(), &[])
                .expect("dbsize"),
            RespValue::Integer(65)
        );
        let RespValue::Array(Some(keys_arr)) = engine
            .execute_readonly_meta(
                &snap,
                crate::common::lookup_bytes(b"KEYS").unwrap(),
                &[Bytes::from("*")],
            )
            .expect("keys")
        else {
            panic!("keys array");
        };
        assert_eq!(keys_arr.len(), 65);
        let RespValue::Array(Some(scan_arr)) = engine
            .execute_readonly_meta(
                &snap,
                crate::common::lookup_bytes(b"SCAN").unwrap(),
                &[Bytes::from("0"), Bytes::from("COUNT"), Bytes::from("100")],
            )
            .expect("scan")
        else {
            panic!("scan array");
        };
        assert_eq!(scan_arr.len(), 2);
        assert_eq!(db.block_cache_stats().insertions, ins_before);

        // 正对照: 单键点查与 HGETALL 正常填充 BlockCache
        engine
            .execute_readonly_meta(
                &snap,
                crate::common::lookup_bytes(b"GET").unwrap(),
                &[Bytes::from("{scan}:k30")],
            )
            .expect("hot get");
        engine
            .execute_readonly_meta(
                &snap,
                crate::common::lookup_bytes(b"HGETALL").unwrap(),
                &[Bytes::from("{scan}:h")],
            )
            .expect("hot hgetall");
        assert!(db.block_cache_stats().insertions > ins_before);

        let ins_before_flush = db.block_cache_stats().insertions;
        let (resp, batch) = engine.execute(&snap, "FLUSHDB", &[]).expect("flushdb");
        assert_eq!(resp, RespValue::SimpleString("OK".into()));
        assert_eq!(db.block_cache_stats().insertions, ins_before_flush);
        db.apply_batch(&batch, false).expect("apply flush");
        assert_eq!(
            engine.execute(&db, "DBSIZE", &[]).expect("dbsize 0").0,
            RespValue::Integer(0)
        );
    }

    struct CountingView {
        inner: MemStoreView,
        scanned: std::sync::atomic::AtomicUsize,
    }

    impl CountingView {
        fn new(inner: MemStoreView) -> Self {
            Self {
                inner,
                scanned: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn reset(&self) {
            self.scanned.store(0, std::sync::atomic::Ordering::Relaxed);
        }

        fn count(&self) -> usize {
            self.scanned.load(std::sync::atomic::Ordering::Relaxed)
        }
    }

    impl crate::storage::StoreView for CountingView {
        fn get_pinned(&self, cf: crate::storage::CfKind, key: &[u8]) -> Result<Option<Bytes>> {
            self.inner.get_pinned(cf, key)
        }

        fn scan_range(
            &self,
            cf: crate::storage::CfKind,
            start: &[u8],
            end: Option<&[u8]>,
            reverse: bool,
            visitor: &mut dyn FnMut(&[u8], &[u8]) -> Result<bool>,
        ) -> Result<()> {
            self.inner.scan_range(cf, start, end, reverse, &mut |k, v| {
                self.scanned
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                visitor(k, v)
            })
        }

        fn scan_range_uncached(
            &self,
            cf: crate::storage::CfKind,
            start: &[u8],
            end: Option<&[u8]>,
            reverse: bool,
            visitor: &mut dyn FnMut(&[u8], &[u8]) -> Result<bool>,
        ) -> Result<()> {
            self.inner
                .scan_range_uncached(cf, start, end, reverse, &mut |k, v| {
                    self.scanned
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    visitor(k, v)
                })
        }
    }

    #[test]
    fn eng_key_05_scan_bounded_steps_and_hashtag_prefix_seek() {
        let clock = Arc::new(ManualClock::new(10_000));
        let engine = CommandEngine::with_clock(1, clock).expect("engine");
        let base = MemStoreView::default();

        for i in 0..1000u32 {
            let k = format!("noise:{i:04}");
            exec(&engine, &base, "SET", &[k.as_bytes(), b"v"]).expect("set noise");
        }
        for i in 0..15u32 {
            let k = format!("{{panel:1:w0}}:cov:k{i:02}");
            exec(&engine, &base, "SET", &[k.as_bytes(), b"v"]).expect("set target");
        }
        exec(&engine, &base, "SET", &[b"{}:a", b"v"]).expect("set empty tag");
        exec(&engine, &base, "SET", &[b"{}foo{bar}:b", b"v"]).expect("set empty-then-nonempty tag");

        let view = CountingView::new(base);
        let run_scan = |cur: &[u8], pat: &[u8], cnt: &[u8]| -> (Vec<u8>, Vec<Vec<u8>>) {
            let RespValue::Array(Some(parts)) = engine
                .execute(
                    &view,
                    "SCAN",
                    &[
                        Bytes::copy_from_slice(cur),
                        Bytes::from_static(b"MATCH"),
                        Bytes::copy_from_slice(pat),
                        Bytes::from_static(b"COUNT"),
                        Bytes::copy_from_slice(cnt),
                    ],
                )
                .expect("scan")
                .0
            else {
                panic!("scan array");
            };
            let RespValue::BulkString(Some(next_cur)) = &parts[0] else {
                panic!("cursor");
            };
            let RespValue::Array(Some(items)) = &parts[1] else {
                panic!("items");
            };
            let keys = items
                .iter()
                .map(|it| match it {
                    RespValue::BulkString(Some(b)) => b.to_vec(),
                    _ => panic!("bulk key"),
                })
                .collect();
            (next_cur.to_vec(), keys)
        };

        // 1. {hash_tag} 完整前缀直跳: 仅扫描目标前缀区间 (< 30 次)
        view.reset();
        let (cur, keys) = run_scan(b"0", b"{panel:1:w0}:cov:*", b"20");
        assert_eq!(cur, b"0");
        assert_eq!(keys.len(), 15);
        assert!(
            view.count() < 30,
            "expected <30 scanned, got {}",
            view.count()
        );

        // 2. KEYS 同样受益于 {hash_tag} 区间直跳
        view.reset();
        let RespValue::Array(Some(k_items)) = engine
            .execute(&view, "KEYS", &[Bytes::from_static(b"{panel:1:w0}:cov:*")])
            .expect("keys")
            .0
        else {
            panic!("keys array");
        };
        assert_eq!(k_items.len(), 15);
        assert!(
            view.count() < 30,
            "expected <30 scanned, got {}",
            view.count()
        );

        // 3. 通配符开头受步进预算限制 (<= 256) 且返回非 0 游标, 有限轮内可扫完
        view.reset();
        let (mut cur, first_keys) = run_scan(b"0", b"*no_such_key*", b"10");
        assert!(first_keys.is_empty());
        assert_ne!(cur, b"0", "bounded scan must return intermediate cursor");
        assert!(
            view.count() <= 257,
            "expected <=257 scanned, got {}",
            view.count()
        );
        let mut rounds = 1usize;
        while cur != b"0" {
            let (next, _) = run_scan(&cur, b"*no_such_key*", b"10");
            cur = next;
            rounds += 1;
            assert!(rounds <= 10, "scan loop exceeded 10 rounds");
        }

        // 4. 空标签 {} 安全回退全槽扫描, 不漏键
        let collect_all = |pat: &[u8]| -> Vec<Vec<u8>> {
            let mut c = b"0".to_vec();
            let mut out = Vec::new();
            loop {
                let (next, mut ks) = run_scan(&c, pat, b"10");
                out.append(&mut ks);
                if next == b"0" {
                    break;
                }
                c = next;
            }
            out
        };
        assert_eq!(
            collect_all(b"{}*"),
            vec![b"{}:a".to_vec(), b"{}foo{bar}:b".to_vec()]
        );
        assert_eq!(collect_all(b"{}foo{bar}:*"), vec![b"{}foo{bar}:b".to_vec()]);
    }

    #[test]
    fn eng_key_04_metadata_header_semantics_expired_wrongtype_and_overlay() {
        let clock = Arc::new(ManualClock::new(10_000));
        let engine = CommandEngine::with_clock(1, clock.clone()).expect("engine");
        let base = MemStoreView::default();
        let inline = vec![b'a'; 28 * 1024];
        let chunked = vec![b'b'; 40 * 1024];

        exec(&engine, &base, "SET", &[b"big_i", &inline]).expect("set inline");
        exec(&engine, &base, "SET", &[b"big_c", &chunked]).expect("set chunked");
        exec(&engine, &base, "SET", &[b"exp", b"v", b"PX", b"10"]).expect("set exp");
        exec(&engine, &base, "HSET", &[b"h", b"f", b"v"]).expect("hset");

        assert_eq!(
            exec(&engine, &base, "STRLEN", &[b"big_i"]).expect("strlen inline"),
            RespValue::Integer(inline.len() as i64)
        );
        assert_eq!(
            exec(&engine, &base, "STRLEN", &[b"big_c"]).expect("strlen chunked"),
            RespValue::Integer(chunked.len() as i64)
        );
        assert_eq!(
            exec(&engine, &base, "GETRANGE", &[b"big_i", b"0", b"3"]).expect("range inline"),
            bulk_vec(b"aaaa".to_vec())
        );
        assert_eq!(
            exec(&engine, &base, "GETRANGE", &[b"big_c", b"39998", b"40000"])
                .expect("range chunked"),
            bulk_vec(b"bbb".to_vec())
        );
        assert_eq!(
            exec(&engine, &base, "TTL", &[b"big_i"]).expect("ttl inline"),
            RespValue::Integer(-1)
        );
        assert_eq!(
            exec(&engine, &base, "PTTL", &[b"big_c"]).expect("pttl chunked"),
            RespValue::Integer(-1)
        );
        assert_eq!(
            exec(&engine, &base, "TYPE", &[b"big_i"]).expect("type inline"),
            RespValue::SimpleString("string".into())
        );
        assert_eq!(
            exec(&engine, &base, "TYPE", &[b"h"]).expect("type hash"),
            RespValue::SimpleString("hash".into())
        );
        assert_eq!(
            exec(&engine, &base, "TYPE", &[b"missing"]).expect("type missing"),
            RespValue::SimpleString("none".into())
        );

        clock.advance_ms(20);
        assert_eq!(
            exec(&engine, &base, "TYPE", &[b"exp"]).expect("type expired"),
            RespValue::SimpleString("none".into())
        );
        assert_eq!(
            exec(&engine, &base, "STRLEN", &[b"exp"]).expect("strlen expired"),
            RespValue::Integer(0)
        );
        assert_eq!(
            exec(&engine, &base, "GETRANGE", &[b"exp", b"0", b"-1"]).expect("range expired"),
            bulk_vec(Vec::new())
        );
        assert_eq!(
            exec(&engine, &base, "TTL", &[b"exp"]).expect("ttl expired"),
            RespValue::Integer(-2)
        );
        assert_eq!(
            exec(&engine, &base, "PTTL", &[b"exp"]).expect("pttl expired"),
            RespValue::Integer(-2)
        );
        assert_eq!(
            exec(
                &engine,
                &base,
                "EXISTS",
                &[b"big_i", b"exp", b"missing", b"big_i", b"big_c", b"h"]
            )
            .expect("exists mixed"),
            RespValue::Integer(4)
        );
        assert!(matches!(
            exec(&engine, &base, "STRLEN", &[b"h"]),
            Err(Error::WrongType)
        ));
        assert!(matches!(
            exec(&engine, &base, "GETRANGE", &[b"h", b"0", b"1"]),
            Err(Error::WrongType)
        ));
        assert_eq!(
            exec(&engine, &base, "TTL", &[b"h"]).expect("ttl hash"),
            RespValue::Integer(-1)
        );
        assert_eq!(
            exec(&engine, &base, "PTTL", &[b"h"]).expect("pttl hash"),
            RespValue::Integer(-1)
        );
        assert_eq!(
            exec(&engine, &base, "STRLEN", &[b"missing"]).expect("strlen missing"),
            RespValue::Integer(0)
        );
        assert_eq!(
            exec(&engine, &base, "GETRANGE", &[b"missing", b"0", b"-1"]).expect("range missing"),
            bulk_vec(Vec::new())
        );

        // 未提交 overlay 写入必须被元信息与多键命令一致观察
        let mut ov = crate::storage::TxOverlay::new(&base);
        let set_args = [
            bytes::Bytes::from_static(b"ovk"),
            bytes::Bytes::from_static(b"xyz"),
        ];
        engine
            .execute_in_overlay(&mut ov, "SET", &set_args)
            .expect("overlay set");
        assert_eq!(
            engine
                .execute_in_overlay(&mut ov, "EXISTS", &[bytes::Bytes::from_static(b"ovk")])
                .expect("overlay exists"),
            RespValue::Integer(1)
        );
        assert_eq!(
            engine
                .execute_in_overlay(&mut ov, "TYPE", &[bytes::Bytes::from_static(b"ovk")])
                .expect("overlay type"),
            RespValue::SimpleString("string".into())
        );
        assert_eq!(
            engine
                .execute_in_overlay(&mut ov, "STRLEN", &[bytes::Bytes::from_static(b"ovk")])
                .expect("overlay strlen"),
            RespValue::Integer(3)
        );
        assert_eq!(
            engine
                .execute_in_overlay(
                    &mut ov,
                    "GETRANGE",
                    &[
                        bytes::Bytes::from_static(b"ovk"),
                        bytes::Bytes::from_static(b"0"),
                        bytes::Bytes::from_static(b"1"),
                    ]
                )
                .expect("overlay range"),
            bulk_vec(b"xy".to_vec())
        );
        engine
            .execute_in_overlay(&mut ov, "DEL", &[bytes::Bytes::from_static(b"ovk")])
            .expect("overlay del");
        assert_eq!(
            engine
                .execute_in_overlay(&mut ov, "EXISTS", &[bytes::Bytes::from_static(b"ovk")])
                .expect("overlay exists deleted"),
            RespValue::Integer(0)
        );
    }
}
