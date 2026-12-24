//! 唯一同步命令引擎组件 (`CommandEngine`), 统一承接普通命令, `Lua` 回调与 `ATOM.EXEC`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use bytes::Bytes;
use parking_lot::RwLock;

use crate::codec::{VersionGenerator, decode_meta_header};
use crate::common::{
    CommandCategory, CommandFlags, CommandMeta, Error, Result, ServerMetrics, check_arity,
};
use crate::engine::context::{ExecCtx, is_expired};
use crate::protocol::RespValue;
use crate::storage::{CfKind, StorageBatch, StoreView, TxOverlay};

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
        check_arity(meta, args.len() + 1)?;
        let now_ms = self.clock.now_ms();
        if meta.flags.contains(CommandFlags::READONLY)
            && let Some(metrics) = &self.metrics
        {
            let tracked = ReadLookupView {
                base: overlay,
                metrics,
                now_ms,
            };
            let mut ro_overlay = TxOverlay::new_direct(&tracked);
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
        let mut overlay = if meta.supports_direct_write(args.len()) {
            TxOverlay::new_direct(view)
        } else {
            TxOverlay::new(view)
        };
        let resp = self.execute_meta_in_overlay(&mut overlay, meta, args)?;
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
        check_arity(meta, args.len() + 1)?;
        if let Some(metrics) = &self.metrics {
            // 单层直写覆盖层 + 单层统计视图, 避免只读热路径重复套两层 TxOverlay/动态分发.
            let tracked = ReadLookupView {
                base: view,
                metrics,
                now_ms,
            };
            let mut overlay = TxOverlay::new_direct(&tracked);
            let mut ctx = ExecCtx {
                engine: self,
                overlay: &mut overlay,
                now_ms,
            };
            return dispatch_category(&mut ctx, meta, args);
        }
        let mut overlay = TxOverlay::new_direct(view);
        let mut ctx = ExecCtx {
            engine: self,
            overlay: &mut overlay,
            now_ms,
        };
        dispatch_category(&mut ctx, meta, args)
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

struct ReadLookupView<'a> {
    base: &'a dyn StoreView,
    metrics: &'a ServerMetrics,
    now_ms: u64,
}

impl ReadLookupView<'_> {
    fn record_meta_result(&self, raw: Option<&Bytes>) {
        let hit = raw.is_some_and(|bytes| {
            decode_meta_header(bytes).is_ok_and(|hdr| !is_expired(hdr.expire_ms, self.now_ms))
        });
        if hit {
            self.metrics.record_keyspace_hit();
        } else {
            self.metrics.record_keyspace_miss();
        }
    }
}

impl StoreView for ReadLookupView<'_> {
    fn get_pinned(&self, cf: CfKind, key: &[u8]) -> Result<Option<Bytes>> {
        let res = self.base.get_pinned(cf, key)?;
        if cf == CfKind::Meta {
            self.record_meta_result(res.as_ref());
        }
        Ok(res)
    }

    fn multi_get_pinned(&self, cf: CfKind, keys: &[&[u8]]) -> Result<Vec<Option<Bytes>>> {
        let res = self.base.multi_get_pinned(cf, keys)?;
        if cf == CfKind::Meta {
            for item in &res {
                self.record_meta_result(item.as_ref());
            }
        }
        Ok(res)
    }

    fn scan_range(
        &self,
        cf: CfKind,
        start: &[u8],
        end: Option<&[u8]>,
        reverse: bool,
        visitor: &mut dyn FnMut(&[u8], &[u8]) -> Result<bool>,
    ) -> Result<()> {
        self.base.scan_range(cf, start, end, reverse, visitor)
    }

    fn scan_range_uncached(
        &self,
        cf: CfKind,
        start: &[u8],
        end: Option<&[u8]>,
        reverse: bool,
        visitor: &mut dyn FnMut(&[u8], &[u8]) -> Result<bool>,
    ) -> Result<()> {
        self.base
            .scan_range_uncached(cf, start, end, reverse, visitor)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use tempfile::tempdir;

    use super::*;
    use crate::common::StorageConfig;
    use crate::storage::{CfKind, DataDB, MemStoreView, StoreView};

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
}
