//! `Slot` 区间外部 SST 导出与在线安全安装管线.

use std::path::{Path, PathBuf};

use aidb::{PosixFs, SSTableBuilderOptions, SstFileWriter};
use bytes::Bytes;

use crate::codec::{decode_meta_header, decode_meta_key, slot_range_bounds, slot_span_bounds};
use crate::common::Result;
use crate::storage::batch::{CfKind, StorageBatch, StorageOp};
use crate::storage::data_db::DataDB;
use crate::storage::view::StoreView;

#[cfg(test)]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SlotExportResult {
    pub meta_sst: Option<PathBuf>,
    pub subkey_sst: Option<PathBuf>,
}

/// 单个 `Slot` 区间的暂存 SST 文件元数据 (`(文件名, CRC32C)`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StagedSlotRangeFiles {
    pub slot_start: u16,
    pub slot_end: u16,
    pub meta_file: Option<(String, u32)>,
    pub subkey_file: Option<(String, u32)>,
}

/// 基于 `DataDB::snapshot()` 按 `[slot_start, slot_end_exclusive)` 导出业务数据至外部 SST.
#[cfg(test)]
pub fn export_slot_range_to_ssts(
    db: &DataDB,
    slot_start: u16,
    slot_end_exclusive: u16,
    out_dir: &Path,
) -> Result<SlotExportResult> {
    let snap = db.snapshot();
    export_slot_range_from_view(&snap, slot_start, slot_end_exclusive, out_dir)
}

/// 基于既有只读 `StoreView` (如提前捕获的 `OwnedDataSnapshot`) 按 `[slot_start, slot_end_exclusive)` 导出外部 SST.
#[cfg(test)]
pub fn export_slot_range_from_view(
    view: &dyn StoreView,
    slot_start: u16,
    slot_end_exclusive: u16,
    out_dir: &Path,
) -> Result<SlotExportResult> {
    std::fs::create_dir_all(out_dir)?;
    let (start_key, end_key) = slot_span_bounds(slot_start, slot_end_exclusive);
    let meta_sst = export_cf_sst(
        view,
        CfKind::Meta,
        &start_key,
        &end_key,
        &out_dir.join("meta.sst"),
    )?;
    let subkey_sst = export_cf_sst(
        view,
        CfKind::Subkey,
        &start_key,
        &end_key,
        &out_dir.join("subkey.sst"),
    )?;
    Ok(SlotExportResult {
        meta_sst,
        subkey_sst,
    })
}

/// 基于 `StoreView` 按多个 `[slot_start, slot_end)` 区间直出暂存目录 `r_{s}_{e}_{meta|subkey}.sst` 并返回文件列表与总字节数.
pub fn export_slot_ranges_staged(
    view: &dyn StoreView,
    ranges: &[(u16, u16)],
    out_dir: &Path,
) -> Result<(Vec<StagedSlotRangeFiles>, usize)> {
    let _ = std::fs::remove_dir_all(out_dir);
    std::fs::create_dir_all(out_dir)?;
    let mut out = Vec::with_capacity(ranges.len());
    let mut total_bytes = 0usize;
    for &(slot_start, slot_end) in ranges {
        if slot_end <= slot_start {
            continue;
        }
        let (start_key, end_key) = slot_span_bounds(slot_start, slot_end);
        let meta_name = format!("r_{slot_start}_{slot_end}_meta.sst");
        let meta_file = export_staged_cf_sst(
            view,
            CfKind::Meta,
            &start_key,
            &end_key,
            out_dir,
            &meta_name,
            &mut total_bytes,
        )?;
        let subkey_name = format!("r_{slot_start}_{slot_end}_subkey.sst");
        let subkey_file = export_staged_cf_sst(
            view,
            CfKind::Subkey,
            &start_key,
            &end_key,
            out_dir,
            &subkey_name,
            &mut total_bytes,
        )?;
        out.push(StagedSlotRangeFiles {
            slot_start,
            slot_end,
            meta_file,
            subkey_file,
        });
    }
    Ok((out, total_bytes))
}

fn export_staged_cf_sst(
    view: &dyn StoreView,
    cf: CfKind,
    start: &[u8],
    end: &[u8],
    out_dir: &Path,
    name: &str,
    total_bytes: &mut usize,
) -> Result<Option<(String, u32)>> {
    let path = out_dir.join(name);
    let Some(exported_path) = export_cf_sst(view, cf, start, end, &path)? else {
        return Ok(None);
    };
    let (len, crc) = compute_file_len_and_crc32c(&exported_path)?;
    *total_bytes = total_bytes.saturating_add(len as usize);
    Ok(Some((name.to_string(), crc)))
}

fn compute_file_len_and_crc32c(path: &Path) -> Result<(u64, u32)> {
    use std::io::Read;

    let mut f = std::fs::File::open(path)?;
    let mut buf = [0u8; 64 * 1024];
    let mut len = 0u64;
    let mut crc = 0u32;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        len = len.saturating_add(n as u64);
        crc = crc32c::crc32c_append(crc, &buf[..n]);
    }
    Ok((len, crc))
}

/// 向 `StorageBatch` 追加一组 `[slot_start, slot_end)` 逻辑范围删除 (`MetaCF` 必删, 可选包含 `SubkeyCF`).
pub fn append_slot_range_deletes(
    batch: &mut StorageBatch,
    ranges: &[(u16, u16)],
    include_subkey: bool,
) {
    for &(slot_start, slot_end) in ranges {
        if slot_end <= slot_start {
            continue;
        }
        let (begin_k, end_k) = slot_span_bounds(slot_start, slot_end);
        batch.push(StorageOp::DeleteRange {
            cf: CfKind::Meta,
            start: begin_k.to_vec(),
            end: end_k.to_vec(),
        });
        if include_subkey {
            batch.push(StorageOp::DeleteRange {
                cf: CfKind::Subkey,
                start: begin_k.to_vec(),
                end: end_k.to_vec(),
            });
        }
    }
}

/// 物理卸载已删除 `Slot` 区间对应的 `MetaCF` 与 `SubkeyCF` `L1+` `SSTable` 文件.
pub fn unload_slot_ranges_ssts(db: &DataDB, ranges: &[(u16, u16)]) {
    for &(slot_start, slot_end) in ranges {
        if slot_end <= slot_start {
            continue;
        }
        let (begin_k, end_k) = slot_span_bounds(slot_start, slot_end);
        let _ = db.delete_files_in_range(CfKind::Meta, &begin_k, &end_k);
        let _ = db.delete_files_in_range(CfKind::Subkey, &begin_k, &end_k);
    }
}

fn export_cf_sst(
    view: &dyn StoreView,
    cf: CfKind,
    start: &[u8],
    end: &[u8],
    path: &Path,
) -> Result<Option<PathBuf>> {
    let fs = PosixFs::new();
    let mut writer: Option<SstFileWriter> = None;
    let mut count = 0usize;
    view.scan_range_uncached(cf, start, Some(end), false, &mut |k, v| {
        if writer.is_none() {
            writer = Some(SstFileWriter::open(
                &fs,
                path,
                SSTableBuilderOptions::default(),
            )?);
        }
        if let Some(w) = writer.as_mut() {
            w.put(k, v)?;
            count += 1;
        }
        Ok(true)
    })?;
    if let Some(w) = writer
        && count > 0
    {
        w.finish()?;
        return Ok(Some(path.to_path_buf()));
    }
    Ok(None)
}

/// 在线安全导入 `Slot` 区间外部 SST: 先范围删除 `MetaCF` 旧元键, 再按「先 `SubkeyCF` 后 `MetaCF`」导入.
pub fn install_slot_range_from_ssts(
    db: &DataDB,
    slot_start: u16,
    slot_end_exclusive: u16,
    meta_sst: Option<&Path>,
    subkey_sst: Option<&Path>,
) -> Result<()> {
    let mut del_batch = StorageBatch::new();
    let (start_key, end_key) = slot_span_bounds(slot_start, slot_end_exclusive);
    del_batch.push(StorageOp::DeleteRange {
        cf: CfKind::Meta,
        start: start_key.to_vec(),
        end: end_key.to_vec(),
    });
    db.apply_batch(&del_batch, true)?;
    db.raw_db().flush_cf(db.cf_handle(CfKind::Meta))?;

    if let Some(path) = subkey_sst {
        db.ingest_external_sst(CfKind::Subkey, path)?;
    }
    if let Some(path) = meta_sst {
        db.ingest_external_sst(CfKind::Meta, path)?;
    }
    Ok(())
}

/// 扫描指定 `Slot` 内的存活 `MetaKey`, 按 `now_ms` 过滤惰性过期键并在达到 `limit` 时早停.
pub fn scan_live_slot_keys(
    view: &dyn StoreView,
    slot: u16,
    now_ms: u64,
    limit: usize,
) -> Result<Vec<Bytes>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let (start, end) = slot_range_bounds(slot);
    let mut out = Vec::new();
    view.scan_range_uncached(
        CfKind::Meta,
        &start,
        end.as_ref().map(|e| e.as_slice()),
        false,
        &mut |k, v| {
            if let Ok(hdr) = decode_meta_header(v)
                && (hdr.expire_ms == 0 || hdr.expire_ms > now_ms)
                && let Ok((_, user_key)) = decode_meta_key(k)
            {
                out.push(Bytes::copy_from_slice(user_key));
                if out.len() >= limit {
                    return Ok(false);
                }
            }
            Ok(true)
        },
    )?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use tempfile::TempDir;

    use super::*;
    use crate::codec::{MetaValue, SubkeyTag, encode_meta_key, encode_subkey};
    use crate::common::{AiKvConfig, key_slot};
    use crate::storage::batch::{CfKind, StorageBatch, StorageOp};
    use crate::storage::view::StoreView;

    #[test]
    fn export_and_install_slot_range_replaces_target_slot_safely() {
        let src_dir = TempDir::new().expect("src");
        let dst_dir = TempDir::new().expect("dst");
        let export_dir = TempDir::new().expect("export");
        let cfg = AiKvConfig::for_testing().storage;

        let src = DataDB::open(src_dir.path(), &cfg).expect("open src");
        let dst = DataDB::open(dst_dir.path(), &cfg).expect("open dst");

        let k_a = b"a:{slotA}:1";
        let slot_a = key_slot(k_a);
        let mut k_b = b"b:{slotB}:1".to_vec();
        if key_slot(&k_b) == slot_a {
            k_b = b"b:{slotB_alt_99}:1".to_vec();
        }
        let slot_b = key_slot(&k_b);
        assert_ne!(slot_a, slot_b);

        let mut src_batch = StorageBatch::new();
        src_batch.push(StorageOp::Put {
            cf: CfKind::Meta,
            key: encode_meta_key(k_a),
            value: MetaValue::Hash {
                expire_ms: 0,
                version: 55,
                size: 1,
            }
            .encode(),
        });
        src_batch.push(StorageOp::Put {
            cf: CfKind::Subkey,
            key: encode_subkey(k_a, 55, SubkeyTag::Hash, b"f_new"),
            value: b"v_new".to_vec(),
        });
        src.apply_batch(&src_batch, true).expect("apply src");

        let old_a = b"old:{slotA}:1";
        assert_eq!(key_slot(old_a), slot_a);
        let mut dst_batch = StorageBatch::new();
        dst_batch.push(StorageOp::Put {
            cf: CfKind::Meta,
            key: encode_meta_key(old_a),
            value: MetaValue::InlineString {
                expire_ms: 0,
                data: b"stale".to_vec(),
            }
            .encode(),
        });
        dst_batch.push(StorageOp::Put {
            cf: CfKind::Meta,
            key: encode_meta_key(&k_b),
            value: MetaValue::InlineString {
                expire_ms: 0,
                data: b"keep_b".to_vec(),
            }
            .encode(),
        });
        dst.apply_batch(&dst_batch, true).expect("apply dst");

        let exported =
            export_slot_range_to_ssts(&src, slot_a, slot_a + 1, export_dir.path()).expect("export");
        install_slot_range_from_ssts(
            &dst,
            slot_a,
            slot_a + 1,
            exported.meta_sst.as_deref(),
            exported.subkey_sst.as_deref(),
        )
        .expect("install");

        assert_eq!(
            dst.get_pinned(CfKind::Meta, &encode_meta_key(old_a))
                .expect("old"),
            None
        );
        assert!(
            dst.get_pinned(CfKind::Meta, &encode_meta_key(k_a))
                .expect("new")
                .is_some()
        );
        assert_eq!(
            dst.get_pinned(
                CfKind::Subkey,
                &encode_subkey(k_a, 55, SubkeyTag::Hash, b"f_new")
            )
            .expect("sub"),
            Some(Bytes::from_static(b"v_new"))
        );
        assert_eq!(
            dst.get_pinned(CfKind::Meta, &encode_meta_key(&k_b))
                .expect("kb"),
            Some(Bytes::from(
                MetaValue::InlineString {
                    expire_ms: 0,
                    data: b"keep_b".to_vec()
                }
                .encode()
            ))
        );
    }

    #[test]
    fn scan_live_slot_keys_filters_expired_isolates_slots_and_truncates() {
        let dir = TempDir::new().expect("dir");
        let cfg = AiKvConfig::for_testing().storage;
        let db = DataDB::open(dir.path(), &cfg).expect("open");

        let k_live1 = b"{scan_slot_1}:a";
        let k_live2 = b"{scan_slot_1}:b";
        let k_exp = b"{scan_slot_1}:exp";
        let slot = key_slot(k_live1);
        let k_other = (0..10_000)
            .map(|i| format!("{{other_slot_{i}}}:x").into_bytes())
            .find(|k| key_slot(k) != slot)
            .expect("other slot");

        let mut batch = StorageBatch::new();
        for k in [k_live1.as_slice(), k_live2.as_slice(), k_other.as_slice()] {
            batch.push(StorageOp::Put {
                cf: CfKind::Meta,
                key: encode_meta_key(k),
                value: MetaValue::InlineString {
                    expire_ms: 0,
                    data: b"v".to_vec(),
                }
                .encode(),
            });
        }
        batch.push(StorageOp::Put {
            cf: CfKind::Meta,
            key: encode_meta_key(k_exp),
            value: MetaValue::InlineString {
                expire_ms: 1_000,
                data: b"v".to_vec(),
            }
            .encode(),
        });
        db.apply_batch(&batch, true).expect("apply");

        let snap = db.snapshot();
        assert!(
            scan_live_slot_keys(&snap, slot, 2_000, 0)
                .expect("limit 0")
                .is_empty()
        );
        let got_all = scan_live_slot_keys(&snap, slot, 2_000, 10).expect("all");
        assert_eq!(
            got_all,
            vec![
                Bytes::copy_from_slice(k_live1),
                Bytes::copy_from_slice(k_live2)
            ]
        );
        let got_one = scan_live_slot_keys(&snap, slot, 2_000, 1).expect("limit 1");
        assert_eq!(got_one, vec![Bytes::copy_from_slice(k_live1)]);

        // 校验 16383 上界槽位边界隔离
        let k_max = (0..100_000)
            .map(|i| format!("{{max_slot_{i}}}:k").into_bytes())
            .find(|k| key_slot(k) == 16_383)
            .expect("slot 16383");
        let mut b_max = StorageBatch::new();
        b_max.push(StorageOp::Put {
            cf: CfKind::Meta,
            key: encode_meta_key(&k_max),
            value: MetaValue::InlineString {
                expire_ms: 0,
                data: b"m".to_vec(),
            }
            .encode(),
        });
        db.apply_batch(&b_max, true).expect("apply max");
        let snap2 = db.snapshot();
        assert_eq!(
            scan_live_slot_keys(&snap2, 16_383, 2_000, 10).expect("16383"),
            vec![Bytes::copy_from_slice(&k_max)]
        );
    }

    #[test]
    fn staged_export_and_range_purge_roundtrip() {
        let dir = TempDir::new().expect("tempdir");
        let db = DataDB::open(dir.path(), &crate::common::StorageConfig::default()).expect("open");
        let k = b"{staged_slot}:k1";
        let slot = key_slot(k);
        let mut batch = StorageBatch::new();
        batch.push(StorageOp::Put {
            cf: CfKind::Meta,
            key: encode_meta_key(k),
            value: MetaValue::InlineString {
                expire_ms: 0,
                data: b"val".to_vec(),
            }
            .encode(),
        });
        db.apply_batch(&batch, true).expect("apply");

        let staged_dir = dir.path().join("staged");
        let snap = db.snapshot();
        let (files, bytes) =
            export_slot_ranges_staged(&snap, &[(slot, slot + 1)], &staged_dir).expect("export");
        assert!(bytes > 0);
        assert_eq!(files.len(), 1);
        let (name, crc) = files[0].meta_file.as_ref().expect("meta file");
        assert_eq!(name, &format!("r_{slot}_{}_meta.sst", slot + 1));
        let raw = std::fs::read(staged_dir.join(name)).expect("read sst");
        assert_eq!(crc32c::crc32c(&raw), *crc);

        let mut del_batch = StorageBatch::new();
        append_slot_range_deletes(&mut del_batch, &[(slot, slot + 1)], true);
        db.apply_batch(&del_batch, true).expect("delete");
        unload_slot_ranges_ssts(&db, &[(slot, slot + 1)]);
        assert!(
            scan_live_slot_keys(&db.snapshot(), slot, 0, 10)
                .expect("scan")
                .is_empty()
        );
    }

    #[test]
    fn slot_snapshot_export_and_scan_skip_block_cache_fill() {
        let dir = TempDir::new().expect("tempdir");
        let db = DataDB::open(dir.path(), &crate::common::StorageConfig::default()).expect("open");
        let slot = key_slot(b"{snap_uc}:k00");
        let payload = vec![b'z'; 2048];
        let mut batch = StorageBatch::new();
        for i in 0..64u32 {
            let key = format!("{{snap_uc}}:k{i:02}");
            batch.push(StorageOp::Put {
                cf: CfKind::Meta,
                key: encode_meta_key(key.as_bytes()),
                value: MetaValue::InlineString {
                    expire_ms: 0,
                    data: payload.clone(),
                }
                .encode(),
            });
        }
        db.apply_batch(&batch, false).expect("apply");
        db.flush_all().expect("flush");

        assert!(
            db.get_pinned(CfKind::Meta, &encode_meta_key(b"{snap_uc}:k00"))
                .expect("warm")
                .is_some()
        );
        let ins_before = db.block_cache_stats().insertions;

        let snap = db.snapshot();
        let keys = scan_live_slot_keys(&snap, slot, 0, 100).expect("scan slot");
        assert_eq!(keys.len(), 64);
        assert_eq!(db.block_cache_stats().insertions, ins_before);

        let staged_dir = dir.path().join("staged_uc");
        let (files, bytes) =
            export_slot_ranges_staged(&snap, &[(slot, slot + 1)], &staged_dir).expect("export");
        assert!(bytes > 0);
        assert_eq!(files.len(), 1);
        assert_eq!(db.block_cache_stats().insertions, ins_before);

        // 正对照: scan_range (fill_cache=true) 正常填充 BlockCache
        snap.scan_range(CfKind::Meta, &[], None, false, &mut |_, _| Ok(true))
            .expect("scan_range");
        assert!(db.block_cache_stats().insertions >= ins_before + 10);
    }
}
