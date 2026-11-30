#![forbid(unsafe_code)]
//! AiKv: 基于 AiDb 的高性能 RESP2/RESP3 兼容持久化键值服务端.

pub mod cluster;
pub mod codec;
pub mod common;
pub mod engine;
pub mod protocol;
pub mod pubsub;
pub mod script;
pub mod server;
pub mod storage;

pub use cluster::{
    AppendBatcher, ClusterNode, GroupId, GroupRole, GroupTopology, META_GROUP_ID, MetaCommand,
    NodeEndpoint, NodeId, RaftLogDB, RouteSnapshot, RouteStore, SlotEntry, SlotState,
    data_group_id,
};
pub use codec::{
    DataType, DecodedSubkey, DumpValue, MetaHeader, MetaValue, StreamId, SubkeyTag,
    VersionGenerator,
};
pub use common::{
    AiKvConfig, BITFIELD_BIT_ORDER, BitfieldBitOrder, CHUNKED_STRING_SEGMENT_BYTES,
    COLLECTION_KEY_FORBIDDEN_BYTE, ClusterConfig, ClusterPeerConfig, CommandCategory, CommandFlags,
    CommandMeta, DEFAULT_DB_INDEX, Error, INLINE_STRING_THRESHOLD_BYTES, KeySpec,
    MAX_COLLECTION_ELEMENT_BYTES, MetricOp, MetricsSnapshot, Result, SLOT_COUNT, SLOT_MASK,
    ScriptConfig, ServerConfig, ServerMetrics, StorageConfig, is_bitfield_lsb_first,
};
pub use engine::{Clock, CommandEngine, ManualClock, SystemClock, extract_atom_exec_keys};
pub use protocol::{ParseLimits, ProtocolVersion, RespParser, RespValue};
pub use pubsub::{DeliverStatus, PubSubHub, PubSubMessage, PubSubSink, SubscriberId, glob_match};
pub use script::{EvalRequest, ScriptOutput, ScriptRuntime, sha1_hex};
pub use server::{
    AiKvServer, ClusterBackend, ExecRoute, ExecutionBackend, LockManager, ServerState,
    StandaloneBackend, StorageWorkerPool, init_tracing, load_config_file,
};
pub use storage::{
    CfKind, DataDB, DataSnapshot, MetaFilter, OwnedDataSnapshot, SegmentCache, SlotExportResult,
    StorageBatch, StorageOp, StoreView, SubkeyFilter, TxOverlay, install_slot_range_from_ssts,
};
