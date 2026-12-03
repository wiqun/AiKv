//! 流式分块快照与迁槽文件传输 (`SnapshotTransfer` / `StagedSnapshot` / `SnapshotReceiver`).

use std::fs::{self, File};
use std::future::Future;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use openraft::anyerror::AnyError;
use openraft::errors::{ReplicationClosed, StreamingError, Unreachable};
use openraft::raft::SnapshotResponse;
use parking_lot::Mutex;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};

use crate::cluster::rpc::{ChannelKind, RpcClientPool, RpcRequest, RpcResponse};
use crate::cluster::types::{ClusterSnapshotMeta, ClusterTypeConfig, ClusterVote, GroupId};
use crate::common::{Error, Result};

/// 流式传输单块大小 (`4 MiB`), 远低于 `64 MiB` RPC 帧上限.
pub(crate) const SNAPSHOT_CHUNK_BYTES: usize = 4 * 1024 * 1024;
const MAX_CONCURRENT_TRANSFERS: usize = 16;
const STAGED_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const RETAINED_MIGRATION_TTL: Duration = Duration::from_secs(120);
const MAX_RETAINED_MIGRATION_BYTES: usize = 512 * 1024 * 1024;

/// 单个连续 `Slot` 区间的暂存 SST 文件名与 CRC32C 清单.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StagedRangeFiles {
    pub(crate) slot_start: u16,
    pub(crate) slot_end: u16,
    pub(crate) meta_file: Option<(String, u32)>,
    pub(crate) subkey_file: Option<(String, u32)>,
}

/// 本地暂存快照目录句柄 (`Drop` 时自动清理磁盘目录).
#[derive(Debug)]
pub struct StagedSnapshotDir {
    dir: PathBuf,
    ranges: Vec<StagedRangeFiles>,
}

impl StagedSnapshotDir {
    pub(crate) fn new(dir: PathBuf, ranges: Vec<StagedRangeFiles>) -> Self {
        Self { dir, ranges }
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    pub(crate) fn ranges(&self) -> &[StagedRangeFiles] {
        &self.ranges
    }
}

impl Drop for StagedSnapshotDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// 指向本地磁盘一致性快照目录或轻量元数据的 `OpenRaft` `SnapshotData` 句柄.
#[derive(Debug, Clone)]
pub enum StagedSnapshot {
    Meta(Arc<Vec<u8>>),
    DataDir(Arc<StagedSnapshotDir>),
}

/// 单个传输文件的元信息.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TransferFileSpec {
    pub(crate) name: String,
    pub(crate) len: u64,
    pub(crate) crc32c: u32,
}

/// 流式传输会话用途.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum TransferPurpose {
    FullSnapshot {
        group_id: GroupId,
        vote: ClusterVote,
        meta: ClusterSnapshotMeta,
        ranges: Vec<StagedRangeFiles>,
        is_meta: bool,
    },
    Migration {
        group_id: GroupId,
        migration_version: u64,
        slot_start: u16,
        slot_end: u16,
        ranges: Vec<StagedRangeFiles>,
    },
}

/// `SnapshotBegin` 控制帧头.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SnapshotTransferHeader {
    pub(crate) transfer_id: u64,
    pub(crate) purpose: TransferPurpose,
    pub(crate) files: Vec<TransferFileSpec>,
}

/// 已就绪的迁槽暂存文件句柄 (含过期/容量回收).
#[derive(Debug, Clone)]
pub(crate) struct RetainedMigration {
    pub(crate) group_id: GroupId,
    pub(crate) migration_version: u64,
    pub(crate) dir: Arc<StagedSnapshotDir>,
    pub(crate) total_bytes: usize,
    pub(crate) created_at: Instant,
}

struct ActiveReceive {
    header: SnapshotTransferHeader,
    dir: PathBuf,
    written_bytes: FxHashMap<String, u64>,
    meta_buf: Vec<u8>,
    last_active: Instant,
}

impl Drop for ActiveReceive {
    fn drop(&mut self) {
        // commit 成功时会将 dir 转移出去并置空, 其余异常/超时路径自动删盘
        if !self.dir.as_os_str().is_empty() {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

/// 节点级流式快照与迁槽文件接收器.
pub(crate) struct SnapshotReceiver {
    root_dir: PathBuf,
    next_id: AtomicU64,
    active: Mutex<FxHashMap<u64, ActiveReceive>>,
    migrations: Mutex<FxHashMap<u64, RetainedMigration>>,
}

impl SnapshotReceiver {
    pub(crate) fn new(root_dir: PathBuf) -> Self {
        let _ = fs::create_dir_all(&root_dir);
        Self {
            root_dir,
            next_id: AtomicU64::new(1),
            active: Mutex::new(FxHashMap::default()),
            migrations: Mutex::new(FxHashMap::default()),
        }
    }

    pub(crate) fn alloc_transfer_id(&self, node_id: u64) -> u64 {
        let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
        (node_id << 48) | (seq & ((1u64 << 48) - 1))
    }

    /// 本地直接登记一份迁槽暂存目录 (源与目标同节点时跳过网络自传).
    pub(crate) fn stage_local_migration(
        &self,
        transfer_id: u64,
        group_id: GroupId,
        migration_version: u64,
        dir: PathBuf,
        ranges: Vec<StagedRangeFiles>,
        total_bytes: usize,
    ) {
        let staged = Arc::new(StagedSnapshotDir::new(dir, ranges));
        self.insert_retained_migration(
            transfer_id,
            group_id,
            migration_version,
            staged,
            total_bytes,
        );
    }

    pub(crate) fn get_migration(&self, transfer_id: u64) -> Option<RetainedMigration> {
        self.migrations.lock().get(&transfer_id).cloned()
    }

    pub(crate) fn prune_migrations(&self, group_id: GroupId, up_to_version: u64) {
        let now = Instant::now();
        let mut guard = self.migrations.lock();
        guard.retain(|_, m| {
            let expired = now.duration_since(m.created_at) > RETAINED_MIGRATION_TTL;
            let superseded = m.group_id == group_id && m.migration_version < up_to_version;
            !expired && !superseded
        });
    }

    fn insert_retained_migration(
        &self,
        transfer_id: u64,
        group_id: GroupId,
        migration_version: u64,
        dir: Arc<StagedSnapshotDir>,
        total_bytes: usize,
    ) {
        let now = Instant::now();
        let mut guard = self.migrations.lock();
        guard.retain(|_, m| now.duration_since(m.created_at) <= RETAINED_MIGRATION_TTL);
        let mut cur_bytes: usize = guard.values().map(|m| m.total_bytes).sum();
        while cur_bytes + total_bytes > MAX_RETAINED_MIGRATION_BYTES {
            let Some(oldest_id) = guard
                .iter()
                .min_by_key(|(_, m)| m.created_at)
                .map(|(&id, _)| id)
            else {
                break;
            };
            if let Some(old) = guard.remove(&oldest_id) {
                cur_bytes = cur_bytes.saturating_sub(old.total_bytes);
            }
        }
        guard.insert(
            transfer_id,
            RetainedMigration {
                group_id,
                migration_version,
                dir,
                total_bytes,
                created_at: now,
            },
        );
    }

    pub(crate) fn begin(&self, header: SnapshotTransferHeader) -> Result<()> {
        for spec in &header.files {
            validate_safe_filename(&spec.name)?;
        }
        self.sweep_expired();
        let mut guard = self.active.lock();
        if guard.len() >= MAX_CONCURRENT_TRANSFERS && !guard.contains_key(&header.transfer_id) {
            return Err(Error::TryAgain(
                "too many concurrent snapshot transfers".into(),
            ));
        }
        let is_meta = matches!(
            header.purpose,
            TransferPurpose::FullSnapshot { is_meta: true, .. }
        );
        let dir = if is_meta {
            PathBuf::new()
        } else {
            let d = self.root_dir.join(format!("recv-{}", header.transfer_id));
            let _ = fs::remove_dir_all(&d);
            fs::create_dir_all(&d)?;
            d
        };
        guard.insert(
            header.transfer_id,
            ActiveReceive {
                header,
                dir,
                written_bytes: FxHashMap::default(),
                meta_buf: Vec::new(),
                last_active: Instant::now(),
            },
        );
        Ok(())
    }

    pub(crate) fn write_chunk(
        &self,
        transfer_id: u64,
        file_name: &str,
        offset: u64,
        data: &[u8],
        chunk_crc32c: u32,
    ) -> Result<()> {
        validate_safe_filename(file_name)?;
        if crc32c::crc32c(data) != chunk_crc32c {
            return Err(Error::Cluster(format!(
                "snapshot chunk crc32c mismatch for {file_name} at {offset}"
            )));
        }
        let mut guard = self.active.lock();
        let recv = guard
            .get_mut(&transfer_id)
            .ok_or_else(|| Error::Cluster(format!("unknown snapshot transfer {transfer_id}")))?;
        recv.last_active = Instant::now();
        let expected_off = recv.written_bytes.get(file_name).copied().unwrap_or(0);
        if offset != expected_off {
            return Err(Error::Cluster(format!(
                "out-of-order chunk offset {offset}, expected {expected_off}"
            )));
        }
        let is_meta = matches!(
            recv.header.purpose,
            TransferPurpose::FullSnapshot { is_meta: true, .. }
        );
        if is_meta {
            recv.meta_buf.extend_from_slice(data);
        } else {
            let path = recv.dir.join(file_name);
            let mut file = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)?;
            file.write_all(data)?;
        }
        recv.written_bytes
            .insert(file_name.to_string(), offset + data.len() as u64);
        Ok(())
    }

    pub(crate) fn commit(&self, transfer_id: u64) -> Result<CommittedTransfer> {
        let mut recv =
            self.active.lock().remove(&transfer_id).ok_or_else(|| {
                Error::Cluster(format!("unknown snapshot transfer {transfer_id}"))
            })?;

        let is_meta = matches!(
            recv.header.purpose,
            TransferPurpose::FullSnapshot { is_meta: true, .. }
        );
        if is_meta {
            let spec = recv
                .header
                .files
                .first()
                .ok_or_else(|| Error::Cluster("missing meta snapshot file spec".into()))?;
            if recv.meta_buf.len() as u64 != spec.len
                || crc32c::crc32c(&recv.meta_buf) != spec.crc32c
            {
                return Err(Error::Cluster(
                    "meta snapshot crc32c or size mismatch".into(),
                ));
            }
            let TransferPurpose::FullSnapshot {
                group_id,
                vote,
                meta,
                ..
            } = recv.header.purpose.clone()
            else {
                return Err(Error::Cluster("invalid meta purpose".into()));
            };
            let bytes = std::mem::take(&mut recv.meta_buf);
            return Ok(CommittedTransfer::FullSnapshot {
                group_id,
                vote,
                meta,
                staged: StagedSnapshot::Meta(Arc::new(bytes)),
            });
        }

        let mut total_bytes = 0usize;
        for spec in &recv.header.files {
            let p = recv.dir.join(&spec.name);
            let (len, crc) = file_len_and_crc32c(&p)?;
            if len != spec.len || crc != spec.crc32c {
                return Err(Error::Cluster(format!(
                    "snapshot file {} verification failed (len {}/{}, crc {:#x}/{:#x})",
                    spec.name, len, spec.len, crc, spec.crc32c
                )));
            }
            total_bytes = total_bytes.saturating_add(len as usize);
        }

        let dir = std::mem::take(&mut recv.dir);
        match recv.header.purpose.clone() {
            TransferPurpose::FullSnapshot {
                group_id,
                vote,
                meta,
                ranges,
                ..
            } => Ok(CommittedTransfer::FullSnapshot {
                group_id,
                vote,
                meta,
                staged: StagedSnapshot::DataDir(Arc::new(StagedSnapshotDir::new(dir, ranges))),
            }),
            TransferPurpose::Migration {
                group_id,
                migration_version,
                ranges,
                ..
            } => {
                let staged = Arc::new(StagedSnapshotDir::new(dir, ranges));
                self.insert_retained_migration(
                    transfer_id,
                    group_id,
                    migration_version,
                    staged,
                    total_bytes,
                );
                Ok(CommittedTransfer::Migration)
            }
        }
    }

    pub(crate) fn abort(&self, transfer_id: u64) {
        let _ = self.active.lock().remove(&transfer_id);
    }

    fn sweep_expired(&self) {
        let now = Instant::now();
        self.active
            .lock()
            .retain(|_, v| now.duration_since(v.last_active) <= STAGED_IDLE_TIMEOUT);
    }
}

pub(crate) enum CommittedTransfer {
    FullSnapshot {
        group_id: GroupId,
        vote: ClusterVote,
        meta: ClusterSnapshotMeta,
        staged: StagedSnapshot,
    },
    Migration,
}

pub(crate) fn file_len_and_crc32c(path: &Path) -> Result<(u64, u32)> {
    let mut file = File::open(path)?;
    let mut buf = vec![0u8; 256 * 1024];
    let mut len = 0u64;
    let mut crc = 0u32;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        len += n as u64;
        crc = crc32c::crc32c_append(crc, &buf[..n]);
    }
    Ok((len, crc))
}

fn validate_safe_filename(name: &str) -> Result<()> {
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return Err(Error::Protocol(format!("unsafe snapshot filename: {name}")));
    }
    Ok(())
}

/// 经 `ChannelKind::Snapshot` 流式发送 `StagedSnapshot` 并处理取消信号.
pub(crate) async fn send_full_snapshot(
    pool: &RpcClientPool,
    target: u64,
    group_id: GroupId,
    vote: ClusterVote,
    meta: ClusterSnapshotMeta,
    staged: StagedSnapshot,
    cancel: impl Future<Output = ReplicationClosed> + Send + 'static,
) -> std::result::Result<SnapshotResponse<ClusterTypeConfig>, StreamingError<ClusterTypeConfig>> {
    let transfer_id = next_client_transfer_id();
    let pool_abort = Arc::new(pool);
    let send_fut = async move {
        match staged {
            StagedSnapshot::Meta(bytes) => {
                let spec = TransferFileSpec {
                    name: "meta.bin".into(),
                    len: bytes.len() as u64,
                    crc32c: crc32c::crc32c(&bytes),
                };
                let header = SnapshotTransferHeader {
                    transfer_id,
                    purpose: TransferPurpose::FullSnapshot {
                        group_id,
                        vote,
                        meta,
                        ranges: Vec::new(),
                        is_meta: true,
                    },
                    files: vec![spec],
                };
                send_begin(pool, target, header).await?;
                send_slice_chunks(pool, target, transfer_id, "meta.bin", &bytes).await?;
                send_commit_full(pool, target, transfer_id).await
            }
            StagedSnapshot::DataDir(dir_ref) => {
                let specs = collect_range_file_specs(dir_ref.dir(), dir_ref.ranges())
                    .map_err(|e| unreachable_err(&e.to_string()))?;
                let header = SnapshotTransferHeader {
                    transfer_id,
                    purpose: TransferPurpose::FullSnapshot {
                        group_id,
                        vote,
                        meta,
                        ranges: dir_ref.ranges().to_vec(),
                        is_meta: false,
                    },
                    files: specs,
                };
                send_begin(pool, target, header).await?;
                for spec in &collect_range_file_specs(dir_ref.dir(), dir_ref.ranges())
                    .map_err(|e| unreachable_err(&e.to_string()))?
                {
                    let p = dir_ref.dir().join(&spec.name);
                    send_disk_file_chunks(pool, target, transfer_id, &spec.name, &p).await?;
                }
                send_commit_full(pool, target, transfer_id).await
            }
        }
    };
    tokio::select! {
        closed = cancel => {
            let _ = pool_abort.call(target, ChannelKind::Snapshot, &RpcRequest::SnapshotAbort { transfer_id }).await;
            Err(StreamingError::Closed(closed))
        }
        res = send_fut => res,
    }
}

pub(crate) struct MigrationPushReq<'a> {
    pub(crate) target: u64,
    pub(crate) group_id: GroupId,
    pub(crate) migration_version: u64,
    pub(crate) slot_start: u16,
    pub(crate) slot_end: u16,
    pub(crate) transfer_id: u64,
    pub(crate) dir: &'a Path,
    pub(crate) ranges: &'a [StagedRangeFiles],
}

/// 经 `ChannelKind::Snapshot` 流式推送迁槽 SST 目录至目标节点.
pub(crate) async fn push_migration_files(
    pool: &RpcClientPool,
    req: MigrationPushReq<'_>,
) -> Result<()> {
    let specs = collect_range_file_specs(req.dir, req.ranges)?;
    let header = SnapshotTransferHeader {
        transfer_id: req.transfer_id,
        purpose: TransferPurpose::Migration {
            group_id: req.group_id,
            migration_version: req.migration_version,
            slot_start: req.slot_start,
            slot_end: req.slot_end,
            ranges: req.ranges.to_vec(),
        },
        files: specs.clone(),
    };
    send_begin(pool, req.target, header)
        .await
        .map_err(|e| Error::Cluster(e.to_string()))?;
    for spec in &specs {
        let p = req.dir.join(&spec.name);
        if let Err(e) =
            send_disk_file_chunks(pool, req.target, req.transfer_id, &spec.name, &p).await
        {
            let _ = pool
                .call(
                    req.target,
                    ChannelKind::Snapshot,
                    &RpcRequest::SnapshotAbort {
                        transfer_id: req.transfer_id,
                    },
                )
                .await;
            return Err(Error::Cluster(e.to_string()));
        }
    }
    match pool
        .call(
            req.target,
            ChannelKind::Snapshot,
            &RpcRequest::SnapshotCommit {
                transfer_id: req.transfer_id,
            },
        )
        .await?
    {
        RpcResponse::SnapshotCommitMigration(Ok(())) => Ok(()),
        RpcResponse::SnapshotCommitMigration(Err(msg)) | RpcResponse::Err(msg) => {
            Err(Error::Cluster(msg))
        }
        _ => Err(Error::Cluster(
            "unexpected SnapshotCommitMigration response".into(),
        )),
    }
}

fn collect_range_file_specs(
    dir: &Path,
    ranges: &[StagedRangeFiles],
) -> Result<Vec<TransferFileSpec>> {
    let mut specs = Vec::new();
    for r in ranges {
        for (name, expected_crc) in [&r.meta_file, &r.subkey_file].into_iter().flatten() {
            let p = dir.join(name);
            let (len, crc) = file_len_and_crc32c(&p)?;
            if crc != *expected_crc {
                return Err(Error::Cluster(format!(
                    "staged file {name} crc mismatch before send"
                )));
            }
            specs.push(TransferFileSpec {
                name: name.clone(),
                len,
                crc32c: crc,
            });
        }
    }
    Ok(specs)
}

async fn send_begin(
    pool: &RpcClientPool,
    target: u64,
    header: SnapshotTransferHeader,
) -> std::result::Result<(), StreamingError<ClusterTypeConfig>> {
    let resp = pool
        .call(
            target,
            ChannelKind::Snapshot,
            &RpcRequest::SnapshotBegin(header),
        )
        .await
        .map_err(|e| unreachable_err(&e.to_string()))?;
    match resp {
        RpcResponse::SnapshotAck(Ok(())) => Ok(()),
        RpcResponse::SnapshotAck(Err(msg)) | RpcResponse::Err(msg) => Err(unreachable_err(&msg)),
        _ => Err(unreachable_err("unexpected SnapshotBegin response")),
    }
}

async fn send_slice_chunks(
    pool: &RpcClientPool,
    target: u64,
    transfer_id: u64,
    file_name: &str,
    data: &[u8],
) -> std::result::Result<(), StreamingError<ClusterTypeConfig>> {
    let mut off = 0usize;
    while off < data.len() {
        let end = (off + SNAPSHOT_CHUNK_BYTES).min(data.len());
        let slice = &data[off..end];
        send_one_chunk(
            pool,
            target,
            transfer_id,
            file_name,
            off as u64,
            slice.to_vec(),
        )
        .await?;
        off = end;
    }
    Ok(())
}

async fn send_disk_file_chunks(
    pool: &RpcClientPool,
    target: u64,
    transfer_id: u64,
    file_name: &str,
    path: &Path,
) -> std::result::Result<(), StreamingError<ClusterTypeConfig>> {
    let mut file = File::open(path).map_err(|e| unreachable_err(&e.to_string()))?;
    let mut off = 0u64;
    loop {
        let mut buf = vec![0u8; SNAPSHOT_CHUNK_BYTES];
        let n =
            read_full_or_eof(&mut file, &mut buf).map_err(|e| unreachable_err(&e.to_string()))?;
        if n == 0 {
            break;
        }
        buf.truncate(n);
        send_one_chunk(pool, target, transfer_id, file_name, off, buf).await?;
        off += n as u64;
    }
    Ok(())
}

fn read_full_or_eof(file: &mut File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        let n = file.read(&mut buf[total..])?;
        if n == 0 {
            break;
        }
        total += n;
    }
    Ok(total)
}

async fn send_one_chunk(
    pool: &RpcClientPool,
    target: u64,
    transfer_id: u64,
    file_name: &str,
    offset: u64,
    data: Vec<u8>,
) -> std::result::Result<(), StreamingError<ClusterTypeConfig>> {
    let crc = crc32c::crc32c(&data);
    let resp = pool
        .call(
            target,
            ChannelKind::Snapshot,
            &RpcRequest::SnapshotChunk {
                transfer_id,
                file_name: file_name.to_string(),
                offset,
                data,
                crc32c: crc,
            },
        )
        .await
        .map_err(|e| unreachable_err(&e.to_string()))?;
    match resp {
        RpcResponse::SnapshotAck(Ok(())) => Ok(()),
        RpcResponse::SnapshotAck(Err(msg)) | RpcResponse::Err(msg) => Err(unreachable_err(&msg)),
        _ => Err(unreachable_err("unexpected SnapshotChunk response")),
    }
}

async fn send_commit_full(
    pool: &RpcClientPool,
    target: u64,
    transfer_id: u64,
) -> std::result::Result<SnapshotResponse<ClusterTypeConfig>, StreamingError<ClusterTypeConfig>> {
    let resp = pool
        .call(
            target,
            ChannelKind::Snapshot,
            &RpcRequest::SnapshotCommit { transfer_id },
        )
        .await
        .map_err(|e| unreachable_err(&e.to_string()))?;
    match resp {
        RpcResponse::InstallFullSnapshot(Ok(r)) => Ok(r),
        RpcResponse::InstallFullSnapshot(Err(msg)) | RpcResponse::Err(msg) => {
            Err(unreachable_err(&msg))
        }
        _ => Err(unreachable_err("unexpected SnapshotCommit response")),
    }
}

fn next_client_transfer_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn unreachable_err(msg: &str) -> StreamingError<ClusterTypeConfig> {
    StreamingError::Unreachable(Unreachable::new(&AnyError::error(msg)))
}

#[cfg(test)]
#[path = "snapshot_transfer_tests.rs"]
mod tests;
