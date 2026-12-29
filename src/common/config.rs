//! 分层配置模型, 共享编码常量与编译期 `BITFIELD` 位序开关.

use aidb::CompressionType;
use serde::{Deserialize, Serialize};

use crate::common::error::Result;

/// 服务端固定暴露逻辑库编号.
pub const DEFAULT_DB_INDEX: usize = 0;

/// `InlineString` 与 `ChunkedString` 晋升阈值 (`32 KiB`).
pub const INLINE_STRING_THRESHOLD_BYTES: usize = 32 * 1024;

/// `ChunkedString` 固定稀疏分块大小 (`4 KiB`).
pub const CHUNKED_STRING_SEGMENT_BYTES: usize = 4 * 1024;

/// 集合元素最大允许字节长度 (`65_535 B`).
pub const MAX_COLLECTION_ELEMENT_BYTES: usize = 65_535;

/// 集合逻辑主名禁止包含的保留字节.
pub const COLLECTION_KEY_FORBIDDEN_BYTE: u8 = 0x01;

/// `BITFIELD` 字节内位序枚举.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitfieldBitOrder {
    #[cfg_attr(feature = "bitfield-lsb", allow(dead_code))]
    MsbFirst,
    #[cfg_attr(not(feature = "bitfield-lsb"), allow(dead_code))]
    LsbFirst,
}

#[cfg(not(feature = "bitfield-lsb"))]
pub const BITFIELD_BIT_ORDER: BitfieldBitOrder = BitfieldBitOrder::MsbFirst;

#[cfg(feature = "bitfield-lsb")]
pub const BITFIELD_BIT_ORDER: BitfieldBitOrder = BitfieldBitOrder::LsbFirst;

/// 返回当前构建是否启用 `LSB-first` 兼容位序.
pub const fn is_bitfield_lsb_first() -> bool {
    matches!(BITFIELD_BIT_ORDER, BitfieldBitOrder::LsbFirst)
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AiKvConfig {
    pub server: ServerConfig,
    pub storage: StorageConfig,
    pub script: ScriptConfig,
    pub cluster: ClusterConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServerConfig {
    pub bind: String,
    pub max_clients: usize,
    pub worker_threads: usize,
    pub storage_worker_threads: usize,
    pub script_worker_threads: usize,
    pub key_lock_buckets: usize,
    pub proto_max_bulk_len: usize,
    pub proto_max_buffer_size: usize,
    pub proto_max_parse_depth: usize,
    pub read_timeout_ms: u64,
    pub idle_timeout_ms: u64,
    pub tcp_nodelay: bool,
    pub tcp_keepalive_secs: u64,
    pub requirepass: Option<String>,
    pub slowlog_log_slower_than: i64,
    pub slowlog_max_len: usize,
    pub metrics_bind: Option<String>,
    pub dbsize_cache_ttl_ms: u64,
}

/// 存储文件系统 I/O 后端选择.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IoBackend {
    /// 默认标准同步 POSIX 缓冲读 (`PosixFs`).
    #[default]
    Posix,
    /// 对齐 `O_DIRECT` 读, 不支持时逐文件降级缓冲读.
    Direct,
    /// 对齐 `O_DIRECT` + `io_uring` 批量读, 不可用时降级同步路径.
    IoUring,
}

impl IoBackend {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Posix => "posix",
            Self::Direct => "direct",
            Self::IoUring => "io_uring",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StorageConfig {
    pub data_dir: String,
    pub sync_wal: bool,
    pub block_cache_bytes: usize,
    pub write_buffer_manager_bytes: usize,
    pub table_cache_capacity: usize,
    pub meta_cf_write_buffer_bytes: usize,
    pub subkey_cf_write_buffer_bytes: usize,
    pub compression: CompressionType,
    /// 最底层 (`Lmax`) 压缩算法, 默认保持 `Lz4`; 显式设为 `Zstd` 需启用 `zstd` feature.
    pub bottommost_compression: CompressionType,
    pub periodic_compaction_secs: u64,
    pub tombstone_grace_secs: u64,
    /// 存储语义层有界热点点查缓存总字节上限 (`0` 表示禁用).
    pub hot_cache_bytes: usize,
    /// 单条热点缓存条目的最大键值字节数上限 (超过时跳过缓存).
    pub hot_cache_max_entry_bytes: usize,
    /// 文件系统 I/O 后端, 默认 `posix`; `direct`/`io_uring` 仅作用于 `.sst` 只读句柄.
    pub io_backend: IoBackend,
    /// `io_uring` 队列深度与单次批量提交上限.
    pub io_queue_depth: usize,
    /// Direct I/O 对齐字节数, `0` 表示按文件系统 `STATX_DIOALIGN` 自动探测.
    pub io_alignment_bytes: usize,
}

/// Lua 脚本访问 key 的校验策略; 默认 Warn 用于灰度观测, 严格模式设为 Reject.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ScriptKeyValidation {
    Allow,
    #[default]
    Warn,
    Reject,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScriptConfig {
    pub timeout_ms: u64,
    pub memory_limit_bytes: usize,
    pub cache_max_scripts: usize,
    pub key_validation: ScriptKeyValidation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClusterPeerConfig {
    pub node_id: u16,
    pub client_addr: String,
    pub raft_addr: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClusterConfig {
    pub enabled: bool,
    pub node_id: u16,
    pub data_group_count: u16,
    pub raft_log_dir: String,
    pub raft_write_buffer_bytes: usize,
    pub raft_block_cache_bytes: usize,
    pub heartbeat_interval_ms: u64,
    pub election_timeout_min_ms: u64,
    pub election_timeout_max_ms: u64,
    pub rpc_connect_timeout_ms: u64,
    pub rpc_request_timeout_ms: u64,
    pub raft_bind: String,
    pub advertise_client_addr: Option<String>,
    pub advertise_raft_addr: Option<String>,
    pub snapshot_logs_threshold: u64,
    /// `RaftLogDB` 刷盘线程收到首条追加后继续收集同伴的上限, 单位毫秒. `0` 表示不等待.
    pub raft_log_coalesce_ms: u64,
    /// `RaftLogDB` 刷盘线程收到首条追加后继续收集同伴的上限, 单位微秒. 非 `0` 时优先于 `raft_log_coalesce_ms`.
    pub raft_log_coalesce_us: u64,
    /// 正常日志追加是否在 `NodeSharedWal` 落盘时调用 `sync_data` (`META_GROUP_ID` 与 `SaveVote`/`TruncateAfter`/`Purge` 始终强制刷盘).
    pub raft_sync_log: bool,
    /// `raft_sync_log=false` 时后台周期调用 `sync_data()` 的间隔毫秒数 (`0` 禁用, 建议 `50..=100`, 上限 `5000`).
    pub raft_log_async_sync_interval_ms: u64,
    /// `NodeSharedWal` 活跃段预分配并零填充的字节数 (`0` 禁用). 非 0 时同时作为段轮转阈值, 通过后台预构造下一文件避免轮转停顿.
    pub raft_wal_preallocate_bytes: u64,
    /// 集群模式是否关闭 `DataDB` 本地 WAL, 由 `DurableApplyBarrier` 在后台持久化屏障推进水位; 默认关闭, 仅实验验证通过后显式开启.
    pub disable_data_wal: bool,
    /// 集群共识运行时线程数 (`0` 表示按可用核数自动伸缩到 `2..=8`).
    pub consensus_threads: usize,
    pub auto_balance_leaders: bool,
    pub bootstrap: bool,
    pub join: bool,
    pub replication_factor: u16,
    /// 每个 `DataGroup` 内作为 `Log-Only Witness` 的仲裁副本数 (`0` 禁用; 启用时须满足 `RF >= 3` 且 `RF - witness_replicas >= 2`).
    pub witness_replicas: u16,
    pub meta_voter_cap: u16,
    pub peers: Vec<ClusterPeerConfig>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1:6379".into(),
            max_clients: 10_000,
            worker_threads: 0,
            storage_worker_threads: 8,
            script_worker_threads: 4,
            key_lock_buckets: 4096,
            proto_max_bulk_len: 512 * 1024 * 1024,
            proto_max_buffer_size: 64 * 1024 * 1024,
            proto_max_parse_depth: 64,
            read_timeout_ms: 0,
            idle_timeout_ms: 0,
            tcp_nodelay: true,
            tcp_keepalive_secs: 60,
            requirepass: None,
            slowlog_log_slower_than: 5_000,
            slowlog_max_len: 2048,
            metrics_bind: None,
            dbsize_cache_ttl_ms: 10_000,
        }
    }
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            data_dir: "./data".into(),
            sync_wal: false,
            block_cache_bytes: 384 * 1024 * 1024,
            write_buffer_manager_bytes: 128 * 1024 * 1024,
            table_cache_capacity: 1024,
            meta_cf_write_buffer_bytes: 32 * 1024 * 1024,
            subkey_cf_write_buffer_bytes: 32 * 1024 * 1024,
            compression: CompressionType::Lz4,
            bottommost_compression: CompressionType::Lz4,
            periodic_compaction_secs: 86_400,
            tombstone_grace_secs: 300,
            hot_cache_bytes: 0,
            hot_cache_max_entry_bytes: 4096,
            io_backend: IoBackend::Posix,
            io_queue_depth: 32,
            io_alignment_bytes: 0,
        }
    }
}

impl Default for ScriptConfig {
    fn default() -> Self {
        Self {
            timeout_ms: 5_000,
            memory_limit_bytes: 64 * 1024 * 1024,
            cache_max_scripts: 4_096,
            key_validation: ScriptKeyValidation::Warn,
        }
    }
}

impl Default for ClusterConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            node_id: 1,
            data_group_count: 16,
            raft_log_dir: "./raft_log".into(),
            raft_write_buffer_bytes: 32 * 1024 * 1024,
            raft_block_cache_bytes: 16 * 1024 * 1024,
            heartbeat_interval_ms: 100,
            election_timeout_min_ms: 300,
            election_timeout_max_ms: 600,
            rpc_connect_timeout_ms: 1_000,
            rpc_request_timeout_ms: 3_000,
            raft_bind: "127.0.0.1:16379".into(),
            advertise_client_addr: None,
            advertise_raft_addr: None,
            snapshot_logs_threshold: 10_000,
            raft_log_coalesce_ms: 0,
            raft_log_coalesce_us: 0,
            raft_sync_log: true,
            raft_log_async_sync_interval_ms: 0,
            raft_wal_preallocate_bytes: 32 * 1024 * 1024,
            disable_data_wal: false,
            consensus_threads: 0,
            auto_balance_leaders: true,
            bootstrap: false,
            join: false,
            replication_factor: 3,
            witness_replicas: 0,
            meta_voter_cap: 3,
            peers: Vec::new(),
        }
    }
}

impl AiKvConfig {
    /// 构造低资源消耗的测试预设配置.
    pub fn for_testing() -> Self {
        let mut cfg = Self::default();
        cfg.server.storage_worker_threads = 2;
        cfg.server.script_worker_threads = 1;
        cfg.server.dbsize_cache_ttl_ms = 0;
        cfg.storage.block_cache_bytes = 8 * 1024 * 1024;
        cfg.storage.write_buffer_manager_bytes = 8 * 1024 * 1024;
        cfg.storage.table_cache_capacity = 64;
        cfg.storage.meta_cf_write_buffer_bytes = 256 * 1024;
        cfg.storage.subkey_cf_write_buffer_bytes = 512 * 1024;
        cfg.script.memory_limit_bytes = 4 * 1024 * 1024;
        cfg.script.cache_max_scripts = 64;
        cfg.cluster.raft_write_buffer_bytes = 2 * 1024 * 1024;
        cfg.cluster.raft_block_cache_bytes = 2 * 1024 * 1024;
        cfg.cluster.raft_wal_preallocate_bytes = 0;
        cfg.cluster.snapshot_logs_threshold = 500;
        cfg.cluster.consensus_threads = 2;
        cfg.cluster.auto_balance_leaders = false;
        cfg
    }

    /// 校验全量配置合法性与参数边界.
    pub fn validate(&self) -> Result<()> {
        validate_server(&self.server)?;
        validate_storage(&self.storage)?;
        validate_script(&self.script)?;
        validate_cluster(&self.cluster)
    }
}

impl ClusterConfig {
    /// 返回生效的 `RaftLogDB` 攒批等待窗口 (`raft_log_coalesce_us > 0` 时优先使用微秒精度).
    pub fn effective_raft_log_coalesce(&self) -> std::time::Duration {
        if self.raft_log_coalesce_us > 0 {
            std::time::Duration::from_micros(self.raft_log_coalesce_us)
        } else {
            std::time::Duration::from_millis(self.raft_log_coalesce_ms)
        }
    }
}

fn cfg_err(msg: impl Into<String>) -> crate::common::error::Error {
    crate::common::error::Error::Config(msg.into())
}

fn validate_server(s: &ServerConfig) -> Result<()> {
    if s.bind.trim().is_empty() {
        return Err(cfg_err("server.bind must not be empty"));
    }
    if s.max_clients == 0 {
        return Err(cfg_err("server.max_clients must be >= 1"));
    }
    if s.storage_worker_threads == 0 || s.script_worker_threads == 0 {
        return Err(cfg_err("worker thread counts must be >= 1"));
    }
    if s.key_lock_buckets < 64 || !s.key_lock_buckets.is_power_of_two() {
        return Err(cfg_err(
            "server.key_lock_buckets must be power-of-two >= 64",
        ));
    }
    if s.proto_max_bulk_len < 1024 {
        return Err(cfg_err("server.proto_max_bulk_len must be >= 1024"));
    }
    let min_buf = s.proto_max_bulk_len.clamp(4096, 64 * 1024);
    if s.proto_max_buffer_size < min_buf || s.proto_max_parse_depth == 0 {
        return Err(cfg_err("invalid protocol buffer size or parse depth"));
    }
    if matches!(&s.requirepass, Some(p) if p.is_empty()) {
        return Err(cfg_err("server.requirepass must not be empty when set"));
    }
    Ok(())
}

fn validate_storage(st: &StorageConfig) -> Result<()> {
    const MIB: usize = 1024 * 1024;
    if st.data_dir.trim().is_empty() {
        return Err(cfg_err("storage.data_dir must not be empty"));
    }
    if st.block_cache_bytes < MIB || st.write_buffer_manager_bytes < MIB {
        return Err(cfg_err(
            "block_cache_bytes and write_buffer_manager_bytes must be >= 1 MiB",
        ));
    }
    if st.table_cache_capacity < 16 {
        return Err(cfg_err("storage.table_cache_capacity must be >= 16"));
    }
    if st.meta_cf_write_buffer_bytes < 64 * 1024 || st.subkey_cf_write_buffer_bytes < 64 * 1024 {
        return Err(cfg_err("CF write buffer sizes must be >= 64 KiB"));
    }
    if st.hot_cache_bytes > 0 && st.hot_cache_max_entry_bytes < 64 {
        return Err(cfg_err(
            "storage.hot_cache_max_entry_bytes must be >= 64 when hot cache is enabled",
        ));
    }
    if st.io_queue_depth == 0 || st.io_queue_depth > 4096 {
        return Err(cfg_err("storage.io_queue_depth must be in 1..=4096"));
    }
    if st.io_alignment_bytes != 0
        && (st.io_alignment_bytes < 512
            || st.io_alignment_bytes > 65536
            || !st.io_alignment_bytes.is_power_of_two())
    {
        return Err(cfg_err(
            "storage.io_alignment_bytes must be 0 or a power-of-two in 512..=65536",
        ));
    }
    if (st.compression == CompressionType::Zstd
        || st.bottommost_compression == CompressionType::Zstd)
        && !cfg!(feature = "zstd")
    {
        return Err(cfg_err(
            "CompressionType::Zstd requires cargo `zstd` feature",
        ));
    }
    Ok(())
}

fn validate_script(sc: &ScriptConfig) -> Result<()> {
    if sc.timeout_ms == 0 {
        return Err(cfg_err("script.timeout_ms must be >= 1"));
    }
    if sc.memory_limit_bytes < 1024 * 1024 {
        return Err(cfg_err("script.memory_limit_bytes must be >= 1 MiB"));
    }
    if sc.cache_max_scripts == 0 {
        return Err(cfg_err("script.cache_max_scripts must be >= 1"));
    }
    Ok(())
}

fn validate_cluster(cl: &ClusterConfig) -> Result<()> {
    const MIB: usize = 1024 * 1024;
    if cl.node_id > 1023 {
        return Err(cfg_err("cluster.node_id must be <= 1023"));
    }
    if cl.data_group_count == 0 || cl.data_group_count > 16_384 {
        return Err(cfg_err("cluster.data_group_count must be in 1..=16384"));
    }
    if cl.raft_log_dir.trim().is_empty() {
        return Err(cfg_err("cluster.raft_log_dir must not be empty"));
    }
    if cl.raft_write_buffer_bytes < MIB || cl.raft_block_cache_bytes < MIB {
        return Err(cfg_err("cluster raft buffer/cache sizes must be >= 1 MiB"));
    }
    if cl.heartbeat_interval_ms == 0
        || cl.election_timeout_min_ms <= cl.heartbeat_interval_ms
        || cl.election_timeout_max_ms <= cl.election_timeout_min_ms
    {
        return Err(cfg_err(
            "invalid cluster heartbeat/election timeout hierarchy",
        ));
    }
    if cl.rpc_connect_timeout_ms == 0 || cl.rpc_request_timeout_ms == 0 {
        return Err(cfg_err("cluster rpc timeouts must be >= 1"));
    }
    if cl.snapshot_logs_threshold == 0 {
        return Err(cfg_err("cluster.snapshot_logs_threshold must be >= 1"));
    }
    const WAL_PREALLOC_MIB: u64 = 1024 * 1024;
    if cl.raft_wal_preallocate_bytes != 0
        && !(WAL_PREALLOC_MIB..=64 * WAL_PREALLOC_MIB).contains(&cl.raft_wal_preallocate_bytes)
    {
        return Err(cfg_err(
            "cluster.raft_wal_preallocate_bytes must be 0 or in 1..=64 MiB",
        ));
    }
    if cl.raft_log_coalesce_ms > 100 {
        return Err(cfg_err("cluster.raft_log_coalesce_ms must be <= 100"));
    }
    if cl.raft_log_coalesce_us > 100_000 {
        return Err(cfg_err("cluster.raft_log_coalesce_us must be <= 100000"));
    }
    if cl.raft_log_async_sync_interval_ms > 5_000 {
        return Err(cfg_err(
            "cluster.raft_log_async_sync_interval_ms must be <= 5000",
        ));
    }
    if cl.replication_factor == 0 || cl.meta_voter_cap == 0 {
        return Err(cfg_err(
            "cluster.replication_factor and cluster.meta_voter_cap must be >= 1",
        ));
    }
    if cl.witness_replicas > 0 {
        if cl.replication_factor < 3 || cl.witness_replicas >= cl.replication_factor {
            return Err(cfg_err(
                "cluster.witness_replicas requires replication_factor >= 3 and witness_replicas < replication_factor",
            ));
        }
        if cl.replication_factor.saturating_sub(cl.witness_replicas) < 2 {
            return Err(cfg_err(
                "cluster.witness_replicas must leave at least 2 full DataReplica nodes per group",
            ));
        }
    }
    if cl.raft_bind.trim().is_empty() {
        return Err(cfg_err("cluster.raft_bind must not be empty"));
    }
    if cl.enabled {
        validate_cluster_peers(&cl.peers)?;
    }
    Ok(())
}

fn validate_cluster_peers(peers: &[ClusterPeerConfig]) -> Result<()> {
    let mut seen = std::collections::HashSet::with_capacity(peers.len());
    for peer in peers {
        if peer.node_id > 1023 {
            return Err(cfg_err("cluster peer node_id must be <= 1023"));
        }
        if peer.client_addr.trim().is_empty() || peer.raft_addr.trim().is_empty() {
            return Err(cfg_err("cluster peer addresses must not be empty"));
        }
        if !seen.insert(peer.node_id) {
            return Err(cfg_err(format!(
                "duplicate cluster peer node_id {}",
                peer.node_id
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::error::Error;

    #[test]
    fn default_and_testing_configs_validate_ok() {
        assert!(AiKvConfig::default().validate().is_ok());
        assert!(AiKvConfig::for_testing().validate().is_ok());
    }

    #[test]
    fn server_and_storage_invalid_bounds_rejected() {
        let mut cfg = AiKvConfig::for_testing();
        cfg.server.bind = String::new();
        assert!(matches!(cfg.validate(), Err(Error::Config(_))));

        let mut cfg = AiKvConfig::for_testing();
        cfg.server.max_clients = 0;
        assert!(matches!(cfg.validate(), Err(Error::Config(_))));

        let mut cfg = AiKvConfig::for_testing();
        cfg.server.key_lock_buckets = 100;
        assert!(matches!(cfg.validate(), Err(Error::Config(_))));

        let mut cfg = AiKvConfig::for_testing();
        cfg.server.key_lock_buckets = 32;
        assert!(matches!(cfg.validate(), Err(Error::Config(_))));

        let mut cfg = AiKvConfig::for_testing();
        cfg.server.proto_max_bulk_len = 512;
        assert!(matches!(cfg.validate(), Err(Error::Config(_))));

        let mut cfg = AiKvConfig::for_testing();
        cfg.storage.block_cache_bytes = 512 * 1024;
        assert!(matches!(cfg.validate(), Err(Error::Config(_))));

        let mut cfg = AiKvConfig::for_testing();
        cfg.storage.table_cache_capacity = 8;
        assert!(matches!(cfg.validate(), Err(Error::Config(_))));

        let mut cfg = AiKvConfig::for_testing();
        cfg.storage.meta_cf_write_buffer_bytes = 32 * 1024;
        assert!(matches!(cfg.validate(), Err(Error::Config(_))));

        let mut cfg = AiKvConfig::for_testing();
        assert_eq!(cfg.storage.hot_cache_bytes, 0);
        assert_eq!(cfg.storage.hot_cache_max_entry_bytes, 4096);
        assert!(!cfg.cluster.disable_data_wal);
        assert_eq!(cfg.cluster.raft_wal_preallocate_bytes, 0);
        assert_eq!(cfg.script.key_validation, ScriptKeyValidation::Warn);
        assert_eq!(cfg.storage.bottommost_compression, CompressionType::Lz4);
        cfg.storage.hot_cache_bytes = 1024 * 1024;
        cfg.storage.hot_cache_max_entry_bytes = 32;
        assert!(matches!(cfg.validate(), Err(Error::Config(_))));
        cfg.storage.hot_cache_max_entry_bytes = 64;
        assert!(cfg.validate().is_ok());

        let mut cfg = AiKvConfig::for_testing();
        assert_eq!(cfg.storage.io_backend, IoBackend::Posix);
        assert_eq!(cfg.storage.io_queue_depth, 32);
        assert_eq!(cfg.storage.io_alignment_bytes, 0);
        cfg.storage.io_queue_depth = 0;
        assert!(matches!(cfg.validate(), Err(Error::Config(_))));
        cfg.storage.io_queue_depth = 4097;
        assert!(matches!(cfg.validate(), Err(Error::Config(_))));
        cfg.storage.io_queue_depth = 64;
        cfg.storage.io_alignment_bytes = 1000;
        assert!(matches!(cfg.validate(), Err(Error::Config(_))));
        cfg.storage.io_alignment_bytes = 256;
        assert!(matches!(cfg.validate(), Err(Error::Config(_))));
        cfg.storage.io_alignment_bytes = 512;
        cfg.storage.io_backend = IoBackend::IoUring;
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn script_and_cluster_invalid_bounds_rejected() {
        let mut cfg = AiKvConfig::for_testing();
        cfg.script.timeout_ms = 0;
        assert!(matches!(cfg.validate(), Err(Error::Config(_))));

        let mut cfg = AiKvConfig::for_testing();
        cfg.script.memory_limit_bytes = 512 * 1024;
        assert!(matches!(cfg.validate(), Err(Error::Config(_))));

        let mut cfg = AiKvConfig::for_testing();
        cfg.cluster.node_id = 1024;
        assert!(matches!(cfg.validate(), Err(Error::Config(_))));

        let mut cfg = AiKvConfig::for_testing();
        cfg.cluster.data_group_count = 0;
        assert!(matches!(cfg.validate(), Err(Error::Config(_))));

        let mut cfg = AiKvConfig::for_testing();
        cfg.cluster.election_timeout_min_ms = cfg.cluster.heartbeat_interval_ms;
        assert!(matches!(cfg.validate(), Err(Error::Config(_))));

        let mut cfg = AiKvConfig::for_testing();
        cfg.cluster.election_timeout_max_ms = cfg.cluster.election_timeout_min_ms;
        assert!(matches!(cfg.validate(), Err(Error::Config(_))));

        let mut cfg = AiKvConfig::for_testing();
        cfg.cluster.raft_wal_preallocate_bytes = 512 * 1024;
        assert!(matches!(cfg.validate(), Err(Error::Config(_))));
        cfg.cluster.raft_wal_preallocate_bytes = 65 * 1024 * 1024;
        assert!(matches!(cfg.validate(), Err(Error::Config(_))));
        cfg.cluster.raft_wal_preallocate_bytes = 32 * 1024 * 1024;
        assert!(cfg.validate().is_ok());

        let mut cfg = AiKvConfig::for_testing();
        cfg.cluster.replication_factor = 3;
        cfg.cluster.witness_replicas = 2; // leaves only 1 DataReplica -> forbidden
        assert!(matches!(cfg.validate(), Err(Error::Config(_))));
        cfg.cluster.replication_factor = 2;
        cfg.cluster.witness_replicas = 1; // RF < 3 -> forbidden
        assert!(matches!(cfg.validate(), Err(Error::Config(_))));
        cfg.cluster.replication_factor = 3;
        cfg.cluster.witness_replicas = 1; // 2 DataReplica + 1 Witness -> ok
        assert!(cfg.validate().is_ok());

        let mut cfg = AiKvConfig::for_testing();
        cfg.cluster.raft_bind = String::new();
        assert!(matches!(cfg.validate(), Err(Error::Config(_))));

        let mut cfg = AiKvConfig::for_testing();
        cfg.cluster.raft_log_coalesce_ms = 101;
        assert!(matches!(cfg.validate(), Err(Error::Config(_))));

        let mut cfg = AiKvConfig::for_testing();
        cfg.cluster.raft_log_coalesce_ms = 0;
        assert!(cfg.validate().is_ok());

        let mut cfg = AiKvConfig::for_testing();
        cfg.cluster.raft_log_async_sync_interval_ms = 5_001;
        assert!(matches!(cfg.validate(), Err(Error::Config(_))));
        cfg.cluster.raft_log_async_sync_interval_ms = 50;
        assert!(cfg.validate().is_ok());

        let mut cfg = AiKvConfig::for_testing();
        cfg.cluster.raft_log_coalesce_us = 100_001;
        assert!(matches!(cfg.validate(), Err(Error::Config(_))));

        let mut cfg = AiKvConfig::for_testing();
        cfg.cluster.raft_log_coalesce_ms = 5;
        assert_eq!(
            cfg.cluster.effective_raft_log_coalesce(),
            std::time::Duration::from_millis(5)
        );
        cfg.cluster.raft_log_coalesce_us = 250;
        assert_eq!(
            cfg.cluster.effective_raft_log_coalesce(),
            std::time::Duration::from_micros(250)
        );

        let mut cfg = AiKvConfig::for_testing();
        cfg.cluster.enabled = true;
        cfg.cluster.peers = vec![
            ClusterPeerConfig {
                node_id: 1,
                client_addr: "127.0.0.1:7001".into(),
                raft_addr: "127.0.0.1:17001".into(),
            },
            ClusterPeerConfig {
                node_id: 1,
                client_addr: "127.0.0.1:7002".into(),
                raft_addr: "127.0.0.1:17002".into(),
            },
        ];
        assert!(matches!(cfg.validate(), Err(Error::Config(_))));
    }

    #[test]
    fn zstd_and_bitfield_feature_gates() {
        let mut cfg = AiKvConfig::for_testing();
        cfg.storage.compression = CompressionType::Zstd;
        if cfg!(feature = "zstd") {
            assert!(cfg.validate().is_ok());
        } else {
            assert!(matches!(cfg.validate(), Err(Error::Config(_))));
        }
        let mut cfg = AiKvConfig::for_testing();
        cfg.storage.bottommost_compression = CompressionType::Zstd;
        if cfg!(feature = "zstd") {
            assert!(cfg.validate().is_ok());
        } else {
            assert!(matches!(cfg.validate(), Err(Error::Config(_))));
        }

        if cfg!(feature = "bitfield-lsb") {
            assert_eq!(BITFIELD_BIT_ORDER, BitfieldBitOrder::LsbFirst);
            assert!(is_bitfield_lsb_first());
        } else {
            assert_eq!(BITFIELD_BIT_ORDER, BitfieldBitOrder::MsbFirst);
            assert!(!is_bitfield_lsb_first());
        }
    }

    #[test]
    fn serde_partial_defaults_and_unknown_field_rejected() {
        let parsed: AiKvConfig =
            serde_json::from_str(r#"{"server":{"max_clients":256}}"#).expect("partial json");
        assert_eq!(parsed.server.max_clients, 256);
        assert_eq!(parsed.server.key_lock_buckets, 4096);
        assert_eq!(parsed.storage.table_cache_capacity, 1024);
        assert_eq!(parsed.cluster.data_group_count, 16);
        assert_eq!(parsed.cluster.consensus_threads, 0);
        assert_eq!(parsed.cluster.raft_log_coalesce_us, 0);
        assert!(parsed.cluster.raft_sync_log);
        assert_eq!(parsed.cluster.raft_log_async_sync_interval_ms, 0);
        assert_eq!(parsed.cluster.witness_replicas, 0);
        assert_eq!(parsed.cluster.raft_wal_preallocate_bytes, 32 * 1024 * 1024);
        assert!(!parsed.cluster.disable_data_wal);
        assert_eq!(parsed.storage.hot_cache_bytes, 0);
        assert_eq!(parsed.storage.hot_cache_max_entry_bytes, 4096);
        assert_eq!(parsed.storage.bottommost_compression, CompressionType::Lz4);
        assert_eq!(parsed.script.key_validation, ScriptKeyValidation::Warn);
        let strict_cfg: AiKvConfig =
            serde_json::from_str(r#"{"script":{"key_validation":"reject"}}"#)
                .expect("strict script key validation json");
        assert_eq!(
            strict_cfg.script.key_validation,
            ScriptKeyValidation::Reject
        );
        let zstd_cfg: AiKvConfig =
            serde_json::from_str(r#"{"storage":{"bottommost_compression":"zstd"}}"#)
                .expect("bottommost config json");
        assert_eq!(
            zstd_cfg.storage.bottommost_compression,
            CompressionType::Zstd
        );
        assert_eq!(parsed.storage.io_backend, IoBackend::Posix);
        assert_eq!(parsed.storage.io_queue_depth, 32);
        assert_eq!(parsed.storage.io_alignment_bytes, 0);
        let io_cfg: AiKvConfig = serde_json::from_str(
            r#"{"storage":{"io_backend":"io_uring","io_queue_depth":16,"io_alignment_bytes":4096}}"#,
        )
        .expect("io config json");
        assert_eq!(io_cfg.storage.io_backend, IoBackend::IoUring);
        assert_eq!(io_cfg.storage.io_queue_depth, 16);
        assert_eq!(io_cfg.storage.io_alignment_bytes, 4096);

        let unknown = serde_json::from_str::<AiKvConfig>(r#"{"server":{"bogus":1}}"#);
        assert!(unknown.is_err());
    }
}
