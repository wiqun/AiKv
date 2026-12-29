//! 纯同步无 `unsafe` 无异步运行时依赖的 Raft 状态机内核 (`RaftCore`).
//!
//! 为 TiKV / Dragonboat 范式的同步 `Ready`-Loop 批驱动 MultiRaft (`ADR-0027`) 设计:
//! - 支持 `PreVote`, 租约保护防扰动选主, 快速冲突回退 (`conflict_index`/`conflict_term`),
//!   Leader 并行发网与落盘 (Raft §10.2.1), `LeaseRead` 优先 + `ReadIndex` 回退,
//!   单步成员变更 (`AddLearner`/`AddVoter`/`RemoveVoter`/`RemoveNode`), `TransferLeader` (`TimeoutNow`),
//!   快照位点追平与同名空盘节点 (`conflict_index == 0`) 自动回退恢复 (`T25`).

use std::collections::{BTreeMap, BTreeSet};

use bytes::Bytes;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};

use crate::cluster::shared_wal::WalEntry;
use crate::cluster::shared_wal_io::{WalHardState, WalRecordKind};
use crate::cluster::types::{GroupId, NodeId};

/// 单步成员变更命令 (编码于 `WalRecordKind::EntryConfChange` payload).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum ConfChangeCmd {
    SetMembership {
        voters: BTreeSet<NodeId>,
        learners: BTreeSet<NodeId>,
    },
    AddLearner {
        node_id: NodeId,
    },
    AddVoter {
        node_id: NodeId,
    },
    RemoveVoter {
        node_id: NodeId,
    },
    RemoveNode {
        node_id: NodeId,
    },
}

/// 跨节点单帧 `MultiRaftBatch` 内的轻量共识消息.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct WireEntry {
    pub(crate) kind: u8,
    pub(crate) index: u64,
    pub(crate) term: u64,
    pub(crate) leader_node: NodeId,
    pub(crate) payload: Bytes,
}

impl From<&WalEntry> for WireEntry {
    fn from(e: &WalEntry) -> Self {
        Self {
            kind: e.kind as u8,
            index: e.index,
            term: e.term,
            leader_node: e.leader_node,
            payload: e.payload.clone(),
        }
    }
}

impl WireEntry {
    pub(crate) fn to_wal_entry(&self) -> Option<WalEntry> {
        Some(WalEntry {
            kind: WalRecordKind::from_u8(self.kind)?,
            index: self.index,
            term: self.term,
            leader_node: self.leader_node,
            payload: self.payload.clone(),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum RaftMsgPayload {
    PreVoteReq {
        last_log_index: u64,
        last_log_term: u64,
    },
    PreVoteResp {
        granted: bool,
    },
    VoteReq {
        last_log_index: u64,
        last_log_term: u64,
        is_transfer: bool,
    },
    VoteResp {
        granted: bool,
    },
    AppendEntries {
        prev_log_index: u64,
        prev_log_term: u64,
        entries: Vec<WireEntry>,
        leader_commit: u64,
        /// 非 0 时携带 `ReadIndex` 心跳上下文, 对端回包原样带回.
        read_ctx: u64,
    },
    AppendResp {
        success: bool,
        match_index: u64,
        conflict_index: u64,
        conflict_term: u64,
        read_ctx: u64,
    },
    TimeoutNow,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RaftWireMsg {
    pub(crate) group_id: GroupId,
    pub(crate) from: NodeId,
    pub(crate) to: NodeId,
    pub(crate) term: u64,
    pub(crate) payload: RaftMsgPayload,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CoreRole {
    Follower,
    PreCandidate,
    Candidate,
    Leader,
}

#[derive(Debug, Clone)]
pub(crate) struct CoreConfig {
    pub(crate) group_id: GroupId,
    pub(crate) node_id: NodeId,
    pub(crate) heartbeat_ticks: u32,
    pub(crate) election_min_ticks: u32,
    pub(crate) election_max_ticks: u32,
    /// `LeaseRead` 有效窗口 (tick 数), 通常取 `election_min_ticks / 2`.
    pub(crate) lease_ticks: u32,
}

pub(crate) use handlers::{LEASE_SEND_CTX_BIT, monotonic_now_ns};

#[derive(Debug, Clone)]
struct PeerProgress {
    match_index: u64,
    next_index: u64,
    /// 最近一次已确认心跳/追加的**发包时刻**单调纳秒 (锚定 t0, 消除网络/停顿延迟虚增租约).
    last_ack_send_ns: u64,
    snapshot_inflight: bool,
    /// 收到冲突回退后进入 `StateProbe`: 同一批在途过期 `false` 应答不得反复触发 `wal_reader` 重发风暴.
    probing: bool,
    probe_tick: u64,
}

struct PendingRead {
    read_index: u64,
    send_ns: u64,
    acks: BTreeSet<NodeId>,
}

/// 每轮 `Ready` 产出给 `ReadyDriver` 执行的纯输出 (可并行发网与刷盘).
#[derive(Default)]
pub(crate) struct ReadyBatch {
    pub(crate) outbound_msgs: Vec<RaftWireMsg>,
    pub(crate) wal_entries: Vec<WalEntry>,
    pub(crate) wal_truncate_after: Option<u64>,
    pub(crate) hard_state_to_save: Option<(WalHardState, bool)>,
    pub(crate) committed_entries: Vec<WalEntry>,
    pub(crate) ready_reads: Vec<u64>,
    pub(crate) need_send_snapshot_to: Vec<NodeId>,
    /// 本轮 `propose` 聚合完毕后统一触发一次 `broadcast_append` (消除单轮 O(N^2) 重复发送).
    pub(crate) need_broadcast: bool,
}

impl ReadyBatch {
    pub(crate) fn is_empty(&self) -> bool {
        self.outbound_msgs.is_empty()
            && self.wal_entries.is_empty()
            && self.wal_truncate_after.is_none()
            && self.hard_state_to_save.is_none()
            && self.committed_entries.is_empty()
            && self.ready_reads.is_empty()
            && self.need_send_snapshot_to.is_empty()
            && !self.need_broadcast
    }
}

/// 单共识组纯同步状态机.
pub(crate) struct RaftCore {
    cfg: CoreConfig,
    role: CoreRole,
    term: u64,
    voted_for: NodeId,
    vote_committed: bool,
    current_leader: Option<NodeId>,
    voters: BTreeSet<NodeId>,
    learners: BTreeSet<NodeId>,
    committed_index: u64,
    committed_term: u64,
    /// 本轮已推入 `ReadyBatch::committed_entries` 的最高索引, 防止单轮多次 commit 触发 O(N^2) 重复应用与内存爆炸.
    emitted_index: u64,
    applied_index: u64,
    applied_term: u64,
    purged_index: u64,
    purged_term: u64,
    wal_durable_index: u64,
    /// 最近日志内存环 (用于热路径零磁盘回读).
    mem_log: BTreeMap<u64, WalEntry>,
    last_log_index: u64,
    last_log_term: u64,
    progress: FxHashMap<NodeId, PeerProgress>,
    votes_received: BTreeSet<NodeId>,
    pre_votes_received: BTreeSet<NodeId>,
    tick_now: u64,
    election_elapsed: u32,
    election_timeout: u32,
    heartbeat_elapsed: u32,
    leader_contact_tick: u64,
    next_read_ctx: u64,
    pending_reads: BTreeMap<u64, PendingRead>,
    hard_state_dirty: bool,
    /// `vote` / `term` / `snapshot` 变更置位, 触发强制 `sync_data`; 纯 `committed_index` 推进不强刷.
    vote_dirty: bool,
    rng_state: u64,
    /// 上一次 leader 任期 entry 索引 (Raft §5.4.2 commit 与 LeaseRead 判定).
    leader_term_start_index: u64,
    /// 首次引导成为 Leader 时将初始成员集合写入日志, 使所有从节点与空盘重入节点自动收敛.
    needs_init_membership_entry: bool,
}

impl RaftCore {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        cfg: CoreConfig,
        hs: WalHardState,
        purged_index: u64,
        purged_term: u64,
        last_log_index: u64,
        last_log_term: u64,
        voters: BTreeSet<NodeId>,
        learners: BTreeSet<NodeId>,
    ) -> Self {
        let seed = cfg
            .node_id
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .wrapping_add(cfg.group_id.wrapping_mul(0xBF58_476D_1CE4_E5B9))
            ^ 0x94D0_49BB_1331_11EB;
        let mut core = Self {
            cfg,
            role: CoreRole::Follower,
            term: hs.vote_term,
            voted_for: hs.vote_node,
            vote_committed: hs.vote_committed,
            // 重启后本节点一律以 Follower 身份且未知 Leader 启动, 严禁沿用旧 vote_node 导致自指向 "forward to leader <self>".
            current_leader: None,
            voters,
            learners,
            committed_index: hs.committed_index.max(purged_index),
            committed_term: hs.committed_term.max(purged_term),
            emitted_index: purged_index,
            applied_index: purged_index,
            applied_term: purged_term,
            purged_index,
            purged_term,
            wal_durable_index: last_log_index,
            mem_log: BTreeMap::new(),
            last_log_index,
            last_log_term,
            progress: FxHashMap::default(),
            votes_received: BTreeSet::new(),
            pre_votes_received: BTreeSet::new(),
            tick_now: 1,
            election_elapsed: 0,
            election_timeout: 10,
            heartbeat_elapsed: 0,
            leader_contact_tick: 0,
            next_read_ctx: 1,
            pending_reads: BTreeMap::new(),
            hard_state_dirty: false,
            vote_dirty: false,
            rng_state: seed.max(1),
            leader_term_start_index: 0,
            needs_init_membership_entry: false,
        };
        core.reset_election_timeout();
        core
    }

    pub(crate) fn role(&self) -> CoreRole {
        self.role
    }
    pub(crate) fn term(&self) -> u64 {
        self.term
    }
    pub(crate) fn current_leader(&self) -> Option<NodeId> {
        self.current_leader
    }
    #[allow(dead_code)]
    pub(crate) fn committed_index(&self) -> u64 {
        self.committed_index
    }
    pub(crate) fn applied_index(&self) -> u64 {
        self.applied_index
    }
    pub(crate) fn applied_term(&self) -> u64 {
        self.applied_term
    }
    pub(crate) fn last_log_index(&self) -> u64 {
        self.last_log_index
    }
    #[allow(dead_code)]
    pub(crate) fn last_log_term(&self) -> u64 {
        self.last_log_term
    }
    pub(crate) fn purged_index(&self) -> u64 {
        self.purged_index
    }
    #[allow(dead_code)]
    pub(crate) fn purged_term(&self) -> u64 {
        self.purged_term
    }
    pub(crate) fn vote_committed(&self) -> bool {
        self.vote_committed
    }
    pub(crate) fn voters(&self) -> &BTreeSet<NodeId> {
        &self.voters
    }
    pub(crate) fn learners(&self) -> &BTreeSet<NodeId> {
        &self.learners
    }
    pub(crate) fn replication_map(&self) -> FxHashMap<NodeId, Option<u64>> {
        self.progress
            .iter()
            .map(|(&id, p)| (id, Some(p.match_index)))
            .collect()
    }

    #[allow(dead_code)]
    pub(crate) fn is_initialized(&self) -> bool {
        !self.voters.is_empty() || self.last_log_index > 0 || self.term > 0
    }

    #[allow(dead_code)]
    pub(crate) fn term_applied(&self) -> bool {
        self.role == CoreRole::Leader
            && self.vote_committed
            && self.leader_term_start_index > 0
            && self.applied_index >= self.leader_term_start_index
    }

    /// 供重放/初始化装填初始成员集合.
    pub(crate) fn set_membership(&mut self, voters: BTreeSet<NodeId>, learners: BTreeSet<NodeId>) {
        self.voters = voters;
        self.learners = learners;
        if self.role == CoreRole::Leader {
            self.sync_progress_peers();
        }
    }

    /// 供初始引导调用: 设置初始成员并在成为 Leader 时自动追加 `SetMembership` 日志广播给全部从节点.
    pub(crate) fn bootstrap_membership(
        &mut self,
        voters: BTreeSet<NodeId>,
        learners: BTreeSet<NodeId>,
    ) {
        self.voters = voters;
        self.learners = learners;
        self.needs_init_membership_entry = true;
        self.reset_election_timeout();
        self.election_elapsed = self.election_timeout;
    }

    pub(crate) fn seed_applied_state(&mut self, applied_index: u64, applied_term: u64) {
        let clamped = applied_index.min(self.last_log_index);
        if clamped > self.applied_index {
            self.applied_index = clamped;
            self.applied_term = if clamped == applied_index {
                applied_term
            } else {
                self.term_at(clamped).unwrap_or(applied_term)
            };
            if clamped > self.emitted_index {
                self.emitted_index = clamped;
            }
        }
    }

    pub(crate) fn seed_mem_log(&mut self, entries: Vec<WalEntry>) {
        for e in entries {
            if e.index > self.purged_index {
                self.last_log_index = self.last_log_index.max(e.index);
                if e.index == self.last_log_index {
                    self.last_log_term = e.term;
                }
                self.mem_log.insert(e.index, e);
            }
        }
    }

    pub(crate) fn on_wal_persisted(&mut self, durable_last_index: u64, out: &mut ReadyBatch) {
        if durable_last_index > self.wal_durable_index {
            self.wal_durable_index = durable_last_index;
        }
        if self.role == CoreRole::Leader {
            self.try_advance_commit(out);
        }
    }

    pub(crate) fn on_applied(&mut self, applied: u64, applied_term: u64, out: &mut ReadyBatch) {
        if applied > self.applied_index {
            self.applied_index = applied;
            self.applied_term = applied_term;
            if applied > self.emitted_index {
                self.emitted_index = applied;
            }
        }
        self.resolve_ready_reads(out);
    }

    pub(crate) fn on_purged(&mut self, purged_index: u64, purged_term: u64) {
        if purged_index <= self.purged_index {
            return;
        }
        self.purged_index = purged_index;
        self.purged_term = purged_term;
        self.mem_log = self.mem_log.split_off(&purged_index.saturating_add(1));
    }

    /// 快照流式发送完成后由 `ReadyDriver` 回投, 清理 `snapshot_inflight` 并推进追平水位.
    pub(crate) fn on_snapshot_sent(
        &mut self,
        target: NodeId,
        term: u64,
        last_index: u64,
        success: bool,
    ) {
        if term > self.term {
            self.become_follower(term, None);
            return;
        }
        if self.role != CoreRole::Leader || term != self.term {
            return;
        }
        if let Some(p) = self.progress.get_mut(&target) {
            p.snapshot_inflight = false;
            if success && last_index > p.match_index {
                p.match_index = last_index;
                if p.next_index <= last_index {
                    p.next_index = last_index + 1;
                }
                p.probing = false;
            }
        }
    }

    /// 接收端已将 `DataDB` 与 `NodeSharedWal` (`Purge` + `SaveHardState(force_sync=true)`)
    /// 全部持久化完成后调用, 杜绝提前 ack 导致崩溃丢数.
    pub(crate) fn apply_committed_snapshot(
        &mut self,
        leader_term: u64,
        from: NodeId,
        last_index: u64,
        last_term: u64,
        voters: BTreeSet<NodeId>,
        learners: BTreeSet<NodeId>,
    ) -> bool {
        if leader_term < self.term {
            return false;
        }
        self.become_follower(leader_term, Some(from));
        if last_index <= self.committed_index {
            return true;
        }
        self.purged_index = last_index;
        self.purged_term = last_term;
        self.committed_index = last_index;
        self.committed_term = last_term;
        self.emitted_index = last_index;
        self.applied_index = last_index;
        self.applied_term = last_term;
        self.last_log_index = self.last_log_index.max(last_index);
        if self.last_log_index == last_index {
            self.last_log_term = last_term;
        }
        self.voters = voters;
        self.learners = learners;
        self.mem_log.clear();
        self.hard_state_dirty = false;
        self.vote_dirty = false;
        true
    }

    pub(crate) fn committed_hard_state(&self) -> WalHardState {
        WalHardState {
            vote_term: self.term,
            vote_node: self.voted_for,
            vote_committed: self.vote_committed,
            committed_index: self.committed_index,
            committed_term: self.committed_term,
            committed_node: self.current_leader.unwrap_or(0),
        }
    }

    pub(crate) fn term_of_mem(&self, index: u64) -> Option<u64> {
        self.term_at(index)
    }

    /// 返回当前已知最慢追平从节点的 `match_index` (仅在 Leader 且有 peer 时返回 `Some`).
    pub(crate) fn min_peer_match_index(&self) -> Option<u64> {
        if self.role != CoreRole::Leader || self.progress.is_empty() {
            return None;
        }
        self.progress.values().map(|p| p.match_index).min()
    }

    /// 推进逻辑时钟 1 个 tick (通常 10ms-20ms).
    pub(crate) fn tick(
        &mut self,
        out: &mut ReadyBatch,
        wal_reader: &dyn Fn(u64, u64) -> Vec<WalEntry>,
    ) {
        self.tick_now = self.tick_now.saturating_add(1);
        if self.role == CoreRole::Leader {
            self.heartbeat_elapsed = self.heartbeat_elapsed.saturating_add(1);
            if self.heartbeat_elapsed >= self.cfg.heartbeat_ticks {
                self.heartbeat_elapsed = 0;
                self.broadcast_append(0, out, wal_reader);
            }
            return;
        }
        if !self.voters.contains(&self.cfg.node_id) {
            return;
        }
        self.election_elapsed = self.election_elapsed.saturating_add(1);
        if self.election_elapsed >= self.election_timeout {
            self.election_elapsed = 0;
            self.start_pre_vote(out);
        }
    }

    /// 提交新日志提案 (仅 Leader 允许); 遵循 Raft §10.2.1 先入 `outbound_msgs` 再写盘.
    pub(crate) fn propose(
        &mut self,
        kind: WalRecordKind,
        payload: Bytes,
        out: &mut ReadyBatch,
        _wal_reader: &dyn Fn(u64, u64) -> Vec<WalEntry>,
    ) -> std::result::Result<u64, Option<NodeId>> {
        if self.role != CoreRole::Leader {
            return Err(self.current_leader);
        }
        let idx = self.last_log_index + 1;
        let entry = WalEntry {
            kind,
            index: idx,
            term: self.term,
            leader_node: self.cfg.node_id,
            payload,
        };
        if kind == WalRecordKind::EntryConfChange
            && let Ok(cc) = postcard::from_bytes::<ConfChangeCmd>(&entry.payload)
        {
            self.apply_conf_change_local(&cc);
        }
        self.last_log_index = idx;
        self.last_log_term = self.term;
        self.mem_log.insert(idx, entry.clone());
        out.wal_entries.push(entry);
        out.need_broadcast = true;
        self.try_advance_commit(out);
        self.trim_mem_log();
        Ok(idx)
    }

    /// 发起线性一致读: `LeaseRead` 有效时 0 RTT 立即就绪, 否则广播 `ReadIndex` 心跳.
    pub(crate) fn read_linearizable(
        &mut self,
        out: &mut ReadyBatch,
        wal_reader: &dyn Fn(u64, u64) -> Vec<WalEntry>,
    ) -> std::result::Result<(Option<u64>, u64), Option<NodeId>> {
        if self.role != CoreRole::Leader {
            return Err(self.current_leader);
        }
        if self.voters.len() <= 1 || self.has_valid_lease() {
            let idx = self.committed_index;
            if self.applied_index >= idx {
                return Ok((None, idx));
            }
            let ctx = self.alloc_read_ctx();
            self.pending_reads.insert(
                ctx,
                PendingRead {
                    read_index: idx,
                    send_ns: monotonic_now_ns(),
                    acks: self.voters.clone(),
                },
            );
            return Ok((Some(ctx), idx));
        }
        let ctx = self.alloc_read_ctx();
        let mut acks = BTreeSet::new();
        acks.insert(self.cfg.node_id);
        self.pending_reads.insert(
            ctx,
            PendingRead {
                read_index: self.committed_index,
                send_ns: monotonic_now_ns(),
                acks,
            },
        );
        self.broadcast_append(ctx, out, wal_reader);
        Ok((Some(ctx), self.committed_index))
    }

    pub(crate) fn transfer_leader(&mut self, target: NodeId, out: &mut ReadyBatch) -> bool {
        if self.role != CoreRole::Leader || !self.voters.contains(&target) {
            return false;
        }
        if target == self.cfg.node_id {
            return true;
        }
        self.send_msg(target, RaftMsgPayload::TimeoutNow, out);
        true
    }

    /// 统一处理一条入站 `RaftWireMsg`.
    pub(crate) fn step(
        &mut self,
        msg: RaftWireMsg,
        out: &mut ReadyBatch,
        wal_reader: &dyn Fn(u64, u64) -> Vec<WalEntry>,
    ) {
        match msg.payload {
            RaftMsgPayload::PreVoteReq {
                last_log_index,
                last_log_term,
            } => self.handle_pre_vote_req(msg.from, msg.term, last_log_index, last_log_term, out),
            RaftMsgPayload::PreVoteResp { granted } => {
                self.handle_pre_vote_resp(msg.from, msg.term, granted, out)
            }
            RaftMsgPayload::VoteReq {
                last_log_index,
                last_log_term,
                is_transfer,
            } => self.handle_vote_req(
                msg.from,
                msg.term,
                last_log_index,
                last_log_term,
                is_transfer,
                out,
            ),
            RaftMsgPayload::VoteResp { granted } => {
                self.handle_vote_resp(msg.from, msg.term, granted, out, wal_reader)
            }
            RaftMsgPayload::AppendEntries {
                prev_log_index,
                prev_log_term,
                entries,
                leader_commit,
                read_ctx,
            } => self.handle_append_entries(
                msg.from,
                msg.term,
                prev_log_index,
                prev_log_term,
                entries,
                leader_commit,
                read_ctx,
                out,
            ),
            RaftMsgPayload::AppendResp {
                success,
                match_index,
                conflict_index,
                conflict_term,
                read_ctx,
            } => self.handle_append_resp(
                msg.from,
                msg.term,
                success,
                match_index,
                conflict_index,
                conflict_term,
                read_ctx,
                out,
                wal_reader,
            ),
            RaftMsgPayload::TimeoutNow => {
                if self.voters.contains(&self.cfg.node_id) {
                    self.start_campaign(true, out);
                }
            }
        }
        self.flush_hard_state_if_dirty(out);
    }

    pub(crate) fn flush_pending_broadcast(
        &mut self,
        out: &mut ReadyBatch,
        wal_reader: &dyn Fn(u64, u64) -> Vec<WalEntry>,
    ) {
        if out.need_broadcast {
            out.need_broadcast = false;
            self.broadcast_append(0, out, wal_reader);
        }
    }

    pub(crate) fn flush_hard_state_if_dirty(&mut self, out: &mut ReadyBatch) {
        if !self.hard_state_dirty {
            return;
        }
        let force_sync = self.vote_dirty;
        self.hard_state_dirty = false;
        self.vote_dirty = false;
        out.hard_state_to_save = Some((
            WalHardState {
                vote_term: self.term,
                vote_node: self.voted_for,
                vote_committed: self.vote_committed,
                committed_index: self.committed_index,
                committed_term: self.committed_term,
                committed_node: self.current_leader.unwrap_or(0),
            },
            force_sync,
        ));
    }
}

impl RaftCore {
    pub(super) fn term_at(&self, index: u64) -> Option<u64> {
        if index == 0 {
            return Some(0);
        }
        if index == self.purged_index {
            return Some(self.purged_term);
        }
        self.mem_log.get(&index).map(|e| e.term)
    }

    pub(super) fn first_index_of_term(&self, term: u64, hint: u64) -> u64 {
        let mut idx = hint;
        while idx > self.purged_index + 1 {
            if self.term_at(idx - 1) != Some(term) {
                break;
            }
            idx -= 1;
        }
        idx
    }

    pub(super) fn is_up_to_date(&self, last_index: u64, last_term: u64) -> bool {
        last_term > self.last_log_term
            || (last_term == self.last_log_term && last_index >= self.last_log_index)
    }

    pub(super) fn quorum_size(&self) -> usize {
        self.voters.len() / 2 + 1
    }

    pub(super) fn alloc_read_ctx(&mut self) -> u64 {
        let c = self.next_read_ctx;
        let next = self.next_read_ctx.wrapping_add(1) & ((1u64 << 62) - 1);
        self.next_read_ctx = next.max(1);
        c
    }

    pub(super) fn trim_mem_log(&mut self) {
        let cap = 1024u64;
        if self.mem_log.len() <= cap as usize {
            return;
        }
        let safe = self.applied_index.min(self.committed_index);
        let cutoff = safe.saturating_sub(cap / 2);
        if cutoff > self.purged_index {
            self.mem_log = self.mem_log.split_off(&cutoff);
        }
    }

    pub(super) fn reset_election_timeout(&mut self) {
        let span = self
            .cfg
            .election_max_ticks
            .saturating_sub(self.cfg.election_min_ticks)
            .max(1);
        self.rng_state ^= self.rng_state << 13;
        self.rng_state ^= self.rng_state >> 7;
        self.rng_state ^= self.rng_state << 17;
        self.election_timeout = self.cfg.election_min_ticks + (self.rng_state as u32 % span);
    }

    pub(super) fn send_msg(&self, to: NodeId, payload: RaftMsgPayload, out: &mut ReadyBatch) {
        out.outbound_msgs.push(RaftWireMsg {
            group_id: self.cfg.group_id,
            from: self.cfg.node_id,
            to,
            term: self.term,
            payload,
        });
    }
}

#[path = "raft_core_handlers.rs"]
mod handlers;
