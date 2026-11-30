//! 基础公共组件: 错误类型, 分层配置, 编译期开关, 槽位路由, 命令元数据与实例级原子指标.

pub mod command;
pub mod config;
pub mod error;
pub mod metrics;
pub mod slot;

pub use command::{
    CommandCategory, CommandFlags, CommandMeta, KeySpec, all_commands, check_arity, command_count,
    extract_keys, is_readonly_command, lookup, lookup_bytes,
};
pub use config::{
    AiKvConfig, BITFIELD_BIT_ORDER, BitfieldBitOrder, CHUNKED_STRING_SEGMENT_BYTES,
    COLLECTION_KEY_FORBIDDEN_BYTE, ClusterConfig, ClusterPeerConfig, DEFAULT_DB_INDEX,
    INLINE_STRING_THRESHOLD_BYTES, MAX_COLLECTION_ELEMENT_BYTES, ScriptConfig, ServerConfig,
    StorageConfig, is_bitfield_lsb_first,
};
pub use error::{Error, Result};
pub use metrics::{MetricOp, MetricsSnapshot, ServerMetrics};
pub use slot::{SLOT_COUNT, SLOT_MASK, crc16, hash_tag, key_slot, single_slot};
