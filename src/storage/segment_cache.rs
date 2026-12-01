//! 稀疏脏段缓存 `SegmentCache` (围绕单逻辑键按需加载与写回 `4 KiB` 分块).

use std::collections::BTreeMap;

use crate::codec::{SubkeyTag, chunk_index_and_offset, encode_subkey};
use crate::common::{CHUNKED_STRING_SEGMENT_BYTES, Result};
use crate::storage::batch::CfKind;
use crate::storage::view::{StoreView, TxOverlay};

#[derive(Debug)]
pub struct SegmentCache {
    user_key: Vec<u8>,
    version: u64,
    byte_len: u64,
    segments: BTreeMap<u64, Vec<u8>>,
    dirty: BTreeMap<u64, bool>,
}

impl SegmentCache {
    pub fn new(user_key: Vec<u8>, version: u64, byte_len: u64) -> Self {
        Self {
            user_key,
            version,
            byte_len,
            segments: BTreeMap::new(),
            dirty: BTreeMap::new(),
        }
    }

    pub fn byte_len(&self) -> u64 {
        self.byte_len
    }

    pub fn read_range(
        &mut self,
        view: &dyn StoreView,
        offset: usize,
        len: usize,
    ) -> Result<Vec<u8>> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let mut out = vec![0u8; len];
        let mut written = 0usize;
        while written < len {
            let (seg_idx, seg_off) = chunk_index_and_offset(offset + written);
            let avail = (CHUNKED_STRING_SEGMENT_BYTES - seg_off).min(len - written);
            let seg = self.load_segment(view, seg_idx)?;
            out[written..written + avail].copy_from_slice(&seg[seg_off..seg_off + avail]);
            written += avail;
        }
        Ok(out)
    }

    pub fn write_range(&mut self, view: &dyn StoreView, offset: usize, data: &[u8]) -> Result<()> {
        let mut consumed = 0usize;
        while consumed < data.len() {
            let (seg_idx, seg_off) = chunk_index_and_offset(offset + consumed);
            let avail = (CHUNKED_STRING_SEGMENT_BYTES - seg_off).min(data.len() - consumed);
            self.load_segment(view, seg_idx)?;
            if let Some(seg) = self.segments.get_mut(&seg_idx) {
                seg[seg_off..seg_off + avail].copy_from_slice(&data[consumed..consumed + avail]);
            }
            self.dirty.insert(seg_idx, true);
            consumed += avail;
        }
        let end_len = offset.saturating_add(data.len()) as u64;
        if end_len > self.byte_len {
            self.byte_len = end_len;
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn get_byte(&mut self, view: &dyn StoreView, offset: usize) -> Result<u8> {
        let (seg_idx, seg_off) = chunk_index_and_offset(offset);
        let seg = self.load_segment(view, seg_idx)?;
        Ok(seg[seg_off])
    }

    #[cfg(test)]
    pub fn set_byte(&mut self, view: &dyn StoreView, offset: usize, val: u8) -> Result<()> {
        self.write_range(view, offset, &[val])
    }

    pub fn flush_into(self, overlay: &mut TxOverlay<'_>) {
        for (seg_idx, is_dirty) in self.dirty {
            if !is_dirty {
                continue;
            }
            let Some(data) = self.segments.get(&seg_idx) else {
                continue;
            };
            let sk = encode_subkey(
                &self.user_key,
                self.version,
                SubkeyTag::Chunk,
                &seg_idx.to_be_bytes(),
            );
            if data.iter().all(|&b| b == 0) {
                overlay.delete(CfKind::Subkey, sk);
            } else {
                overlay.put(CfKind::Subkey, sk, data.clone());
            }
        }
    }

    fn load_segment(&mut self, view: &dyn StoreView, seg_idx: u64) -> Result<&[u8]> {
        if !self.segments.contains_key(&seg_idx) {
            let sk = encode_subkey(
                &self.user_key,
                self.version,
                SubkeyTag::Chunk,
                &seg_idx.to_be_bytes(),
            );
            let mut buf = vec![0u8; CHUNKED_STRING_SEGMENT_BYTES];
            if let Some(raw) = view.get_pinned(CfKind::Subkey, &sk)? {
                let copy_len = raw.len().min(CHUNKED_STRING_SEGMENT_BYTES);
                buf[..copy_len].copy_from_slice(&raw[..copy_len]);
            }
            self.segments.insert(seg_idx, buf);
        }
        Ok(self.segments.get(&seg_idx).map_or(&[], Vec::as_slice))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::CHUNKED_STRING_SEGMENT_BYTES;
    use crate::storage::batch::{CfKind, StorageOp};
    use crate::storage::view::tests::MemStoreView;

    #[test]
    fn sparse_read_partial_write_and_zero_hole_cleanup() {
        let base = MemStoreView::default();
        let mut overlay = TxOverlay::new(&base);
        let user_key = b"big:{1}:state";
        let mut cache = SegmentCache::new(user_key.to_vec(), 99, 0);

        let offset = 1_572_864 - 12;
        cache
            .write_range(&overlay, offset, b"123456789012")
            .expect("write");
        assert_eq!(cache.byte_len(), 1_572_864);
        assert_eq!(
            cache.read_range(&overlay, 0, 8).expect("hole"),
            vec![0u8; 8]
        );
        assert_eq!(
            cache.read_range(&overlay, offset, 12).expect("read"),
            b"123456789012"
        );
        cache.flush_into(&mut overlay);
        let batch = overlay.into_batch();
        assert_eq!(batch.len(), 1);
        assert!(matches!(
            batch.ops()[0],
            StorageOp::Put {
                cf: CfKind::Subkey,
                ..
            }
        ));

        for op in batch.ops() {
            if let StorageOp::Put { cf, key, value } = op {
                base.insert(*cf, key, value);
            }
        }
        let mut ov2 = TxOverlay::new(&base);
        let mut cache2 = SegmentCache::new(user_key.to_vec(), 99, 1_572_864);
        cache2
            .write_range(&ov2, offset, &[0u8; 12])
            .expect("zero out");
        cache2.flush_into(&mut ov2);
        let b2 = ov2.into_batch();
        assert_eq!(b2.len(), 1);
        assert!(matches!(
            b2.ops()[0],
            StorageOp::Delete {
                cf: CfKind::Subkey,
                ..
            }
        ));

        let ov3 = TxOverlay::new(&base);
        let mut cache3 = SegmentCache::new(user_key.to_vec(), 100, 0);
        cache3
            .write_range(&ov3, CHUNKED_STRING_SEGMENT_BYTES - 2, b"ABCD")
            .expect("cross");
        assert_eq!(
            cache3
                .read_range(&ov3, CHUNKED_STRING_SEGMENT_BYTES - 2, 4)
                .expect("cross read"),
            b"ABCD"
        );
        cache3.set_byte(&ov3, 10, 0x5A).expect("set_byte");
        assert_eq!(cache3.get_byte(&ov3, 10).expect("get_byte"), 0x5A);
    }
}
