//! 纯 Rust FIPS 180-4 SHA-1 摘要与精确 LRU 脚本缓存 (`ScriptCache`).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use parking_lot::RwLock;
use rustc_hash::FxHashMap;

const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

/// 计算输入字节切片的 `40` 位小写十六进制 SHA-1 摘要.
pub fn sha1_hex(data: &[u8]) -> String {
    let digest = sha1_digest(data);
    let mut out = String::with_capacity(40);
    for b in digest {
        out.push(HEX_LOWER[(b >> 4) as usize] as char);
        out.push(HEX_LOWER[(b & 0x0f) as usize] as char);
    }
    out
}

fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut state: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let (chunks, rem) = data.as_chunks::<64>();
    for block in chunks {
        sha1_compress(&mut state, block);
    }
    let mut tail = [0u8; 128];
    tail[..rem.len()].copy_from_slice(rem);
    tail[rem.len()] = 0x80;
    let total_blocks = if rem.len() + 9 <= 64 { 1 } else { 2 };
    let len_offset = total_blocks * 64 - 8;
    tail[len_offset..len_offset + 8].copy_from_slice(&bit_len.to_be_bytes());
    for i in 0..total_blocks {
        sha1_compress(&mut state, &tail[i * 64..(i + 1) * 64]);
    }
    let mut out = [0u8; 20];
    for (idx, word) in state.iter().enumerate() {
        out[idx * 4..idx * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn sha1_compress(state: &mut [u32; 5], block: &[u8]) {
    let mut w = [0u32; 80];
    for (i, slot) in w[..16].iter_mut().enumerate() {
        let base = i * 4;
        *slot = u32::from_be_bytes([
            block[base],
            block[base + 1],
            block[base + 2],
            block[base + 3],
        ]);
    }
    for i in 16..80 {
        w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
    }
    let [mut a, mut b, mut c, mut d, mut e] = *state;
    for (i, &word) in w.iter().enumerate() {
        let (f, k) = match i {
            0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
            20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
            40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDCu32),
            _ => (b ^ c ^ d, 0xCA62_C1D6u32),
        };
        let temp = a
            .rotate_left(5)
            .wrapping_add(f)
            .wrapping_add(e)
            .wrapping_add(k)
            .wrapping_add(word);
        e = d;
        d = c;
        c = b.rotate_left(30);
        b = a;
        a = temp;
    }
    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
}

/// 已缓存脚本源码条目, 按原始字节保存并在命中时原子刷新 LRU 时钟.
#[derive(Debug)]
pub(crate) struct CachedScript {
    pub(crate) sha1: String,
    pub(crate) source: Bytes,
    last_used: AtomicU64,
}

/// 线程安全 LRU 脚本缓存与全局 `cache_epoch` 管理器.
pub(crate) struct ScriptCache {
    max_scripts: usize,
    entries: RwLock<FxHashMap<String, Arc<CachedScript>>>,
    access_clock: AtomicU64,
    cache_epoch: AtomicU64,
}

impl ScriptCache {
    pub(crate) fn new(max_scripts: usize) -> Self {
        Self {
            max_scripts: max_scripts.max(1),
            entries: RwLock::new(FxHashMap::default()),
            access_clock: AtomicU64::new(1),
            cache_epoch: AtomicU64::new(1),
        }
    }

    pub(crate) fn epoch(&self) -> u64 {
        self.cache_epoch.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.read().len()
    }

    pub(crate) fn exists(&self, sha1: &str) -> bool {
        let key = normalize_sha1(sha1);
        let Some(k) = key else {
            return false;
        };
        self.entries.read().contains_key(k.as_ref())
    }

    pub(crate) fn get(&self, sha1: &str) -> Option<Arc<CachedScript>> {
        let key = normalize_sha1(sha1)?;
        let guard = self.entries.read();
        let entry = guard.get(key.as_ref())?;
        let tick = self.access_clock.fetch_add(1, Ordering::Relaxed);
        entry.last_used.store(tick, Ordering::Relaxed);
        Some(Arc::clone(entry))
    }

    pub(crate) fn insert_bytes(&self, source: Bytes) -> Arc<CachedScript> {
        let sha1 = sha1_hex(&source);
        if let Some(existing) = self.get(&sha1) {
            return existing;
        }
        let mut guard = self.entries.write();
        if let Some(existing) = guard.get(&sha1) {
            let tick = self.access_clock.fetch_add(1, Ordering::Relaxed);
            existing.last_used.store(tick, Ordering::Relaxed);
            return Arc::clone(existing);
        }
        if guard.len() >= self.max_scripts {
            evict_lru_entry(&mut guard);
        }
        let tick = self.access_clock.fetch_add(1, Ordering::Relaxed);
        let entry = Arc::new(CachedScript {
            sha1: sha1.clone(),
            source,
            last_used: AtomicU64::new(tick),
        });
        guard.insert(sha1, Arc::clone(&entry));
        entry
    }

    pub(crate) fn flush(&self) -> u64 {
        let mut guard = self.entries.write();
        guard.clear();
        self.cache_epoch.fetch_add(1, Ordering::AcqRel) + 1
    }
}

fn normalize_sha1(sha1: &str) -> Option<std::borrow::Cow<'_, str>> {
    if sha1.len() != 40 || !sha1.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    if sha1.bytes().all(|b| !b.is_ascii_uppercase()) {
        Some(std::borrow::Cow::Borrowed(sha1))
    } else {
        Some(std::borrow::Cow::Owned(sha1.to_ascii_lowercase()))
    }
}

fn evict_lru_entry(map: &mut FxHashMap<String, Arc<CachedScript>>) {
    let victim = map
        .iter()
        .min_by_key(|(_, entry)| entry.last_used.load(Ordering::Relaxed))
        .map(|(k, _)| k.clone());
    if let Some(key) = victim {
        map.remove(&key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scr_cache_01_sha1_nist_vectors_and_binary_nul() {
        assert_eq!(sha1_hex(b""), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(sha1_hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(
            sha1_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
        let bin_a = sha1_hex(b"return '\x00a'");
        let bin_b = sha1_hex(b"return '\x00b'");
        assert_ne!(bin_a, bin_b);
        assert_eq!(bin_a.len(), 40);
    }

    #[test]
    fn scr_cache_02_exact_lru_case_insensitive_and_flush_epoch() {
        let cache = ScriptCache::new(3);
        let e1 = cache.insert_bytes(Bytes::from_static(b"return 1"));
        let e2 = cache.insert_bytes(Bytes::from_static(b"return 2"));
        let e3 = cache.insert_bytes(Bytes::from_static(b"return 3"));
        assert_eq!(cache.len(), 3);

        // 访问 e1 使其最新, 真正最久未用的应为 e2.
        assert!(cache.get(&e1.sha1.to_ascii_uppercase()).is_some());
        let e4 = cache.insert_bytes(Bytes::from_static(b"return 4"));
        assert_eq!(cache.len(), 3);
        assert!(cache.exists(&e1.sha1));
        assert!(!cache.exists(&e2.sha1));
        assert!(cache.exists(&e3.sha1));
        assert!(cache.exists(&e4.sha1));

        let epoch_before = cache.epoch();
        let epoch_after = cache.flush();
        assert_eq!(epoch_after, epoch_before + 1);
        assert_eq!(cache.len(), 0);
        assert!(!cache.exists(&e1.sha1));
    }
}
