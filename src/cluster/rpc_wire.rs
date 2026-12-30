//! `RpcTransport` 帧编解码, 零拷贝单帧 `write_vectored` 与有界缓冲回收 (`rpc_wire`).

use bytes::{Buf, BufMut, Bytes, BytesMut};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::OwnedWriteHalf;

use crate::common::{Error, Result};

pub(super) const MAX_RPC_FRAME_BYTES: usize = 64 * 1024 * 1024;
pub(super) const RPC_IO_BUF_BYTES: usize = 64 * 1024;
pub(super) const MAX_WRITE_BATCH_BYTES: usize = 256 * 1024;

pub(super) fn append_frame(buf: &mut BytesMut, req_id: u64, body: &[u8]) {
    buf.reserve(12 + body.len());
    buf.put_u32(body.len() as u32);
    buf.put_u64(req_id);
    buf.put_slice(body);
}

pub(super) fn maybe_shrink_write_buf(buf: &mut BytesMut) {
    if buf.capacity() > MAX_WRITE_BATCH_BYTES * 2 {
        *buf = BytesMut::with_capacity(RPC_IO_BUF_BYTES);
    }
}

/// 单帧单向热路径 (`MultiRaftBatch`): `write_vectored` 零拷贝直写 `[12B header][payload]`.
pub(super) async fn write_single_oneway_vectored(
    writer: &mut OwnedWriteHalf,
    payload: &[u8],
) -> std::io::Result<()> {
    let mut hdr = [0u8; 12];
    hdr[..4].copy_from_slice(&(payload.len() as u32).to_be_bytes());
    let mut h_off = 0usize;
    let mut p_off = 0usize;
    while h_off < 12 || p_off < payload.len() {
        let n = if h_off < 12 && p_off < payload.len() {
            let bufs = [
                std::io::IoSlice::new(&hdr[h_off..]),
                std::io::IoSlice::new(&payload[p_off..]),
            ];
            writer.write_vectored(&bufs).await?
        } else if h_off < 12 {
            writer.write(&hdr[h_off..]).await?
        } else {
            writer.write(&payload[p_off..]).await?
        };
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "zero write",
            ));
        }
        let h_adv = n.min(12 - h_off);
        h_off += h_adv;
        p_off += n - h_adv;
    }
    Ok(())
}

pub(super) struct FrameReader {
    buf: BytesMut,
}

impl FrameReader {
    pub(super) fn new() -> Self {
        Self {
            buf: BytesMut::with_capacity(RPC_IO_BUF_BYTES),
        }
    }

    pub(super) async fn read_frame<R: AsyncReadExt + Unpin>(
        &mut self,
        reader: &mut R,
    ) -> Result<(u64, Bytes)> {
        loop {
            if self.buf.len() >= 12 {
                let len = u32::from_be_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]])
                    as usize;
                if len > MAX_RPC_FRAME_BYTES {
                    return Err(Error::Protocol("RPC frame exceeds max size".into()));
                }
                let total = 12usize
                    .checked_add(len)
                    .ok_or_else(|| Error::Protocol("RPC frame size overflow".into()))?;
                if self.buf.len() >= total {
                    let req_id = u64::from_be_bytes([
                        self.buf[4],
                        self.buf[5],
                        self.buf[6],
                        self.buf[7],
                        self.buf[8],
                        self.buf[9],
                        self.buf[10],
                        self.buf[11],
                    ]);
                    self.buf.advance(12);
                    let body = self.buf.split_to(len).freeze();
                    return Ok((req_id, body));
                }
                let missing = total - self.buf.len();
                let spare = self.buf.capacity().saturating_sub(self.buf.len());
                if spare < missing {
                    self.buf.reserve(missing);
                }
            } else {
                let spare = self.buf.capacity().saturating_sub(self.buf.len());
                if spare < 4096 {
                    self.buf.reserve(RPC_IO_BUF_BYTES);
                }
            }
            if reader.read_buf(&mut self.buf).await? == 0 {
                return Err(Error::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "RPC connection closed",
                )));
            }
        }
    }
}
