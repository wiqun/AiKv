#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]
//! AiKv: 基于 AiDb 的高性能 RESP2/RESP3 兼容持久化键值服务端.

pub(crate) mod cluster;
pub(crate) mod codec;
pub(crate) mod common;
pub(crate) mod engine;
pub(crate) mod protocol;
pub(crate) mod pubsub;
pub(crate) mod script;
pub(crate) mod server;
pub(crate) mod storage;

pub use common::{
    AiKvConfig, ClusterConfig, ClusterPeerConfig, CommandStatSnapshot, Error, ErrorStatKind,
    MetricsSnapshot, Result, ScriptConfig, ServerConfig, ServerMetrics, StorageConfig,
};
pub use server::{AiKvServer, ServerState, init_tracing, load_config_file};
