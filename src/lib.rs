#![forbid(unsafe_code)]
//! AiKv: 基于 AiDb 的高性能 RESP2/RESP3 兼容持久化键值服务端.

pub mod common;

pub use common::{
    AiKvConfig, BITFIELD_BIT_ORDER, BitfieldBitOrder, CHUNKED_STRING_SEGMENT_BYTES,
    COLLECTION_KEY_FORBIDDEN_BYTE, ClusterConfig, CommandCategory, CommandFlags, CommandMeta,
    DEFAULT_DB_INDEX, Error, INLINE_STRING_THRESHOLD_BYTES, KeySpec, MAX_COLLECTION_ELEMENT_BYTES,
    MetricOp, MetricsSnapshot, Result, SLOT_COUNT, SLOT_MASK, ScriptConfig, ServerConfig,
    ServerMetrics, StorageConfig, is_bitfield_lsb_first,
};
