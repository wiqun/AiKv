//! v1 精简命令元数据表, 零堆分配字节查表, 参数个数校验与键位置提取.

use std::sync::OnceLock;

use rustc_hash::FxHashMap;

use crate::common::command_table::COMMAND_TABLE;
use crate::common::error::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandCategory {
    String,
    Bitmap,
    Hash,
    List,
    Set,
    ZSet,
    Stream,
    Json,
    Key,
    Script,
    PubSub,
    Transaction,
    Server,
    Cluster,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CommandFlags(u16);

impl CommandFlags {
    pub const READONLY: Self = Self(1 << 0);
    pub const WRITE: Self = Self(1 << 1);
    pub const FAST: Self = Self(1 << 2);
    pub const ADMIN: Self = Self(1 << 3);
    pub const DENYOOM: Self = Self(1 << 4);
    pub const NOSCRIPT: Self = Self(1 << 5);
    pub const PUBSUB: Self = Self(1 << 6);
    pub const MOVABLEKEYS: Self = Self(1 << 7);
    pub const ALLOW_STALE: Self = Self(1 << 8);
    pub const NO_READ_SNAPSHOT: Self = Self(1 << 9);
    pub const OFFLOAD_BLOCKING: Self = Self(1 << 10);
    pub const ENGINE_SERVER: Self = Self(1 << 11);

    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeySpec {
    None,
    Range {
        first: usize,
        last: isize,
        step: usize,
    },
    Counted {
        count_arg: usize,
        first_key: usize,
    },
    Dynamic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DirectWritePolicy {
    #[default]
    Never,
    Always,
    ExactArgs(usize),
    MaxArgs(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandMeta {
    pub id: u16,
    pub name: &'static str,
    pub category: CommandCategory,
    pub arity: isize,
    pub flags: CommandFlags,
    pub key_spec: KeySpec,
    pub direct_write: DirectWritePolicy,
}

impl CommandMeta {
    pub(super) const fn with_flag(mut self, flag: CommandFlags) -> Self {
        self.flags = self.flags.union(flag);
        self
    }

    pub const fn needs_read_snapshot(&self) -> bool {
        !self.flags.contains(CommandFlags::NO_READ_SNAPSHOT)
    }

    pub const fn is_blocking_offload(&self) -> bool {
        self.flags.contains(CommandFlags::OFFLOAD_BLOCKING)
    }

    pub const fn is_engine_server_cmd(&self) -> bool {
        self.flags.contains(CommandFlags::ENGINE_SERVER)
    }

    pub const fn is_pipeline_batchable(&self) -> bool {
        matches!(
            self.category,
            CommandCategory::String
                | CommandCategory::Bitmap
                | CommandCategory::Hash
                | CommandCategory::List
                | CommandCategory::Set
                | CommandCategory::ZSet
                | CommandCategory::Stream
                | CommandCategory::Json
                | CommandCategory::Key
        ) && !self.is_blocking_offload()
    }

    pub const fn supports_direct_write(&self, arg_count: usize) -> bool {
        match self.direct_write {
            DirectWritePolicy::Never => false,
            DirectWritePolicy::Always => true,
            DirectWritePolicy::ExactArgs(n) => arg_count == n,
            DirectWritePolicy::MaxArgs(n) => arg_count <= n,
        }
    }
}

static COMMAND_INDEX: OnceLock<FxHashMap<&'static str, &'static CommandMeta>> = OnceLock::new();

fn command_index() -> &'static FxHashMap<&'static str, &'static CommandMeta> {
    COMMAND_INDEX.get_or_init(|| COMMAND_TABLE.iter().map(|m| (m.name, m)).collect())
}

/// 大小写不敏感查询命令元数据.
pub fn lookup(name: &str) -> Option<&'static CommandMeta> {
    if name.bytes().all(|b| !b.is_ascii_lowercase()) {
        return command_index().get(name).copied();
    }
    let upper = name.to_ascii_uppercase();
    command_index().get(upper.as_str()).copied()
}

/// 字节形态查表; 命令名 `<= 32` 字节时在栈上折叠大写, 零堆分配.
pub fn lookup_bytes(name: &[u8]) -> Option<&'static CommandMeta> {
    const STACK_CAP: usize = 32;
    if name.len() <= STACK_CAP {
        let mut buf = [0u8; STACK_CAP];
        for (dst, src) in buf.iter_mut().zip(name) {
            *dst = src.to_ascii_uppercase();
        }
        return std::str::from_utf8(&buf[..name.len()])
            .ok()
            .and_then(|upper| command_index().get(upper).copied());
    }
    std::str::from_utf8(name).ok().and_then(lookup)
}

pub fn all_commands() -> &'static [CommandMeta] {
    COMMAND_TABLE
}

pub fn command_count() -> usize {
    COMMAND_TABLE.len()
}

/// 校验命令参数个数 (`argc` 含命令名本身).
pub fn check_arity(meta: &CommandMeta, argc: usize) -> Result<()> {
    let ok = if meta.arity > 0 {
        argc == meta.arity as usize
    } else if meta.arity < 0 {
        argc >= (-meta.arity) as usize
    } else {
        true
    };
    if ok {
        Ok(())
    } else {
        Err(Error::WrongArity(meta.name.to_ascii_lowercase()))
    }
}

/// 按 `KeySpec` 从去掉命令名的参数切片中提取目标键.
pub fn extract_keys<'a>(meta: &CommandMeta, args: &'a [&'a [u8]]) -> Result<Vec<&'a [u8]>> {
    match meta.key_spec {
        KeySpec::None | KeySpec::Dynamic => Ok(Vec::new()),
        KeySpec::Range { first, last, step } => Ok(extract_range_keys(args, first, last, step)),
        KeySpec::Counted {
            count_arg,
            first_key,
        } => extract_counted_keys(meta.name, args, count_arg, first_key),
    }
}

fn extract_range_keys<'a>(
    args: &'a [&'a [u8]],
    first: usize,
    last: isize,
    step: usize,
) -> Vec<&'a [u8]> {
    let argc = args.len() + 1;
    let end = if last >= 0 {
        last
    } else {
        argc as isize + last
    };
    if first == 0 || end < first as isize {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut pos = first;
    while (pos as isize) <= end {
        if let Some(arg) = args.get(pos - 1) {
            out.push(*arg);
        }
        if step == 0 {
            break;
        }
        pos += step;
    }
    out
}

fn extract_counted_keys<'a>(
    cmd_name: &str,
    args: &'a [&'a [u8]],
    count_arg: usize,
    first_key: usize,
) -> Result<Vec<&'a [u8]>> {
    let raw_count = args
        .get(count_arg.saturating_sub(1))
        .ok_or_else(|| Error::WrongArity(cmd_name.to_ascii_lowercase()))?;
    let count_str = std::str::from_utf8(raw_count).map_err(|_| Error::NotInteger)?;
    let count: isize = count_str.parse().map_err(|_| Error::NotInteger)?;
    if count < 0 {
        return Err(Error::Syntax("Number of keys can't be negative".into()));
    }
    let count = count as usize;
    let start_idx = first_key.saturating_sub(1);
    if args.len() < start_idx.saturating_add(count) {
        return Err(Error::Syntax(
            "Number of keys can't be greater than number of args".into(),
        ));
    }
    Ok(args[start_idx..start_idx + count].to_vec())
}

#[cfg(test)]
pub fn is_readonly_command(name: &str) -> bool {
    lookup(name).is_some_and(|meta| meta.flags.contains(CommandFlags::READONLY))
}

#[cfg(test)]
mod tests {
    use rustc_hash::FxHashSet;

    use super::*;
    use crate::common::error::Error;

    #[test]
    fn command_table_invariants_and_pruned_commands_absent() {
        let cmds = all_commands();
        assert!(!cmds.is_empty());
        assert_eq!(command_count(), cmds.len());
        assert_eq!(cmds.len(), crate::common::command_table::COMMAND_COUNT);
        let mut seen = FxHashSet::default();
        for (idx, meta) in cmds.iter().enumerate() {
            assert_eq!(meta.id as usize, idx, "id mismatch for {}", meta.name);
            assert_eq!(meta.name, meta.name.to_ascii_uppercase());
            assert!(seen.insert(meta.name), "duplicate command {}", meta.name);
        }
        for pruned in [
            "BLPOP",
            "BRPOP",
            "BZPOPMIN",
            "SINTER",
            "SUNION",
            "ZINTER",
            "ZUNION",
            "MULTI",
            "EXEC",
            "WATCH",
            "SORT",
            "SWAPDB",
            "MOVE",
            "MIGRATE",
            "FT.SEARCH",
        ] {
            assert!(lookup(pruned).is_none(), "{pruned} must be pruned");
        }
    }

    #[test]
    fn lookup_case_insensitive_long_fallback_and_special_flags() {
        let get = lookup("get").expect("get");
        assert_eq!(get.name, "GET");
        assert_eq!(lookup_bytes(b"gEt"), Some(get));
        assert!(is_readonly_command("get"));
        assert!(!is_readonly_command("set"));
        assert!(lookup_bytes(&[b'X'; 40]).is_none());

        for ro in ["TIME", "PING", "ECHO"] {
            let meta = lookup(ro).expect("ro cmd");
            assert!(meta.flags.contains(CommandFlags::READONLY), "{ro} readonly");
        }
        let atom = lookup("ATOM.EXEC").expect("ATOM.EXEC");
        assert_eq!(atom.arity, 2);
        assert_eq!(atom.key_spec, KeySpec::Dynamic);
        assert!(atom.flags.contains(CommandFlags::WRITE));
    }

    #[test]
    fn check_arity_and_extract_keys_boundaries() {
        let get = lookup("GET").expect("GET");
        assert!(check_arity(get, 2).is_ok());
        assert!(matches!(check_arity(get, 3), Err(Error::WrongArity(_))));
        assert_eq!(extract_keys(get, &[b"k1"]).expect("get keys"), vec![b"k1"]);

        let mset = lookup("MSET").expect("MSET");
        assert!(check_arity(mset, 5).is_ok());
        assert!(matches!(check_arity(mset, 2), Err(Error::WrongArity(_))));
        assert_eq!(
            extract_keys(mset, &[b"k1", b"v1", b"k2", b"v2"]).expect("mset keys"),
            vec![b"k1", b"k2"]
        );

        let eval = lookup("EVAL").expect("EVAL");
        assert_eq!(
            extract_keys(eval, &[b"return 1", b"2", b"k1", b"k2", b"a1"]).expect("eval keys"),
            vec![b"k1", b"k2"]
        );
        assert!(
            extract_keys(eval, &[b"return 1", b"0"])
                .expect("zero")
                .is_empty()
        );
        assert!(matches!(
            extract_keys(eval, &[b"return 1", b"-1", b"k1"]),
            Err(Error::Syntax(_)) | Err(Error::NotInteger)
        ));
        assert!(matches!(
            extract_keys(eval, &[b"return 1", b"3", b"k1"]),
            Err(Error::WrongArity(_)) | Err(Error::Syntax(_))
        ));
    }

    #[test]
    fn command_meta_execution_policies() {
        let get = lookup("GET").expect("GET");
        assert!(!get.needs_read_snapshot());
        assert!(get.is_pipeline_batchable());
        assert!(!get.is_blocking_offload());
        assert!(!get.supports_direct_write(1));

        let mget = lookup("MGET").expect("MGET");
        assert!(!mget.needs_read_snapshot());
        for name in ["MGET", "ZMSCORE", "SMISMEMBER", "EXISTS"] {
            let meta = lookup(name).expect(name);
            assert!(
                !meta.needs_read_snapshot(),
                "{name} should use direct batch read"
            );
        }
        let getrange = lookup("GETRANGE").expect("GETRANGE");
        assert!(getrange.needs_read_snapshot());

        let keys = lookup("KEYS").expect("KEYS");
        assert!(keys.is_blocking_offload());
        assert!(!keys.is_pipeline_batchable());

        for name in ["DBSIZE", "FLUSHDB", "FLUSHALL"] {
            let meta = lookup(name).expect(name);
            assert!(meta.is_blocking_offload(), "{name} should offload");
            assert!(
                meta.is_engine_server_cmd(),
                "{name} should be ENGINE_SERVER"
            );
            assert!(!meta.is_pipeline_batchable(), "{name} must not batch");
        }
        let dbsize = lookup("DBSIZE").expect("DBSIZE");
        assert!(!dbsize.flags.contains(CommandFlags::FAST));

        let hset = lookup("HSET").expect("HSET");
        assert!(hset.supports_direct_write(3));
        assert!(!hset.supports_direct_write(5));

        let lpush = lookup("LPUSH").expect("LPUSH");
        assert!(lpush.supports_direct_write(2));
        assert!(!lpush.supports_direct_write(3));

        let ping = lookup("PING").expect("PING");
        assert!(ping.is_engine_server_cmd());
        assert!(!ping.needs_read_snapshot());
        assert!(!ping.is_pipeline_batchable());
    }
}
