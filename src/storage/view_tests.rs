use std::collections::BTreeMap;

use parking_lot::RwLock;

use super::*;
use crate::storage::batch::StorageOp;

#[derive(Default)]
pub(crate) struct MemStoreView {
    cfs: [RwLock<BTreeMap<Vec<u8>, Vec<u8>>>; 3],
}

impl MemStoreView {
    pub(crate) fn insert(&self, cf: CfKind, key: &[u8], val: &[u8]) {
        self.cfs[cf as usize]
            .write()
            .insert(key.to_vec(), val.to_vec());
    }

    pub(crate) fn apply_batch(&self, batch: &crate::storage::batch::StorageBatch) {
        for op in batch.ops() {
            match op {
                StorageOp::Put { cf, key, value } => {
                    self.cfs[*cf as usize]
                        .write()
                        .insert(key.clone(), value.clone());
                }
                StorageOp::Delete { cf, key } => {
                    self.cfs[*cf as usize].write().remove(key);
                }
                StorageOp::DeleteRange { cf, start, end } => {
                    self.cfs[*cf as usize].write().retain(|k, _| {
                        k.as_slice() < start.as_slice() || k.as_slice() >= end.as_slice()
                    });
                }
            }
        }
    }
}

impl StoreView for MemStoreView {
    fn get_pinned(&self, cf: CfKind, key: &[u8]) -> Result<Option<Bytes>> {
        Ok(self.cfs[cf as usize]
            .read()
            .get(key)
            .cloned()
            .map(Bytes::from))
    }

    fn scan_range(
        &self,
        cf: CfKind,
        start: &[u8],
        end: Option<&[u8]>,
        reverse: bool,
        visitor: &mut dyn FnMut(&[u8], &[u8]) -> Result<bool>,
    ) -> Result<()> {
        let guard = self.cfs[cf as usize].read();
        let items: Vec<(Vec<u8>, Vec<u8>)> = guard
            .iter()
            .filter(|(k, _)| k.as_slice() >= start && end.is_none_or(|e| k.as_slice() < e))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let iter: Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)>> = if reverse {
            Box::new(items.into_iter().rev())
        } else {
            Box::new(items.into_iter())
        };
        for (k, v) in iter {
            if !visitor(&k, &v)? {
                break;
            }
        }
        Ok(())
    }

    fn scan_range_uncached(
        &self,
        cf: CfKind,
        start: &[u8],
        end: Option<&[u8]>,
        reverse: bool,
        visitor: &mut dyn FnMut(&[u8], &[u8]) -> Result<bool>,
    ) -> Result<()> {
        self.scan_range(cf, start, end, reverse, visitor)
    }
}

#[test]
fn tx_overlay_read_scan_merge_and_drop_rollback() {
    let base = MemStoreView::default();
    base.insert(CfKind::Meta, b"k1", b"v1");
    base.insert(CfKind::Meta, b"k2", b"v2");
    base.insert(CfKind::Meta, b"k4", b"v4");

    let mut overlay = TxOverlay::new(&base);
    assert_eq!(
        overlay.get_pinned(CfKind::Meta, b"k1").expect("k1"),
        Some(Bytes::from_static(b"v1"))
    );

    overlay.put(CfKind::Meta, b"k2".to_vec(), b"v2_new".to_vec());
    overlay.put(CfKind::Meta, b"k3".to_vec(), b"v3".to_vec());
    overlay.delete(CfKind::Meta, b"k1".to_vec());
    assert_eq!(overlay.get_pinned(CfKind::Meta, b"k1").expect("del"), None);
    assert_eq!(
        overlay.get_pinned(CfKind::Meta, b"k2").expect("mod"),
        Some(Bytes::from_static(b"v2_new"))
    );

    let mut fwd = Vec::new();
    overlay
        .scan_range(CfKind::Meta, b"k1", Some(b"k5"), false, &mut |k, v| {
            fwd.push((k.to_vec(), v.to_vec()));
            Ok(true)
        })
        .expect("fwd");
    assert_eq!(
        fwd,
        vec![
            (b"k2".to_vec(), b"v2_new".to_vec()),
            (b"k3".to_vec(), b"v3".to_vec()),
            (b"k4".to_vec(), b"v4".to_vec()),
        ]
    );

    let mut rev = Vec::new();
    overlay
        .scan_range(CfKind::Meta, b"k1", Some(b"k5"), true, &mut |k, v| {
            rev.push((k.to_vec(), v.to_vec()));
            Ok(rev.len() < 2)
        })
        .expect("rev");
    assert_eq!(
        rev,
        vec![
            (b"k4".to_vec(), b"v4".to_vec()),
            (b"k3".to_vec(), b"v3".to_vec()),
        ]
    );

    overlay.put(CfKind::Meta, b"k3".to_vec(), b"v3_final".to_vec());
    let batch = overlay.into_batch();
    assert_eq!(batch.len(), 3);
    assert!(matches!(batch.ops()[0], StorageOp::Delete { .. }));
    assert_eq!(
        base.get_pinned(CfKind::Meta, b"k1").expect("base"),
        Some(Bytes::from_static(b"v1"))
    );
}

#[test]
fn tx_overlay_direct_indexed_read_scan_and_truncate() {
    let base = MemStoreView::default();
    base.insert(CfKind::Meta, b"k1", b"v1");
    base.insert(CfKind::Meta, b"k3", b"v3");
    let mut ov = TxOverlay::new_direct_indexed(&base);
    assert_eq!(
        ov.get_pinned(CfKind::Meta, b"k1").expect("base read"),
        Some(Bytes::from_static(b"v1"))
    );
    ov.put(CfKind::Meta, b"k1".to_vec(), b"v1_new".to_vec());
    ov.put(CfKind::Subkey, b"s1".to_vec(), b"sv1".to_vec());
    ov.delete(CfKind::Meta, b"k3".to_vec());
    assert_eq!(
        ov.get_pinned(CfKind::Meta, b"k1").expect("overlay read"),
        Some(Bytes::from_static(b"v1_new"))
    );
    assert_eq!(
        ov.get_pinned(CfKind::Meta, b"k3").expect("delete read"),
        None
    );
    assert_eq!(
        ov.get_pinned(CfKind::Subkey, b"s1").expect("subkey read"),
        Some(Bytes::from_static(b"sv1"))
    );
    let before = ov.op_len();
    assert_eq!(before, 3);
    ov.put(CfKind::Meta, b"bad".to_vec(), b"bad".to_vec());
    ov.delete(CfKind::Meta, b"k1".to_vec());
    assert_eq!(ov.op_len(), before + 2);
    ov.truncate_to(before);
    assert_eq!(ov.op_len(), before);
    assert_eq!(
        ov.get_pinned(CfKind::Meta, b"k1").expect("restored read"),
        Some(Bytes::from_static(b"v1_new"))
    );
    assert_eq!(ov.get_pinned(CfKind::Meta, b"bad").expect("bad read"), None);

    let mut forward = Vec::new();
    ov.scan_range(CfKind::Meta, b"k1", Some(b"k4"), false, &mut |k, v| {
        forward.push((k.to_vec(), v.to_vec()));
        Ok(true)
    })
    .expect("scan forward");
    assert_eq!(forward, vec![(b"k1".to_vec(), b"v1_new".to_vec())]);
    let mut reverse = Vec::new();
    ov.scan_range(CfKind::Meta, b"k1", Some(b"k4"), true, &mut |k, v| {
        reverse.push((k.to_vec(), v.to_vec()));
        Ok(true)
    })
    .expect("scan reverse");
    assert_eq!(reverse, forward);
    assert_eq!(ov.into_batch().len(), before);
}

#[test]
fn tx_overlay_direct_truncate_restores_batch_and_approx_bytes() {
    let base = MemStoreView::default();
    base.insert(CfKind::Meta, b"k1", b"v1");
    let mut ov = TxOverlay::new_direct(&base);
    ov.put(CfKind::Meta, b"k1".to_vec(), b"v1_next".to_vec());
    let mark = ov.op_len();
    let bytes_mark = ov.approx_write_bytes();
    ov.put(CfKind::Meta, b"k2".to_vec(), b"bad".to_vec());
    ov.delete(CfKind::Meta, b"k1".to_vec());
    assert!(ov.op_len() > mark);
    assert!(ov.approx_write_bytes() > bytes_mark);
    ov.truncate_to(mark);
    assert_eq!(ov.op_len(), mark);
    assert_eq!(ov.approx_write_bytes(), bytes_mark);
    let batch = ov.into_batch();
    assert_eq!(batch.len(), mark);
    assert!(matches!(
        &batch.ops()[0],
        StorageOp::Put { key, value, .. } if key == &b"k1".to_vec() && value == b"v1_next"
    ));
}

#[test]
fn tx_overlay_direct_indexed_batch_rollback_and_visibility() {
    let base = MemStoreView::default();
    base.insert(CfKind::Meta, b"k1", b"v1");
    let mut ov = TxOverlay::new_direct_indexed(&base);
    ov.put(CfKind::Meta, b"k1".to_vec(), b"v1_next".to_vec());
    ov.put(CfKind::Subkey, b"s1".to_vec(), b"sv1".to_vec());
    let mark = ov.op_len();
    let bytes_mark = ov.approx_write_bytes();
    ov.put(CfKind::Meta, b"k2".to_vec(), b"bad".to_vec());
    ov.delete(CfKind::Meta, b"k1".to_vec());
    assert_eq!(
        ov.get_pinned(CfKind::Meta, b"k2").expect("k2"),
        Some(Bytes::from_static(b"bad"))
    );
    assert_eq!(ov.get_pinned(CfKind::Meta, b"k1").expect("k1"), None);
    ov.truncate_to(mark);
    assert_eq!(ov.op_len(), mark);
    assert_eq!(ov.approx_write_bytes(), bytes_mark);
    assert_eq!(
        ov.get_pinned(CfKind::Meta, b"k1").expect("k1 restored"),
        Some(Bytes::from_static(b"v1_next"))
    );
    assert_eq!(
        ov.get_pinned(CfKind::Meta, b"k2").expect("k2 rolled back"),
        None
    );
    assert_eq!(
        ov.get_pinned(CfKind::Subkey, b"s1").expect("s1 kept"),
        Some(Bytes::from_static(b"sv1"))
    );
    let batch = ov.into_batch();
    assert_eq!(batch.len(), mark);
}

#[test]
fn tx_overlay_savepoint_commit_and_rollback() {
    let base = MemStoreView::default();
    base.insert(CfKind::Meta, b"k3", b"v3_base");
    let mut ov = TxOverlay::new(&base);

    // 先写入 k1 并提交保存点
    ov.begin_savepoint();
    ov.put(CfKind::Meta, b"k1".to_vec(), b"v1".to_vec());
    ov.commit_savepoint();

    // 开启新保存点: 覆写 k1, 新增 k2, 删除 k3, 再整组回滚
    ov.begin_savepoint();
    ov.put(CfKind::Meta, b"k1".to_vec(), b"v1_bad".to_vec());
    ov.put(CfKind::Meta, b"k2".to_vec(), b"v2_bad".to_vec());
    ov.delete(CfKind::Meta, b"k3".to_vec());
    assert_eq!(
        ov.get_pinned(CfKind::Meta, b"k1").expect("in-sp k1"),
        Some(Bytes::from_static(b"v1_bad"))
    );
    assert_eq!(ov.get_pinned(CfKind::Meta, b"k3").expect("in-sp k3"), None);

    ov.rollback_savepoint();
    assert_eq!(
        ov.get_pinned(CfKind::Meta, b"k1").expect("after k1"),
        Some(Bytes::from_static(b"v1"))
    );
    assert_eq!(ov.get_pinned(CfKind::Meta, b"k2").expect("after k2"), None);
    assert_eq!(
        ov.get_pinned(CfKind::Meta, b"k3").expect("after k3"),
        Some(Bytes::from_static(b"v3_base"))
    );
    let batch = ov.into_batch();
    assert_eq!(batch.len(), 1);
}
