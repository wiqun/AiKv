//! 唯一同步命令引擎组件 (`CommandEngine`), 统一承接普通命令, `Lua` 回调与 `ATOM.EXEC`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use bytes::Bytes;
use parking_lot::RwLock;

use crate::codec::VersionGenerator;
use crate::common::{
    CommandCategory, CommandFlags, CommandMeta, Error, Result, ServerMetrics, check_arity,
};
use crate::engine::context::ExecCtx;
use crate::protocol::RespValue;
use crate::storage::{StorageBatch, StoreView, TxOverlay};

mod atom;
mod bitmap;
mod context;
mod hash;
mod json;
mod key;
mod list;
mod set;
mod stream;
mod string;
mod zset;

pub(crate) use atom::extract_atom_exec_keys;
#[cfg(test)]
pub(crate) use context::ManualClock;
pub(crate) use context::{Clock, SystemClock};

/// 最近一次 `DBSIZE` 扫描的精确键空间统计快照.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeyspaceScanSnapshot {
    pub keys: u64,
    pub expires: u64,
    pub avg_ttl_ms: u64,
    pub scanned_at_sec: u64,
}

/// 唯一同步命令引擎.
pub struct CommandEngine {
    versions: VersionGenerator,
    clock: Arc<dyn Clock>,
    metrics: Option<Arc<ServerMetrics>>,
    keyspace_cache: RwLock<KeyspaceScanSnapshot>,
    dbsize_cache_ttl_ms: u64,
    keyspace_last_completed_ms: AtomicU64,
    keyspace_refresh_in_flight: AtomicBool,
}

/// 保证单飞 `DBSIZE` 后台刷新标记在任何退出路径都能释放的 RAII 守卫.
pub(crate) struct KeyspaceRefreshGuard {
    engine: Arc<CommandEngine>,
}

impl Drop for KeyspaceRefreshGuard {
    fn drop(&mut self) {
        self.engine
            .keyspace_refresh_in_flight
            .store(false, Ordering::Release);
    }
}

impl CommandEngine {
    #[cfg(test)]
    pub fn new(node_id: u16) -> Result<Self> {
        Self::with_clock_and_metrics(node_id, Arc::new(SystemClock), None)
    }

    pub fn with_metrics(node_id: u16, metrics: Arc<ServerMetrics>) -> Result<Self> {
        Self::with_clock_and_metrics(node_id, Arc::new(SystemClock), Some(metrics))
    }

    #[cfg(test)]
    pub fn with_clock(node_id: u16, clock: Arc<dyn Clock>) -> Result<Self> {
        Self::with_clock_and_metrics(node_id, clock, None)
    }

    pub fn with_clock_and_metrics(
        node_id: u16,
        clock: Arc<dyn Clock>,
        metrics: Option<Arc<ServerMetrics>>,
    ) -> Result<Self> {
        Ok(Self {
            versions: VersionGenerator::new(node_id)?,
            clock,
            metrics,
            keyspace_cache: RwLock::new(KeyspaceScanSnapshot::default()),
            dbsize_cache_ttl_ms: 0,
            keyspace_last_completed_ms: AtomicU64::new(0),
            keyspace_refresh_in_flight: AtomicBool::new(false),
        })
    }

    pub fn with_dbsize_cache_ttl_ms(mut self, ttl_ms: u64) -> Self {
        self.dbsize_cache_ttl_ms = ttl_ms;
        self
    }

    pub(crate) fn dbsize_cache_ttl_ms(&self) -> u64 {
        self.dbsize_cache_ttl_ms
    }

    pub(crate) fn keyspace_last_completed_ms(&self) -> u64 {
        self.keyspace_last_completed_ms.load(Ordering::Acquire)
    }

    pub(crate) fn try_begin_keyspace_refresh(self: &Arc<Self>) -> Option<KeyspaceRefreshGuard> {
        self.keyspace_refresh_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| KeyspaceRefreshGuard {
                engine: Arc::clone(self),
            })
    }

    pub fn keyspace_scan_snapshot(&self) -> KeyspaceScanSnapshot {
        *self.keyspace_cache.read()
    }

    pub(crate) fn update_keyspace_cache_at(&self, snap: KeyspaceScanSnapshot, completed_ms: u64) {
        *self.keyspace_cache.write() = snap;
        self.keyspace_last_completed_ms
            .store(completed_ms, Ordering::Release);
    }

    pub(crate) fn refresh_keyspace_cache_sync(
        &self,
        view: &dyn StoreView,
    ) -> Result<KeyspaceScanSnapshot> {
        let snap = key::scan_keyspace_stats(view, self.now_ms())?;
        self.update_keyspace_cache_at(snap, self.now_ms());
        Ok(snap)
    }

    pub fn versions(&self) -> &VersionGenerator {
        &self.versions
    }

    pub fn now_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    pub fn clock(&self) -> &dyn Clock {
        self.clock.as_ref()
    }

    /// 在已有 `TxOverlay` 中同步执行单条命令 (供 `LuaSandbox` 与 `ATOM.EXEC` 复用).
    #[cfg(test)]
    pub fn execute_in_overlay(
        &self,
        overlay: &mut TxOverlay<'_>,
        cmd: &str,
        args: &[Bytes],
    ) -> Result<RespValue> {
        let Some(meta) = crate::common::lookup_bytes(cmd.as_bytes()) else {
            return Err(Error::UnknownCommand(cmd.to_string()));
        };
        self.execute_meta_in_overlay(overlay, meta, args)
    }

    /// 按已解析的静态命令元数据在 `TxOverlay` 中执行单条命令, 避免重复查表.
    pub(crate) fn execute_meta_in_overlay(
        &self,
        overlay: &mut TxOverlay<'_>,
        meta: &'static CommandMeta,
        args: &[Bytes],
    ) -> Result<RespValue> {
        let now_ms = self.clock.now_ms();
        self.execute_meta_in_overlay_at(overlay, meta, args, now_ms)
    }

    /// 使用调用方已获取的毫秒时间在 `TxOverlay` 中执行命令, 供批处理复用单次时钟读取.
    pub(crate) fn execute_meta_in_overlay_at(
        &self,
        overlay: &mut TxOverlay<'_>,
        meta: &'static CommandMeta,
        args: &[Bytes],
        now_ms: u64,
    ) -> Result<RespValue> {
        check_arity(meta, args.len() + 1)?;
        if meta.flags.contains(CommandFlags::READONLY)
            && let Some(metrics) = &self.metrics
        {
            let mut ro_overlay = TxOverlay::new_direct_tracked(overlay, metrics, now_ms);
            let mut ctx = ExecCtx {
                engine: self,
                overlay: &mut ro_overlay,
                now_ms,
            };
            return dispatch_category(&mut ctx, meta, args);
        }
        let mut ctx = ExecCtx {
            engine: self,
            overlay,
            now_ms,
        };
        dispatch_category(&mut ctx, meta, args)
    }

    /// 独立执行单条命令并返回 `(RespValue, StorageBatch)`.
    #[cfg(test)]
    pub fn execute(
        &self,
        view: &dyn StoreView,
        cmd: &str,
        args: &[Bytes],
    ) -> Result<(RespValue, StorageBatch)> {
        let mut overlay = TxOverlay::new(view);
        let resp = self.execute_in_overlay(&mut overlay, cmd, args)?;
        Ok((resp, overlay.into_batch()))
    }

    /// 按已解析的静态命令元数据独立执行单条命令并返回 `(RespValue, StorageBatch)`.
    pub fn execute_meta(
        &self,
        view: &dyn StoreView,
        meta: &'static CommandMeta,
        args: &[Bytes],
    ) -> Result<(RespValue, StorageBatch)> {
        let now_ms = self.clock.now_ms();
        self.execute_meta_at(view, meta, args, now_ms)
    }

    /// 使用调用方已获取的毫秒时间执行命令并返回 `(RespValue, StorageBatch)`.
    pub(crate) fn execute_meta_at(
        &self,
        view: &dyn StoreView,
        meta: &'static CommandMeta,
        args: &[Bytes],
        now_ms: u64,
    ) -> Result<(RespValue, StorageBatch)> {
        let mut overlay = if meta.supports_direct_write(args.len()) {
            TxOverlay::new_direct(view)
        } else {
            TxOverlay::new(view)
        };
        let resp = self.execute_meta_in_overlay_at(&mut overlay, meta, args, now_ms)?;
        Ok((resp, overlay.into_batch()))
    }

    /// 按已解析的静态命令元数据直接执行只读命令, 不构造 `StorageBatch`.
    pub fn execute_readonly_meta(
        &self,
        view: &dyn StoreView,
        meta: &'static CommandMeta,
        args: &[Bytes],
    ) -> Result<RespValue> {
        let now_ms = self.clock.now_ms();
        self.execute_readonly_meta_at(view, meta, args, now_ms)
    }

    /// 使用调用方已获取的毫秒时间直接执行只读命令, 供批处理复用单次时钟读取.
    pub(crate) fn execute_readonly_meta_at(
        &self,
        view: &dyn StoreView,
        meta: &'static CommandMeta,
        args: &[Bytes],
        now_ms: u64,
    ) -> Result<RespValue> {
        check_arity(meta, args.len() + 1)?;
        let mut overlay = if let Some(metrics) = &self.metrics {
            TxOverlay::new_direct_tracked(view, metrics, now_ms)
        } else {
            TxOverlay::new_direct(view)
        };
        let mut ctx = ExecCtx {
            engine: self,
            overlay: &mut overlay,
            now_ms,
        };
        dispatch_category(&mut ctx, meta, args)
    }

    /// 批量执行同质 `GET` 命令: 单次 `multi_get_pinned` 读取并保持 keyspace 统计语义.
    pub(crate) fn execute_get_batch(
        &self,
        view: &dyn StoreView,
        keys: &[&[u8]],
        now_ms: u64,
    ) -> Vec<Result<RespValue>> {
        string::batch_get(view, self.metrics.as_deref(), keys, now_ms)
    }
}

fn dispatch_category(
    ctx: &mut ExecCtx<'_, '_>,
    meta: &'static CommandMeta,
    args: &[Bytes],
) -> Result<RespValue> {
    match meta.category {
        CommandCategory::String => string::dispatch(ctx, meta.name, args),
        CommandCategory::Bitmap => bitmap::dispatch(ctx, meta.name, args),
        CommandCategory::Hash => hash::dispatch(ctx, meta.name, args),
        CommandCategory::Set => set::dispatch(ctx, meta.name, args),
        CommandCategory::List => list::dispatch(ctx, meta.name, args),
        CommandCategory::ZSet => zset::dispatch(ctx, meta.name, args),
        CommandCategory::Stream => stream::dispatch(ctx, meta.name, args),
        CommandCategory::Json => json::dispatch(ctx, meta.name, args),
        CommandCategory::Transaction if meta.name == "ATOM.EXEC" => atom::dispatch(ctx, args),
        CommandCategory::Key | CommandCategory::Server => key::dispatch(ctx, meta.name, args),
        _ => Err(Error::UnknownCommand(meta.name.to_string())),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Arc;
    use std::thread;

    use tempfile::tempdir;

    use super::*;
    use crate::codec::{MetaValue, encode_meta_key};
    use crate::common::StorageConfig;
    use crate::storage::{CfKind, DataDB, MemStoreView, StorageBatch, StorageOp, StoreView};

    fn exec_live(
        engine: &CommandEngine,
        db: &DataDB,
        cmd: &str,
        args: &[&[u8]],
    ) -> Result<RespValue> {
        let b_args: Vec<Bytes> = args.iter().map(|a| Bytes::copy_from_slice(a)).collect();
        let (resp, batch) = engine.execute(db, cmd, &b_args)?;
        if !batch.is_empty() {
            db.apply_batch(&batch, false)?;
        }
        Ok(resp)
    }

    pub(crate) fn exec_mem(
        engine: &CommandEngine,
        base: &MemStoreView,
        cmd: &str,
        args: &[&[u8]],
    ) -> Result<RespValue> {
        let b_args: Vec<Bytes> = args.iter().map(|a| Bytes::copy_from_slice(a)).collect();
        let (resp, batch) = engine.execute(base, cmd, &b_args)?;
        base.apply_batch(&batch);
        Ok(resp)
    }

    fn db_exec(
        db: &DataDB,
        engine: &CommandEngine,
        cmd: &str,
        args: &[&[u8]],
    ) -> Result<RespValue> {
        let b_args: Vec<Bytes> = args.iter().map(|a| Bytes::copy_from_slice(a)).collect();
        let snap = db.snapshot();
        let (resp, batch) = engine.execute(&snap, cmd, &b_args)?;
        if !batch.is_empty() {
            db.apply_batch(&batch, false)?;
        }
        Ok(resp)
    }

    #[test]
    fn e2e_datadb_large_zset_gc_1_5mib_string_and_atom_rollback() {
        let dir = tempdir().expect("tmp");
        let db = DataDB::open(dir.path(), &StorageConfig::default()).expect("open db");
        let engine = CommandEngine::new(1).expect("engine");

        // 1. Large ZSet (>64) DEL + rebuild + compact_all physical GC
        for i in 0..80 {
            let s = i.to_string();
            let m = format!("old-{i:03}");
            db_exec(&db, &engine, "ZADD", &[b"bigz", s.as_bytes(), m.as_bytes()]).expect("zadd");
        }
        assert_eq!(
            db_exec(&db, &engine, "ZCARD", &[b"bigz"]).expect("zcard"),
            RespValue::Integer(80)
        );
        assert_eq!(
            db_exec(&db, &engine, "DEL", &[b"bigz"]).expect("del"),
            RespValue::Integer(1)
        );
        for i in 0..80 {
            let s = (i + 100).to_string();
            let m = format!("new-{i:03}");
            db_exec(&db, &engine, "ZADD", &[b"bigz", s.as_bytes(), m.as_bytes()]).expect("zadd2");
        }
        db.flush_all().expect("flush");
        db.compact_all().expect("compact");
        assert_eq!(
            db_exec(&db, &engine, "ZCARD", &[b"bigz"]).expect("zcard2"),
            RespValue::Integer(80)
        );
        let mut sub_count = 0usize;
        db.snapshot()
            .scan_range(CfKind::Subkey, &[], None, false, &mut |_, _| {
                sub_count += 1;
                Ok(true)
            })
            .expect("scan");
        assert_eq!(sub_count, 160); // 80 ZSetMember + 80 ZSetScore

        // 2. 1.5 MiB SETRANGE + BITFIELD + TTL persistence on DataDB
        let off = 1_572_864 - 12;
        db_exec(
            &db,
            &engine,
            "SETRANGE",
            &[b"blob", off.to_string().as_bytes(), b"123456789012"],
        )
        .expect("sr");
        db_exec(&db, &engine, "EXPIRE", &[b"blob", b"120"]).expect("exp");
        db_exec(
            &db,
            &engine,
            "BITFIELD",
            &[b"blob", b"SET", b"u16", b"0", b"4242"],
        )
        .expect("bf");
        assert_eq!(
            db_exec(
                &db,
                &engine,
                "GETRANGE",
                &[
                    b"blob",
                    off.to_string().as_bytes(),
                    (1_572_864 - 1).to_string().as_bytes()
                ]
            )
            .expect("gr"),
            RespValue::BulkString(Some(Bytes::from_static(b"123456789012")))
        );
        assert!(
            matches!(db_exec(&db, &engine, "TTL", &[b"blob"]).expect("ttl"), RespValue::Integer(t) if t > 0)
        );

        // 3. ATOM.EXEC commit vs zero-copy rollback on DataDB
        db_exec(
            &db,
            &engine,
            "JSON.SET",
            &[b"j1", b"$", br#"[{"Version":1,"V":1}]"#],
        )
        .expect("j1");
        db_exec(
            &db,
            &engine,
            "JSON.SET",
            &[b"j2", b"$", br#"[{"Version":1,"V":2}]"#],
        )
        .expect("j2");
        let fail = br#"[["JSON.UPDATE","j1","$[*][?(@.Version==1)]","$[*].V","9",""],["JSON.UPDATE","j2","$[*][?(@.Version==99)]","$[*].V","9",""]]"#;
        assert!(db_exec(&db, &engine, "ATOM.EXEC", &[fail]).is_err());
        let RespValue::BulkString(Some(j1_raw)) =
            db_exec(&db, &engine, "JSON.GET", &[b"j1", b"$[*]"]).expect("jget")
        else {
            panic!("bulk");
        };
        assert!(String::from_utf8_lossy(&j1_raw).contains("\"V\":1"));
    }

    #[test]
    fn t59_metadata_commands_hot_cache_on_off() {
        for hot in [0usize, 64 * 1024] {
            let dir = tempdir().expect("tmp");
            let mut cfg = crate::common::AiKvConfig::for_testing().storage;
            cfg.hot_cache_bytes = hot;
            let db = DataDB::open(dir.path(), &cfg).expect("open db");
            let clock = Arc::new(crate::engine::ManualClock::new(10_000));
            let engine = CommandEngine::with_clock(1, clock.clone()).expect("engine");
            let inline = vec![b'a'; 28 * 1024];
            let chunked = vec![b'b'; 40 * 1024];
            exec_live(&engine, &db, "SET", &[b"big_i", &inline]).expect("set inline");
            exec_live(&engine, &db, "SET", &[b"big_c", &chunked]).expect("set chunked");
            exec_live(&engine, &db, "HSET", &[b"h", b"f", b"v"]).expect("hset");
            exec_live(&engine, &db, "SADD", &[b"s", b"a", b"b"]).expect("sadd");
            exec_live(&engine, &db, "ZADD", &[b"z", b"1.5", b"m1", b"2", b"m2"]).expect("zadd");
            exec_live(&engine, &db, "SET", &[b"exp", b"v", b"PX", b"10"]).expect("set exp");

            for _ in 0..2 {
                assert_eq!(
                    exec_live(
                        &engine,
                        &db,
                        "MGET",
                        &[b"big_i", b"big_c", b"missing", b"h"]
                    )
                    .expect("mget"),
                    RespValue::Array(Some(vec![
                        RespValue::BulkString(Some(Bytes::from(inline.clone()))),
                        RespValue::BulkString(Some(Bytes::from(chunked.clone()))),
                        RespValue::BulkString(None),
                        RespValue::BulkString(None),
                    ]))
                );
                assert_eq!(
                    exec_live(&engine, &db, "SMISMEMBER", &[b"s", b"a", b"x", b"b", b"a"])
                        .expect("smismember"),
                    RespValue::Array(Some(vec![
                        RespValue::Integer(1),
                        RespValue::Integer(0),
                        RespValue::Integer(1),
                        RespValue::Integer(1),
                    ]))
                );
                assert_eq!(
                    exec_live(
                        &engine,
                        &db,
                        "ZMSCORE",
                        &[b"z", b"m1", b"missing", b"m2", b"m1"]
                    )
                    .expect("zmscore"),
                    RespValue::Array(Some(vec![
                        RespValue::BulkString(Some(Bytes::from_static(b"1.5"))),
                        RespValue::BulkString(None),
                        RespValue::BulkString(Some(Bytes::from_static(b"2"))),
                        RespValue::BulkString(Some(Bytes::from_static(b"1.5"))),
                    ]))
                );
                assert_eq!(
                    exec_live(
                        &engine,
                        &db,
                        "EXISTS",
                        &[b"big_i", b"h", b"missing", b"big_i"]
                    )
                    .expect("exists"),
                    RespValue::Integer(3)
                );
            }
            assert_eq!(
                exec_live(&engine, &db, "TYPE", &[b"h"]).expect("type"),
                RespValue::SimpleString("hash".into())
            );
            assert_eq!(
                exec_live(&engine, &db, "STRLEN", &[b"big_i"]).expect("strlen"),
                RespValue::Integer(inline.len() as i64)
            );
            assert_eq!(
                exec_live(&engine, &db, "GETRANGE", &[b"big_c", b"39998", b"40000"])
                    .expect("getrange"),
                RespValue::BulkString(Some(Bytes::from_static(b"bbb")))
            );
            assert_eq!(
                exec_live(&engine, &db, "PTTL", &[b"exp"]).expect("pttl"),
                RespValue::Integer(10)
            );
            clock.advance_ms(20);
            assert_eq!(
                exec_live(&engine, &db, "TYPE", &[b"exp"]).expect("type exp"),
                RespValue::SimpleString("none".into())
            );
            assert_eq!(
                exec_live(&engine, &db, "EXISTS", &[b"exp"]).expect("exists exp"),
                RespValue::Integer(0)
            );
            assert_eq!(
                exec_live(&engine, &db, "TTL", &[b"exp"]).expect("ttl exp"),
                RespValue::Integer(-2)
            );
            assert_eq!(
                exec_live(&engine, &db, "STRLEN", &[b"exp"]).expect("strlen exp"),
                RespValue::Integer(0)
            );
            assert_eq!(
                exec_live(&engine, &db, "GETRANGE", &[b"exp", b"0", b"1"]).expect("range exp"),
                RespValue::BulkString(Some(Bytes::new()))
            );

            let stats = db.hot_cache_stats();
            if hot > 0 {
                assert!(stats.enabled);
                assert!(stats.hits > 0);
                assert!(stats.entries > 0);
                assert!(stats.bytes <= hot);
            } else {
                assert!(!stats.enabled);
                assert_eq!(stats.entries, 0);
            }
        }
    }

    #[test]
    fn t59_concurrent_mget_observes_single_batch_snapshot() {
        let dir = tempdir().expect("tmp");
        let db = Arc::new(DataDB::open(dir.path(), &StorageConfig::default()).expect("open db"));
        let engine = CommandEngine::new(1).expect("engine");
        let keys = [b"{snap}:a".as_slice(), b"{snap}:b".as_slice()];
        let mk1 = encode_meta_key(keys[0]);
        let mk2 = encode_meta_key(keys[1]);
        let encode_val = |v: &[u8]| {
            MetaValue::InlineString {
                expire_ms: 0,
                data: v.to_vec(),
            }
            .encode()
        };
        let mut seed = StorageBatch::default();
        seed.push(StorageOp::Put {
            cf: CfKind::Meta,
            key: mk1.clone(),
            value: encode_val(b"0"),
        });
        seed.push(StorageOp::Put {
            cf: CfKind::Meta,
            key: mk2.clone(),
            value: encode_val(b"0"),
        });
        db.apply_batch(&seed, false).expect("seed");

        let db_w = Arc::clone(&db);
        let writer = thread::spawn(move || {
            for i in 1..=300u32 {
                let v = i.to_string();
                let mut batch = StorageBatch::default();
                batch.push(StorageOp::Put {
                    cf: CfKind::Meta,
                    key: mk1.clone(),
                    value: encode_val(v.as_bytes()),
                });
                batch.push(StorageOp::Put {
                    cf: CfKind::Meta,
                    key: mk2.clone(),
                    value: encode_val(v.as_bytes()),
                });
                db_w.apply_batch(&batch, false).expect("apply");
            }
        });
        let args = [
            Bytes::from_static(b"{snap}:a"),
            Bytes::from_static(b"{snap}:b"),
        ];
        let mut reads = 0usize;
        loop {
            let (resp, batch) = engine.execute(db.as_ref(), "MGET", &args).expect("mget");
            assert!(batch.is_empty());
            let RespValue::Array(Some(items)) = resp else {
                panic!("mget array");
            };
            let RespValue::BulkString(Some(a)) = &items[0] else {
                panic!("bulk a");
            };
            let RespValue::BulkString(Some(b)) = &items[1] else {
                panic!("bulk b");
            };
            assert_eq!(a, b, "MGET observed torn batch value at read {reads}");
            reads += 1;
            if writer.is_finished() && reads >= 200 {
                break;
            }
            assert!(reads < 50_000, "writer did not finish in bounded reads");
        }
        writer.join().expect("writer join");
    }
}
