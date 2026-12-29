//! `ReadyLoop` 引擎无关流式全量快照元数据与发送辅助 (`ReadySnapshotMeta`).
//!
//! 100% 复用 `ChannelKind::Snapshot` 的 `4 MiB` 分块, 逐块 `CRC32C` 与
//! `SnapshotBegin`/`SnapshotChunk`/`SnapshotCommit` 协议.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::cluster::rpc::{ChannelKind, RpcClientPool, RpcRequest, RpcResponse};
use crate::cluster::snapshot_transfer::{
    SnapshotTransferHeader, StagedRangeFiles, StagedSnapshot, TransferFileSpec, TransferPurpose,
    collect_range_file_specs, next_client_transfer_id, send_begin, send_disk_file_chunks,
    send_slice_chunks,
};
use crate::cluster::types::{GroupId, NodeId};
use crate::common::{Error, Result};

/// 引擎无关的 `ReadyLoop` 全量快照元信息.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ReadySnapshotMeta {
    pub(crate) group_id: GroupId,
    pub(crate) from: NodeId,
    pub(crate) leader_term: u64,
    pub(crate) last_index: u64,
    pub(crate) last_term: u64,
    pub(crate) voters: BTreeSet<NodeId>,
    pub(crate) learners: BTreeSet<NodeId>,
    pub(crate) is_meta: bool,
    pub(crate) is_witness: bool,
}

/// 经 `ChannelKind::Snapshot` 向对端流式推送 `ReadyFullSnapshot` 并等待对端持久化完成后再返回 `Ok(())`.
pub(crate) async fn send_ready_full_snapshot(
    pool: &RpcClientPool,
    target: NodeId,
    meta: ReadySnapshotMeta,
    staged: StagedSnapshot,
) -> Result<()> {
    let transfer_id = next_client_transfer_id();
    let res = match staged {
        StagedSnapshot::Meta(bytes) => {
            let spec = TransferFileSpec {
                name: "meta.bin".into(),
                len: bytes.len() as u64,
                crc32c: crc32c::crc32c(&bytes),
            };
            let header = SnapshotTransferHeader {
                transfer_id,
                purpose: TransferPurpose::ReadyFullSnapshot {
                    meta,
                    ranges: Vec::new(),
                },
                files: vec![spec],
            };
            send_begin(pool, target, header)
                .await
                .map_err(|e| Error::Cluster(e.to_string()))?;
            send_slice_chunks(pool, target, transfer_id, "meta.bin", &bytes)
                .await
                .map_err(|e| Error::Cluster(e.to_string()))?;
            send_commit_ready(pool, target, transfer_id).await
        }
        StagedSnapshot::WitnessMeta => {
            let header = SnapshotTransferHeader {
                transfer_id,
                purpose: TransferPurpose::ReadyFullSnapshot {
                    meta,
                    ranges: Vec::new(),
                },
                files: Vec::new(),
            };
            send_begin(pool, target, header)
                .await
                .map_err(|e| Error::Cluster(e.to_string()))?;
            send_commit_ready(pool, target, transfer_id).await
        }
        StagedSnapshot::DataDir(dir_ref) => {
            let ranges: Vec<StagedRangeFiles> = dir_ref.ranges().to_vec();
            let specs = collect_range_file_specs(dir_ref.dir(), &ranges)?;
            let header = SnapshotTransferHeader {
                transfer_id,
                purpose: TransferPurpose::ReadyFullSnapshot { meta, ranges },
                files: specs.clone(),
            };
            send_begin(pool, target, header)
                .await
                .map_err(|e| Error::Cluster(e.to_string()))?;
            for spec in &specs {
                let p = dir_ref.dir().join(&spec.name);
                send_disk_file_chunks(pool, target, transfer_id, &spec.name, &p)
                    .await
                    .map_err(|e| Error::Cluster(e.to_string()))?;
            }
            send_commit_ready(pool, target, transfer_id).await
        }
    };
    if res.is_err() {
        let _ = pool
            .call(
                target,
                ChannelKind::Snapshot,
                &RpcRequest::SnapshotAbort { transfer_id },
            )
            .await;
    }
    res
}

async fn send_commit_ready(pool: &RpcClientPool, target: NodeId, transfer_id: u64) -> Result<()> {
    let resp = pool
        .call(
            target,
            ChannelKind::Snapshot,
            &RpcRequest::SnapshotCommit { transfer_id },
        )
        .await?;
    match resp {
        RpcResponse::SnapshotAck(Ok(())) => Ok(()),
        RpcResponse::SnapshotAck(Err(msg)) | RpcResponse::Err(msg) => Err(Error::Cluster(msg)),
        _ => Err(Error::Cluster(
            "unexpected ReadyFullSnapshot commit response".into(),
        )),
    }
}

pub(crate) fn encode_ready_meta_bytes<T: serde::Serialize>(val: &T) -> Result<Arc<Vec<u8>>> {
    crate::cluster::types::encode_bin(val).map(Arc::new)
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

pub(super) fn validate_safe_filename(name: &str) -> Result<()> {
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return Err(Error::Protocol(format!("unsafe snapshot filename: {name}")));
    }
    Ok(())
}

pub(super) fn read_full_or_eof(file: &mut File, buf: &mut [u8]) -> std::io::Result<usize> {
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
