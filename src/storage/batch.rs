//! 跨列族原子写批 `StorageBatch` 与二进制序列化.

use bytes::Bytes;

use crate::codec::decode_slot_prefix;
use crate::common::{Error, Result};

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CfKind {
    Meta = 0,
    Subkey = 1,
    RaftMeta = 2,
}

impl CfKind {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            0 => Ok(Self::Meta),
            1 => Ok(Self::Subkey),
            2 => Ok(Self::RaftMeta),
            _ => Err(Error::Codec("unknown CfKind".into())),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageOp {
    Put {
        cf: CfKind,
        key: Vec<u8>,
        value: Vec<u8>,
    },
    Delete {
        cf: CfKind,
        key: Vec<u8>,
    },
    DeleteRange {
        cf: CfKind,
        start: Vec<u8>,
        end: Vec<u8>,
    },
}

/// 零拷贝切片视图 (`EncodedStorageOp`): 从共享连续编码缓冲切出键值 `Bytes`, 供状态机直落引擎.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EncodedStorageOp {
    Put {
        cf: CfKind,
        key: Bytes,
        value: Bytes,
    },
    Delete {
        cf: CfKind,
        key: Bytes,
    },
    DeleteRange {
        cf: CfKind,
        start: Bytes,
        end: Bytes,
    },
}

impl EncodedStorageOp {
    /// 提取单槽位操作所属的 `Slot`, 跨槽范围删除或 `RaftMeta` 操作返回 `None`.
    pub fn single_slot(&self) -> Option<u16> {
        match self {
            Self::Put { cf, key, .. } | Self::Delete { cf, key } if *cf != CfKind::RaftMeta => {
                decode_slot_prefix(key)
            }
            Self::DeleteRange { cf, start, end } if *cf != CfKind::RaftMeta => {
                let s = decode_slot_prefix(start)?;
                let e = decode_slot_prefix(end)?;
                (e == s.saturating_add(1)).then_some(s)
            }
            _ => None,
        }
    }
}

impl StorageOp {
    /// 提取单槽位操作所属的 `Slot`, 跨槽范围删除或 `RaftMeta` 操作返回 `None`.
    pub fn single_slot(&self) -> Option<u16> {
        match self {
            Self::Put { cf, key, .. } | Self::Delete { cf, key } if *cf != CfKind::RaftMeta => {
                decode_slot_prefix(key)
            }
            Self::DeleteRange { cf, start, end } if *cf != CfKind::RaftMeta => {
                let s = decode_slot_prefix(start)?;
                let e = decode_slot_prefix(end)?;
                (e == s.saturating_add(1)).then_some(s)
            }
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StorageBatch {
    ops: Vec<StorageOp>,
}

impl StorageBatch {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, op: StorageOp) {
        self.ops.push(op);
    }

    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    pub fn len(&self) -> usize {
        self.ops.len()
    }

    pub fn ops(&self) -> &[StorageOp] {
        &self.ops
    }

    pub fn into_ops(self) -> Vec<StorageOp> {
        self.ops
    }

    pub(crate) fn truncate(&mut self, len: usize) {
        self.ops.truncate(len);
    }

    pub fn encode(&self) -> Vec<u8> {
        let cap = self.ops.iter().fold(4usize, |acc, op| {
            acc.saturating_add(match op {
                StorageOp::Put { key, value, .. } => 10 + key.len() + value.len(),
                StorageOp::Delete { key, .. } => 6 + key.len(),
                StorageOp::DeleteRange { start, end, .. } => 10 + start.len() + end.len(),
            })
        });
        let mut out = Vec::with_capacity(cap);
        out.extend_from_slice(&(self.ops.len() as u32).to_be_bytes());
        for op in &self.ops {
            encode_op(&mut out, op);
        }
        out
    }

    pub fn encode_bytes(&self) -> Bytes {
        Bytes::from(self.encode())
    }

    /// 零拷贝流式解析已编码 `StorageBatch`, 以 `Bytes::slice` 零拷贝回调每条存储操作.
    pub fn visit_encoded_bytes(raw: &Bytes, mut f: impl FnMut(EncodedStorageOp)) -> Result<()> {
        let mut cur = 0usize;
        let count = read_u32(raw, &mut cur)? as usize;
        for _ in 0..count {
            f(decode_op_bytes(raw, &mut cur)?);
        }
        if cur != raw.len() {
            return Err(Error::Codec("trailing bytes in StorageBatch".into()));
        }
        Ok(())
    }

    pub fn decode(raw: &[u8]) -> Result<Self> {
        let mut cur = 0usize;
        let count = read_u32(raw, &mut cur)? as usize;
        let mut ops = Vec::with_capacity(count.min(4096));
        for _ in 0..count {
            ops.push(decode_op(raw, &mut cur)?);
        }
        if cur != raw.len() {
            return Err(Error::Codec("trailing bytes in StorageBatch".into()));
        }
        Ok(Self { ops })
    }
}

fn encode_op(out: &mut Vec<u8>, op: &StorageOp) {
    match op {
        StorageOp::Put { cf, key, value } => {
            out.push(0);
            out.push(*cf as u8);
            push_bytes(out, key);
            push_bytes(out, value);
        }
        StorageOp::Delete { cf, key } => {
            out.push(1);
            out.push(*cf as u8);
            push_bytes(out, key);
        }
        StorageOp::DeleteRange { cf, start, end } => {
            out.push(2);
            out.push(*cf as u8);
            push_bytes(out, start);
            push_bytes(out, end);
        }
    }
}

fn decode_op(raw: &[u8], cur: &mut usize) -> Result<StorageOp> {
    let tag = read_u8(raw, cur)?;
    let cf = CfKind::from_u8(read_u8(raw, cur)?)?;
    match tag {
        0 => Ok(StorageOp::Put {
            cf,
            key: read_bytes(raw, cur)?,
            value: read_bytes(raw, cur)?,
        }),
        1 => Ok(StorageOp::Delete {
            cf,
            key: read_bytes(raw, cur)?,
        }),
        2 => Ok(StorageOp::DeleteRange {
            cf,
            start: read_bytes(raw, cur)?,
            end: read_bytes(raw, cur)?,
        }),
        _ => Err(Error::Codec("unknown StorageOp tag".into())),
    }
}

fn push_bytes(out: &mut Vec<u8>, data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(data);
}

fn read_u8(raw: &[u8], cur: &mut usize) -> Result<u8> {
    let b = *raw
        .get(*cur)
        .ok_or_else(|| Error::Codec("unexpected EOF in StorageBatch".into()))?;
    *cur += 1;
    Ok(b)
}

fn read_u32(raw: &[u8], cur: &mut usize) -> Result<u32> {
    let end = cur
        .checked_add(4)
        .ok_or_else(|| Error::Codec("StorageBatch offset overflow".into()))?;
    let slice = raw
        .get(*cur..end)
        .ok_or_else(|| Error::Codec("truncated u32 in StorageBatch".into()))?;
    *cur = end;
    let arr: [u8; 4] = slice
        .try_into()
        .map_err(|_| Error::Codec("u32 slice".into()))?;
    Ok(u32::from_be_bytes(arr))
}

fn read_bytes(raw: &[u8], cur: &mut usize) -> Result<Vec<u8>> {
    let len = read_u32(raw, cur)? as usize;
    let end = cur
        .checked_add(len)
        .ok_or_else(|| Error::Codec("StorageBatch length overflow".into()))?;
    let slice = raw
        .get(*cur..end)
        .ok_or_else(|| Error::Codec("truncated payload in StorageBatch".into()))?;
    *cur = end;
    Ok(slice.to_vec())
}

fn decode_op_bytes(raw: &Bytes, cur: &mut usize) -> Result<EncodedStorageOp> {
    let tag = read_u8(raw, cur)?;
    let cf = CfKind::from_u8(read_u8(raw, cur)?)?;
    match tag {
        0 => Ok(EncodedStorageOp::Put {
            cf,
            key: read_slice_bytes(raw, cur)?,
            value: read_slice_bytes(raw, cur)?,
        }),
        1 => Ok(EncodedStorageOp::Delete {
            cf,
            key: read_slice_bytes(raw, cur)?,
        }),
        2 => Ok(EncodedStorageOp::DeleteRange {
            cf,
            start: read_slice_bytes(raw, cur)?,
            end: read_slice_bytes(raw, cur)?,
        }),
        _ => Err(Error::Codec("unknown StorageOp tag".into())),
    }
}

fn read_slice_bytes(raw: &Bytes, cur: &mut usize) -> Result<Bytes> {
    let len = read_u32(raw, cur)? as usize;
    let end = cur
        .checked_add(len)
        .ok_or_else(|| Error::Codec("StorageBatch length overflow".into()))?;
    if end > raw.len() {
        return Err(Error::Codec("truncated payload in StorageBatch".into()));
    }
    let slice = raw.slice(*cur..end);
    *cur = end;
    Ok(slice)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_batch_encode_decode_roundtrip_and_corruption() {
        let mut batch = StorageBatch::new();
        batch.push(StorageOp::Put {
            cf: CfKind::Meta,
            key: b"m1".to_vec(),
            value: b"v1".to_vec(),
        });
        batch.push(StorageOp::Delete {
            cf: CfKind::Subkey,
            key: b"s1".to_vec(),
        });
        batch.push(StorageOp::DeleteRange {
            cf: CfKind::RaftMeta,
            start: b"a".to_vec(),
            end: b"z".to_vec(),
        });

        let mut raw = batch.encode();
        assert_eq!(StorageBatch::decode(&raw).expect("decode"), batch);

        raw.pop();
        assert!(matches!(StorageBatch::decode(&raw), Err(Error::Codec(_))));
        assert!(matches!(
            StorageBatch::decode(&[0xff]),
            Err(Error::Codec(_))
        ));
    }

    #[test]
    fn storage_batch_encode_preallocates_exact_capacity() {
        let mut batch = StorageBatch::new();
        let expected_empty = 4usize;
        assert_eq!(batch.encode().capacity(), expected_empty);

        batch.push(StorageOp::Put {
            cf: CfKind::Meta,
            key: b"key".to_vec(),
            value: b"value".to_vec(),
        });
        batch.push(StorageOp::Delete {
            cf: CfKind::Subkey,
            key: b"del".to_vec(),
        });
        batch.push(StorageOp::DeleteRange {
            cf: CfKind::RaftMeta,
            start: b"a".to_vec(),
            end: b"zz".to_vec(),
        });
        let expected = 4 + (10 + 3 + 5) + (6 + 3) + (10 + 1 + 2);
        let raw = batch.encode();
        assert_eq!(raw.len(), expected);
        assert_eq!(raw.capacity(), expected);
        assert_eq!(StorageBatch::decode(&raw).expect("decode"), batch);
    }

    #[test]
    fn storage_op_single_slot_extraction() {
        let put_meta = StorageOp::Put {
            cf: CfKind::Meta,
            key: vec![0x01, 0x02, b'k'],
            value: vec![],
        };
        assert_eq!(put_meta.single_slot(), Some(0x0102));

        let del_sub = StorageOp::Delete {
            cf: CfKind::Subkey,
            key: vec![0x00, 0x10, b's'],
        };
        assert_eq!(del_sub.single_slot(), Some(16));

        let raft = StorageOp::Put {
            cf: CfKind::RaftMeta,
            key: vec![0x00, 0x10],
            value: vec![],
        };
        assert_eq!(raft.single_slot(), None);

        let single_range = StorageOp::DeleteRange {
            cf: CfKind::Meta,
            start: 42u16.to_be_bytes().to_vec(),
            end: 43u16.to_be_bytes().to_vec(),
        };
        assert_eq!(single_range.single_slot(), Some(42));

        let multi_range = StorageOp::DeleteRange {
            cf: CfKind::Meta,
            start: 42u16.to_be_bytes().to_vec(),
            end: 44u16.to_be_bytes().to_vec(),
        };
        assert_eq!(multi_range.single_slot(), None);
    }

    #[test]
    fn storage_batch_visit_encoded_bytes_zero_copy_roundtrip_and_corruption() {
        let mut batch = StorageBatch::new();
        batch.push(StorageOp::Put {
            cf: CfKind::Meta,
            key: vec![0x00, 0x07, b'k'],
            value: b"val".to_vec(),
        });
        batch.push(StorageOp::Delete {
            cf: CfKind::Subkey,
            key: vec![0x00, 0x07, b's'],
        });
        batch.push(StorageOp::DeleteRange {
            cf: CfKind::Meta,
            start: 8u16.to_be_bytes().to_vec(),
            end: 9u16.to_be_bytes().to_vec(),
        });

        let raw = batch.encode_bytes();
        let mut ops = Vec::new();
        StorageBatch::visit_encoded_bytes(&raw, |op| ops.push(op)).expect("visit");
        assert_eq!(ops.len(), 3);
        assert_eq!(ops[0].single_slot(), Some(7));
        assert_eq!(ops[1].single_slot(), Some(7));
        assert_eq!(ops[2].single_slot(), Some(8));

        let truncated = raw.slice(..raw.len() - 1);
        assert!(matches!(
            StorageBatch::visit_encoded_bytes(&truncated, |_| {}),
            Err(Error::Codec(_))
        ));
        let mut with_trailing = raw.to_vec();
        with_trailing.push(0);
        assert!(matches!(
            StorageBatch::visit_encoded_bytes(&Bytes::from(with_trailing), |_| {}),
            Err(Error::Codec(_))
        ));
    }
}
