//! 静态命令元数据注册表 (`COMMAND_TABLE`) 及表内声明式执行策略标注.

use crate::common::command::{
    CommandCategory, CommandFlags, CommandMeta, DirectWritePolicy, KeySpec,
};

const RO: CommandFlags = CommandFlags::READONLY;
const RO_FAST: CommandFlags = CommandFlags::READONLY.union(CommandFlags::FAST);
const RO_FAST_NOSNAP: CommandFlags = RO_FAST.union(CommandFlags::NO_READ_SNAPSHOT);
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
    cmd_dw(
        name,
        category,
        arity,
        flags,
        key_spec,
        DirectWritePolicy::Never,
    )
}

const fn cmd_dw(
    name: &'static str,
    category: CommandCategory,
    arity: isize,
    flags: CommandFlags,
    key_spec: KeySpec,
    direct_write: DirectWritePolicy,
) -> CommandMeta {
    CommandMeta {
        id: 0,
        name,
        category,
        arity,
        flags,
        key_spec,
        direct_write,
    }
}

pub const COMMAND_COUNT: usize = 146;

const fn assign_command_ids<const N: usize>(mut table: [CommandMeta; N]) -> [CommandMeta; N] {
    let mut i = 0;
    while i < N {
        table[i].id = i as u16;
        i += 1;
    }
    table
}

const DW_ALL: DirectWritePolicy = DirectWritePolicy::Always;
const DW_E1: DirectWritePolicy = DirectWritePolicy::ExactArgs(1);
const DW_E2: DirectWritePolicy = DirectWritePolicy::ExactArgs(2);
const DW_E3: DirectWritePolicy = DirectWritePolicy::ExactArgs(3);
const DW_M2: DirectWritePolicy = DirectWritePolicy::MaxArgs(2);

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

const COMMAND_TABLE_ARRAY: [CommandMeta; COMMAND_COUNT] = assign_command_ids([
    // String
    cmd("GET", CommandCategory::String, 2, RO_FAST_NOSNAP, K1),
    cmd_dw("SET", CommandCategory::String, -3, WR_OOM, K1, DW_ALL),
    cmd_dw("SETNX", CommandCategory::String, 3, WR_OOM_FAST, K1, DW_ALL),
    cmd_dw("SETEX", CommandCategory::String, 4, WR_OOM, K1, DW_ALL),
    cmd_dw("PSETEX", CommandCategory::String, 4, WR_OOM, K1, DW_ALL),
    cmd_dw(
        "GETSET",
        CommandCategory::String,
        3,
        WR_OOM_FAST,
        K1,
        DW_ALL,
    ),
    cmd("MGET", CommandCategory::String, -2, RO_FAST_NOSNAP, K_ALL),
    cmd("MSET", CommandCategory::String, -3, WR_OOM, K_STEP2),
    cmd("MSETNX", CommandCategory::String, -3, WR_OOM, K_STEP2),
    cmd("STRLEN", CommandCategory::String, 2, RO_FAST_NOSNAP, K1),
    cmd("GETRANGE", CommandCategory::String, 4, RO_FAST, K1),
    cmd("SUBSTR", CommandCategory::String, 4, RO_FAST, K1),
    cmd_dw("SETRANGE", CommandCategory::String, 4, WR_OOM, K1, DW_ALL),
    cmd_dw(
        "APPEND",
        CommandCategory::String,
        3,
        WR_OOM_FAST,
        K1,
        DW_ALL,
    ),
    cmd_dw("INCR", CommandCategory::String, 2, WR_OOM_FAST, K1, DW_ALL),
    cmd_dw("DECR", CommandCategory::String, 2, WR_OOM_FAST, K1, DW_ALL),
    cmd_dw(
        "INCRBY",
        CommandCategory::String,
        3,
        WR_OOM_FAST,
        K1,
        DW_ALL,
    ),
    cmd_dw(
        "DECRBY",
        CommandCategory::String,
        3,
        WR_OOM_FAST,
        K1,
        DW_ALL,
    ),
    cmd_dw(
        "INCRBYFLOAT",
        CommandCategory::String,
        3,
        WR_OOM_FAST,
        K1,
        DW_ALL,
    ),
    // Bitmap
    cmd("SETBIT", CommandCategory::Bitmap, 4, WR_OOM, K1),
    cmd("GETBIT", CommandCategory::Bitmap, 3, RO_FAST_NOSNAP, K1),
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
    cmd_dw("HSET", CommandCategory::Hash, -4, WR_OOM_FAST, K1, DW_E3),
    cmd("HMSET", CommandCategory::Hash, -4, WR_OOM_FAST, K1),
    cmd_dw("HSETNX", CommandCategory::Hash, 4, WR_OOM_FAST, K1, DW_E3),
    cmd("HGET", CommandCategory::Hash, 3, RO_FAST_NOSNAP, K1),
    cmd("HMGET", CommandCategory::Hash, -3, RO_FAST_NOSNAP, K1),
    cmd_dw("HDEL", CommandCategory::Hash, -3, WR_FAST, K1, DW_E2),
    cmd("HEXISTS", CommandCategory::Hash, 3, RO_FAST_NOSNAP, K1),
    cmd("HLEN", CommandCategory::Hash, 2, RO_FAST_NOSNAP, K1),
    cmd("HKEYS", CommandCategory::Hash, 2, RO, K1),
    cmd("HVALS", CommandCategory::Hash, 2, RO, K1),
    cmd("HGETALL", CommandCategory::Hash, 2, RO, K1),
    cmd_dw("HINCRBY", CommandCategory::Hash, 4, WR_OOM_FAST, K1, DW_ALL),
    cmd_dw(
        "HINCRBYFLOAT",
        CommandCategory::Hash,
        4,
        WR_OOM_FAST,
        K1,
        DW_ALL,
    ),
    // List
    cmd_dw("LPUSH", CommandCategory::List, -3, WR_OOM_FAST, K1, DW_M2),
    cmd("LPUSHX", CommandCategory::List, -3, WR_OOM_FAST, K1),
    cmd_dw("RPUSH", CommandCategory::List, -3, WR_OOM_FAST, K1, DW_M2),
    cmd("RPUSHX", CommandCategory::List, -3, WR_OOM_FAST, K1),
    cmd_dw("LPOP", CommandCategory::List, -2, WR_FAST, K1, DW_M2),
    cmd_dw("RPOP", CommandCategory::List, -2, WR_FAST, K1, DW_M2),
    cmd("LLEN", CommandCategory::List, 2, RO_FAST_NOSNAP, K1),
    cmd("LRANGE", CommandCategory::List, 4, RO, K1),
    cmd("LINDEX", CommandCategory::List, 3, RO_FAST_NOSNAP, K1),
    cmd("LSET", CommandCategory::List, 4, WR_OOM, K1),
    cmd("LREM", CommandCategory::List, 4, WR, K1),
    cmd("LTRIM", CommandCategory::List, 4, WR, K1),
    cmd("LINSERT", CommandCategory::List, 5, WR_OOM, K1),
    // Set
    cmd_dw("SADD", CommandCategory::Set, -3, WR_OOM_FAST, K1, DW_E2),
    cmd_dw("SREM", CommandCategory::Set, -3, WR_FAST, K1, DW_E2),
    cmd("SISMEMBER", CommandCategory::Set, 3, RO_FAST_NOSNAP, K1),
    cmd("SMISMEMBER", CommandCategory::Set, -3, RO_FAST_NOSNAP, K1),
    cmd("SMEMBERS", CommandCategory::Set, 2, RO, K1),
    cmd("SCARD", CommandCategory::Set, 2, RO_FAST_NOSNAP, K1),
    cmd("SPOP", CommandCategory::Set, -2, WR_FAST, K1),
    cmd("SRANDMEMBER", CommandCategory::Set, -2, RO, K1),
    cmd("SSCAN", CommandCategory::Set, -3, RO, K1),
    // ZSet
    cmd_dw("ZADD", CommandCategory::ZSet, -4, WR_OOM_FAST, K1, DW_E3),
    cmd_dw("ZREM", CommandCategory::ZSet, -3, WR_FAST, K1, DW_E2),
    cmd("ZSCORE", CommandCategory::ZSet, 3, RO_FAST_NOSNAP, K1),
    cmd("ZMSCORE", CommandCategory::ZSet, -3, RO_FAST_NOSNAP, K1),
    cmd("ZRANK", CommandCategory::ZSet, 3, RO_FAST, K1),
    cmd("ZREVRANK", CommandCategory::ZSet, 3, RO_FAST, K1),
    cmd("ZRANGE", CommandCategory::ZSet, -4, RO, K1),
    cmd("ZREVRANGE", CommandCategory::ZSet, -4, RO, K1),
    cmd("ZRANGEBYSCORE", CommandCategory::ZSet, -4, RO, K1),
    cmd("ZREVRANGEBYSCORE", CommandCategory::ZSet, -4, RO, K1),
    cmd("ZRANGEBYLEX", CommandCategory::ZSet, -4, RO, K1),
    cmd("ZREVRANGEBYLEX", CommandCategory::ZSet, -4, RO, K1),
    cmd("ZLEXCOUNT", CommandCategory::ZSet, 4, RO_FAST, K1),
    cmd("ZCARD", CommandCategory::ZSet, 2, RO_FAST_NOSNAP, K1),
    cmd("ZCOUNT", CommandCategory::ZSet, 4, RO_FAST, K1),
    cmd_dw("ZINCRBY", CommandCategory::ZSet, 4, WR_OOM_FAST, K1, DW_ALL),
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
    cmd("XLEN", CommandCategory::Stream, 2, RO_FAST_NOSNAP, K1),
    // JSON
    cmd("JSON.GET", CommandCategory::Json, -2, RO, K1).with_flag(CommandFlags::NO_READ_SNAPSHOT),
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
    cmd_dw("DEL", CommandCategory::Key, -2, WR, K_ALL, DW_E1),
    cmd_dw("UNLINK", CommandCategory::Key, -2, WR, K_ALL, DW_E1),
    cmd("EXISTS", CommandCategory::Key, -2, RO_FAST_NOSNAP, K_ALL),
    cmd("TYPE", CommandCategory::Key, 2, RO_FAST_NOSNAP, K1),
    cmd_dw("EXPIRE", CommandCategory::Key, -3, WR_FAST, K1, DW_ALL),
    cmd_dw("PEXPIRE", CommandCategory::Key, -3, WR_FAST, K1, DW_ALL),
    cmd_dw("EXPIREAT", CommandCategory::Key, -3, WR_FAST, K1, DW_ALL),
    cmd_dw("PEXPIREAT", CommandCategory::Key, -3, WR_FAST, K1, DW_ALL),
    cmd("TTL", CommandCategory::Key, 2, RO_FAST_NOSNAP, K1),
    cmd("PTTL", CommandCategory::Key, 2, RO_FAST_NOSNAP, K1),
    cmd_dw("PERSIST", CommandCategory::Key, 2, WR_FAST, K1, DW_ALL),
    cmd("KEYS", CommandCategory::Key, 2, RO, KeySpec::None)
        .with_flag(CommandFlags::OFFLOAD_BLOCKING),
    cmd("SCAN", CommandCategory::Key, -2, RO, KeySpec::None)
        .with_flag(CommandFlags::OFFLOAD_BLOCKING),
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
        RO_FAST_NOSNAP.union(CommandFlags::ALLOW_STALE),
        KeySpec::None,
    )
    .with_flag(CommandFlags::ENGINE_SERVER),
    cmd(
        "ECHO",
        CommandCategory::Server,
        2,
        RO_FAST_NOSNAP,
        KeySpec::None,
    )
    .with_flag(CommandFlags::ENGINE_SERVER),
    cmd(
        "TIME",
        CommandCategory::Server,
        1,
        RO_FAST.union(CommandFlags::ALLOW_STALE),
        KeySpec::None,
    )
    .with_flag(CommandFlags::ENGINE_SERVER),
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
    cmd("DBSIZE", CommandCategory::Server, -1, RO, KeySpec::None)
        .with_flag(CommandFlags::OFFLOAD_BLOCKING)
        .with_flag(CommandFlags::ENGINE_SERVER),
    cmd("FLUSHDB", CommandCategory::Server, -1, WR, KeySpec::None)
        .with_flag(CommandFlags::OFFLOAD_BLOCKING)
        .with_flag(CommandFlags::ENGINE_SERVER),
    cmd("FLUSHALL", CommandCategory::Server, -1, WR, KeySpec::None)
        .with_flag(CommandFlags::OFFLOAD_BLOCKING)
        .with_flag(CommandFlags::ENGINE_SERVER),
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
    )
    .with_flag(CommandFlags::ENGINE_SERVER),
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
]);

pub(super) static COMMAND_TABLE: &[CommandMeta] = &COMMAND_TABLE_ARRAY;
