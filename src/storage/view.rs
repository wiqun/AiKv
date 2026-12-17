//! 同步只读存储视图 `StoreView` 与内存事务覆盖层 `TxOverlay`.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::Arc;

use bytes::Bytes;

use crate::common::Result;
use crate::storage::batch::{CfKind, StorageBatch, StorageOp};

pub type ScanVisitor<'v> = &'v mut dyn FnMut(&[u8], &[u8]) -> Result<bool>;

pub trait StoreView: Send + Sync {
    fn get_pinned(&self, cf: CfKind, key: &[u8]) -> Result<Option<Bytes>>;
    fn multi_get_pinned(&self, cf: CfKind, keys: &[&[u8]]) -> Result<Vec<Option<Bytes>>> {
        let mut out = Vec::with_capacity(keys.len());
        for key in keys {
            out.push(self.get_pinned(cf, key)?);
        }
        Ok(out)
    }
    fn scan_range(
        &self,
        cf: CfKind,
        start: &[u8],
        end: Option<&[u8]>,
        reverse: bool,
        visitor: ScanVisitor<'_>,
    ) -> Result<()>;
    fn scan_range_uncached(
        &self,
        cf: CfKind,
        start: &[u8],
        end: Option<&[u8]>,
        reverse: bool,
        visitor: ScanVisitor<'_>,
    ) -> Result<()>;
}

impl<T: StoreView + ?Sized> StoreView for std::sync::Arc<T> {
    fn get_pinned(&self, cf: CfKind, key: &[u8]) -> Result<Option<Bytes>> {
        (**self).get_pinned(cf, key)
    }

    fn multi_get_pinned(&self, cf: CfKind, keys: &[&[u8]]) -> Result<Vec<Option<Bytes>>> {
        (**self).multi_get_pinned(cf, keys)
    }

    fn scan_range(
        &self,
        cf: CfKind,
        start: &[u8],
        end: Option<&[u8]>,
        reverse: bool,
        visitor: ScanVisitor<'_>,
    ) -> Result<()> {
        (**self).scan_range(cf, start, end, reverse, visitor)
    }

    fn scan_range_uncached(
        &self,
        cf: CfKind,
        start: &[u8],
        end: Option<&[u8]>,
        reverse: bool,
        visitor: ScanVisitor<'_>,
    ) -> Result<()> {
        (**self).scan_range_uncached(cf, start, end, reverse, visitor)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum OverlayEntry {
    Put(Vec<u8>),
    Delete,
}

/// 无生命周期绑定的 `TxOverlay` 增量写集, 供单批多命令隔离执行后合并.
#[derive(Debug, Default)]
pub struct OverlayDelta {
    cfs: [BTreeMap<Vec<u8>, OverlayEntry>; 3],
}

enum OverlayBase<'a> {
    Borrowed(&'a dyn StoreView),
    Owned(Arc<dyn StoreView>),
}

impl OverlayBase<'_> {
    fn as_view(&self) -> &dyn StoreView {
        match self {
            Self::Borrowed(v) => *v,
            Self::Owned(v) => v.as_ref(),
        }
    }
}

enum OverlayStorage {
    Map([BTreeMap<Vec<u8>, OverlayEntry>; 3]),
    Direct(StorageBatch),
}

type UndoLog = Vec<(CfKind, Vec<u8>, Option<OverlayEntry>)>;

pub struct TxOverlay<'a> {
    base: OverlayBase<'a>,
    storage: OverlayStorage,
    undo: Option<UndoLog>,
}

impl<'a> TxOverlay<'a> {
    pub fn new(base: &'a dyn StoreView) -> Self {
        Self {
            base: OverlayBase::Borrowed(base),
            storage: OverlayStorage::Map([BTreeMap::new(), BTreeMap::new(), BTreeMap::new()]),
            undo: None,
        }
    }

    /// 构造直写模式覆盖层: 跳过 `BTreeMap` 缓冲, 写操作直接追加到 `StorageBatch`.
    pub fn new_direct(base: &'a dyn StoreView) -> Self {
        Self {
            base: OverlayBase::Borrowed(base),
            storage: OverlayStorage::Direct(StorageBatch::new()),
            undo: None,
        }
    }

    /// 开启批内单条脚本保存点: 记录后续覆盖层变更前镜像, 支持单条报错精确回滚.
    pub fn begin_savepoint(&mut self) {
        self.undo = Some(Vec::new());
    }

    /// 提交当前保存点并丢弃回滚日志.
    pub fn commit_savepoint(&mut self) {
        self.undo = None;
    }

    /// 逆序回滚当前保存点期间对覆盖层的全部写入与删除.
    pub fn rollback_savepoint(&mut self) {
        if let (OverlayStorage::Map(cfs), Some(log)) = (&mut self.storage, self.undo.take()) {
            for (cf, key, prev) in log.into_iter().rev() {
                match prev {
                    Some(entry) => {
                        cfs[cf as usize].insert(key, entry);
                    }
                    None => {
                        cfs[cf as usize].remove(&key);
                    }
                }
            }
        }
    }

    pub fn put(&mut self, cf: CfKind, key: Vec<u8>, value: Vec<u8>) {
        match &mut self.storage {
            OverlayStorage::Map(cfs) => {
                if let Some(log) = &mut self.undo {
                    let prev = cfs[cf as usize].insert(key.clone(), OverlayEntry::Put(value));
                    log.push((cf, key, prev));
                } else {
                    cfs[cf as usize].insert(key, OverlayEntry::Put(value));
                }
            }
            OverlayStorage::Direct(batch) => {
                batch.push(StorageOp::Put { cf, key, value });
            }
        }
    }

    pub fn delete(&mut self, cf: CfKind, key: Vec<u8>) {
        match &mut self.storage {
            OverlayStorage::Map(cfs) => {
                if let Some(log) = &mut self.undo {
                    let prev = cfs[cf as usize].insert(key.clone(), OverlayEntry::Delete);
                    log.push((cf, key, prev));
                } else {
                    cfs[cf as usize].insert(key, OverlayEntry::Delete);
                }
            }
            OverlayStorage::Direct(batch) => {
                batch.push(StorageOp::Delete { cf, key });
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        match &self.storage {
            OverlayStorage::Map(cfs) => cfs.iter().all(BTreeMap::is_empty),
            OverlayStorage::Direct(batch) => batch.is_empty(),
        }
    }

    /// 导出无生命周期绑定的增量写集 (用于多命令合批时释放对基底 `TxOverlay` 的借用).
    pub fn into_delta(self) -> OverlayDelta {
        match self.storage {
            OverlayStorage::Map(cfs) => OverlayDelta { cfs },
            OverlayStorage::Direct(batch) => {
                let mut cfs = [BTreeMap::new(), BTreeMap::new(), BTreeMap::new()];
                for op in batch.into_ops() {
                    match op {
                        StorageOp::Put { cf, key, value } => {
                            cfs[cf as usize].insert(key, OverlayEntry::Put(value));
                        }
                        StorageOp::Delete { cf, key } => {
                            cfs[cf as usize].insert(key, OverlayEntry::Delete);
                        }
                        StorageOp::DeleteRange { .. } => {}
                    }
                }
                OverlayDelta { cfs }
            }
        }
    }

    /// 将子命令产出的 `OverlayDelta` 合并入当前覆盖层.
    pub fn merge_delta(&mut self, delta: OverlayDelta) {
        if let OverlayStorage::Map(cfs) = &mut self.storage {
            for (dst, src) in cfs.iter_mut().zip(delta.cfs) {
                dst.extend(src);
            }
        }
    }

    pub fn into_batch(self) -> StorageBatch {
        match self.storage {
            OverlayStorage::Direct(batch) => batch,
            OverlayStorage::Map(cfs) => {
                let mut batch = StorageBatch::new();
                for (idx, map) in cfs.into_iter().enumerate() {
                    let cf = match idx {
                        0 => CfKind::Meta,
                        1 => CfKind::Subkey,
                        _ => CfKind::RaftMeta,
                    };
                    for (key, entry) in map {
                        match entry {
                            OverlayEntry::Put(value) => {
                                batch.push(StorageOp::Put { cf, key, value })
                            }
                            OverlayEntry::Delete => batch.push(StorageOp::Delete { cf, key }),
                        }
                    }
                }
                batch
            }
        }
    }

    fn scan_with_cache(
        &self,
        cf: CfKind,
        start: &[u8],
        end: Option<&[u8]>,
        reverse: bool,
        fill_cache: bool,
        visitor: ScanVisitor<'_>,
    ) -> Result<()> {
        let base = self.base.as_view();
        let OverlayStorage::Map(cfs) = &self.storage else {
            return scan_base(base, cf, start, end, reverse, fill_cache, visitor);
        };
        let map = &cfs[cf as usize];
        if map.is_empty() {
            return scan_base(base, cf, start, end, reverse, fill_cache, visitor);
        }
        let ov_items: Vec<(&[u8], &OverlayEntry)> = collect_overlay_range(map, start, end, reverse);
        if ov_items.is_empty() {
            return scan_base(base, cf, start, end, reverse, fill_cache, visitor);
        }
        merge_scan_with_overlay(
            base, cf, start, end, reverse, fill_cache, &ov_items, visitor,
        )
    }
}

fn scan_base(
    base: &dyn StoreView,
    cf: CfKind,
    start: &[u8],
    end: Option<&[u8]>,
    reverse: bool,
    fill_cache: bool,
    visitor: ScanVisitor<'_>,
) -> Result<()> {
    if fill_cache {
        base.scan_range(cf, start, end, reverse, visitor)
    } else {
        base.scan_range_uncached(cf, start, end, reverse, visitor)
    }
}

impl TxOverlay<'static> {
    pub fn from_arc(base: Arc<dyn StoreView>) -> Self {
        Self {
            base: OverlayBase::Owned(base),
            storage: OverlayStorage::Map([BTreeMap::new(), BTreeMap::new(), BTreeMap::new()]),
            undo: None,
        }
    }
}

impl StoreView for TxOverlay<'_> {
    fn get_pinned(&self, cf: CfKind, key: &[u8]) -> Result<Option<Bytes>> {
        if let OverlayStorage::Map(cfs) = &self.storage
            && let Some(entry) = cfs[cf as usize].get(key)
        {
            return match entry {
                OverlayEntry::Put(v) => Ok(Some(Bytes::copy_from_slice(v))),
                OverlayEntry::Delete => Ok(None),
            };
        }
        self.base.as_view().get_pinned(cf, key)
    }

    fn multi_get_pinned(&self, cf: CfKind, keys: &[&[u8]]) -> Result<Vec<Option<Bytes>>> {
        if let OverlayStorage::Map(cfs) = &self.storage
            && !cfs[cf as usize].is_empty()
        {
            let mut out = Vec::with_capacity(keys.len());
            for key in keys {
                out.push(self.get_pinned(cf, key)?);
            }
            return Ok(out);
        }
        self.base.as_view().multi_get_pinned(cf, keys)
    }

    fn scan_range(
        &self,
        cf: CfKind,
        start: &[u8],
        end: Option<&[u8]>,
        reverse: bool,
        visitor: ScanVisitor<'_>,
    ) -> Result<()> {
        self.scan_with_cache(cf, start, end, reverse, true, visitor)
    }

    fn scan_range_uncached(
        &self,
        cf: CfKind,
        start: &[u8],
        end: Option<&[u8]>,
        reverse: bool,
        visitor: ScanVisitor<'_>,
    ) -> Result<()> {
        self.scan_with_cache(cf, start, end, reverse, false, visitor)
    }
}

fn collect_overlay_range<'m>(
    map: &'m BTreeMap<Vec<u8>, OverlayEntry>,
    start: &[u8],
    end: Option<&[u8]>,
    reverse: bool,
) -> Vec<(&'m [u8], &'m OverlayEntry)> {
    if end.is_some_and(|e| e <= start) {
        return Vec::new();
    }
    let end_bound = end.map_or(Bound::Unbounded, Bound::Excluded);
    let mut items: Vec<(&[u8], &OverlayEntry)> = map
        .range::<[u8], _>((Bound::Included(start), end_bound))
        .map(|(k, v)| (k.as_slice(), v))
        .collect();
    if reverse {
        items.reverse();
    }
    items
}

#[allow(clippy::too_many_arguments)]
fn merge_scan_with_overlay(
    base: &dyn StoreView,
    cf: CfKind,
    start: &[u8],
    end: Option<&[u8]>,
    reverse: bool,
    fill_cache: bool,
    ov_items: &[(&[u8], &OverlayEntry)],
    visitor: ScanVisitor<'_>,
) -> Result<()> {
    let mut ov_idx = 0usize;
    let mut stopped = false;
    scan_base(base, cf, start, end, reverse, fill_cache, &mut |bk, bv| {
        if let Some(cont) = step_overlay(ov_items, &mut ov_idx, bk, reverse, visitor, &mut stopped)?
        {
            return Ok(cont);
        }
        let cont = visitor(bk, bv)?;
        stopped = !cont;
        Ok(cont)
    })?;
    if !stopped {
        for &(ok, ov) in &ov_items[ov_idx..] {
            if let OverlayEntry::Put(val) = ov
                && !visitor(ok, val)?
            {
                break;
            }
        }
    }
    Ok(())
}

fn step_overlay(
    ov_items: &[(&[u8], &OverlayEntry)],
    ov_idx: &mut usize,
    bk: &[u8],
    reverse: bool,
    visitor: ScanVisitor<'_>,
    stopped: &mut bool,
) -> Result<Option<bool>> {
    while *ov_idx < ov_items.len() {
        let (ok, ov) = ov_items[*ov_idx];
        let ord = if reverse {
            ok.cmp(bk).reverse()
        } else {
            ok.cmp(bk)
        };
        if ord == Ordering::Greater {
            break;
        }
        *ov_idx += 1;
        if let OverlayEntry::Put(val) = ov
            && !visitor(ok, val)?
        {
            *stopped = true;
            return Ok(Some(false));
        }
        if ord == Ordering::Equal {
            return Ok(Some(true));
        }
    }
    Ok(None)
}

#[cfg(test)]
pub(crate) mod tests {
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
    fn tx_overlay_delta_merge_and_drop_isolation() {
        let base = MemStoreView::default();
        base.insert(CfKind::Meta, b"k1", b"v1");
        let mut batch_ov = TxOverlay::new(&base);

        // 第一条命令成功并合入
        let mut cmd1 = TxOverlay::new(&batch_ov);
        cmd1.put(CfKind::Meta, b"k1".to_vec(), b"v1_next".to_vec());
        cmd1.put(CfKind::Subkey, b"s1".to_vec(), b"sv1".to_vec());
        let d1 = cmd1.into_delta();
        batch_ov.merge_delta(d1);

        // 第二条命令读取到前一条的修改, 但随后丢弃 delta 模拟报错回滚
        let mut cmd2 = TxOverlay::new(&batch_ov);
        assert_eq!(
            cmd2.get_pinned(CfKind::Meta, b"k1").expect("read1"),
            Some(Bytes::from_static(b"v1_next"))
        );
        cmd2.put(CfKind::Meta, b"k1".to_vec(), b"bad".to_vec());
        let d2 = cmd2.into_delta();
        drop(d2);

        assert_eq!(
            batch_ov.get_pinned(CfKind::Meta, b"k1").expect("still1"),
            Some(Bytes::from_static(b"v1_next"))
        );
        let batch = batch_ov.into_batch();
        assert_eq!(batch.len(), 2);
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
}
