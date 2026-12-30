//! `DriverRunner` 异步重操作子模块 (`T31` 迁槽控制载荷 + `T32` 流式快照发送/安装/触发).
//!
//! 所有重型 SST 导出/安装/清理与分块网络传输均卸载至 `runtime_handle` + `spawn_blocking`,
//! 绝不阻塞同分片 `MetaRaft` 与其余 `DataGroup` 的心跳和热路径.

use std::sync::Arc;

use tokio::sync::oneshot;

use super::DriverRunner;
use crate::cluster::ready_driver::DriverCmd;
use crate::cluster::route::RouteSnapshot;
use crate::cluster::shared_wal::{WalEntry, WalWriteOp};
use crate::cluster::slot_apply::{
    append_purge_deletes_into_batch, compute_purge_ranges, flush_durable_group,
    install_migration_manifest,
};
use crate::cluster::snapshot_ready::ReadySnapshotMeta;
use crate::cluster::types::{GroupId, META_GROUP_ID, NodeId, RaftPayload, decode_bin};
use crate::common::{Error, Result};
use crate::storage::{CacheInvalidation, unload_slot_ranges_ssts};

const SNAPSHOT_TAIL_LOGS_TO_KEEP: u64 = 64;

pub(super) struct DeferredApply {
    pub(super) gid: GroupId,
    pub(super) last_idx: u64,
    pub(super) last_term: u64,
    pub(super) meta_ver: u64,
    pub(super) ready_reads: Vec<u64>,
    pub(super) heavy_to_spawn: Option<(WalEntry, bool)>,
    pub(super) should_auto_snap: bool,
}

impl DriverRunner {
    pub(super) fn finalize_deferred_applies(
        &mut self,
        shared_wb: aidb::WriteBatch,
        shared_inv: &[CacheInvalidation],
        shared_wrote: bool,
        deferred: Vec<DeferredApply>,
    ) {
        if shared_wrote {
            let _ = self
                .data_db
                .write_raw_batch_with_invalidation(shared_wb, false, shared_inv);
        }
        let barrier_enabled = self.barrier.as_ref().is_some_and(|b| b.is_enabled());
        for mut item in deferred {
            let gid = item.gid;
            if let Some(mg) = self.groups.get_mut(&gid) {
                if gid != META_GROUP_ID
                    && barrier_enabled
                    && let Some(barrier) = &self.barrier
                {
                    let applied_id = crate::cluster::types::BarrierLogId::new(
                        item.last_term,
                        mg.core.current_leader().unwrap_or(self.node_id),
                        item.last_idx,
                    );
                    barrier.note_group_applied(gid, Some(applied_id));
                }
                let post_reads = Self::mark_group_applied_and_wake(
                    mg,
                    item.last_idx,
                    item.last_term,
                    item.meta_ver,
                );
                item.ready_reads.extend(post_reads);
                for ctx in item.ready_reads {
                    if let Some(tx) = mg.pending_reads.remove(&ctx) {
                        let _ = tx.send(Ok(()));
                    }
                }
                if gid != META_GROUP_ID {
                    let min_peer = mg.core.min_peer_match_index();
                    let gap = item.last_idx.saturating_sub(mg.core.purged_index());
                    if gap >= self.snapshot_logs_threshold && !mg.snapshot_build_inflight {
                        item.should_auto_snap = true;
                    } else if let Some(m) = min_peer {
                        if gap >= 4096 {
                            let new_purge = item.last_idx.saturating_sub(512).min(m);
                            if new_purge > mg.core.purged_index() {
                                let purge_term =
                                    mg.core.term_of_mem(new_purge).unwrap_or(item.last_term);
                                mg.core.on_purged(new_purge, purge_term);
                                let _ = self.wal.purge_group_with_barrier(
                                    gid,
                                    new_purge,
                                    purge_term,
                                    self.node_id,
                                );
                            }
                        }
                    } else if gap >= 16_384 {
                        let new_purge = item.last_idx.saturating_sub(4096);
                        if new_purge > mg.core.purged_index() {
                            let purge_term =
                                mg.core.term_of_mem(new_purge).unwrap_or(item.last_term);
                            mg.core.on_purged(new_purge, purge_term);
                            let _ = self.wal.purge_group_with_barrier(
                                gid,
                                new_purge,
                                purge_term,
                                self.node_id,
                            );
                        }
                    }
                }
            }
            if let Some((heavy_entry, is_wit)) = item.heavy_to_spawn {
                self.spawn_heavy_slot_op(gid, heavy_entry, is_wit);
            }
            if item.should_auto_snap {
                self.handle_trigger_snapshot(gid, None);
            }
        }
    }

    /// 异步执行 `InstallSlotRange` 或 `PurgeMigratedSlot`, 完成后回投 `DriverCmd::HeavyApplyDone`.
    pub(super) fn spawn_heavy_slot_op(&self, group_id: GroupId, entry: WalEntry, is_witness: bool) {
        let queue = Arc::clone(&self.queue);
        let db = Arc::clone(&self.data_db);
        let slot_fence = Arc::clone(&self.slot_fence);
        let snap_receiver = Arc::clone(&self.snap_receiver);
        let rpc_pool = Arc::clone(&self.rpc_pool);
        let route_store = self.route_store.clone();
        let barrier = self.barrier.clone();
        let node_id = self.node_id;
        let idx = entry.index;
        let term = entry.term;
        let payload = entry.payload;

        self.runtime_handle.spawn(async move {
            let res: std::result::Result<(), String> = if is_witness {
                Ok(())
            } else {
                match decode_bin::<RaftPayload>(&payload) {
                    Ok(RaftPayload::InstallSlotRange {
                        migration_version,
                        manifest,
                    }) => install_migration_manifest(
                        &db,
                        &slot_fence,
                        &snap_receiver,
                        &rpc_pool,
                        &route_store,
                        node_id,
                        group_id,
                        barrier.as_ref(),
                        migration_version,
                        manifest,
                    )
                    .await
                    .map_err(|e| e.to_string()),
                    Ok(RaftPayload::PurgeMigratedSlot {
                        slot_start,
                        slot_end,
                        target_group,
                        ..
                    }) => {
                        let ranges = compute_purge_ranges(
                            &route_store,
                            node_id,
                            slot_start,
                            slot_end,
                            target_group,
                        );
                        if ranges.is_empty() {
                            Ok(())
                        } else {
                            let db_c = Arc::clone(&db);
                            let r_c = ranges.clone();
                            tokio::task::spawn_blocking(move || {
                                let mut wb = db_c.new_write_batch(16);
                                let mut inv: Vec<CacheInvalidation> = Vec::new();
                                append_purge_deletes_into_batch(&db_c, &mut wb, &mut inv, &r_c);
                                db_c.write_raw_batch_with_invalidation(wb, false, &inv)?;
                                unload_slot_ranges_ssts(&db_c, &r_c);
                                Ok::<(), Error>(())
                            })
                            .await
                            .map_err(|e| e.to_string())
                            .and_then(|r| r.map_err(|e| e.to_string()))
                        }
                    }
                    Ok(_) => Ok(()),
                    Err(e) => Err(e.to_string()),
                }
            };
            queue.push(DriverCmd::HeavyApplyDone {
                group_id,
                applied_index: idx,
                applied_term: term,
                err: res.err(),
            });
        });
    }

    /// 异步完成重操作后推进本组水位, 唤醒等待者并继续排空 `pending_apply_queue`.
    pub(super) fn handle_heavy_apply_done(
        &mut self,
        group_id: GroupId,
        applied_index: u64,
        applied_term: u64,
        err: Option<String>,
    ) {
        if let Some(ref msg) = err {
            tracing::error!(group_id, applied_index, error = %msg, "ReadyLoop heavy slot apply failed");
        }
        let mut ready_reads = Vec::new();
        let queued = {
            let Some(mg) = self.groups.get_mut(&group_id) else {
                return;
            };
            mg.heavy_op_inflight = false;
            if let Some(ref msg) = err {
                Self::fail_group_pending_upto(mg, applied_index, msg);
            } else {
                ready_reads.extend(Self::mark_group_applied_and_wake(
                    mg,
                    applied_index,
                    applied_term,
                    0,
                ));
            }
            mg.pending_apply_queue.drain(..).collect::<Vec<_>>()
        };
        if !queued.is_empty() {
            let mut shared_wb = aidb::WriteBatch::with_capacity(64);
            let mut shared_inv = Vec::new();
            let mut shared_wrote = false;
            if let Some(d) = self.stage_committed_batch(
                group_id,
                queued,
                std::mem::take(&mut ready_reads),
                &mut shared_wb,
                &mut shared_inv,
                &mut shared_wrote,
            ) {
                self.finalize_deferred_applies(shared_wb, &shared_inv, shared_wrote, vec![d]);
            }
        }
        if let Some(mg) = self.groups.get_mut(&group_id) {
            for ctx in ready_reads {
                if let Some(tx) = mg.pending_reads.remove(&ctx) {
                    let _ = tx.send(Ok(()));
                }
            }
            mg.refresh_metrics(self.node_id);
        }
    }

    /// 消费 `ReadyBatch::need_send_snapshot_to`, 为目标节点异步构建并推送 `ReadyFullSnapshot`.
    pub(super) fn spawn_send_snapshots(&self, group_id: GroupId, targets: Vec<NodeId>) {
        if targets.is_empty() {
            return;
        }
        let Some(mg) = self.groups.get(&group_id) else {
            return;
        };
        let leader_term = mg.core.term();
        let last_index = mg.core.applied_index();
        let last_term = mg.core.applied_term();
        let voters = mg.core.voters().clone();
        let learners = mg.core.learners().clone();
        let is_meta = group_id == META_GROUP_ID;
        let route = self.route_store.load();
        let meta_route = is_meta.then(|| {
            mg.meta_snapshot
                .clone()
                .unwrap_or_else(|| (**route).clone())
        });
        let ranges = if is_meta {
            Vec::new()
        } else {
            route.group_slot_ranges(group_id)
        };
        let db_snap = if is_meta {
            None
        } else {
            Some(self.data_db.owned_snapshot())
        };

        for target in targets {
            let target_is_witness = !is_meta
                && route
                    .groups
                    .get(&group_id)
                    .is_some_and(|g| g.is_witness(target));
            let meta = ReadySnapshotMeta {
                group_id,
                from: self.node_id,
                leader_term,
                last_index,
                last_term,
                voters: voters.clone(),
                learners: learners.clone(),
                is_meta,
                is_witness: target_is_witness,
            };
            let pool = Arc::clone(&self.rpc_pool);
            let snap_dir = self.snap_dir.clone();
            let queue = Arc::clone(&self.queue);
            let mr = meta_route.clone();
            let ds = if target_is_witness {
                None
            } else {
                db_snap.clone()
            };
            let rg = ranges.clone();
            self.runtime_handle.spawn(async move {
                let res = crate::cluster::ready_driver::snap::build_and_send_snapshot(
                    pool, snap_dir, target, meta, mr, ds, rg,
                )
                .await;
                let success = res.is_ok();
                if let Err(ref e) = res {
                    tracing::warn!(group_id, target, error = %e, "ReadyLoop snapshot send failed");
                }
                queue.push(DriverCmd::SnapshotSent {
                    group_id,
                    target,
                    term: leader_term,
                    last_index,
                    success,
                });
            });
        }
    }

    /// 触发本地组快照构建与安全日志裁剪 (`trigger_snapshot` 与 `snapshot_logs_threshold` 共用).
    pub(super) fn handle_trigger_snapshot(
        &mut self,
        group_id: GroupId,
        done: Option<oneshot::Sender<Result<()>>>,
    ) {
        let Some(mg) = self.groups.get_mut(&group_id) else {
            if let Some(tx) = done {
                let _ = tx.send(Err(Error::Cluster(format!("group {group_id} missing"))));
            }
            return;
        };
        let applied = mg.core.applied_index();
        let applied_term = mg.core.applied_term();
        let purged = mg.core.purged_index();
        if applied <= purged || mg.snapshot_build_inflight {
            if let Some(tx) = done {
                let _ = tx.send(Ok(()));
            }
            return;
        }
        let target_purge = applied.saturating_sub(SNAPSHOT_TAIL_LOGS_TO_KEEP);
        if target_purge <= purged {
            if let Some(tx) = done {
                let _ = tx.send(Ok(()));
            }
            return;
        }
        let purge_term = mg.core.term_of_mem(target_purge).unwrap_or(applied_term);
        mg.snapshot_build_inflight = true;
        let db = Arc::clone(&self.data_db);
        let barrier = self.barrier.clone();
        let wal = Arc::clone(&self.wal);
        let node_id = self.node_id;
        let queue = Arc::clone(&self.queue);
        self.runtime_handle.spawn(async move {
            let flush_res = if group_id == META_GROUP_ID {
                Ok(())
            } else {
                flush_durable_group(&db, barrier.as_ref(), group_id)
                    .await
                    .map_err(|e| Error::Cluster(e.to_string()))
            };
            let res = match flush_res {
                Ok(()) => wal.append_batch(
                    &[WalWriteOp::Purge {
                        group_id,
                        purged_index: target_purge,
                        purged_term: purge_term,
                        purged_leader_node: node_id,
                    }],
                    true,
                ),
                Err(e) => Err(e),
            };
            let ok = res.is_ok();
            if ok {
                // 通过 SnapshotSent 复用队列安全回调以清理标志位与推进 Core purged 水位.
                queue.push(DriverCmd::SnapshotSent {
                    group_id,
                    target: 0,
                    term: purge_term,
                    last_index: target_purge,
                    success: true,
                });
            } else {
                queue.push(DriverCmd::SnapshotSent {
                    group_id,
                    target: 0,
                    term: 0,
                    last_index: 0,
                    success: false,
                });
            }
            if let Some(tx) = done {
                let _ = tx.send(res);
            }
        });
    }

    pub(super) fn handle_snapshot_sent(
        &mut self,
        group_id: GroupId,
        target: NodeId,
        term: u64,
        last_index: u64,
        success: bool,
    ) {
        let Some(mg) = self.groups.get_mut(&group_id) else {
            return;
        };
        if target == 0 {
            mg.snapshot_build_inflight = false;
            if success && last_index > 0 {
                mg.core.on_purged(last_index, term);
            }
        } else {
            mg.core.on_snapshot_sent(target, term, last_index, success);
        }
        mg.refresh_metrics(self.node_id);
    }

    /// 接收端崩溃安全提交: 先同步强刷 `NodeSharedWal` (`Purge + SaveHardState`),
    /// 全部持久化成功后才推进 `RaftCore` 状态并返回 `Ok(())`.
    pub(super) fn handle_install_committed_snapshot(
        &mut self,
        meta: ReadySnapshotMeta,
        route: Option<RouteSnapshot>,
        done: oneshot::Sender<Result<()>>,
    ) {
        let gid = meta.group_id;
        let Some(mg) = self.groups.get_mut(&gid) else {
            let _ = done.send(Err(Error::Cluster(format!("group {gid} missing"))));
            return;
        };
        if meta.leader_term < mg.core.term() {
            let _ = done.send(Err(Error::Cluster(format!(
                "stale snapshot term {} < {}",
                meta.leader_term,
                mg.core.term()
            ))));
            return;
        }
        let mut next_hs = mg.core.committed_hard_state();
        next_hs.vote_term = meta.leader_term;
        next_hs.vote_node = meta.from;
        next_hs.vote_committed = true;
        if meta.last_index > next_hs.committed_index {
            next_hs.committed_index = meta.last_index;
            next_hs.committed_term = meta.last_term;
            next_hs.committed_node = meta.from;
        }
        if meta.last_index > mg.core.committed_index()
            && let Err(err) = self.wal.append_batch(
                &[
                    WalWriteOp::Purge {
                        group_id: gid,
                        purged_index: meta.last_index,
                        purged_term: meta.last_term,
                        purged_leader_node: meta.from,
                    },
                    WalWriteOp::SaveHardState {
                        group_id: gid,
                        state: next_hs,
                        force_sync: true,
                    },
                ],
                true,
            )
        {
            let _ = done.send(Err(err));
            return;
        }
        let ok = mg.core.apply_committed_snapshot(
            meta.leader_term,
            meta.from,
            meta.last_index,
            meta.last_term,
            meta.voters,
            meta.learners,
        );
        if ok && let Some(r) = route {
            mg.meta_snapshot = Some(r);
        }
        mg.pending_apply_queue.clear();
        mg.heavy_op_inflight = false;
        mg.refresh_metrics(self.node_id);
        let _ = done.send(if ok {
            Ok(())
        } else {
            Err(Error::Cluster("snapshot rejected by raft core".into()))
        });
    }

    fn fail_group_pending_upto(mg: &mut super::ManagedGroup, last_idx: u64, msg: &str) {
        let mut rem = Vec::new();
        for (idx, tx) in mg.pending_writes.drain(..) {
            if idx <= last_idx {
                let _ = tx.send(Err(crate::cluster::consensus::ProposeError::Other(
                    msg.to_string(),
                )));
            } else {
                rem.push((idx, tx));
            }
        }
        mg.pending_writes = rem;
    }

    fn mark_group_applied_and_wake(
        mg: &mut super::ManagedGroup,
        last_idx: u64,
        last_term: u64,
        meta_ver: u64,
    ) -> Vec<u64> {
        let mut post_rb = crate::cluster::raft_core::ReadyBatch::default();
        mg.core.on_applied(last_idx, last_term, &mut post_rb);

        let mut rem_writes = Vec::new();
        for (idx, tx) in mg.pending_writes.drain(..) {
            if idx <= last_idx {
                let resp = if mg.group_id == META_GROUP_ID {
                    crate::cluster::types::RaftResponse::TopologyVersion(meta_ver)
                } else {
                    crate::cluster::types::RaftResponse::Ok
                };
                let _ = tx.send(Ok(resp));
            } else {
                rem_writes.push((idx, tx));
            }
        }
        mg.pending_writes = rem_writes;

        let mut rem_conf = Vec::new();
        for (idx, tx) in mg.pending_conf.drain(..) {
            if idx <= last_idx {
                let _ = tx.send(Ok(()));
            } else {
                rem_conf.push((idx, tx));
            }
        }
        mg.pending_conf = rem_conf;
        post_rb.ready_reads
    }
}
