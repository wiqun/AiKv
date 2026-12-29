//! `RaftCore` 内部选举, 日志复制, 快速冲突回退与快照处理子模块.

use std::collections::BTreeSet;

use bytes::Bytes;

use super::{
    ConfChangeCmd, CoreRole, PeerProgress, RaftCore, RaftMsgPayload, RaftWireMsg, ReadyBatch,
    WireEntry,
};
use crate::cluster::shared_wal::WalEntry;
use crate::cluster::shared_wal_io::WalRecordKind;
use crate::cluster::types::NodeId;

/// `read_ctx` 最高位标记心跳/复制 `send_ms` 锚点 (T35: 租约必须锚定发包时刻 t0, 严禁锚定收包时刻 t2).
pub(crate) const LEASE_SEND_CTX_BIT: u64 = 1u64 << 63;

#[inline]
pub(crate) fn monotonic_now_ns() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_nanos() as u64
}

impl RaftCore {
    /// T35: 基于各 Follower 已确认心跳/复制的**发包时刻 `last_ack_send_ns` (t0)** 计算保守单调租约截止纳秒.
    ///
    /// 网络延迟与本机卡顿自动从租约窗中扣除, 严禁以收包时刻 t2 续租 (杜绝延迟 ack 导致陈旧读).
    pub(crate) fn lease_valid_until_ns(&self) -> u64 {
        if self.role != CoreRole::Leader
            || self.leader_term_start_index == 0
            || self.committed_index < self.leader_term_start_index
            || self.applied_index < self.committed_index
        {
            return 0;
        }
        let lease_win_ns = u64::from(self.cfg.lease_ticks).saturating_mul(20_000_000);
        let now_ns = crate::cluster::raft_core::monotonic_now_ns();
        let safe_win = lease_win_ns.saturating_sub(10_000_000);
        if safe_win == 0 {
            return 0;
        }
        if self.voters.len() <= 1 {
            return now_ns.saturating_add(safe_win);
        }
        let quorum = self.quorum_size();
        let mut send_times: Vec<u64> = Vec::with_capacity(self.voters.len());
        for &id in &self.voters {
            if id == self.cfg.node_id {
                send_times.push(now_ns);
            } else {
                send_times.push(self.progress.get(&id).map_or(0, |p| p.last_ack_send_ns));
            }
        }
        send_times.sort_unstable_by(|a, b| b.cmp(a));
        let Some(&q_send_ns) = send_times.get(quorum.saturating_sub(1)) else {
            return 0;
        };
        if q_send_ns == 0 {
            return 0;
        }
        let until = q_send_ns.saturating_add(safe_win);
        if until > now_ns { until } else { 0 }
    }

    pub(super) fn has_valid_lease(&self) -> bool {
        self.lease_valid_until_ns() > 0
    }

    pub(super) fn start_pre_vote(&mut self, out: &mut ReadyBatch) {
        if self.voters.len() == 1 && self.voters.contains(&self.cfg.node_id) {
            self.start_campaign(false, out);
            return;
        }
        self.role = CoreRole::PreCandidate;
        self.pre_votes_received.clear();
        self.pre_votes_received.insert(self.cfg.node_id);
        let next_term = self.term + 1;
        let peers: Vec<NodeId> = self
            .voters
            .iter()
            .copied()
            .filter(|&id| id != self.cfg.node_id)
            .collect();
        for peer in peers {
            out.outbound_msgs.push(RaftWireMsg {
                group_id: self.cfg.group_id,
                from: self.cfg.node_id,
                to: peer,
                term: next_term,
                payload: RaftMsgPayload::PreVoteReq {
                    last_log_index: self.last_log_index,
                    last_log_term: self.last_log_term,
                },
            });
        }
    }

    pub(super) fn start_campaign(&mut self, is_transfer: bool, out: &mut ReadyBatch) {
        self.term += 1;
        self.role = CoreRole::Candidate;
        self.voted_for = self.cfg.node_id;
        self.vote_committed = false;
        self.current_leader = None;
        self.hard_state_dirty = true;
        self.vote_dirty = true;
        self.votes_received.clear();
        self.votes_received.insert(self.cfg.node_id);
        self.reset_election_timeout();
        if self.votes_received.len() >= self.quorum_size() {
            self.become_leader(out);
            return;
        }
        let peers: Vec<NodeId> = self
            .voters
            .iter()
            .copied()
            .filter(|&id| id != self.cfg.node_id)
            .collect();
        for peer in peers {
            self.send_msg(
                peer,
                RaftMsgPayload::VoteReq {
                    last_log_index: self.last_log_index,
                    last_log_term: self.last_log_term,
                    is_transfer,
                },
                out,
            );
        }
    }

    pub(super) fn become_leader(&mut self, out: &mut ReadyBatch) {
        self.role = CoreRole::Leader;
        self.vote_committed = true;
        self.current_leader = Some(self.cfg.node_id);
        self.heartbeat_elapsed = 0;
        self.hard_state_dirty = true;
        self.vote_dirty = true;
        self.pending_reads.clear();
        self.sync_progress_peers();

        // 追加本任期 blank no-op 以安全推进旧任期已复制条目并建立 LeaseRead 起点.
        let idx = self.last_log_index + 1;
        self.leader_term_start_index = idx;
        let noop = WalEntry {
            kind: WalRecordKind::EntryBlank,
            index: idx,
            term: self.term,
            leader_node: self.cfg.node_id,
            payload: Bytes::new(),
        };
        self.last_log_index = idx;
        self.last_log_term = self.term;
        self.mem_log.insert(idx, noop.clone());
        out.wal_entries.push(noop);
        if self.needs_init_membership_entry {
            self.needs_init_membership_entry = false;
            if let Ok(raw) = postcard::to_allocvec(&ConfChangeCmd::SetMembership {
                voters: self.voters.clone(),
                learners: self.learners.clone(),
            }) {
                let m_idx = self.last_log_index + 1;
                let entry = WalEntry {
                    kind: WalRecordKind::EntryConfChange,
                    index: m_idx,
                    term: self.term,
                    leader_node: self.cfg.node_id,
                    payload: Bytes::from(raw),
                };
                self.last_log_index = m_idx;
                self.last_log_term = self.term;
                self.mem_log.insert(m_idx, entry.clone());
                out.wal_entries.push(entry);
            }
        }
        self.try_advance_commit(out);
    }

    pub(super) fn become_follower(&mut self, term: u64, leader: Option<NodeId>) {
        let term_changed = term > self.term;
        if term_changed {
            self.term = term;
            self.voted_for = 0;
            self.vote_committed = false;
            self.current_leader = None;
            self.hard_state_dirty = true;
            self.vote_dirty = true;
        }
        self.role = CoreRole::Follower;
        if leader.is_some() {
            self.current_leader = leader;
            self.leader_contact_tick = self.tick_now;
        } else if self.current_leader == Some(self.cfg.node_id) {
            self.current_leader = None;
        }
        self.pending_reads.clear();
        self.leader_term_start_index = 0;
        self.election_elapsed = 0;
    }

    pub(super) fn sync_progress_peers(&mut self) {
        let all_peers: BTreeSet<NodeId> = self
            .voters
            .union(&self.learners)
            .copied()
            .filter(|&id| id != self.cfg.node_id)
            .collect();
        self.progress.retain(|id, _| all_peers.contains(id));
        let voter_next = self.last_log_index + 1;
        let learner_next = self.purged_index + 1;
        for peer in all_peers {
            // 新加入 Learner 可能尚未持有任何节点地址/路由表 (join=true), 直接从 purged_index+1 复制可首包打破鸡生蛋死锁.
            let next_index = if self.learners.contains(&peer) {
                learner_next
            } else {
                voter_next
            };
            self.progress.entry(peer).or_insert(PeerProgress {
                match_index: 0,
                next_index,
                last_ack_send_ns: 0,
                snapshot_inflight: false,
                probing: false,
                probe_tick: 0,
            });
        }
    }

    pub(super) fn apply_conf_change_local(&mut self, cc: &ConfChangeCmd) {
        match cc {
            ConfChangeCmd::SetMembership { voters, learners } => {
                self.voters = voters.clone();
                self.learners = learners.clone();
            }
            ConfChangeCmd::AddLearner { node_id } => {
                if !self.voters.contains(node_id) {
                    self.learners.insert(*node_id);
                }
            }
            ConfChangeCmd::AddVoter { node_id } => {
                self.learners.remove(node_id);
                self.voters.insert(*node_id);
            }
            ConfChangeCmd::RemoveVoter { node_id } => {
                self.voters.remove(node_id);
            }
            ConfChangeCmd::RemoveNode { node_id } => {
                self.voters.remove(node_id);
                self.learners.remove(node_id);
            }
        }
        if self.role == CoreRole::Leader {
            self.sync_progress_peers();
        }
    }

    pub(super) fn handle_pre_vote_req(
        &mut self,
        from: NodeId,
        req_term: u64,
        last_log_index: u64,
        last_log_term: u64,
        out: &mut ReadyBatch,
    ) {
        let in_lease = self.current_leader.is_some()
            && self.tick_now.saturating_sub(self.leader_contact_tick)
                < u64::from(self.cfg.election_min_ticks);
        let granted =
            !in_lease && req_term >= self.term && self.is_up_to_date(last_log_index, last_log_term);
        out.outbound_msgs.push(RaftWireMsg {
            group_id: self.cfg.group_id,
            from: self.cfg.node_id,
            to: from,
            term: self.term,
            payload: RaftMsgPayload::PreVoteResp { granted },
        });
    }

    pub(super) fn handle_pre_vote_resp(
        &mut self,
        from: NodeId,
        resp_term: u64,
        granted: bool,
        out: &mut ReadyBatch,
    ) {
        if resp_term > self.term {
            self.become_follower(resp_term, None);
            return;
        }
        if self.role != CoreRole::PreCandidate || !granted {
            return;
        }
        self.pre_votes_received.insert(from);
        if self.pre_votes_received.len() >= self.quorum_size() {
            self.start_campaign(false, out);
        }
    }

    pub(super) fn handle_vote_req(
        &mut self,
        from: NodeId,
        req_term: u64,
        last_log_index: u64,
        last_log_term: u64,
        is_transfer: bool,
        out: &mut ReadyBatch,
    ) {
        let in_lease = !is_transfer
            && self.current_leader.is_some()
            && self.tick_now.saturating_sub(self.leader_contact_tick)
                < u64::from(self.cfg.election_min_ticks);
        if in_lease {
            self.send_msg(from, RaftMsgPayload::VoteResp { granted: false }, out);
            return;
        }
        if req_term > self.term {
            self.become_follower(req_term, None);
        }
        let can_vote = req_term == self.term
            && (self.voted_for == 0 || self.voted_for == from)
            && self.is_up_to_date(last_log_index, last_log_term);
        if can_vote {
            self.voted_for = from;
            self.hard_state_dirty = true;
            self.vote_dirty = true;
            self.election_elapsed = 0;
        }
        self.send_msg(from, RaftMsgPayload::VoteResp { granted: can_vote }, out);
    }

    pub(super) fn handle_vote_resp(
        &mut self,
        from: NodeId,
        resp_term: u64,
        granted: bool,
        out: &mut ReadyBatch,
        wal_reader: &dyn Fn(u64, u64) -> Vec<WalEntry>,
    ) {
        if resp_term > self.term {
            self.become_follower(resp_term, None);
            return;
        }
        if self.role != CoreRole::Candidate || resp_term != self.term || !granted {
            return;
        }
        self.votes_received.insert(from);
        if self.votes_received.len() >= self.quorum_size() {
            self.become_leader(out);
            self.broadcast_append(0, out, wal_reader);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_append_entries(
        &mut self,
        from: NodeId,
        leader_term: u64,
        prev_log_index: u64,
        prev_log_term: u64,
        entries: Vec<WireEntry>,
        leader_commit: u64,
        read_ctx: u64,
        out: &mut ReadyBatch,
    ) {
        if leader_term < self.term {
            self.send_msg(
                from,
                RaftMsgPayload::AppendResp {
                    success: false,
                    match_index: 0,
                    conflict_index: 0,
                    conflict_term: 0,
                    read_ctx,
                },
                out,
            );
            return;
        }
        self.become_follower(leader_term, Some(from));
        if prev_log_index > self.last_log_index {
            // 若本节点完全空盘 (如 T25 原地清盘重启), 回报 conflict_index = 0 通知 Leader 安全回退至 1 或发快照.
            self.send_msg(
                from,
                RaftMsgPayload::AppendResp {
                    success: false,
                    match_index: 0,
                    conflict_index: if self.last_log_index == 0 {
                        0
                    } else {
                        self.last_log_index + 1
                    },
                    conflict_term: 0,
                    read_ctx,
                },
                out,
            );
            return;
        }
        if prev_log_index >= self.purged_index
            && let Some(local_term) = self.term_at(prev_log_index)
            && local_term != prev_log_term
        {
            let conflict_index = self.first_index_of_term(local_term, prev_log_index);
            self.send_msg(
                from,
                RaftMsgPayload::AppendResp {
                    success: false,
                    match_index: 0,
                    conflict_index,
                    conflict_term: local_term,
                    read_ctx,
                },
                out,
            );
            return;
        }

        // 逐条比对冲突并仅截断真正分叉的尾部.
        let mut to_append = Vec::new();
        for w in entries {
            let Some(e) = w.to_wal_entry() else {
                continue;
            };
            if e.index <= self.purged_index {
                continue;
            }
            if e.index <= self.last_log_index && self.term_at(e.index) == Some(e.term) {
                continue;
            }
            if e.index <= self.last_log_index {
                let keep = e.index - 1;
                out.wal_truncate_after =
                    Some(out.wal_truncate_after.map_or(keep, |prev| prev.min(keep)));
                let _ = self.mem_log.split_off(&e.index);
                self.last_log_index = keep;
                self.last_log_term = self.term_at(keep).unwrap_or(0);
            }
            if e.kind == WalRecordKind::EntryConfChange
                && let Ok(cc) = postcard::from_bytes::<ConfChangeCmd>(&e.payload)
            {
                self.apply_conf_change_local(&cc);
            }
            self.last_log_index = e.index;
            self.last_log_term = e.term;
            self.mem_log.insert(e.index, e.clone());
            to_append.push(e);
        }
        if !to_append.is_empty() {
            out.wal_entries.extend(to_append);
        }
        if leader_commit > self.committed_index {
            let new_c = leader_commit.min(self.last_log_index);
            if new_c > self.committed_index {
                self.committed_index = new_c;
                self.committed_term = self.term_at(new_c).unwrap_or(self.committed_term);
                // committed_index 属 Raft 易失状态 (Figure 2), 无需每次 commit 额外写 SaveHardState.
                self.emit_committed(out);
            }
        }
        self.trim_mem_log();
        self.send_msg(
            from,
            RaftMsgPayload::AppendResp {
                success: true,
                match_index: self.last_log_index,
                conflict_index: 0,
                conflict_term: 0,
                read_ctx,
            },
            out,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_append_resp(
        &mut self,
        from: NodeId,
        resp_term: u64,
        success: bool,
        match_index: u64,
        conflict_index: u64,
        conflict_term: u64,
        read_ctx: u64,
        out: &mut ReadyBatch,
        wal_reader: &dyn Fn(u64, u64) -> Vec<WalEntry>,
    ) {
        if resp_term > self.term {
            self.become_follower(resp_term, None);
            return;
        }
        if self.role != CoreRole::Leader || resp_term != self.term {
            return;
        }
        if !self.progress.contains_key(&from) {
            return;
        }
        let now_ns = crate::cluster::raft_core::monotonic_now_ns();
        let ack_send_ns = if (read_ctx & crate::cluster::raft_core::LEASE_SEND_CTX_BIT) != 0 {
            (read_ctx & !crate::cluster::raft_core::LEASE_SEND_CTX_BIT).saturating_mul(1_000_000)
        } else if read_ctx != 0 {
            self.pending_reads.get(&read_ctx).map_or(0, |pr| pr.send_ns)
        } else {
            0
        };
        if ack_send_ns > 0
            && ack_send_ns <= now_ns
            && let Some(p) = self.progress.get_mut(&from)
            && ack_send_ns > p.last_ack_send_ns
        {
            p.last_ack_send_ns = ack_send_ns;
        }
        if read_ctx != 0
            && (read_ctx & crate::cluster::raft_core::LEASE_SEND_CTX_BIT) == 0
            && let Some(pr) = self.pending_reads.get_mut(&read_ctx)
        {
            pr.acks.insert(from);
            self.resolve_ready_reads(out);
        }
        if success {
            if let Some(p) = self.progress.get_mut(&from) {
                if match_index > p.match_index {
                    p.match_index = match_index;
                }
                // 流水线模式下保持在途乐观 next_index 不回退, 避免重复重发已发出条目.
                if p.next_index <= p.match_index {
                    p.next_index = p.match_index + 1;
                }
                p.snapshot_inflight = false;
                if p.probing && p.match_index >= p.next_index.saturating_sub(1) {
                    p.probing = false;
                }
            }
            self.try_advance_commit(out);
            return;
        }
        // StateProbe 防抖: 若已在探测中且本 tick 尚未超时, 忽略同一批在途过期 AppendResp(false),
        // 彻底杜绝 500x 重复 wal_reader pread + 广播内存风暴.
        let tick_now = self.tick_now;
        if let Some(p) = self.progress.get(&from)
            && p.probing
            && tick_now.saturating_sub(p.probe_tick) < u64::from(self.cfg.heartbeat_ticks.max(2))
        {
            return;
        }
        // 快速冲突回退; 若 conflict_index == 0 (T25 空盘同名节点重启), 安全重置匹配进度至 0.
        let new_next = if conflict_index == 0 {
            1
        } else if conflict_term > 0 {
            let mut found = None;
            for idx in (self.purged_index + 1..=self.last_log_index).rev() {
                if self.term_at(idx) == Some(conflict_term) {
                    found = Some(idx);
                    break;
                }
            }
            found.map_or(conflict_index, |i| i + 1)
        } else {
            conflict_index.min(self.last_log_index + 1).max(1)
        };
        let send_now = if let Some(p) = self.progress.get_mut(&from) {
            if conflict_index == 0 {
                p.match_index = 0;
            }
            p.next_index = new_next;
            p.probing = true;
            p.probe_tick = tick_now;
            if p.next_index <= self.purged_index {
                if !p.snapshot_inflight {
                    p.snapshot_inflight = true;
                    out.need_send_snapshot_to.push(from);
                }
                None
            } else {
                p.snapshot_inflight = false;
                Some(p.next_index)
            }
        } else {
            None
        };
        if let Some(next_idx) = send_now
            && let Some(end_idx) = self.send_append_to_peer(from, next_idx, 0, out, wal_reader)
            && let Some(p) = self.progress.get_mut(&from)
            && end_idx >= p.next_index
        {
            p.next_index = end_idx + 1;
        }
    }

    pub(super) fn broadcast_append(
        &mut self,
        read_ctx: u64,
        out: &mut ReadyBatch,
        wal_reader: &dyn Fn(u64, u64) -> Vec<WalEntry>,
    ) {
        let tick_now = self.tick_now;
        let hb_ticks = u64::from(self.cfg.heartbeat_ticks.max(2));
        let peers: Vec<(NodeId, u64, bool, bool, u64)> = self
            .progress
            .iter()
            .map(|(&id, p)| {
                (
                    id,
                    p.next_index,
                    p.snapshot_inflight,
                    p.probing,
                    p.probe_tick,
                )
            })
            .collect();
        for (peer, next_idx, inflight, probing, probe_tick) in peers {
            if probing && read_ctx == 0 && tick_now.saturating_sub(probe_tick) < hb_ticks {
                continue;
            }
            if next_idx <= self.purged_index {
                if !inflight {
                    if let Some(p) = self.progress.get_mut(&peer) {
                        p.snapshot_inflight = true;
                    }
                    out.need_send_snapshot_to.push(peer);
                }
                continue;
            }
            let sent_end = self.send_append_to_peer(peer, next_idx, read_ctx, out, wal_reader);
            if let Some(end_idx) = sent_end
                && let Some(p) = self.progress.get_mut(&peer)
                && end_idx >= p.next_index
            {
                p.next_index = end_idx + 1;
            }
        }
    }

    pub(super) fn send_append_to_peer(
        &self,
        peer: NodeId,
        next_idx: u64,
        read_ctx: u64,
        out: &mut ReadyBatch,
        wal_reader: &dyn Fn(u64, u64) -> Vec<WalEntry>,
    ) -> Option<u64> {
        let prev_idx = next_idx.saturating_sub(1);
        let prev_term = match self.term_at(prev_idx) {
            Some(t) => t,
            None => wal_reader(prev_idx, prev_idx).first().map_or(0, |e| e.term),
        };
        let mut entries = Vec::new();
        let mut last_sent = None;
        if next_idx <= self.last_log_index {
            let max_send = (next_idx + 127).min(self.last_log_index);
            let mem_hit = self.mem_log.contains_key(&next_idx);
            if mem_hit {
                for (_, e) in self.mem_log.range(next_idx..=max_send) {
                    entries.push(WireEntry::from(e));
                }
            } else {
                for e in wal_reader(next_idx, max_send) {
                    entries.push(WireEntry::from(&e));
                }
            }
            last_sent = entries.last().map(|e| e.index);
        }
        let wire_read_ctx = if read_ctx == 0 {
            let send_ms = (crate::cluster::raft_core::monotonic_now_ns() / 1_000_000)
                & !crate::cluster::raft_core::LEASE_SEND_CTX_BIT;
            crate::cluster::raft_core::LEASE_SEND_CTX_BIT | send_ms
        } else {
            read_ctx
        };
        self.send_msg(
            peer,
            RaftMsgPayload::AppendEntries {
                prev_log_index: prev_idx,
                prev_log_term: prev_term,
                entries,
                leader_commit: self.committed_index,
                read_ctx: wire_read_ctx,
            },
            out,
        );
        last_sent
    }

    pub(super) fn try_advance_commit(&mut self, out: &mut ReadyBatch) {
        let mut matches: Vec<u64> = Vec::with_capacity(self.voters.len());
        for &vid in &self.voters {
            if vid == self.cfg.node_id {
                matches.push(self.wal_durable_index.min(self.last_log_index));
            } else {
                matches.push(self.progress.get(&vid).map_or(0, |p| p.match_index));
            }
        }
        matches.sort_unstable_by(|a, b| b.cmp(a));
        let quorum_idx = self.quorum_size().saturating_sub(1);
        let Some(&candidate) = matches.get(quorum_idx) else {
            return;
        };
        if candidate > self.committed_index && self.term_at(candidate) == Some(self.term) {
            self.committed_index = candidate;
            self.committed_term = self.term;
            // committed_index 属 Raft 易失状态 (Figure 2), 无需每次 commit 额外写 SaveHardState.
            self.emit_committed(out);
            self.resolve_ready_reads(out);
        }
    }

    pub(super) fn emit_committed(&mut self, out: &mut ReadyBatch) {
        let start = self.emitted_index.max(self.applied_index) + 1;
        if start > self.committed_index {
            return;
        }
        let mut emitted = self.emitted_index;
        for (&idx, e) in self.mem_log.range(start..=self.committed_index) {
            out.committed_entries.push(e.clone());
            emitted = idx;
        }
        self.emitted_index = emitted;
    }

    pub(super) fn resolve_ready_reads(&mut self, out: &mut ReadyBatch) {
        let quorum = self.quorum_size();
        let applied = self.applied_index;
        let ready: Vec<u64> = self
            .pending_reads
            .iter()
            .filter(|(_, pr)| pr.acks.len() >= quorum && applied >= pr.read_index)
            .map(|(&ctx, _)| ctx)
            .collect();
        for ctx in ready {
            self.pending_reads.remove(&ctx);
            out.ready_reads.push(ctx);
        }
    }
}
