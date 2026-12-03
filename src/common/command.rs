//! v1 精简命令元数据表, 零堆分配字节查表, 参数个数校验与键位置提取.

use std::sync::OnceLock;

use rustc_hash::FxHashMap;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandMeta {
    pub name: &'static str,
    pub category: CommandCategory,
    pub arity: isize,
    pub flags: CommandFlags,
    pub key_spec: KeySpec,
}

const RO: CommandFlags = CommandFlags::READONLY;
const RO_FAST: CommandFlags = CommandFlags::READONLY.union(CommandFlags::FAST);
const WR: CommandFlags = CommandFlags::WRITE;
const WR_OOM: CommandFlags = CommandFlags::WRITE.union(CommandFlags::DENYOOM);
const WR_FAST: CommandFlags = CommandFlags::WRITE.union(CommandFlags::FAST);
const WR_OOM_FAST: CommandFlags = WR_OOM.union(CommandFlags::FAST);
const ADMIN_STALE: CommandFlags = CommandFlags::ADMIN.union(CommandFlags::ALLOW_STALE);

const fn cmd(
    name: &'static str,
    category: CommandCategory,
    arity: isize,
    flags: CommandFlags,
    key_spec: KeySpec,
) -> CommandMeta {
    CommandMeta {
        name,
        category,
        arity,
        flags,
        key_spec,
    }
}

const K1: KeySpec = KeySpec::Range {
    first: 1,
    last: 1,
    step: 1,
};
const K_ALL: KeySpec = KeySpec::Range {
    first: 1,
    last: -1,
    step: 1,
};
const K_STEP2: KeySpec = KeySpec::Range {
    first: 1,
    last: -1,
    step: 2,
};

static COMMAND_TABLE: &[CommandMeta] = &[
    // String
    cmd("GET", CommandCategory::String, 2, RO_FAST, K1),
    cmd("SET", CommandCategory::String, -3, WR_OOM, K1),
    cmd("SETNX", CommandCategory::String, 3, WR_OOM_FAST, K1),
    cmd("SETEX", CommandCategory::String, 4, WR_OOM, K1),
    cmd("PSETEX", CommandCategory::String, 4, WR_OOM, K1),
    cmd("GETSET", CommandCategory::String, 3, WR_OOM_FAST, K1),
    cmd("MGET", CommandCategory::String, -2, RO_FAST, K_ALL),
    cmd("MSET", CommandCategory::String, -3, WR_OOM, K_STEP2),
    cmd("MSETNX", CommandCategory::String, -3, WR_OOM, K_STEP2),
    cmd("STRLEN", CommandCategory::String, 2, RO_FAST, K1),
    cmd("GETRANGE", CommandCategory::String, 4, RO_FAST, K1),
    cmd("SUBSTR", CommandCategory::String, 4, RO_FAST, K1),
    cmd("SETRANGE", CommandCategory::String, 4, WR_OOM, K1),
    cmd("APPEND", CommandCategory::String, 3, WR_OOM_FAST, K1),
    cmd("INCR", CommandCategory::String, 2, WR_OOM_FAST, K1),
    cmd("DECR", CommandCategory::String, 2, WR_OOM_FAST, K1),
    cmd("INCRBY", CommandCategory::String, 3, WR_OOM_FAST, K1),
    cmd("DECRBY", CommandCategory::String, 3, WR_OOM_FAST, K1),
    cmd("INCRBYFLOAT", CommandCategory::String, 3, WR_OOM_FAST, K1),
    // Bitmap
    cmd("SETBIT", CommandCategory::Bitmap, 4, WR_OOM, K1),
    cmd("GETBIT", CommandCategory::Bitmap, 3, RO_FAST, K1),
    cmd("BITCOUNT", CommandCategory::Bitmap, -2, RO, K1),
    cmd("BITPOS", CommandCategory::Bitmap, -3, RO, K1),
    cmd(
        "BITOP",
        CommandCategory::Bitmap,
        -4,
        WR_OOM,
        KeySpec::Range {
            first: 2,
            last: -1,
            step: 1,
        },
    ),
    cmd("BITFIELD", CommandCategory::Bitmap, -2, WR_OOM, K1),
    cmd("BITFIELD_RO", CommandCategory::Bitmap, -2, RO_FAST, K1),
    // Hash
    cmd("HSET", CommandCategory::Hash, -4, WR_OOM_FAST, K1),
    cmd("HMSET", CommandCategory::Hash, -4, WR_OOM_FAST, K1),
    cmd("HSETNX", CommandCategory::Hash, 4, WR_OOM_FAST, K1),
    cmd("HGET", CommandCategory::Hash, 3, RO_FAST, K1),
    cmd("HMGET", CommandCategory::Hash, -3, RO_FAST, K1),
    cmd("HDEL", CommandCategory::Hash, -3, WR_FAST, K1),
    cmd("HEXISTS", CommandCategory::Hash, 3, RO_FAST, K1),
    cmd("HLEN", CommandCategory::Hash, 2, RO_FAST, K1),
    cmd("HKEYS", CommandCategory::Hash, 2, RO, K1),
    cmd("HVALS", CommandCategory::Hash, 2, RO, K1),
    cmd("HGETALL", CommandCategory::Hash, 2, RO, K1),
    cmd("HINCRBY", CommandCategory::Hash, 4, WR_OOM_FAST, K1),
    cmd("HINCRBYFLOAT", CommandCategory::Hash, 4, WR_OOM_FAST, K1),
    // List
    cmd("LPUSH", CommandCategory::List, -3, WR_OOM_FAST, K1),
    cmd("LPUSHX", CommandCategory::List, -3, WR_OOM_FAST, K1),
    cmd("RPUSH", CommandCategory::List, -3, WR_OOM_FAST, K1),
    cmd("RPUSHX", CommandCategory::List, -3, WR_OOM_FAST, K1),
    cmd("LPOP", CommandCategory::List, -2, WR_FAST, K1),
    cmd("RPOP", CommandCategory::List, -2, WR_FAST, K1),
    cmd("LLEN", CommandCategory::List, 2, RO_FAST, K1),
    cmd("LRANGE", CommandCategory::List, 4, RO, K1),
    cmd("LINDEX", CommandCategory::List, 3, RO, K1),
    cmd("LSET", CommandCategory::List, 4, WR_OOM, K1),
    cmd("LREM", CommandCategory::List, 4, WR, K1),
    cmd("LTRIM", CommandCategory::List, 4, WR, K1),
    cmd("LINSERT", CommandCategory::List, 5, WR_OOM, K1),
    // Set
    cmd("SADD", CommandCategory::Set, -3, WR_OOM_FAST, K1),
    cmd("SREM", CommandCategory::Set, -3, WR_FAST, K1),
    cmd("SISMEMBER", CommandCategory::Set, 3, RO_FAST, K1),
    cmd("SMISMEMBER", CommandCategory::Set, -3, RO_FAST, K1),
    cmd("SMEMBERS", CommandCategory::Set, 2, RO, K1),
    cmd("SCARD", CommandCategory::Set, 2, RO_FAST, K1),
    cmd("SPOP", CommandCategory::Set, -2, WR_FAST, K1),
    cmd("SRANDMEMBER", CommandCategory::Set, -2, RO, K1),
    cmd("SSCAN", CommandCategory::Set, -3, RO, K1),
    // ZSet
    cmd("ZADD", CommandCategory::ZSet, -4, WR_OOM_FAST, K1),
    cmd("ZREM", CommandCategory::ZSet, -3, WR_FAST, K1),
    cmd("ZSCORE", CommandCategory::ZSet, 3, RO_FAST, K1),
    cmd("ZMSCORE", CommandCategory::ZSet, -3, RO_FAST, K1),
    cmd("ZRANK", CommandCategory::ZSet, 3, RO_FAST, K1),
    cmd("ZREVRANK", CommandCategory::ZSet, 3, RO_FAST, K1),
    cmd("ZRANGE", CommandCategory::ZSet, -4, RO, K1),
    cmd("ZREVRANGE", CommandCategory::ZSet, -4, RO, K1),
    cmd("ZRANGEBYSCORE", CommandCategory::ZSet, -4, RO, K1),
    cmd("ZREVRANGEBYSCORE", CommandCategory::ZSet, -4, RO, K1),
    cmd("ZRANGEBYLEX", CommandCategory::ZSet, -4, RO, K1),
    cmd("ZREVRANGEBYLEX", CommandCategory::ZSet, -4, RO, K1),
    cmd("ZLEXCOUNT", CommandCategory::ZSet, 4, RO_FAST, K1),
    cmd("ZCARD", CommandCategory::ZSet, 2, RO_FAST, K1),
    cmd("ZCOUNT", CommandCategory::ZSet, 4, RO_FAST, K1),
    cmd("ZINCRBY", CommandCategory::ZSet, 4, WR_OOM_FAST, K1),
    cmd("ZPOPMIN", CommandCategory::ZSet, -2, WR_FAST, K1),
    cmd("ZPOPMAX", CommandCategory::ZSet, -2, WR_FAST, K1),
    cmd("ZREMRANGEBYLEX", CommandCategory::ZSet, 4, WR_FAST, K1),
    cmd("ZREMRANGEBYRANK", CommandCategory::ZSet, 4, WR_FAST, K1),
    cmd("ZREMRANGEBYSCORE", CommandCategory::ZSet, 4, WR_FAST, K1),
    // Streams
    cmd("XADD", CommandCategory::Stream, -5, WR_OOM_FAST, K1),
    cmd("XDEL", CommandCategory::Stream, -3, WR_FAST, K1),
    cmd("XRANGE", CommandCategory::Stream, -4, RO, K1),
    cmd("XREVRANGE", CommandCategory::Stream, -4, RO, K1),
    cmd("XLEN", CommandCategory::Stream, 2, RO_FAST, K1),
    // JSON
    cmd("JSON.GET", CommandCategory::Json, -2, RO, K1),
    cmd(
        "JSON.MGET",
        CommandCategory::Json,
        -3,
        RO,
        KeySpec::Range {
            first: 1,
            last: -2,
            step: 1,
        },
    ),
    cmd("JSON.SET", CommandCategory::Json, -4, WR_OOM, K1),
    cmd("JSON.DEL", CommandCategory::Json, -2, WR, K1),
    cmd("JSON.UPDATE", CommandCategory::Json, -4, WR_OOM, K1),
    cmd("JSON.NUMINCRBY", CommandCategory::Json, -3, WR, K1),
    cmd("JSON.ARRAPPEND", CommandCategory::Json, -3, WR_OOM, K1),
    cmd(
        "JSON.MSET",
        CommandCategory::Json,
        -4,
        WR_OOM,
        KeySpec::Range {
            first: 1,
            last: -1,
            step: 3,
        },
    ),
    cmd("JSON.TYPE", CommandCategory::Json, -2, RO, K1),
    cmd("JSON.STRLEN", CommandCategory::Json, -2, RO, K1),
    cmd("JSON.ARRLEN", CommandCategory::Json, -2, RO, K1),
    cmd("JSON.OBJLEN", CommandCategory::Json, -2, RO, K1),
    // Key
    cmd("DEL", CommandCategory::Key, -2, WR, K_ALL),
    cmd("UNLINK", CommandCategory::Key, -2, WR, K_ALL),
    cmd("EXISTS", CommandCategory::Key, -2, RO_FAST, K_ALL),
    cmd("TYPE", CommandCategory::Key, 2, RO_FAST, K1),
    cmd("EXPIRE", CommandCategory::Key, -3, WR_FAST, K1),
    cmd("PEXPIRE", CommandCategory::Key, -3, WR_FAST, K1),
    cmd("EXPIREAT", CommandCategory::Key, -3, WR_FAST, K1),
    cmd("PEXPIREAT", CommandCategory::Key, -3, WR_FAST, K1),
    cmd("TTL", CommandCategory::Key, 2, RO_FAST, K1),
    cmd("PTTL", CommandCategory::Key, 2, RO_FAST, K1),
    cmd("PERSIST", CommandCategory::Key, 2, WR_FAST, K1),
    cmd("KEYS", CommandCategory::Key, 2, RO, KeySpec::None),
    cmd("SCAN", CommandCategory::Key, -2, RO, KeySpec::None),
    cmd("DUMP", CommandCategory::Key, 2, RO_FAST, K1),
    cmd("RESTORE", CommandCategory::Key, -4, WR_OOM, K1),
    // Script
    cmd(
        "EVAL",
        CommandCategory::Script,
        -3,
        WR_OOM.union(CommandFlags::NOSCRIPT),
        KeySpec::Counted {
            count_arg: 2,
            first_key: 3,
        },
    ),
    cmd(
        "EVALSHA",
        CommandCategory::Script,
        -3,
        WR_OOM.union(CommandFlags::NOSCRIPT),
        KeySpec::Counted {
            count_arg: 2,
            first_key: 3,
        },
    ),
    cmd(
        "EVAL_RO",
        CommandCategory::Script,
        -3,
        RO.union(CommandFlags::NOSCRIPT),
        KeySpec::Counted {
            count_arg: 2,
            first_key: 3,
        },
    ),
    cmd(
        "EVALSHA_RO",
        CommandCategory::Script,
        -3,
        RO.union(CommandFlags::NOSCRIPT),
        KeySpec::Counted {
            count_arg: 2,
            first_key: 3,
        },
    ),
    cmd(
        "SCRIPT",
        CommandCategory::Script,
        -2,
        WR.union(CommandFlags::NOSCRIPT),
        KeySpec::None,
    ),
    // Transaction
    cmd(
        "ATOM.EXEC",
        CommandCategory::Transaction,
        2,
        WR,
        KeySpec::Dynamic,
    ),
    // PubSub
    cmd(
        "PUBLISH",
        CommandCategory::PubSub,
        3,
        CommandFlags::PUBSUB.union(CommandFlags::FAST),
        KeySpec::None,
    ),
    cmd(
        "SUBSCRIBE",
        CommandCategory::PubSub,
        -2,
        CommandFlags::PUBSUB.union(CommandFlags::NOSCRIPT),
        KeySpec::None,
    ),
    cmd(
        "UNSUBSCRIBE",
        CommandCategory::PubSub,
        -1,
        CommandFlags::PUBSUB.union(CommandFlags::NOSCRIPT),
        KeySpec::None,
    ),
    // Server & Connection
    cmd(
        "PING",
        CommandCategory::Server,
        -1,
        RO_FAST.union(CommandFlags::ALLOW_STALE),
        KeySpec::None,
    ),
    cmd("ECHO", CommandCategory::Server, 2, RO_FAST, KeySpec::None),
    cmd(
        "TIME",
        CommandCategory::Server,
        1,
        RO_FAST.union(CommandFlags::ALLOW_STALE),
        KeySpec::None,
    ),
    cmd(
        "AUTH",
        CommandCategory::Server,
        -2,
        RO_FAST.union(CommandFlags::ALLOW_STALE),
        KeySpec::None,
    ),
    cmd(
        "HELLO",
        CommandCategory::Server,
        -1,
        RO_FAST.union(CommandFlags::ALLOW_STALE),
        KeySpec::None,
    ),
    cmd("QUIT", CommandCategory::Server, 1, RO_FAST, KeySpec::None),
    cmd("SELECT", CommandCategory::Server, 2, RO_FAST, KeySpec::None),
    cmd("DBSIZE", CommandCategory::Server, 1, RO_FAST, KeySpec::None),
    cmd("FLUSHDB", CommandCategory::Server, -1, WR, KeySpec::None),
    cmd("FLUSHALL", CommandCategory::Server, -1, WR, KeySpec::None),
    cmd(
        "INFO",
        CommandCategory::Server,
        -1,
        RO_FAST.union(CommandFlags::ALLOW_STALE),
        KeySpec::None,
    ),
    cmd(
        "CONFIG",
        CommandCategory::Server,
        -2,
        ADMIN_STALE,
        KeySpec::None,
    ),
    cmd(
        "COMMAND",
        CommandCategory::Server,
        -1,
        RO.union(CommandFlags::ALLOW_STALE),
        KeySpec::None,
    ),
    cmd(
        "CLIENT",
        CommandCategory::Server,
        -2,
        ADMIN_STALE,
        KeySpec::None,
    ),
    cmd(
        "SLOWLOG",
        CommandCategory::Server,
        -2,
        ADMIN_STALE,
        KeySpec::None,
    ),
    cmd(
        "OBJECT",
        CommandCategory::Server,
        -2,
        RO_FAST,
        KeySpec::Range {
            first: 2,
            last: 2,
            step: 1,
        },
    ),
    cmd(
        "SAVE",
        CommandCategory::Server,
        1,
        CommandFlags::ADMIN,
        KeySpec::None,
    ),
    cmd(
        "BGSAVE",
        CommandCategory::Server,
        1,
        CommandFlags::ADMIN,
        KeySpec::None,
    ),
    cmd(
        "SHUTDOWN",
        CommandCategory::Server,
        -1,
        CommandFlags::ADMIN,
        KeySpec::None,
    ),
    // Cluster
    cmd(
        "CLUSTER",
        CommandCategory::Cluster,
        -2,
        RO.union(CommandFlags::MOVABLEKEYS),
        KeySpec::None,
    ),
    cmd(
        "READONLY",
        CommandCategory::Cluster,
        1,
        RO_FAST,
        KeySpec::None,
    ),
    cmd(
        "READWRITE",
        CommandCategory::Cluster,
        1,
        RO_FAST,
        KeySpec::None,
    ),
    cmd(
        "ASKING",
        CommandCategory::Cluster,
        1,
        RO_FAST,
        KeySpec::None,
    ),
];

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
        let mut seen = FxHashSet::default();
        for meta in cmds {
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
}
