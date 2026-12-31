//! 异步网络编排服务端 (`AiKvServer`), 生命周期状态机 (`ServerState`) 与配置文件加载.

use std::net::{SocketAddr, ToSocketAddrs};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::net::TcpListener;
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinHandle;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

use crate::cluster::{ClusterNode, NodeEndpoint};
use crate::common::{AiKvConfig, Error, Result, ServerMetrics};
use crate::engine::CommandEngine;
use crate::pubsub::PubSubHub;
use crate::script::ScriptRuntime;
use crate::server::connection::serve_connection;
use crate::server::dispatcher::{Dispatcher, ServerContext};
use crate::storage::DataDB;

mod admin;
mod backend;
mod cluster_backend;
mod cluster_cmd;
mod cluster_coalescer;
mod coalescer;
mod connection;
mod dispatcher;
mod info;
mod locks;
mod metrics_http;
mod script_batch;
mod script_coalescer;
mod script_standalone;
mod slowlog;
mod worker;

#[cfg(test)]
#[path = "script_cluster_tests.rs"]
mod script_cluster_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_cluster;
#[cfg(test)]
mod tests_cluster_migration;
#[cfg(test)]
mod tests_cluster_support;

use backend::{ExecutionBackend, StandaloneBackend};
use cluster_backend::ClusterBackend;
use locks::LockManager;
use slowlog::SlowLog;
use worker::StorageWorkerPool;

/// 服务端运行生命周期状态 (`Initializing` -> `Recovering` -> `Running` -> `Draining` -> `Closed`).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerState {
    Initializing = 0,
    Recovering = 1,
    Running = 2,
    Draining = 3,
    Closed = 4,
}

impl ServerState {
    fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Initializing,
            1 => Self::Recovering,
            2 => Self::Running,
            3 => Self::Draining,
            _ => Self::Closed,
        }
    }
}

/// 初始化轻量 `tracing` 日志订阅器.
pub fn init_tracing(default_filter: &str) {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_filter));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
}

/// 从 `.toml` 或 `.json` 文件加载并校验 `AiKvConfig`.
pub fn load_config_file(path: &Path) -> Result<AiKvConfig> {
    let text = std::fs::read_to_string(path)?;
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase);
    let cfg: AiKvConfig = match ext.as_deref() {
        Some("json") => serde_json::from_str(&text)
            .map_err(|e| Error::Config(format!("invalid JSON config: {e}")))?,
        _ => {
            toml::from_str(&text).map_err(|e| Error::Config(format!("invalid TOML config: {e}")))?
        }
    };
    cfg.validate()?;
    Ok(cfg)
}

/// `SAVE` / `BGSAVE` 持久化状态跟踪.
#[derive(Debug)]
pub(crate) struct PersistenceState {
    pub(crate) in_progress: AtomicBool,
    pub(crate) last_time_sec: AtomicU64,
    pub(crate) last_status_ok: AtomicBool,
    pub(crate) last_duration_sec: AtomicU64,
}

impl PersistenceState {
    fn new(now_sec: u64) -> Self {
        Self {
            in_progress: AtomicBool::new(false),
            last_time_sec: AtomicU64::new(now_sec),
            last_status_ok: AtomicBool::new(true),
            last_duration_sec: AtomicU64::new(0),
        }
    }
}

/// 服务端进程运行态只读元信息 (`INFO` 消费).
#[derive(Debug)]
pub(crate) struct ServerRuntimeInfo {
    pub(crate) start_instant: Instant,
    pub(crate) run_id: String,
    pub(crate) tcp_port: u16,
    pub(crate) config_file: String,
    pub(crate) startup_rss_bytes: u64,
    pub(crate) peak_rss_bytes: AtomicU64,
    pub(crate) persistence: PersistenceState,
}

impl ServerRuntimeInfo {
    fn new(tcp_port: u16, config_file: Option<String>) -> Self {
        let start_unix_sec = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let startup_rss_bytes = info::sys::read_process_rss_bytes();
        Self {
            start_instant: Instant::now(),
            run_id: generate_run_id(start_unix_sec),
            tcp_port,
            config_file: config_file.unwrap_or_default(),
            startup_rss_bytes,
            peak_rss_bytes: AtomicU64::new(startup_rss_bytes),
            persistence: PersistenceState::new(start_unix_sec),
        }
    }

    pub(crate) fn refresh_peak_rss(&self) {
        let rss = info::sys::read_process_rss_bytes();
        self.peak_rss_bytes.fetch_max(rss, Ordering::Relaxed);
    }
}

fn generate_run_id(seed_sec: u64) -> String {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos() as u64);
    let mut x = seed_sec.wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ nanos.wrapping_mul(0xBF58_476D_1CE4_E5B9)
        ^ u64::from(std::process::id()).wrapping_mul(0x94D0_49BB_1331_11EB)
        ^ SEQ.fetch_add(1, Ordering::Relaxed);
    let mut out = String::with_capacity(40);
    for _ in 0..5 {
        x ^= x >> 30;
        x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
        x ^= x >> 27;
        x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
        x ^= x >> 31;
        use std::fmt::Write;
        let _ = write!(out, "{x:016x}");
    }
    out.truncate(40);
    out
}

/// `AiKv` 服务端句柄.
pub struct AiKvServer {
    local_addr: SocketAddr,
    metrics_addr: Option<SocketAddr>,
    state: Arc<AtomicU8>,
    metrics: Arc<ServerMetrics>,
    db: Arc<DataDB>,
    io_pool: Arc<StorageWorkerPool>,
    cluster: Option<Arc<ClusterNode>>,
    consensus_rt: Option<tokio::runtime::Runtime>,
    shutdown_tx: watch::Sender<bool>,
    worker_handles: Vec<std::thread::JoinHandle<()>>,
}

impl AiKvServer {
    /// 按配置启动单机或集群 `AiKvServer`.
    pub async fn start(cfg: AiKvConfig) -> Result<Self> {
        Self::start_with_config_path(cfg, None).await
    }

    /// 按配置与可选配置文件路径启动单机或集群 `AiKvServer`.
    pub async fn start_with_config_path(
        cfg: AiKvConfig,
        config_file: Option<String>,
    ) -> Result<Self> {
        cfg.validate()?;
        let state = Arc::new(AtomicU8::new(ServerState::Initializing as u8));
        state.store(ServerState::Recovering as u8, Ordering::Release);

        let disable_wal = cfg.cluster.enabled && cfg.cluster.disable_data_wal;
        if disable_wal {
            warn!(
                "cluster.disable_data_wal=true 已启用: 依赖后台持久化屏障与延迟日志回收, 请关注持久化水位指标"
            );
        }
        let db = Arc::new(if disable_wal {
            DataDB::open_with_wal_mode(&cfg.storage.data_dir, &cfg.storage, true)?
        } else {
            DataDB::open(&cfg.storage.data_dir, &cfg.storage)?
        });
        let io_pool = Arc::new(StorageWorkerPool::start(cfg.server.storage_worker_threads)?);
        let pubsub = Arc::new(PubSubHub::new());
        let metrics = Arc::new(ServerMetrics::new());
        let engine = Arc::new(
            CommandEngine::with_metrics(cfg.cluster.node_id, Arc::clone(&metrics))?
                .with_dbsize_cache_ttl_ms(cfg.server.dbsize_cache_ttl_ms),
        );
        let locks = Arc::new(if cfg.cluster.enabled {
            LockManager::new_cluster(cfg.server.key_lock_buckets)
        } else {
            LockManager::new_standalone(cfg.server.key_lock_buckets)
        });
        let scripts = Arc::new(ScriptRuntime::with_metrics(
            Arc::clone(&engine),
            &cfg.script,
            cfg.server.script_worker_threads,
            Some(Arc::clone(&metrics)),
        )?);
        if cfg.cluster.enabled {
            return start_cluster_server(
                cfg,
                config_file,
                state,
                db,
                io_pool,
                pubsub,
                engine,
                metrics,
                scripts,
                locks,
            )
            .await;
        }
        let backend = ExecutionBackend::Standalone(Arc::new(StandaloneBackend::new(
            Arc::clone(&db),
            Arc::clone(&io_pool),
            Arc::clone(&pubsub),
            Arc::clone(&engine),
            locks,
            cfg.storage.sync_wal,
            cfg.script.key_validation,
        )));
        let (local_addr, listeners) = prepare_worker_listeners(&cfg.server, false)?;
        Self::start_with_listeners(ServerStartup {
            cfg,
            config_file,
            state,
            db,
            io_pool,
            pubsub,
            engine,
            metrics,
            scripts,
            backend,
            local_addr,
            listeners,
            cluster: None,
            consensus_rt: None,
        })
    }

    fn start_with_listeners(startup: ServerStartup) -> Result<Self> {
        let runtime = Arc::new(ServerRuntimeInfo::new(
            startup.local_addr.port(),
            startup.config_file,
        ));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let dispatcher = build_dispatcher(
            &startup.cfg,
            startup.engine,
            startup.scripts,
            startup.backend,
            &startup.io_pool,
            startup.pubsub,
            &startup.metrics,
            &runtime,
            shutdown_tx.clone(),
        )?;
        startup
            .state
            .store(ServerState::Running as u8, Ordering::Release);
        info!(addr = %startup.local_addr, workers = startup.listeners.len(), "AiKv server listening");
        let mut worker_handles = spawn_worker_runtimes(
            startup.listeners,
            Arc::clone(&dispatcher),
            shutdown_rx.clone(),
            startup.cfg.server.max_clients,
        )?;
        let metrics_addr = match startup.cfg.server.metrics_bind {
            Some(ref bind) => {
                let (m_addr, m_handle) = metrics_http::spawn_metrics_server(
                    bind,
                    Arc::clone(dispatcher.context()),
                    shutdown_rx,
                )?;
                worker_handles.push(m_handle);
                Some(m_addr)
            }
            None => None,
        };
        Ok(Self {
            local_addr: startup.local_addr,
            metrics_addr,
            state: startup.state,
            metrics: startup.metrics,
            db: startup.db,
            io_pool: startup.io_pool,
            cluster: startup.cluster,
            consensus_rt: startup.consensus_rt,
            shutdown_tx,
            worker_handles,
        })
    }

    pub fn cluster_node(&self) -> Option<&Arc<ClusterNode>> {
        self.cluster.as_ref()
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn metrics_addr(&self) -> Option<SocketAddr> {
        self.metrics_addr
    }

    pub fn state(&self) -> ServerState {
        ServerState::from_u8(self.state.load(Ordering::Acquire))
    }

    pub fn metrics(&self) -> &Arc<ServerMetrics> {
        &self.metrics
    }

    /// 订阅来自 `SHUTDOWN` 命令或外部的停服通知.
    pub fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    /// 优雅停服: 停止接入 -> 排空连接 -> 停止集群 -> 刷盘 -> `Closed`.
    pub async fn shutdown(self) -> Result<()> {
        self.state
            .store(ServerState::Draining as u8, Ordering::Release);
        let _ = self.shutdown_tx.send(true);
        let handles = self.worker_handles;
        let _ = tokio::task::spawn_blocking(move || {
            for h in handles {
                let _ = h.join();
            }
        })
        .await;
        if let Some(cluster) = self.cluster {
            if let Some(rt) = self.consensus_rt {
                let c = Arc::clone(&cluster);
                let stop_res = rt.spawn(async move { c.stop().await }).await;
                let _ = tokio::task::spawn_blocking(move || drop(rt)).await;
                if let Ok(res) = stop_res {
                    res?;
                }
            } else {
                cluster.stop().await?;
            }
        }
        let db = Arc::clone(&self.db);
        self.io_pool.run(move || db.flush_all()).await??;
        self.state
            .store(ServerState::Closed as u8, Ordering::Release);
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn build_dispatcher(
    cfg: &AiKvConfig,
    engine: Arc<CommandEngine>,
    scripts: Arc<ScriptRuntime>,
    backend: ExecutionBackend,
    io_pool: &Arc<StorageWorkerPool>,
    pubsub: Arc<PubSubHub>,
    metrics: &Arc<ServerMetrics>,
    runtime: &Arc<ServerRuntimeInfo>,
    shutdown_tx: watch::Sender<bool>,
) -> Result<Arc<Dispatcher>> {
    let slowlog_instance = std::env::var("AIKV_INSTANCE")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if cfg.cluster.enabled {
                format!("node-{}-{}", cfg.cluster.node_id, cfg.server.bind)
            } else {
                cfg.server.bind.clone()
            }
        });
    Ok(Dispatcher::new(ServerContext {
        config: Arc::new(cfg.clone()),
        engine,
        scripts,
        backend,
        io_pool: Arc::clone(io_pool),
        pubsub,
        metrics: Arc::clone(metrics),
        runtime: Arc::clone(runtime),
        slowlog: Arc::new(SlowLog::with_instance(
            cfg.server.slowlog_log_slower_than,
            cfg.server.slowlog_max_len,
            slowlog_instance,
        )),
        shutdown_tx,
    }))
}

struct ServerStartup {
    cfg: AiKvConfig,
    config_file: Option<String>,
    state: Arc<AtomicU8>,
    db: Arc<DataDB>,
    io_pool: Arc<StorageWorkerPool>,
    pubsub: Arc<PubSubHub>,
    engine: Arc<CommandEngine>,
    metrics: Arc<ServerMetrics>,
    scripts: Arc<ScriptRuntime>,
    backend: ExecutionBackend,
    local_addr: SocketAddr,
    listeners: Vec<std::net::TcpListener>,
    cluster: Option<Arc<ClusterNode>>,
    consensus_rt: Option<tokio::runtime::Runtime>,
}

fn build_cluster_peers(
    cfg: &AiKvConfig,
    client_addr: String,
    raft_addr: String,
) -> Vec<NodeEndpoint> {
    if cfg.cluster.peers.is_empty() {
        return vec![NodeEndpoint {
            node_id: u64::from(cfg.cluster.node_id),
            client_addr,
            raft_addr,
        }];
    }
    cfg.cluster
        .peers
        .iter()
        .map(|p| NodeEndpoint {
            node_id: u64::from(p.node_id),
            client_addr: p.client_addr.clone(),
            raft_addr: p.raft_addr.clone(),
        })
        .collect()
}

async fn init_cluster_node(
    cfg: &AiKvConfig,
    local_addr: SocketAddr,
    db: &Arc<DataDB>,
    pubsub: &Arc<PubSubHub>,
) -> Result<Arc<ClusterNode>> {
    let client_addr = cfg
        .cluster
        .advertise_client_addr
        .clone()
        .unwrap_or_else(|| local_addr.to_string());
    let cluster = Arc::new(
        ClusterNode::start(
            &cfg.cluster,
            Arc::clone(db),
            Arc::clone(pubsub),
            client_addr.clone(),
            &cfg.cluster.raft_bind,
        )
        .await?,
    );
    let raft_addr = cfg
        .cluster
        .advertise_raft_addr
        .clone()
        .unwrap_or_else(|| cluster.raft_addr().to_string());
    let peers = build_cluster_peers(cfg, client_addr, raft_addr);
    cluster.register_peers(&peers);
    if cfg.cluster.bootstrap {
        cluster.bootstrap_members(peers).await?;
    }
    Ok(cluster)
}

#[allow(clippy::too_many_arguments)]
async fn start_cluster_server(
    cfg: AiKvConfig,
    config_file: Option<String>,
    state: Arc<AtomicU8>,
    db: Arc<DataDB>,
    io_pool: Arc<StorageWorkerPool>,
    pubsub: Arc<PubSubHub>,
    engine: Arc<CommandEngine>,
    metrics: Arc<ServerMetrics>,
    scripts: Arc<ScriptRuntime>,
    locks: Arc<LockManager>,
) -> Result<AiKvServer> {
    let (local_addr, listeners) = prepare_worker_listeners(&cfg.server, true)?;
    let consensus_threads = resolve_cluster_worker_threads(cfg.cluster.consensus_threads);
    let consensus_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(consensus_threads)
        .thread_name("aikv-raft")
        .enable_all()
        .build()?;
    let cfg_c = cfg.clone();
    let db_c = Arc::clone(&db);
    let pubsub_c = Arc::clone(&pubsub);
    let cluster = consensus_rt
        .spawn(async move { init_cluster_node(&cfg_c, local_addr, &db_c, &pubsub_c).await })
        .await
        .map_err(|e| Error::Command(format!("consensus runtime join failed: {e}")))??;
    let backend = ExecutionBackend::Cluster(Arc::new(ClusterBackend::new(
        Arc::clone(&cluster),
        Arc::clone(&io_pool),
        Arc::clone(&engine),
        locks,
        Arc::clone(&scripts),
    )));
    AiKvServer::start_with_listeners(ServerStartup {
        cfg,
        config_file,
        state,
        db,
        io_pool,
        pubsub,
        engine,
        metrics,
        scripts,
        backend,
        local_addr,
        listeners,
        cluster: Some(cluster),
        consensus_rt: Some(consensus_rt),
    })
}

fn resolve_cluster_worker_threads(configured: usize) -> usize {
    resolve_worker_threads(configured, true)
}

/// 解析 `WorkerRuntime` 监听线程数: 显式配置优先; `0` 时单机按可用核数 `2..=8`, 集群按减半规则 `1..=8`.
fn resolve_worker_threads(configured: usize, cluster_enabled: bool) -> usize {
    let cpus = std::thread::available_parallelism().map_or(2, |n| n.get());
    resolve_worker_threads_for_cpus(configured, cluster_enabled, cpus)
}

fn resolve_worker_threads_for_cpus(configured: usize, cluster_enabled: bool, cpus: usize) -> usize {
    if configured > 0 {
        return configured;
    }
    if cluster_enabled {
        // 集群 2C 容器收敛至 1 线程, 避免 Worker/Consensus/ReadyDriver 争抢 2 核.
        (cpus / 2).clamp(1, 8)
    } else {
        // 高核数机型也限制在 8 线程内.
        cpus.clamp(2, 8)
    }
}

fn prepare_worker_listeners(
    srv_cfg: &crate::common::ServerConfig,
    cluster_enabled: bool,
) -> Result<(SocketAddr, Vec<std::net::TcpListener>)> {
    let addr =
        srv_cfg.bind.to_socket_addrs()?.next().ok_or_else(|| {
            Error::Config(format!("cannot resolve bind address: {}", srv_cfg.bind))
        })?;
    if addr.port() == 0 {
        let std_listener = std::net::TcpListener::bind(addr)?;
        std_listener.set_nonblocking(true)?;
        let actual = std_listener.local_addr()?;
        return Ok((actual, vec![std_listener]));
    }
    let count = resolve_worker_threads(srv_cfg.worker_threads, cluster_enabled);
    let mut listeners = Vec::with_capacity(count);
    for _ in 0..count {
        listeners.push(bind_reuseport_listener(addr, 1024)?);
    }
    Ok((addr, listeners))
}

fn bind_reuseport_listener(addr: SocketAddr, backlog: i32) -> Result<std::net::TcpListener> {
    let domain = if addr.is_ipv4() {
        socket2::Domain::IPV4
    } else {
        socket2::Domain::IPV6
    };
    let sock = socket2::Socket::new(domain, socket2::Type::STREAM, Some(socket2::Protocol::TCP))?;
    sock.set_reuse_address(true)?;
    #[cfg(unix)]
    sock.set_reuse_port(true)?;
    sock.set_nonblocking(true)?;
    sock.bind(&addr.into())?;
    sock.listen(backlog)?;
    Ok(sock.into())
}

fn spawn_worker_runtimes(
    listeners: Vec<std::net::TcpListener>,
    dispatcher: Arc<Dispatcher>,
    shutdown_rx: watch::Receiver<bool>,
    max_clients: usize,
) -> Result<Vec<std::thread::JoinHandle<()>>> {
    let total = listeners.len().max(1);
    let per_worker_clients = (max_clients / total).max(1);
    let mut handles = Vec::with_capacity(listeners.len());
    for (idx, std_listener) in listeners.into_iter().enumerate() {
        let d = Arc::clone(&dispatcher);
        let rx = shutdown_rx.clone();
        let h = std::thread::Builder::new()
            .name(format!("aikv-worker-{idx}"))
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    error!(worker = idx, "failed to build worker runtime");
                    return;
                };
                rt.block_on(async move {
                    let sampler = (idx == 0).then(|| {
                        let d = Arc::clone(&d);
                        let mut srx = rx.clone();
                        tokio::spawn(async move {
                            d.ctx().metrics.sample_tick();
                            let mut ticker = tokio::time::interval(Duration::from_millis(200));
                            loop {
                                tokio::select! {
                                    _ = srx.changed() => break,
                                    _ = ticker.tick() => {
                                        d.ctx().metrics.sample_tick();
                                        d.ctx().runtime.refresh_peak_rss();
                                    }
                                }
                            }
                        })
                    });
                    match TcpListener::from_std(std_listener) {
                        Ok(listener) => accept_loop(listener, d, rx, per_worker_clients).await,
                        Err(err) => {
                            error!(worker = idx, error = %err, "failed to wrap TcpListener")
                        }
                    }
                    if let Some(h) = sampler {
                        let _ = h.await;
                    }
                });
            })
            .map_err(|e| Error::Io(std::io::Error::other(e)))?;
        handles.push(h);
    }
    Ok(handles)
}

async fn accept_loop(
    listener: TcpListener,
    dispatcher: Arc<Dispatcher>,
    mut shutdown_rx: watch::Receiver<bool>,
    max_clients: usize,
) {
    let conn_seq = AtomicU64::new(1);
    let permits = Arc::new(Semaphore::new(max_clients.max(1)));
    let mut conns: Vec<JoinHandle<()>> = Vec::new();

    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => break,
            accept_res = listener.accept() => {
                let Ok((stream, _peer)) = accept_res else {
                    warn!("TCP accept failed");
                    continue;
                };
                let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
                    dispatcher.ctx().metrics.record_rejected_connection();
                    drop(stream);
                    continue;
                };
                let id = conn_seq.fetch_add(1, Ordering::Relaxed);
                dispatcher.ctx().metrics.connection_opened();
                let d = Arc::clone(&dispatcher);
                let rx = shutdown_rx.clone();
                conns.retain(|h| !h.is_finished());
                conns.push(tokio::spawn(serve_connection(stream, id, d, rx, permit)));
            }
        }
    }
    for handle in conns {
        let _ = handle.await;
    }
}
