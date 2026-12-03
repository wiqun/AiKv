//! 唯一同步命令引擎组件 (`CommandEngine`), 统一承接普通命令, `Lua` 回调与 `ATOM.EXEC`.

use std::sync::Arc;

use bytes::Bytes;

use crate::codec::VersionGenerator;
use crate::common::{CommandCategory, CommandMeta, Error, Result, check_arity};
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

/// 唯一同步命令引擎.
pub struct CommandEngine {
    versions: VersionGenerator,
    clock: Arc<dyn Clock>,
}

impl CommandEngine {
    pub fn new(node_id: u16) -> Result<Self> {
        Self::with_clock(node_id, Arc::new(SystemClock))
    }

    pub fn with_clock(node_id: u16, clock: Arc<dyn Clock>) -> Result<Self> {
        Ok(Self {
            versions: VersionGenerator::new(node_id)?,
            clock,
        })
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
        let mut ctx = ExecCtx {
            engine: self,
            overlay,
            now_ms: self.clock.now_ms(),
        };
        match meta.category {
            CommandCategory::String => string::dispatch(&mut ctx, meta.name, args),
            CommandCategory::Bitmap => bitmap::dispatch(&mut ctx, meta.name, args),
            CommandCategory::Hash => hash::dispatch(&mut ctx, meta.name, args),
            CommandCategory::Set => set::dispatch(&mut ctx, meta.name, args),
            CommandCategory::List => list::dispatch(&mut ctx, meta.name, args),
            CommandCategory::ZSet => zset::dispatch(&mut ctx, meta.name, args),
            CommandCategory::Stream => stream::dispatch(&mut ctx, meta.name, args),
            CommandCategory::Json => json::dispatch(&mut ctx, meta.name, args),
            CommandCategory::Transaction if meta.name == "ATOM.EXEC" => {
                atom::dispatch(&mut ctx, args)
            }
            CommandCategory::Key | CommandCategory::Server => {
                key::dispatch(&mut ctx, meta.name, args)
            }
            _ => Err(Error::UnknownCommand(meta.name.to_string())),
        }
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
        let mut overlay = if supports_direct_write(meta.name, args) {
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
        let mut overlay = TxOverlay::new_direct(view);
        self.execute_meta_in_overlay(&mut overlay, meta, args)
    }
}

/// 判断单条命令是否无单条内写后读依赖, 可安全跳过 `TxOverlay` `BTreeMap` 直写 `StorageBatch`.
fn supports_direct_write(name: &str, args: &[Bytes]) -> bool {
    match name {
        "SET" | "SETEX" | "PSETEX" | "SETNX" | "INCR" | "DECR" | "INCRBY" | "DECRBY"
        | "INCRBYFLOAT" | "APPEND" | "GETSET" | "SETRANGE" | "EXPIRE" | "PEXPIRE"
        | "EXPIREAT" | "PEXPIREAT" | "PERSIST" | "HINCRBY" | "HINCRBYFLOAT" | "ZINCRBY" => true,
        "DEL" | "UNLINK" => args.len() == 1,
        "HSET" | "HSETNX" | "ZADD" => args.len() == 3,
        "HDEL" | "ZREM" | "SADD" | "SREM" => args.len() == 2,
        "LPUSH" | "RPUSH" | "LPOP" | "RPOP" => args.len() <= 2,
        _ => false,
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

    #[test]
    fn supports_direct_write_cmds_registered() {
        const DIRECT_CMDS: &[&str] = &[
            "SET",
            "SETEX",
            "PSETEX",
            "SETNX",
            "INCR",
            "DECR",
            "INCRBY",
            "DECRBY",
            "INCRBYFLOAT",
            "APPEND",
            "GETSET",
            "SETRANGE",
            "EXPIRE",
            "PEXPIRE",
            "EXPIREAT",
            "PEXPIREAT",
            "PERSIST",
            "HINCRBY",
            "HINCRBYFLOAT",
            "ZINCRBY",
            "DEL",
            "UNLINK",
            "HSET",
            "HSETNX",
            "ZADD",
            "HDEL",
            "ZREM",
            "SADD",
            "SREM",
            "LPUSH",
            "RPUSH",
            "LPOP",
            "RPOP",
        ];
        for name in DIRECT_CMDS {
            assert!(
                crate::common::lookup_bytes(name.as_bytes()).is_some(),
                "direct-write command {name} missing from command registry"
            );
        }
    }
}
