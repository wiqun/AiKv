//! 同步 `Ready`-Loop 批驱动 MultiRaft 引擎 (`ADR-0027`, `T28`).
//!
//! 单条固定 OS 线程 (`aikv-ready-driver`) 批量驱动本节点全部 `MetaRaft` + `DataGroup`:
//! 1. 事件驱动零额外休眠唤醒 (`c=1` 立即推进, `c=50` 单轮自然聚批);
//! 2. 每轮 `Ready` 先将全部组出站消息按 peer 打包为单帧 `MultiRaftBatch` **异步发出**;
//! 3. 并行对节点级 `NodeSharedWal` 执行 **1 次** `write_all` + 至多 **1 次** `fdatasync`
//!    (`META_GROUP_ID` 与屏障无条件强制同步, Raft §10.2.1);
//! 4. 零 per-group `tokio` 任务, 零 `stream_append` 双通道包装, 端到端 3 跳.

use std::collections::{BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::RwLock as SyncRwLock;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, oneshot};

use crate::cluster::consensus::{GroupMetrics, ProposeError, ReadError};
use crate::cluster::durable_barrier::DurableApplyBarrier;
use crate::cluster::migration::SlotOwnerFence;
use crate::cluster::raft_core::{ConfChangeCmd, CoreRole, RaftCore, RaftWireMsg};
use crate::cluster::ready_net::ReadyNetDispatcher;
use crate::cluster::route::{RouteSnapshot, RouteStore};
use crate::cluster::rpc::RpcClientPool;
use crate::cluster::shared_wal::{NodeSharedWal, WalEntry};
use crate::cluster::snapshot_ready::ReadySnapshotMeta;
use crate::cluster::snapshot_transfer::SnapshotReceiver;
use crate::cluster::types::{GroupId, GroupRole, NodeEndpoint, NodeId, RaftPayload, RaftResponse};
use crate::common::{ClusterConfig, Error, Result};
use crate::storage::DataDB;

pub(super) const TICK_INTERVAL: Duration = Duration::from_millis(20);
pub(crate) const META_SM_KEY: &[u8] = b"meta:0:ready_state";
use crate::cluster::raft_core::monotonic_now_ns;

#[derive(Serialize, Deserialize)]
pub(super) struct ReadyMetaState {
    pub(super) last_applied_index: u64,
    pub(super) last_applied_term: u64,
    pub(super) voters: BTreeSet<NodeId>,
    pub(super) learners: BTreeSet<NodeId>,
    pub(super) snapshot: RouteSnapshot,
}

#[derive(Serialize, Deserialize)]
pub(super) struct ReadyDataMeta {
    pub(super) last_applied_index: u64,
    pub(super) last_applied_term: u64,
    pub(super) voters: BTreeSet<NodeId>,
    pub(super) learners: BTreeSet<NodeId>,
}

pub(crate) fn ready_data_meta_key(gid: GroupId) -> Vec<u8> {
    let mut k = Vec::with_capacity(24);
    k.extend_from_slice(b"data:");
    k.extend_from_slice(&gid.to_be_bytes());
    k.extend_from_slice(b":rmeta");
    k
}

/// `ReadyDriver` 启动依赖集合.
pub(crate) struct ReadyDriverDeps {
    pub(crate) data_db: Arc<DataDB>,
    pub(crate) wal: Arc<NodeSharedWal>,
    pub(crate) route_store: RouteStore,
    pub(crate) slot_fence: Arc<SlotOwnerFence>,
    pub(crate) rpc_pool: Arc<RpcClientPool>,
    pub(crate) snap_dir: PathBuf,
    pub(crate) snap_receiver: Arc<SnapshotReceiver>,
    pub(crate) net: ReadyNetDispatcher,
    pub(crate) barrier: Option<DurableApplyBarrier>,
    pub(crate) runtime_handle: tokio::runtime::Handle,
}

pub(super) enum DriverCmd {
    AddGroup {
        group_id: GroupId,
        metrics: Arc<SyncRwLock<GroupMetrics>>,
        fast_state: Arc<AtomicU64>,
        lease_until_ns: Arc<AtomicU64>,
        notify: Arc<Notify>,
        done: oneshot::Sender<Result<()>>,
    },
    RemoveGroup {
        group_id: GroupId,
        done: oneshot::Sender<()>,
    },
    InitGroup {
        group_id: GroupId,
        voters: BTreeSet<NodeId>,
        learners: BTreeSet<NodeId>,
        done: oneshot::Sender<Result<()>>,
    },
    Propose {
        group_id: GroupId,
        payload: RaftPayload,
        done: oneshot::Sender<std::result::Result<RaftResponse, ProposeError>>,
    },
    ConfChange {
        group_id: GroupId,
        cmd: ConfChangeCmd,
        done: oneshot::Sender<Result<()>>,
    },
    LinearRead {
        group_id: GroupId,
        done: oneshot::Sender<std::result::Result<(), ReadError>>,
    },
    TransferLeader {
        group_id: GroupId,
        target: NodeId,
        done: oneshot::Sender<Result<()>>,
    },
    InboundBatch(Vec<RaftWireMsg>),
    TriggerHeartbeat(GroupId),
    TriggerSnapshot {
        group_id: GroupId,
        done: oneshot::Sender<Result<()>>,
    },
    SnapshotSent {
        group_id: GroupId,
        target: NodeId,
        term: u64,
        last_index: u64,
        success: bool,
    },
    InstallCommittedSnapshot {
        meta: ReadySnapshotMeta,
        route: Option<RouteSnapshot>,
        done: oneshot::Sender<Result<()>>,
    },
    HeavyApplyDone {
        group_id: GroupId,
        applied_index: u64,
        applied_term: u64,
        err: Option<String>,
    },
    Shutdown,
}

const SPIN_BEFORE_PARK: Duration = Duration::from_micros(500);
const PURE_SPIN_ITERS: u32 = 128;
const METRICS_REFRESH_INTERVAL: Duration = Duration::from_millis(100);

#[inline]
pub(super) fn pack_fast_state(role: GroupRole, leader: Option<NodeId>, term_applied: bool) -> u64 {
    let r = match role {
        GroupRole::Initializing => 0u64,
        GroupRole::Follower => 1u64,
        GroupRole::Candidate => 2u64,
        GroupRole::Leader => 3u64,
        GroupRole::Snapshotting => 4u64,
        GroupRole::Stopped => 5u64,
    };
    let ta = u64::from(term_applied) << 3;
    let l = leader.unwrap_or(0) << 4;
    r | ta | l
}

#[inline]
fn unpack_fast_state(v: u64) -> (GroupRole, Option<NodeId>, bool) {
    let role = match v & 0b111 {
        0 => GroupRole::Initializing,
        1 => GroupRole::Follower,
        2 => GroupRole::Candidate,
        3 => GroupRole::Leader,
        4 => GroupRole::Snapshotting,
        _ => GroupRole::Stopped,
    };
    let ta = (v & 0b1000) != 0;
    let l_raw = v >> 4;
    (role, (l_raw != 0).then_some(l_raw), ta)
}

pub(super) struct DriverQueue {
    cmds: Mutex<VecDeque<DriverCmd>>,
    cv: Condvar,
    has_work: AtomicBool,
}

impl DriverQueue {
    fn new() -> Self {
        Self {
            cmds: Mutex::new(VecDeque::new()),
            cv: Condvar::new(),
            has_work: AtomicBool::new(false),
        }
    }

    fn push(&self, cmd: DriverCmd) {
        let mut q = self.cmds.lock().unwrap_or_else(|e| e.into_inner());
        q.push_back(cmd);
        let was_empty = q.len() == 1;
        if was_empty {
            self.has_work.store(true, Ordering::Release);
            drop(q);
            self.cv.notify_one();
        }
    }

    pub(super) fn drain_or_wait(&self, deadline: Instant, out: &mut Vec<DriverCmd>) {
        // 先执行纯自旋 (零 clock_gettime 系统调用), 仍空再做有界短自旋 (500us, 低频采样时钟),
        // 完整覆盖 c=1 跨核/loopback RTT (避免 futex 睡眠导致延迟翻倍), 同时每 4096 次让出 CPU
        // 给 2C 节点上的同组 Raft/Worker 线程, 消除满载纯自旋抢占并保持低频 clock_gettime 采样.
        if !self.has_work.load(Ordering::Acquire) {
            let mut woke = false;
            for _ in 0..PURE_SPIN_ITERS {
                if self.has_work.load(Ordering::Acquire) {
                    woke = true;
                    break;
                }
                std::hint::spin_loop();
            }
            if !woke {
                let spin_until = Instant::now() + SPIN_BEFORE_PARK;
                let mut iters = 0u32;
                while !self.has_work.load(Ordering::Acquire) {
                    std::hint::spin_loop();
                    iters = iters.wrapping_add(1);
                    if iters & 1023 == 0 {
                        if iters & 4095 == 0 {
                            std::thread::yield_now();
                        }
                        let now = Instant::now();
                        if now >= deadline || now >= spin_until {
                            break;
                        }
                    }
                }
            }
        }
        let mut q = self.cmds.lock().unwrap_or_else(|e| e.into_inner());
        while q.is_empty() {
            self.has_work.store(false, Ordering::Release);
            let now = Instant::now();
            if now >= deadline {
                return;
            }
            let (g, _) = self
                .cv
                .wait_timeout(q, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            q = g;
        }
        out.extend(q.drain(..));
        self.has_work.store(false, Ordering::Release);
    }
}

pub(super) struct ManagedGroup {
    #[allow(dead_code)]
    group_id: GroupId,
    core: RaftCore,
    metrics: Arc<SyncRwLock<GroupMetrics>>,
    fast_state: Arc<AtomicU64>,
    /// T34: 单调时钟租约截止纳秒 (0 = 无效), 供 WorkerRuntime 15ns 无锁 LeaseRead 直通.
    lease_until_ns: Arc<AtomicU64>,
    last_metrics_key: u64,
    last_term_key: (u64, bool, usize, usize),
    last_metrics_at: Instant,
    notify: Arc<Notify>,
    pending_writes: Vec<(
        u64,
        oneshot::Sender<std::result::Result<RaftResponse, ProposeError>>,
    )>,
    pending_conf: Vec<(u64, oneshot::Sender<Result<()>>)>,
    pending_reads: FxHashMap<u64, oneshot::Sender<std::result::Result<(), ReadError>>>,
    meta_snapshot: Option<RouteSnapshot>,
    /// 当前组正在异步执行迁槽重操作 (`InstallSlotRange` / `PurgeMigratedSlot`) 时仅暂停本组后续 apply.
    heavy_op_inflight: bool,
    pending_apply_queue: VecDeque<WalEntry>,
    /// 避免同一组重复并发触发全量快照导出与裁剪.
    snapshot_build_inflight: bool,
}

impl ManagedGroup {
    /// T35: 轻量无锁刷新租约截止时间 (心跳 `AppendResp` 产生空 `ReadyBatch` 时也必须调用).
    #[inline]
    pub(super) fn refresh_lease(&self) {
        let lease_until = if self.heavy_op_inflight {
            0
        } else {
            self.core.lease_valid_until_ns()
        };
        self.lease_until_ns.store(lease_until, Ordering::Release);
    }

    pub(super) fn refresh_metrics(&mut self, node_id: NodeId) {
        let role = match self.core.role() {
            CoreRole::Leader => GroupRole::Leader,
            CoreRole::PreCandidate | CoreRole::Candidate => GroupRole::Candidate,
            CoreRole::Follower => GroupRole::Follower,
        };
        let leader = self.core.current_leader();
        let term = self.core.term();
        let vote_committed = self.core.vote_committed();
        let term_applied = vote_committed && self.core.applied_term() == term;
        let fast = pack_fast_state(role, leader, term_applied);
        self.fast_state.store(fast, Ordering::Release);
        self.refresh_lease();

        let term_key = (
            term,
            vote_committed,
            self.core.voters().len(),
            self.core.learners().len(),
        );
        let now = Instant::now();
        // T33: 控制面状态不变且未过刷新周期时跳过 BTreeSet clone / FxHashMap 分配 / RwLock::write / notify.
        if fast == self.last_metrics_key
            && term_key == self.last_term_key
            && now.duration_since(self.last_metrics_at) < METRICS_REFRESH_INTERVAL
        {
            return;
        }
        self.last_metrics_key = fast;
        self.last_term_key = term_key;
        self.last_metrics_at = now;
        let next = GroupMetrics {
            node_id,
            role,
            current_leader: leader,
            current_term: term,
            vote_committed,
            last_applied_index: (self.core.applied_index() > 0)
                .then_some(self.core.applied_index()),
            last_applied_term: (self.core.applied_term() > 0).then_some(self.core.applied_term()),
            last_log_index: (self.core.last_log_index() > 0).then_some(self.core.last_log_index()),
            voters: self.core.voters().clone(),
            learners: self.core.learners().clone(),
            replication: (role == GroupRole::Leader).then(|| self.core.replication_map()),
        };
        *self.metrics.write() = next;
        self.notify.notify_waiters();
    }
}

/// 单个共识组在 `ReadyDriver` 上的轻量零开销句柄 (`GroupHandle`).
#[derive(Clone)]
pub(crate) struct ReadyGroupHandle {
    group_id: GroupId,
    queue: Arc<DriverQueue>,
    metrics: Arc<SyncRwLock<GroupMetrics>>,
    fast_state: Arc<AtomicU64>,
    lease_until_ns: Arc<AtomicU64>,
    notify: Arc<Notify>,
}

impl ReadyGroupHandle {
    #[inline]
    pub(crate) fn role(&self) -> GroupRole {
        unpack_fast_state(self.fast_state.load(Ordering::Acquire)).0
    }

    #[inline]
    pub(crate) fn is_leader(&self) -> bool {
        (self.fast_state.load(Ordering::Acquire) & 0b111) == 3
    }

    #[inline]
    pub(crate) fn current_leader(&self) -> Option<NodeId> {
        unpack_fast_state(self.fast_state.load(Ordering::Acquire)).1
    }

    #[inline]
    pub(crate) fn leader_term_applied(&self) -> (GroupRole, Option<NodeId>, bool) {
        unpack_fast_state(self.fast_state.load(Ordering::Acquire))
    }

    pub(crate) fn metrics_snapshot(&self) -> GroupMetrics {
        self.metrics.read().clone()
    }

    pub(crate) fn is_initialized(&self) -> bool {
        let m = self.metrics.read();
        !m.voters.is_empty() || m.last_log_index.is_some() || m.current_term > 0
    }

    pub(crate) async fn init_membership(
        &self,
        voters: BTreeSet<NodeId>,
        learners: BTreeSet<NodeId>,
    ) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.queue.push(DriverCmd::InitGroup {
            group_id: self.group_id,
            voters,
            learners,
            done: tx,
        });
        rx.await
            .map_err(|_| Error::Cluster("ready driver closed".into()))?
    }

    pub(crate) async fn propose(
        &self,
        payload: RaftPayload,
    ) -> std::result::Result<RaftResponse, ProposeError> {
        let (tx, rx) = oneshot::channel();
        self.queue.push(DriverCmd::Propose {
            group_id: self.group_id,
            payload,
            done: tx,
        });
        rx.await
            .map_err(|_| ProposeError::Other("ready driver closed".into()))?
    }

    pub(crate) async fn read_linearizable(
        &self,
        timeout: Duration,
    ) -> std::result::Result<(), ReadError> {
        // T34: 租约有效期内 15ns 无锁直通, 零 oneshot / 零 DriverQueue Mutex / 零 tokio::time::timeout.
        if monotonic_now_ns() < self.lease_until_ns.load(Ordering::Acquire) && self.is_leader() {
            return Ok(());
        }
        let (tx, rx) = oneshot::channel();
        self.queue.push(DriverCmd::LinearRead {
            group_id: self.group_id,
            done: tx,
        });
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(ReadError::Other("ready driver closed".into())),
            Err(_) => Err(ReadError::Other("linearizable read timeout".into())),
        }
    }

    pub(crate) async fn transfer_leader(&self, target: NodeId) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.queue.push(DriverCmd::TransferLeader {
            group_id: self.group_id,
            target,
            done: tx,
        });
        rx.await
            .map_err(|_| Error::Cluster("ready driver closed".into()))?
    }

    pub(crate) async fn wait_leader(&self, timeout: Duration) -> Option<NodeId> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(lid) = self.current_leader() {
                return Some(lid);
            }
            let notified = self.notify.notified();
            if let Some(lid) = self.current_leader() {
                return Some(lid);
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return self.current_leader();
            }
        }
    }

    pub(crate) async fn wait_leader_change(
        &self,
        old_leader: NodeId,
        timeout: Duration,
    ) -> Result<()> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if self.current_leader().is_some_and(|l| l != old_leader) {
                return Ok(());
            }
            let notified = self.notify.notified();
            if self.current_leader().is_some_and(|l| l != old_leader) {
                return Ok(());
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return Err(Error::TryAgain("MetaRaft leader transfer timeout".into()));
            }
        }
    }

    pub(crate) async fn conf_change(&self, cmd: ConfChangeCmd) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.queue.push(DriverCmd::ConfChange {
            group_id: self.group_id,
            cmd,
            done: tx,
        });
        rx.await
            .map_err(|_| Error::Cluster("ready driver closed".into()))?
    }

    pub(crate) fn heartbeat(&self) {
        self.queue.push(DriverCmd::TriggerHeartbeat(self.group_id));
    }

    pub(crate) async fn trigger_snapshot(&self) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.queue.push(DriverCmd::TriggerSnapshot {
            group_id: self.group_id,
            done: tx,
        });
        rx.await
            .map_err(|_| Error::Cluster("ready driver closed".into()))?
    }
}

/// 节点级多分片同步 `Ready`-Loop MultiRaft 引擎实例 (`2..=4` 分片线程并行驱动全部组).
pub(crate) struct ReadyDriver {
    node_id: NodeId,
    queues: Vec<Arc<DriverQueue>>,
    wal: Arc<NodeSharedWal>,
    net: ReadyNetDispatcher,
    handles: SyncRwLock<FxHashMap<GroupId, ReadyGroupHandle>>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

impl ReadyDriver {
    pub(crate) fn start(cfg: &ClusterConfig, deps: ReadyDriverDeps) -> Result<Self> {
        let node_id = u64::from(cfg.node_id);
        let shard_count = if cfg.consensus_threads > 0 {
            cfg.consensus_threads.clamp(1, 4)
        } else {
            // T33: 2C 容器默认 1 条 ReadyDriver 线程消除 WalState 锁竞争与抢核, 4C+ 使用 2 分片.
            (std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(2)
                / 2)
            .clamp(1, 2)
        };
        let heartbeat_ticks = (cfg.heartbeat_interval_ms / 20).max(1) as u32;
        let election_min_ticks =
            (cfg.election_timeout_min_ms / 20).max(u64::from(heartbeat_ticks) + 2) as u32;
        let election_max_ticks =
            (cfg.election_timeout_max_ms / 20).max(u64::from(election_min_ticks) + 4) as u32;
        let snapshot_logs_threshold = cfg.snapshot_logs_threshold.max(64);
        let wal = Arc::clone(&deps.wal);
        let net = deps.net.clone();

        let mut queues = Vec::with_capacity(shard_count);
        let mut workers = Vec::with_capacity(shard_count);
        for shard in 0..shard_count {
            let queue = Arc::new(DriverQueue::new());
            let q_c = Arc::clone(&queue);
            let wal_c = Arc::clone(&deps.wal);
            let db_c = Arc::clone(&deps.data_db);
            let rs_c = deps.route_store.clone();
            let sf_c = Arc::clone(&deps.slot_fence);
            let rpc_c = Arc::clone(&deps.rpc_pool);
            let sd_c = deps.snap_dir.clone();
            let sr_c = Arc::clone(&deps.snap_receiver);
            let net_c = deps.net.clone();
            let bar_c = deps.barrier.clone();
            let rt_c = deps.runtime_handle.clone();
            let worker = std::thread::Builder::new()
                .name(format!("aikv-ready-d{shard}"))
                .spawn(move || {
                    let mut runner = DriverRunner {
                        node_id,
                        heartbeat_ticks,
                        election_min_ticks,
                        election_max_ticks,
                        snapshot_logs_threshold,
                        queue: q_c,
                        wal: wal_c,
                        data_db: db_c,
                        route_store: rs_c,
                        slot_fence: sf_c,
                        rpc_pool: rpc_c,
                        snap_dir: sd_c,
                        snap_receiver: sr_c,
                        net: net_c,
                        barrier: bar_c,
                        runtime_handle: rt_c,
                        groups: FxHashMap::default(),
                    };
                    runner.run();
                })
                .map_err(|e| Error::Cluster(e.to_string()))?;
            queues.push(queue);
            workers.push(worker);
        }

        Ok(Self {
            node_id,
            queues,
            wal,
            net,
            handles: SyncRwLock::new(FxHashMap::default()),
            workers: Mutex::new(workers),
        })
    }

    /// 写入 `DataDB` 前快速预检任期与存在性, 防止过期快照污染本地状态机.
    pub(crate) fn snapshot_precheck(&self, gid: GroupId, leader_term: u64) -> Result<()> {
        let Some(handle) = self.handles.read().get(&gid).cloned() else {
            return Err(Error::Cluster(format!("group {gid} missing")));
        };
        let cur_term = handle.metrics.read().current_term;
        if leader_term < cur_term {
            return Err(Error::Cluster(format!(
                "stale snapshot term {leader_term} < {cur_term}"
            )));
        }
        Ok(())
    }

    /// 供 `rpc_router.rs` 在 `DataDB` 快照安装完成后同步提交 WAL 裁剪与 `HardState` 强刷.
    pub(crate) async fn install_committed_snapshot(
        &self,
        meta: ReadySnapshotMeta,
        route: Option<RouteSnapshot>,
    ) -> Result<()> {
        let gid = meta.group_id;
        let (tx, rx) = oneshot::channel();
        self.queue_for(gid)
            .push(DriverCmd::InstallCommittedSnapshot {
                meta,
                route,
                done: tx,
            });
        rx.await
            .map_err(|_| Error::Cluster("ready driver closed".into()))?
    }

    #[inline]
    fn queue_for(&self, gid: GroupId) -> &Arc<DriverQueue> {
        &self.queues[(gid as usize) % self.queues.len()]
    }

    pub(crate) async fn add_group(&self, gid: GroupId) -> Result<ReadyGroupHandle> {
        if let Some(h) = self.handles.read().get(&gid).cloned() {
            return Ok(h);
        }
        let metrics = Arc::new(SyncRwLock::new(GroupMetrics {
            node_id: self.node_id,
            role: GroupRole::Follower,
            current_leader: None,
            current_term: 0,
            vote_committed: false,
            last_applied_index: None,
            last_applied_term: None,
            last_log_index: None,
            voters: BTreeSet::new(),
            learners: BTreeSet::new(),
            replication: None,
        }));
        let fast_state = Arc::new(AtomicU64::new(pack_fast_state(
            GroupRole::Follower,
            None,
            false,
        )));
        let lease_until_ns = Arc::new(AtomicU64::new(0));
        let notify = Arc::new(Notify::new());
        let (tx, rx) = oneshot::channel();
        let queue = Arc::clone(self.queue_for(gid));
        queue.push(DriverCmd::AddGroup {
            group_id: gid,
            metrics: Arc::clone(&metrics),
            fast_state: Arc::clone(&fast_state),
            lease_until_ns: Arc::clone(&lease_until_ns),
            notify: Arc::clone(&notify),
            done: tx,
        });
        rx.await
            .map_err(|_| Error::Cluster("ready driver closed".into()))??;
        let handle = ReadyGroupHandle {
            group_id: gid,
            queue,
            metrics,
            fast_state,
            lease_until_ns,
            notify,
        };
        self.handles.write().insert(gid, handle.clone());
        Ok(handle)
    }

    pub(crate) async fn remove_group(&self, gid: GroupId) {
        self.handles.write().remove(&gid);
        let (tx, rx) = oneshot::channel();
        self.queue_for(gid).push(DriverCmd::RemoveGroup {
            group_id: gid,
            done: tx,
        });
        let _ = rx.await;
    }

    /// 供 `RpcRouter` 接收到 `MultiRaftBatch` 后按 `group_id` 分片零阻塞投递至对应 `ReadyDriver` 收件箱.
    pub(crate) fn deliver_inbound(&self, msgs: Vec<RaftWireMsg>) {
        if msgs.is_empty() {
            return;
        }
        let n = self.queues.len();
        if n == 1 {
            self.queues[0].push(DriverCmd::InboundBatch(msgs));
            return;
        }
        let first_s = (msgs[0].group_id as usize) % n;
        if msgs.iter().all(|m| (m.group_id as usize) % n == first_s) {
            self.queues[first_s].push(DriverCmd::InboundBatch(msgs));
            return;
        }
        let mut buckets: Vec<Vec<RaftWireMsg>> = (0..n).map(|_| Vec::new()).collect();
        for m in msgs {
            let s = (m.group_id as usize) % n;
            buckets[s].push(m);
        }
        for (s, b) in buckets.into_iter().enumerate() {
            if !b.is_empty() {
                self.queues[s].push(DriverCmd::InboundBatch(b));
            }
        }
    }

    pub(crate) fn net_stats(&self) -> (u64, u64) {
        self.net.stats()
    }

    pub(crate) fn wal(&self) -> &Arc<NodeSharedWal> {
        &self.wal
    }

    pub(crate) fn shutdown(&self) {
        for q in &self.queues {
            q.push(DriverCmd::Shutdown);
        }
        let workers = std::mem::take(&mut *self.workers.lock().unwrap_or_else(|e| e.into_inner()));
        for h in workers {
            let _ = h.join();
        }
        self.net.shutdown();
        let _ = self.wal.flush();
    }
}

pub(crate) fn meta_voters_learners(
    peers: &[NodeEndpoint],
    meta_voter_cap: u16,
) -> (BTreeSet<NodeId>, BTreeSet<NodeId>) {
    let mut ids: Vec<NodeId> = peers.iter().map(|p| p.node_id).collect();
    ids.sort_unstable();
    ids.dedup();
    let cap = usize::from(meta_voter_cap).clamp(1, ids.len().max(1));
    let voters: BTreeSet<NodeId> = ids.iter().copied().take(cap).collect();
    let learners: BTreeSet<NodeId> = ids.iter().copied().skip(cap).collect();
    (voters, learners)
}

#[path = "ready_apply.rs"]
mod apply;
#[path = "ready_snap.rs"]
pub(super) mod snap;
use apply::DriverRunner;
pub(crate) use snap::persist_ready_snapshot_to_db;
