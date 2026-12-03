//! 异步网络编排服务端 (`AiKvServer`), 生命周期状态机 (`ServerState`) 与配置文件加载.

use std::net::{SocketAddr, ToSocketAddrs};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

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
use crate::server::dispatcher::Dispatcher;
use crate::storage::DataDB;

mod admin;
mod backend;
mod cluster_backend;
mod cluster_cmd;
mod coalescer;
mod connection;
mod dispatcher;
mod info;
mod locks;
mod slowlog;
mod worker;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_cluster;

use backend::{ExecutionBackend, StandaloneBackend};
use cluster_backend::ClusterBackend;
use coalescer::StandaloneCoalescer;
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

/// `AiKv` 服务端句柄.
pub struct AiKvServer {
    local_addr: SocketAddr,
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
        cfg.validate()?;
        let state = Arc::new(AtomicU8::new(ServerState::Initializing as u8));
        state.store(ServerState::Recovering as u8, Ordering::Release);

        let db = Arc::new(DataDB::open(&cfg.storage.data_dir, &cfg.storage)?);
        let io_pool = Arc::new(StorageWorkerPool::start(cfg.server.storage_worker_threads)?);
        let pubsub = Arc::new(PubSubHub::new());
        if cfg.cluster.enabled {
            return start_cluster_server(cfg, state, db, io_pool, pubsub).await;
        }
        let backend: Arc<dyn ExecutionBackend> = Arc::new(StandaloneBackend::new(
            Arc::clone(&db),
            Arc::clone(&io_pool),
            Arc::clone(&pubsub),
            cfg.storage.sync_wal,
        ));
        let (local_addr, listeners) = prepare_worker_listeners(&cfg.server)?;
        Self::start_with_listeners(
            cfg, state, db, io_pool, pubsub, backend, local_addr, listeners, None, None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn start_with_listeners(
        cfg: AiKvConfig,
        state: Arc<AtomicU8>,
        db: Arc<DataDB>,
        io_pool: Arc<StorageWorkerPool>,
        pubsub: Arc<PubSubHub>,
        backend: Arc<dyn ExecutionBackend>,
        local_addr: SocketAddr,
        listeners: Vec<std::net::TcpListener>,
        cluster: Option<Arc<ClusterNode>>,
        consensus_rt: Option<tokio::runtime::Runtime>,
    ) -> Result<Self> {
        let metrics = Arc::new(ServerMetrics::new());
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let dispatcher = build_dispatcher(
            &cfg,
            backend,
            &io_pool,
            pubsub,
            &metrics,
            shutdown_tx.clone(),
        )?;
        state.store(ServerState::Running as u8, Ordering::Release);
        info!(addr = %local_addr, workers = listeners.len(), "AiKv server listening");
        let worker_handles =
            spawn_worker_runtimes(listeners, dispatcher, shutdown_rx, cfg.server.max_clients)?;
        Ok(Self {
            local_addr,
            state,
            metrics,
            db,
            io_pool,
            cluster,
            consensus_rt,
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

fn build_dispatcher(
    cfg: &AiKvConfig,
    backend: Arc<dyn ExecutionBackend>,
    io_pool: &Arc<StorageWorkerPool>,
    pubsub: Arc<PubSubHub>,
    metrics: &Arc<ServerMetrics>,
    shutdown_tx: watch::Sender<bool>,
) -> Result<Arc<Dispatcher>> {
    let engine = Arc::new(CommandEngine::new(cfg.cluster.node_id)?);
    let scripts = Arc::new(ScriptRuntime::with_metrics(
        Arc::clone(&engine),
        &cfg.script,
        cfg.server.script_worker_threads,
        Some(Arc::clone(metrics)),
    )?);
    let locks = Arc::new(LockManager::new(cfg.server.key_lock_buckets));
    let coalescer = (!backend.is_cluster_enabled()).then(|| {
        Arc::new(StandaloneCoalescer::new(
            Arc::clone(&locks),
            Arc::clone(&engine),
            Arc::clone(&backend),
        ))
    });
    Ok(Arc::new(Dispatcher {
        config: Arc::new(cfg.clone()),
        engine,
        scripts,
        backend,
        io_pool: Arc::clone(io_pool),
        locks,
        coalescer,
        pubsub,
        metrics: Arc::clone(metrics),
        slowlog: Arc::new(SlowLog::new(
            cfg.server.slowlog_log_slower_than,
            cfg.server.slowlog_max_len,
        )),
        shutdown_tx,
    }))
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

async fn start_cluster_server(
    cfg: AiKvConfig,
    state: Arc<AtomicU8>,
    db: Arc<DataDB>,
    io_pool: Arc<StorageWorkerPool>,
    pubsub: Arc<PubSubHub>,
) -> Result<AiKvServer> {
    let (local_addr, listeners) = prepare_worker_listeners(&cfg.server)?;
    let consensus_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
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
    let backend: Arc<dyn ExecutionBackend> = Arc::new(ClusterBackend::new(
        Arc::clone(&cluster),
        Arc::clone(&io_pool),
    ));
    AiKvServer::start_with_listeners(
        cfg,
        state,
        db,
        io_pool,
        pubsub,
        backend,
        local_addr,
        listeners,
        Some(cluster),
        Some(consensus_rt),
    )
}

fn resolve_worker_threads(configured: usize) -> usize {
    if configured > 0 {
        configured
    } else {
        std::thread::available_parallelism()
            .map_or(2, |n| n.get())
            .clamp(2, 8)
    }
}

fn prepare_worker_listeners(
    srv_cfg: &crate::common::ServerConfig,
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
    let count = resolve_worker_threads(srv_cfg.worker_threads);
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
                    match TcpListener::from_std(std_listener) {
                        Ok(listener) => accept_loop(listener, d, rx, per_worker_clients).await,
                        Err(err) => {
                            error!(worker = idx, error = %err, "failed to wrap TcpListener")
                        }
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
                    drop(stream);
                    continue;
                };
                let id = conn_seq.fetch_add(1, Ordering::Relaxed);
                dispatcher.metrics.connection_opened();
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
