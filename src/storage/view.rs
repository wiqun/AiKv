//! 同步只读存储视图 `StoreView` 与内存事务覆盖层 `TxOverlay`.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::Arc;

use bytes::Bytes;
use rustc_hash::FxHashMap;

use crate::codec::decode_meta_header;
use crate::common::{Result, ServerMetrics};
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
    DirectIndexed {
        batch: StorageBatch,
        index: [FxHashMap<Vec<u8>, usize>; 3],
    },
}

type UndoLog = Vec<(CfKind, Vec<u8>, Option<OverlayEntry>)>;

pub struct TxOverlay<'a> {
    base: OverlayBase<'a>,
    storage: OverlayStorage,
    undo: Option<UndoLog>,
    approx_write_bytes: usize,
    read_metrics: Option<(&'a ServerMetrics, u64)>,
}

impl<'a> TxOverlay<'a> {
    pub fn new(base: &'a dyn StoreView) -> Self {
        Self {
            base: OverlayBase::Borrowed(base),
            storage: OverlayStorage::Map([BTreeMap::new(), BTreeMap::new(), BTreeMap::new()]),
            undo: None,
            approx_write_bytes: 0,
            read_metrics: None,
        }
    }

    /// 构造直写模式覆盖层: 跳过 `BTreeMap` 缓冲, 写操作直接追加到 `StorageBatch`.
    pub fn new_direct(base: &'a dyn StoreView) -> Self {
        Self {
            base: OverlayBase::Borrowed(base),
            storage: OverlayStorage::Direct(StorageBatch::new()),
            undo: None,
            approx_write_bytes: 0,
            read_metrics: None,
        }
    }

    /// 构造带只读 keyspace 命中/未命中统计的直写覆盖层, 将原 `ReadLookupView` 双层包装收敛为单层.
    pub(crate) fn new_direct_tracked(
        base: &'a dyn StoreView,
        metrics: &'a ServerMetrics,
        now_ms: u64,
    ) -> Self {
        Self {
            base: OverlayBase::Borrowed(base),
            storage: OverlayStorage::Direct(StorageBatch::new()),
            undo: None,
            approx_write_bytes: 0,
            read_metrics: Some((metrics, now_ms)),
        }
    }

    /// 构造带轻量索引的直写覆盖层: 写操作直接追加 `StorageBatch`, 同时维护键到最新操作下标的索引,
    /// 使同批后续命令可读到自己之前的写入而不必复制整份 `BTreeMap` 覆盖层.
    pub fn new_direct_indexed(base: &'a dyn StoreView) -> Self {
        Self {
            base: OverlayBase::Borrowed(base),
            storage: OverlayStorage::DirectIndexed {
                batch: StorageBatch::new(),
                index: std::array::from_fn(|_| FxHashMap::default()),
            },
            undo: None,
            approx_write_bytes: 0,
            read_metrics: None,
        }
    }

    /// 当前已累积写集的估算字节数 (`O(1)`, 供 Lua 批写防 `EntryTooLarge` 门禁使用).
    #[inline]
    pub fn approx_write_bytes(&self) -> usize {
        self.approx_write_bytes
    }

    /// 当前已累积的写入操作数 (仅直写模式精确统计; `Map` 模式按去重键数近似).
    pub fn op_len(&self) -> usize {
        match &self.storage {
            OverlayStorage::Direct(batch) | OverlayStorage::DirectIndexed { batch, .. } => {
                batch.len()
            }
            OverlayStorage::Map(cfs) => cfs.iter().map(BTreeMap::len).sum(),
        }
    }

    /// 截断到此前记录的操作数, 并重建直写索引 (用于批内单条命令报错回滚).
    pub fn truncate_to(&mut self, len: usize) {
        if let OverlayStorage::DirectIndexed { batch, index } = &mut self.storage {
            batch.truncate(len);
            for map in index.iter_mut() {
                map.clear();
            }
            for (idx, op) in batch.ops().iter().enumerate() {
                if let StorageOp::Put { cf, key, .. } | StorageOp::Delete { cf, key } = op {
                    index[*cf as usize].insert(key.clone(), idx);
                }
            }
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
                let removed = match prev {
                    Some(entry) => cfs[cf as usize].insert(key.clone(), entry),
                    None => cfs[cf as usize].remove(&key),
                };
                if let Some(OverlayEntry::Put(ref v)) = removed {
                    self.approx_write_bytes = self
                        .approx_write_bytes
                        .saturating_sub(key.len().saturating_add(v.len()));
                } else if removed.is_some() {
                    self.approx_write_bytes = self.approx_write_bytes.saturating_sub(key.len());
                }
            }
        }
    }

    pub fn put(&mut self, cf: CfKind, key: Vec<u8>, value: Vec<u8>) {
        self.approx_write_bytes = self
            .approx_write_bytes
            .saturating_add(key.len().saturating_add(value.len()));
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
            OverlayStorage::DirectIndexed { batch, index } => {
                let idx = batch.len();
                let key_idx = key.clone();
                batch.push(StorageOp::Put { cf, key, value });
                index[cf as usize].insert(key_idx, idx);
            }
        }
    }

    pub fn delete(&mut self, cf: CfKind, key: Vec<u8>) {
        self.approx_write_bytes = self.approx_write_bytes.saturating_add(key.len());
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
            OverlayStorage::DirectIndexed { batch, index } => {
                let idx = batch.len();
                let key_idx = key.clone();
                batch.push(StorageOp::Delete { cf, key });
                index[cf as usize].insert(key_idx, idx);
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        match &self.storage {
            OverlayStorage::Map(cfs) => cfs.iter().all(BTreeMap::is_empty),
            OverlayStorage::Direct(batch) | OverlayStorage::DirectIndexed { batch, .. } => {
                batch.is_empty()
            }
        }
    }

    /// 导出无生命周期绑定的增量写集 (用于多命令合批时释放对基底 `TxOverlay` 的借用).
    pub fn into_delta(self) -> OverlayDelta {
        match self.storage {
            OverlayStorage::Map(cfs) => OverlayDelta { cfs },
            OverlayStorage::Direct(batch) | OverlayStorage::DirectIndexed { batch, .. } => {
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
            OverlayStorage::Direct(batch) | OverlayStorage::DirectIndexed { batch, .. } => batch,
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
        match &self.storage {
            OverlayStorage::Direct(_) => {
                scan_base(base, cf, start, end, reverse, fill_cache, visitor)
            }
            OverlayStorage::Map(cfs) => {
                let map = &cfs[cf as usize];
                if map.is_empty() {
                    return scan_base(base, cf, start, end, reverse, fill_cache, visitor);
                }
                let ov_items: Vec<(&[u8], &OverlayEntry)> =
                    collect_overlay_range(map, start, end, reverse);
                if ov_items.is_empty() {
                    return scan_base(base, cf, start, end, reverse, fill_cache, visitor);
                }
                merge_scan_with_overlay(
                    base, cf, start, end, reverse, fill_cache, &ov_items, visitor,
                )
            }
            OverlayStorage::DirectIndexed { batch, index } => {
                let map = &index[cf as usize];
                if map.is_empty() {
                    return scan_base(base, cf, start, end, reverse, fill_cache, visitor);
                }
                if end.is_some_and(|e| e <= start) {
                    return Ok(());
                }
                let end_bound = end.map_or(Bound::Unbounded, Bound::Excluded);
                let mut ov_items: Vec<(&[u8], &StorageOp)> = map
                    .iter()
                    .filter(|(k, _)| {
                        k.as_slice() >= start
                            && !matches!(end_bound, Bound::Excluded(e) if k.as_slice() >= e)
                    })
                    .map(|(k, &idx)| (k.as_slice(), &batch.ops()[idx]))
                    .collect();
                if ov_items.is_empty() {
                    return scan_base(base, cf, start, end, reverse, fill_cache, visitor);
                }
                ov_items.sort_unstable_by(|a, b| a.0.cmp(b.0));
                if reverse {
                    ov_items.reverse();
                }
                merge_direct_scan_with_overlay(
                    base, cf, start, end, reverse, fill_cache, &ov_items, visitor,
                )
            }
        }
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
            approx_write_bytes: 0,
            read_metrics: None,
        }
    }
}

impl TxOverlay<'_> {
    fn get_pinned_untracked(&self, cf: CfKind, key: &[u8]) -> Result<Option<Bytes>> {
        match &self.storage {
            OverlayStorage::Map(cfs) => {
                if let Some(entry) = cfs[cf as usize].get(key) {
                    return match entry {
                        OverlayEntry::Put(v) => Ok(Some(Bytes::copy_from_slice(v))),
                        OverlayEntry::Delete => Ok(None),
                    };
                }
            }
            OverlayStorage::DirectIndexed { batch, index } => {
                if let Some(&idx) = index[cf as usize].get(key) {
                    match &batch.ops()[idx] {
                        StorageOp::Put { value, .. } => {
                            return Ok(Some(Bytes::copy_from_slice(value)));
                        }
                        StorageOp::Delete { .. } => return Ok(None),
                        StorageOp::DeleteRange { .. } => {}
                    }
                }
            }
            OverlayStorage::Direct(_) => {}
        }
        self.base.as_view().get_pinned(cf, key)
    }

    fn record_meta_result(&self, cf: CfKind, raw: Option<&Bytes>) {
        if cf != CfKind::Meta {
            return;
        }
        let Some((metrics, now_ms)) = self.read_metrics else {
            return;
        };
        let hit = raw.is_some_and(|bytes| {
            decode_meta_header(bytes)
                .is_ok_and(|hdr| !(hdr.expire_ms > 0 && hdr.expire_ms <= now_ms))
        });
        if hit {
            metrics.record_keyspace_hit();
        } else {
            metrics.record_keyspace_miss();
        }
    }
}

impl StoreView for TxOverlay<'_> {
    fn get_pinned(&self, cf: CfKind, key: &[u8]) -> Result<Option<Bytes>> {
        let res = self.get_pinned_untracked(cf, key);
        if let Ok(ref raw) = res {
            self.record_meta_result(cf, raw.as_ref());
        }
        res
    }

    fn multi_get_pinned(&self, cf: CfKind, keys: &[&[u8]]) -> Result<Vec<Option<Bytes>>> {
        let has_overlay = match &self.storage {
            OverlayStorage::Map(cfs) => !cfs[cf as usize].is_empty(),
            OverlayStorage::DirectIndexed { index, .. } => !index[cf as usize].is_empty(),
            OverlayStorage::Direct(_) => false,
        };
        if has_overlay {
            let mut out = Vec::with_capacity(keys.len());
            for key in keys {
                out.push(self.get_pinned(cf, key)?);
            }
            return Ok(out);
        }
        let res = self.base.as_view().multi_get_pinned(cf, keys)?;
        if self.read_metrics.is_some() {
            for raw in &res {
                self.record_meta_result(cf, raw.as_ref());
            }
        }
        Ok(res)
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

#[allow(clippy::too_many_arguments)]
fn merge_direct_scan_with_overlay(
    base: &dyn StoreView,
    cf: CfKind,
    start: &[u8],
    end: Option<&[u8]>,
    reverse: bool,
    fill_cache: bool,
    ov_items: &[(&[u8], &StorageOp)],
    visitor: ScanVisitor<'_>,
) -> Result<()> {
    let mut ov_idx = 0usize;
    let mut stopped = false;
    scan_base(base, cf, start, end, reverse, fill_cache, &mut |bk, bv| {
        while ov_idx < ov_items.len() {
            let (ok, op) = ov_items[ov_idx];
            let ord = if reverse {
                ok.cmp(bk).reverse()
            } else {
                ok.cmp(bk)
            };
            if ord == Ordering::Greater {
                break;
            }
            ov_idx += 1;
            if let StorageOp::Put { value, .. } = op
                && !visitor(ok, value)?
            {
                stopped = true;
                return Ok(false);
            }
            if ord == Ordering::Equal {
                return Ok(true);
            }
        }
        let cont = visitor(bk, bv)?;
        stopped = !cont;
        Ok(cont)
    })?;
    if !stopped {
        for &(ok, op) in &ov_items[ov_idx..] {
            if let StorageOp::Put { value, .. } = op
                && !visitor(ok, value)?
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
#[path = "view_tests.rs"]
pub(crate) mod tests;
