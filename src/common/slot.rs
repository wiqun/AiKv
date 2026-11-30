//! `Slot` (`0..16384`) CRC16-XMODEM 计算, 二进制安全 `HashTag` 提取与同槽校验.

use crate::common::error::{Error, Result};

/// 逻辑分片槽位总数.
pub const SLOT_COUNT: u16 = 16_384;

/// 逻辑分片槽位掩码 (`SLOT_COUNT - 1`).
pub const SLOT_MASK: u16 = 16_383;

const fn build_crc16_table() -> [u16; 256] {
    let mut table = [0u16; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = (i as u16) << 8;
        let mut bit = 0;
        while bit < 8 {
            crc = if (crc & 0x8000) != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

const CRC16_TABLE: [u16; 256] = build_crc16_table();

/// 计算 Redis Cluster 标准 CRC16-XMODEM 校验和.
pub fn crc16(data: &[u8]) -> u16 {
    let mut crc = 0u16;
    for &byte in data {
        let idx = ((crc >> 8) as u8 ^ byte) as usize;
        crc = (crc << 8) ^ CRC16_TABLE[idx];
    }
    crc
}

/// 从业务键提取首个非空 `{...}` 分片标签; 空 `{}` 或未闭合 `{` 退化为全键.
pub fn hash_tag(key: &[u8]) -> &[u8] {
    let Some(start) = key.iter().position(|&b| b == b'{') else {
        return key;
    };
    let rest = &key[start + 1..];
    let Some(rel_end) = rest.iter().position(|&b| b == b'}') else {
        return key;
    };
    if rel_end == 0 {
        return key;
    }
    &rest[..rel_end]
}

/// 计算键归属的逻辑 `Slot` (`0..16384`).
pub fn key_slot(key: &[u8]) -> u16 {
    crc16(hash_tag(key)) & SLOT_MASK
}

/// 校验多键是否属于同一 `Slot`; 跨槽返回 `Err(Error::CrossSlot)`.
pub fn single_slot<'a, I>(keys: I) -> Result<Option<u16>>
where
    I: IntoIterator<Item = &'a [u8]>,
{
    let mut expected: Option<u16> = None;
    for key in keys {
        let slot = key_slot(key);
        match expected {
            None => expected = Some(slot),
            Some(first) if first != slot => return Err(Error::CrossSlot),
            Some(_) => {}
        }
    }
    Ok(expected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::error::Error;

    #[test]
    fn crc16_standard_vector_and_slot_bounds() {
        assert_eq!(crc16(b"123456789"), 0x31C3);
        assert_eq!(key_slot(b"123456789"), 0x31C3 & SLOT_MASK);
        for key in [
            b"".as_slice(),
            b"alpha",
            b"user:{42}:profile",
            b"\x00\x01\xff",
        ] {
            assert!(key_slot(key) < SLOT_COUNT);
        }
    }

    #[test]
    fn hash_tag_binary_safe_boundaries() {
        assert_eq!(hash_tag(b"{user1000}.following"), b"user1000");
        assert_eq!(hash_tag(b"foo{}{bar}"), b"foo{}{bar}");
        assert_eq!(hash_tag(b"foo{{bar}}zap"), b"{bar");
        assert_eq!(hash_tag(b"foo{bar}{zap}"), b"bar");
        assert_eq!(hash_tag(b"{}foo"), b"{}foo");
        assert_eq!(hash_tag(b"foo{"), b"foo{");
        assert_eq!(hash_tag(b""), b"");
        assert_eq!(hash_tag(b"k{\x00\x01\xff}v"), b"\x00\x01\xff");
    }

    #[test]
    fn single_slot_matches_same_tag_and_rejects_cross_slot() {
        let empty: [&[u8]; 0] = [];
        assert_eq!(single_slot(empty).expect("empty"), None);

        let same = [b"a:{tag}:1".as_slice(), b"b:{tag}:2".as_slice()];
        assert_eq!(
            single_slot(same).expect("same"),
            Some(key_slot(b"a:{tag}:1"))
        );

        let mut diff_a = b"{cross_a}:1".as_slice();
        let mut diff_b = b"{cross_b}:2".as_slice();
        if key_slot(diff_a) == key_slot(diff_b) {
            diff_a = b"{alpha_slot}:1";
            diff_b = b"{beta_slot_2}:2";
        }
        assert_ne!(key_slot(diff_a), key_slot(diff_b));
        assert!(matches!(
            single_slot([diff_a, diff_b]),
            Err(Error::CrossSlot)
        ));
    }
}
