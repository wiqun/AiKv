//! `Slot` 区间外部 SST 导出与在线安全安装管线.

use std::path::{Path, PathBuf};

use aidb::{PosixFs, SSTableBuilderOptions, SstFileWriter};

use crate::common::Result;
use crate::storage::batch::{CfKind, StorageBatch, StorageOp};
use crate::storage::data_db::DataDB;
use crate::storage::view::StoreView;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SlotExportResult {
    pub meta_sst: Option<PathBuf>,
    pub subkey_sst: Option<PathBuf>,
    pub raft_meta_entry: Option<(Vec<u8>, Vec<u8>)>,
}

/// 基于 `DataDB::snapshot()` 按 `[slot_start, slot_end_exclusive)` 导出业务数据至外部 SST.
pub fn export_slot_range_to_ssts(
    db: &DataDB,
    slot_start: u16,
    slot_end_exclusive: u16,
    out_dir: &Path,
) -> Result<SlotExportResult> {
    std::fs::create_dir_all(out_dir)?;
    let snap = db.snapshot();
    let start_key = slot_start.to_be_bytes();
    let end_key = slot_end_exclusive.to_be_bytes();
    let meta_sst = export_cf_sst(
        &snap,
        CfKind::Meta,
        &start_key,
        &end_key,
        &out_dir.join("meta.sst"),
    )?;
    let subkey_sst = export_cf_sst(
        &snap,
        CfKind::Subkey,
        &start_key,
        &end_key,
        &out_dir.join("subkey.sst"),
    )?;
    Ok(SlotExportResult {
        meta_sst,
        subkey_sst,
        raft_meta_entry: None,
    })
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
    view.scan_range(cf, start, Some(end), false, &mut |k, v| {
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
    del_batch.push(StorageOp::DeleteRange {
        cf: CfKind::Meta,
        start: slot_start.to_be_bytes().to_vec(),
        end: slot_end_exclusive.to_be_bytes().to_vec(),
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
}
