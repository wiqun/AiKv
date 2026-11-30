//! `InlineString` / `ChunkedString` 分块坐标换算与切片边界归一化.

use std::ops::RangeInclusive;

use crate::common::{CHUNKED_STRING_SEGMENT_BYTES, INLINE_STRING_THRESHOLD_BYTES};

pub const fn should_promote_chunked(total_len: usize) -> bool {
    total_len > INLINE_STRING_THRESHOLD_BYTES
}

pub const fn chunk_index_and_offset(byte_offset: usize) -> (u64, usize) {
    let idx = (byte_offset / CHUNKED_STRING_SEGMENT_BYTES) as u64;
    let off = byte_offset % CHUNKED_STRING_SEGMENT_BYTES;
    (idx, off)
}

pub fn chunk_range_for_slice(start: usize, end_exclusive: usize) -> RangeInclusive<u64> {
    if end_exclusive <= start {
        return RangeInclusive::new(1, 0);
    }
    let first = (start / CHUNKED_STRING_SEGMENT_BYTES) as u64;
    let last = ((end_exclusive - 1) / CHUNKED_STRING_SEGMENT_BYTES) as u64;
    first..=last
}

pub fn normalize_slice_bounds(
    total_len: usize,
    start: isize,
    end: isize,
) -> Option<(usize, usize)> {
    if total_len == 0 {
        return None;
    }
    let len = total_len as isize;
    let mut s = if start < 0 { len + start } else { start };
    let mut e = if end < 0 { len + end } else { end };
    if s < 0 {
        s = 0;
    }
    if e < 0 || s >= len || s > e {
        return None;
    }
    if e >= len {
        e = len - 1;
    }
    Some((s as usize, e as usize))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::{CHUNKED_STRING_SEGMENT_BYTES, INLINE_STRING_THRESHOLD_BYTES};

    #[test]
    fn chunk_thresholds_and_slice_bounds() {
        assert!(!should_promote_chunked(INLINE_STRING_THRESHOLD_BYTES));
        assert!(should_promote_chunked(INLINE_STRING_THRESHOLD_BYTES + 1));

        assert_eq!(chunk_index_and_offset(0), (0, 0));
        assert_eq!(
            chunk_index_and_offset(CHUNKED_STRING_SEGMENT_BYTES + 12),
            (1, 12)
        );
        assert_eq!(chunk_range_for_slice(4090, 8193), 0..=2);

        assert_eq!(normalize_slice_bounds(0, 0, -1), None);
        assert_eq!(normalize_slice_bounds(10, -3, -1), Some((7, 9)));
        assert_eq!(normalize_slice_bounds(10, -100, 2), Some((0, 2)));
        assert_eq!(normalize_slice_bounds(10, 5, 3), None);
        assert_eq!(normalize_slice_bounds(10, 0, 99), Some((0, 9)));
    }
}
