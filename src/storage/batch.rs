//! 跨列族原子写批 `StorageBatch` 与二进制序列化.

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

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(4 + self.ops.len() * 24);
        out.extend_from_slice(&(self.ops.len() as u32).to_be_bytes());
        for op in &self.ops {
            encode_op(&mut out, op);
        }
        out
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
}
