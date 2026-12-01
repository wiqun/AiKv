//! 统一键值二进制安全编解码, 9B 元数据头, 分块计算与 DUMP/RESTORE RDB 序列化.

mod dump;
mod key;
mod meta;

pub(crate) use dump::{DumpStreamEntry, DumpValue, decode_dump, encode_dump};
pub(crate) use key::{
    StreamId, SubkeyTag, decode_meta_key, decode_slot_prefix, decode_sortable_score, decode_subkey,
    encode_meta_key, encode_sortable_score, encode_subkey, encode_subkey_prefix,
    prefix_upper_bound, slot_range_bounds, slot_span_bounds, validate_collection_element,
    validate_collection_key,
};
pub(crate) use meta::{
    DataType, MetaValue, VersionGenerator, chunk_index_and_offset, decode_meta_header,
    decode_meta_version, normalize_slice_bounds, patch_expire_ms, should_promote_chunked,
};
