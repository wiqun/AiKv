//! 基础公共组件: 错误类型, 分层配置, 编译期开关, 槽位路由, 命令元数据与实例级原子指标.

mod command;
mod command_table;
mod config;
mod error;
mod metrics;
mod slot;

pub(crate) use command::{
    CommandCategory, CommandFlags, CommandMeta, KeySpec, all_commands, check_arity, command_count,
    extract_keys, lookup_bytes,
};
pub use config::{
    AiKvConfig, ClusterConfig, ClusterPeerConfig, IoBackend, ScriptConfig, ScriptKeyValidation,
    ServerConfig, StorageConfig,
};
pub(crate) use config::{
    CHUNKED_STRING_SEGMENT_BYTES, COLLECTION_KEY_FORBIDDEN_BYTE, DEFAULT_DB_INDEX,
    INLINE_STRING_THRESHOLD_BYTES, MAX_COLLECTION_ELEMENT_BYTES, is_bitfield_lsb_first,
};
pub use error::{Error, Result};
pub(crate) use metrics::ALL_ERROR_KINDS;
pub use metrics::{CommandStatSnapshot, ErrorStatKind, MetricsSnapshot, ServerMetrics};
pub(crate) use slot::{SLOT_COUNT, key_slot, single_slot};
