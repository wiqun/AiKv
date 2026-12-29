//! 节点级共享单预零顺序 WAL (`NodeSharedWal`) 底层帧编解码, 预零段文件与崩溃尾恢复.
//!
//! 所有共识组 (`MetaRaft` + 全部 `DataGroup`) 共享同一条顺序预零段序列,
//! 避免 per-group 段文件数膨胀 (`T23` 教训: `54 x 32 MiB = 1.73 GiB`).

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use bytes::Bytes;

use crate::cluster::types::{GroupId, NodeId};

pub(crate) const WAL_MAGIC: [u8; 4] = *b"AWL1";
/// `[magic:4][body_len:4][kind:1][group_id:8][index:8][term:8][leader_node:8][payload_len:4]`
pub(crate) const WAL_HEADER_LEN: usize = 45;
/// 帧尾 `[crc32c:4]` (校验 `body` 即 `kind..payload`).
pub(crate) const WAL_CRC_LEN: usize = 4;
pub(crate) const WAL_OVERHEAD: usize = WAL_HEADER_LEN + WAL_CRC_LEN;
pub(crate) const DEFAULT_SEGMENT_BYTES: u64 = 32 * 1024 * 1024;
const ZERO_CHUNK_BYTES: usize = 1024 * 1024;

/// 共享 WAL 单条持久化记录类型.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WalRecordKind {
    EntryNormal = 1,
    EntryConfChange = 2,
    EntryBlank = 3,
    HardState = 4,
    TruncateAfter = 5,
    Purge = 6,
    PurgeGroupAll = 7,
    /// 迁槽控制载荷 (`InstallSlotRange` / `PurgeMigratedSlot`), 避免给 `DataBatch` 热路径增加封装开销.
    EntrySlotControl = 8,
}

impl WalRecordKind {
    pub(crate) fn from_u8(b: u8) -> Option<Self> {
        match b {
            1 => Some(Self::EntryNormal),
            2 => Some(Self::EntryConfChange),
            3 => Some(Self::EntryBlank),
            4 => Some(Self::HardState),
            5 => Some(Self::TruncateAfter),
            6 => Some(Self::Purge),
            7 => Some(Self::PurgeGroupAll),
            8 => Some(Self::EntrySlotControl),
            _ => None,
        }
    }

    #[allow(dead_code)]
    pub(crate) const fn is_entry(self) -> bool {
        matches!(
            self,
            Self::EntryNormal | Self::EntryConfChange | Self::EntryBlank | Self::EntrySlotControl
        )
    }
}

/// 组级 `HardState` 持久快照 (24B 定长编码).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct WalHardState {
    pub(crate) vote_term: u64,
    pub(crate) vote_node: NodeId,
    pub(crate) vote_committed: bool,
    pub(crate) committed_index: u64,
    pub(crate) committed_term: u64,
    pub(crate) committed_node: NodeId,
}

impl WalHardState {
    pub(crate) const ENCODED_LEN: usize = 41;

    pub(crate) fn encode(&self) -> [u8; Self::ENCODED_LEN] {
        let mut out = [0u8; Self::ENCODED_LEN];
        out[0..8].copy_from_slice(&self.vote_term.to_le_bytes());
        out[8..16].copy_from_slice(&self.vote_node.to_le_bytes());
        out[16] = u8::from(self.vote_committed);
        out[17..25].copy_from_slice(&self.committed_index.to_le_bytes());
        out[25..33].copy_from_slice(&self.committed_term.to_le_bytes());
        out[33..41].copy_from_slice(&self.committed_node.to_le_bytes());
        out
    }

    pub(crate) fn decode(buf: &[u8]) -> Option<Self> {
        if buf.len() != Self::ENCODED_LEN {
            return None;
        }
        let u64_at = |off: usize| -> Option<u64> {
            buf.get(off..off + 8)
                .and_then(|s| s.try_into().ok())
                .map(u64::from_le_bytes)
        };
        Some(Self {
            vote_term: u64_at(0)?,
            vote_node: u64_at(8)?,
            vote_committed: buf[16] != 0,
            committed_index: u64_at(17)?,
            committed_term: u64_at(25)?,
            committed_node: u64_at(33)?,
        })
    }
}

/// 一条已编码/待写入的共享 WAL 帧元数据.
#[derive(Debug, Clone)]
pub(crate) struct WalRecordHeader {
    pub(crate) kind: WalRecordKind,
    pub(crate) group_id: GroupId,
    pub(crate) index: u64,
    pub(crate) term: u64,
    pub(crate) leader_node: NodeId,
    #[allow(dead_code)]
    pub(crate) payload_len: u32,
}

/// 将单条记录追加编码进复用缓冲 `dst`, 返回整帧长度.
pub(crate) fn encode_frame_into(
    dst: &mut Vec<u8>,
    kind: WalRecordKind,
    group_id: GroupId,
    index: u64,
    term: u64,
    leader_node: NodeId,
    payload: &[u8],
) -> io::Result<usize> {
    let payload_len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "wal payload exceeds u32"))?;
    // body = kind(1) + group_id(8) + index(8) + term(8) + leader_node(8) + payload_len(4) + payload
    let body_len = 37usize
        .checked_add(payload.len())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "wal frame overflow"))?;
    let body_len_u32 = u32::try_from(body_len)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "wal body exceeds u32"))?;

    let start = dst.len();
    dst.reserve(WAL_HEADER_LEN + payload.len() + WAL_CRC_LEN);
    dst.extend_from_slice(&WAL_MAGIC);
    dst.extend_from_slice(&body_len_u32.to_le_bytes());
    let body_start = dst.len();
    dst.push(kind as u8);
    dst.extend_from_slice(&group_id.to_le_bytes());
    dst.extend_from_slice(&index.to_le_bytes());
    dst.extend_from_slice(&term.to_le_bytes());
    dst.extend_from_slice(&leader_node.to_le_bytes());
    dst.extend_from_slice(&payload_len.to_le_bytes());
    dst.extend_from_slice(payload);
    let crc = crc32c::crc32c(&dst[body_start..]);
    dst.extend_from_slice(&crc.to_le_bytes());
    Ok(dst.len() - start)
}

/// 解析帧头 + 校验帧体 `CRC32C`.
pub(crate) fn decode_frame_at(buf: &[u8]) -> Option<(WalRecordHeader, &[u8], usize)> {
    if buf.len() < WAL_OVERHEAD {
        return None;
    }
    if buf[0..4] != WAL_MAGIC {
        return None;
    }
    let body_len = u32::from_le_bytes(buf[4..8].try_into().ok()?) as usize;
    let total_len = 8usize.checked_add(body_len)?.checked_add(WAL_CRC_LEN)?;
    if buf.len() < total_len || body_len < 37 {
        return None;
    }
    let body = &buf[8..8 + body_len];
    let crc_bytes: [u8; 4] = buf[8 + body_len..total_len].try_into().ok()?;
    let expected_crc = u32::from_le_bytes(crc_bytes);
    if crc32c::crc32c(body) != expected_crc {
        return None;
    }
    let kind = WalRecordKind::from_u8(body[0])?;
    let u64_at = |off: usize| -> Option<u64> {
        body.get(off..off + 8)
            .and_then(|s| s.try_into().ok())
            .map(u64::from_le_bytes)
    };
    let payload_len = u32::from_le_bytes(body[33..37].try_into().ok()?) as usize;
    if 37usize.checked_add(payload_len)? != body_len {
        return None;
    }
    let header = WalRecordHeader {
        kind,
        group_id: u64_at(1)?,
        index: u64_at(9)?,
        term: u64_at(17)?,
        leader_node: u64_at(25)?,
        payload_len: payload_len as u32,
    };
    Some((header, &body[37..37 + payload_len], total_len))
}

/// 从打开的段文件精确偏移 `offset` 处 `pread` 一条记录并校验 CRC32C.
pub(crate) fn pread_record_payload(file: &File, offset: u64, frame_len: u32) -> io::Result<Bytes> {
    let mut buf = vec![0u8; frame_len as usize];
    file.read_exact_at(&mut buf, offset)?;
    let (_, payload, total) = decode_frame_at(&buf)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "shared wal frame crc error"))?;
    if total != buf.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "shared wal frame length mismatch",
        ));
    }
    Ok(Bytes::copy_from_slice(payload))
}

/// 扫描单个段文件, 遇预零尾 (`0x00000000`) 或撕裂/坏 CRC 帧立即停止,
/// 返回 `(valid_end_offset, saw_corrupt_tail)` 供恢复截断.
pub(crate) fn scan_segment_file(
    path: &Path,
    mut on_record: impl FnMut(WalRecordHeader, &[u8], u64, u32),
) -> io::Result<(u64, bool)> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let mut offset = 0u64;
    let mut saw_corrupt = false;
    let mut header_buf = [0u8; 8];
    let mut frame_buf = Vec::with_capacity(4096);

    // 对于 <= 64 MiB 段文件, 分段流式扫描仅按需读取有效前缀, 避开预零尾大块解析.
    while offset.saturating_add(8) <= file_len {
        file.seek(SeekFrom::Start(offset))?;
        if let Err(err) = file.read_exact(&mut header_buf) {
            if err.kind() == io::ErrorKind::UnexpectedEof {
                break;
            }
            return Err(err);
        }
        // 全零魔数标志预零未使用尾区, 正常停机或崩溃未写区域.
        if header_buf[0..4] == [0u8; 4] {
            break;
        }
        if header_buf[0..4] != WAL_MAGIC {
            saw_corrupt = true;
            break;
        }
        let body_len =
            u32::from_le_bytes([header_buf[4], header_buf[5], header_buf[6], header_buf[7]])
                as usize;
        if body_len < 37 {
            saw_corrupt = true;
            break;
        }
        let Some(total_len) = 8usize
            .checked_add(body_len)
            .and_then(|v| v.checked_add(WAL_CRC_LEN))
        else {
            saw_corrupt = true;
            break;
        };
        if offset.saturating_add(total_len as u64) > file_len {
            saw_corrupt = true;
            break;
        }
        frame_buf.clear();
        frame_buf.resize(total_len, 0);
        frame_buf[0..8].copy_from_slice(&header_buf);
        if file.read_exact(&mut frame_buf[8..]).is_err() {
            saw_corrupt = true;
            break;
        }
        let Some((hdr, payload, parsed_len)) = decode_frame_at(&frame_buf) else {
            saw_corrupt = true;
            break;
        };
        if parsed_len != total_len {
            saw_corrupt = true;
            break;
        }
        on_record(hdr, payload, offset, total_len as u32);
        offset += total_len as u64;
    }
    Ok((offset, saw_corrupt))
}

pub(crate) fn segment_path(dir: &Path, seq: u64) -> PathBuf {
    dir.join(format!("wal-{seq:010}.seg"))
}

pub(crate) fn spare_segment_path(dir: &Path) -> PathBuf {
    dir.join("wal-spare.tmp")
}

/// 枚举目录内全部 `wal-*.seg` 文件并按 `seq` 升序返回.
pub(crate) fn list_segments(dir: &Path) -> io::Result<Vec<(u64, PathBuf)>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(s) = name.to_str() else {
            continue;
        };
        if let Some(num) = s.strip_prefix("wal-").and_then(|r| r.strip_suffix(".seg"))
            && let Ok(seq) = num.parse::<u64>()
        {
            out.push((seq, entry.path()));
        }
    }
    out.sort_unstable_by_key(|(seq, _)| *seq);
    Ok(out)
}

/// 应急创建稀疏定长段文件 (`ftruncate` 微秒级, 零 16MiB 同步清零与 `sync_all`, 绝不阻塞热路径).
pub(crate) fn create_fast_segment_file(path: &Path, len: u64) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)?;
    if len > 0 {
        file.set_len(len)?;
    }
    Ok(file)
}

/// 预分配并零填充定长段文件 (ext4 上使块真实分配, 避免后续 `fdatasync` 更新 inode 元数据).
pub(crate) fn create_prezeroed_file(path: &Path, prezero_bytes: u64) -> io::Result<File> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)?;
    if prezero_bytes > 0 {
        let zeros = vec![0u8; ZERO_CHUNK_BYTES.min(prezero_bytes as usize)];
        let mut remaining = prezero_bytes;
        while remaining > 0 {
            let n = remaining.min(zeros.len() as u64) as usize;
            file.write_all(&zeros[..n])?;
            remaining -= n as u64;
        }
        file.sync_all()?;
        file.seek(SeekFrom::Start(0))?;
    }
    Ok(file)
}

pub(crate) fn open_segment_rw(path: &Path) -> io::Result<File> {
    OpenOptions::new().read(true).write(true).open(path)
}

/// 同步目录项以持久化新建/`rename`/`unlink` 元数据.
pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

/// 若预零尾存在撕裂/坏 CRC 字节, 精确清零或截断至 `valid_offset` 并 `sync_data`.
pub(crate) fn repair_segment_tail(file: &mut File, valid_offset: u64) -> io::Result<()> {
    let cur_len = file.metadata()?.len();
    if valid_offset < cur_len {
        file.set_len(valid_offset)?;
        file.sync_data()?;
    }
    file.seek(SeekFrom::Start(valid_offset))?;
    Ok(())
}
