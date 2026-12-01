//! 统一键值二进制安全编解码, 9B 元数据头, 分块计算与 DUMP/RESTORE RDB 序列化.

pub mod dump;
pub mod key;
pub mod meta;
pub mod string;

pub use dump::{DumpValue, crc64_jones, decode_dump, encode_dump};
pub use key::{
    DecodedSubkey, StreamId, SubkeyTag, decode_meta_key, decode_slot_prefix, decode_sortable_score,
    decode_subkey, encode_meta_key, encode_sortable_score, encode_subkey, encode_subkey_prefix,
    prefix_upper_bound, slot_range_bounds, slot_span_bounds, validate_collection_element,
    validate_collection_key,
};
pub use meta::{
    DataType, META_HEADER_SIZE, MetaHeader, MetaValue, VersionGenerator, decode_meta_header,
    decode_meta_version, patch_expire_ms,
};
pub use string::{
    chunk_index_and_offset, chunk_range_for_slice, normalize_slice_bounds, should_promote_chunked,
};
