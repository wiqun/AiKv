//! 线程安全内存订阅路由枢纽 `PubSubHub`.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use parking_lot::RwLock;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::pubsub::pattern::glob_match;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SubscriberId(pub u64);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PubSubMessage {
    Message {
        channel: Bytes,
        payload: Bytes,
    },
    PMessage {
        pattern: Bytes,
        channel: Bytes,
        payload: Bytes,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliverStatus {
    Delivered,
    Full,
    Closed,
}

pub trait PubSubSink: Send + Sync {
    fn try_send(&self, msg: PubSubMessage) -> DeliverStatus;
}

struct SubscriberEntry {
    sink: Arc<dyn PubSubSink>,
    channels: FxHashSet<Bytes>,
    patterns: FxHashSet<Bytes>,
}

#[derive(Default)]
struct HubInner {
    subscribers: FxHashMap<SubscriberId, SubscriberEntry>,
    channels: FxHashMap<Bytes, FxHashSet<SubscriberId>>,
    patterns: FxHashMap<Bytes, FxHashSet<SubscriberId>>,
}

impl HubInner {
    fn sub_count(&self, id: SubscriberId) -> usize {
        self.subscribers
            .get(&id)
            .map_or(0, |e| e.channels.len() + e.patterns.len())
    }

    fn remove_subscriber(&mut self, id: SubscriberId) {
        let Some(entry) = self.subscribers.remove(&id) else {
            return;
        };
        remove_from_index(&mut self.channels, &entry.channels, id);
        remove_from_index(&mut self.patterns, &entry.patterns, id);
    }
}

fn remove_from_index(
    index: &mut FxHashMap<Bytes, FxHashSet<SubscriberId>>,
    keys: &FxHashSet<Bytes>,
    id: SubscriberId,
) {
    for k in keys {
        if let Some(set) = index.get_mut(k) {
            set.remove(&id);
            if set.is_empty() {
                index.remove(k);
            }
        }
    }
}

pub struct PubSubHub {
    next_id: AtomicU64,
    inner: RwLock<HubInner>,
}

impl Default for PubSubHub {
    fn default() -> Self {
        Self::new()
    }
}

impl PubSubHub {
    pub fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            inner: RwLock::new(HubInner::default()),
        }
    }

    pub fn register_subscriber(&self, sink: Arc<dyn PubSubSink>) -> SubscriberId {
        let id = SubscriberId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.inner.write().subscribers.insert(
            id,
            SubscriberEntry {
                sink,
                channels: FxHashSet::default(),
                patterns: FxHashSet::default(),
            },
        );
        id
    }

    pub fn unregister_subscriber(&self, id: SubscriberId) {
        self.inner.write().remove_subscriber(id);
    }

    pub fn subscribe(&self, id: SubscriberId, channels: &[Bytes]) -> usize {
        let mut guard = self.inner.write();
        if !guard.subscribers.contains_key(&id) {
            return 0;
        }
        for ch in channels {
            if let Some(entry) = guard.subscribers.get_mut(&id) {
                entry.channels.insert(ch.clone());
            }
            guard.channels.entry(ch.clone()).or_default().insert(id);
        }
        guard.sub_count(id)
    }

    pub fn unsubscribe(&self, id: SubscriberId, channels: &[Bytes]) -> usize {
        let mut guard = self.inner.write();
        let targets: Vec<Bytes> = if channels.is_empty() {
            guard
                .subscribers
                .get(&id)
                .map(|e| e.channels.iter().cloned().collect())
                .unwrap_or_default()
        } else {
            channels.to_vec()
        };
        for ch in &targets {
            if let Some(entry) = guard.subscribers.get_mut(&id) {
                entry.channels.remove(ch);
            }
            if let Some(set) = guard.channels.get_mut(ch) {
                set.remove(&id);
                if set.is_empty() {
                    guard.channels.remove(ch);
                }
            }
        }
        guard.sub_count(id)
    }

    pub fn psubscribe(&self, id: SubscriberId, patterns: &[Bytes]) -> usize {
        let mut guard = self.inner.write();
        if !guard.subscribers.contains_key(&id) {
            return 0;
        }
        for pat in patterns {
            if let Some(entry) = guard.subscribers.get_mut(&id) {
                entry.patterns.insert(pat.clone());
            }
            guard.patterns.entry(pat.clone()).or_default().insert(id);
        }
        guard.sub_count(id)
    }

    pub fn punsubscribe(&self, id: SubscriberId, patterns: &[Bytes]) -> usize {
        let mut guard = self.inner.write();
        let targets: Vec<Bytes> = if patterns.is_empty() {
            guard
                .subscribers
                .get(&id)
                .map(|e| e.patterns.iter().cloned().collect())
                .unwrap_or_default()
        } else {
            patterns.to_vec()
        };
        for pat in &targets {
            if let Some(entry) = guard.subscribers.get_mut(&id) {
                entry.patterns.remove(pat);
            }
            if let Some(set) = guard.patterns.get_mut(pat) {
                set.remove(&id);
                if set.is_empty() {
                    guard.patterns.remove(pat);
                }
            }
        }
        guard.sub_count(id)
    }

    pub fn publish(&self, channel: &[u8], payload: &[u8]) -> usize {
        let ch_bytes = Bytes::copy_from_slice(channel);
        let pay_bytes = Bytes::copy_from_slice(payload);
        let targets = self.collect_targets(channel, &ch_bytes, &pay_bytes);
        let mut delivered = 0usize;
        let mut closed = Vec::new();
        for (id, sink, msg) in targets {
            match sink.try_send(msg) {
                DeliverStatus::Delivered => delivered += 1,
                DeliverStatus::Full => {}
                DeliverStatus::Closed => closed.push(id),
            }
        }
        if !closed.is_empty() {
            let mut guard = self.inner.write();
            for id in closed {
                guard.remove_subscriber(id);
            }
        }
        delivered
    }

    fn collect_targets(
        &self,
        channel: &[u8],
        ch_bytes: &Bytes,
        pay_bytes: &Bytes,
    ) -> Vec<(SubscriberId, Arc<dyn PubSubSink>, PubSubMessage)> {
        let guard = self.inner.read();
        let mut targets = Vec::new();
        if let Some(ids) = guard.channels.get(channel) {
            for &id in ids {
                if let Some(entry) = guard.subscribers.get(&id) {
                    targets.push((
                        id,
                        Arc::clone(&entry.sink),
                        PubSubMessage::Message {
                            channel: ch_bytes.clone(),
                            payload: pay_bytes.clone(),
                        },
                    ));
                }
            }
        }
        for (pat, ids) in &guard.patterns {
            if glob_match(pat, channel) {
                for &id in ids {
                    if let Some(entry) = guard.subscribers.get(&id) {
                        targets.push((
                            id,
                            Arc::clone(&entry.sink),
                            PubSubMessage::PMessage {
                                pattern: pat.clone(),
                                channel: ch_bytes.clone(),
                                payload: pay_bytes.clone(),
                            },
                        ));
                    }
                }
            }
        }
        targets
    }

    pub fn subscription_count(&self, id: SubscriberId) -> usize {
        self.inner.read().sub_count(id)
    }

    pub fn active_channels(&self, pattern: Option<&[u8]>) -> Vec<Bytes> {
        let guard = self.inner.read();
        guard
            .channels
            .keys()
            .filter(|ch| pattern.is_none_or(|p| glob_match(p, ch)))
            .cloned()
            .collect()
    }

    pub fn num_sub(&self, channels: &[Bytes]) -> Vec<(Bytes, usize)> {
        let guard = self.inner.read();
        channels
            .iter()
            .map(|ch| {
                let cnt = guard.channels.get(ch).map_or(0, FxHashSet::len);
                (ch.clone(), cnt)
            })
            .collect()
    }

    pub fn num_pat(&self) -> usize {
        self.inner
            .read()
            .patterns
            .values()
            .map(FxHashSet::len)
            .sum()
    }

    /// 返回 `(channels, patterns, pubsub_clients)` 只读统计.
    pub fn info_stats(&self) -> (usize, usize, usize) {
        let guard = self.inner.read();
        let channels = guard.channels.len();
        let patterns = guard.patterns.len();
        let clients = guard
            .subscribers
            .values()
            .filter(|sub| !sub.channels.is_empty() || !sub.patterns.is_empty())
            .count();
        (channels, patterns, clients)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    use parking_lot::Mutex;

    use super::*;

    struct MockSink {
        msgs: Mutex<Vec<PubSubMessage>>,
        full: AtomicBool,
        closed: AtomicBool,
    }

    impl MockSink {
        fn new() -> Self {
            Self {
                msgs: Mutex::new(Vec::new()),
                full: AtomicBool::new(false),
                closed: AtomicBool::new(false),
            }
        }
    }

    impl PubSubSink for MockSink {
        fn try_send(&self, msg: PubSubMessage) -> DeliverStatus {
            if self.closed.load(Ordering::Relaxed) {
                return DeliverStatus::Closed;
            }
            if self.full.load(Ordering::Relaxed) {
                return DeliverStatus::Full;
            }
            self.msgs.lock().push(msg);
            DeliverStatus::Delivered
        }
    }

    #[test]
    fn subscribe_psubscribe_idempotent_and_empty_unsub_all() {
        let hub = PubSubHub::new();
        let sink = Arc::new(MockSink::new());
        let id = hub.register_subscriber(sink.clone());

        let ch = Bytes::from_static(b"news.tech");
        let pat = Bytes::from_static(b"news.*");
        assert_eq!(hub.subscribe(id, &[ch.clone(), ch.clone()]), 1);
        assert_eq!(hub.psubscribe(id, &[pat.clone(), pat.clone()]), 2);

        assert_eq!(hub.publish(b"news.tech", b"hello"), 2);
        assert_eq!(sink.msgs.lock().len(), 2);

        assert_eq!(hub.unsubscribe(id, &[]), 1);
        assert_eq!(hub.punsubscribe(id, &[]), 0);
        assert_eq!(hub.publish(b"news.tech", b"bye"), 0);
        hub.unregister_subscriber(id);
    }

    #[test]
    fn full_and_closed_sinks_handled_and_pruned() {
        let hub = PubSubHub::new();
        let full_sink = Arc::new(MockSink::new());
        full_sink.full.store(true, Ordering::Relaxed);
        let closed_sink = Arc::new(MockSink::new());
        closed_sink.closed.store(true, Ordering::Relaxed);

        let ch = Bytes::from_static(b"ch1");
        let id_full = hub.register_subscriber(full_sink);
        let id_closed = hub.register_subscriber(closed_sink);
        hub.subscribe(id_full, std::slice::from_ref(&ch));
        hub.subscribe(id_closed, std::slice::from_ref(&ch));

        assert_eq!(hub.publish(b"ch1", b"msg"), 0);
        assert_eq!(hub.num_sub(std::slice::from_ref(&ch)), vec![(ch, 1)]);
        assert_eq!(hub.subscription_count(id_closed), 0);
    }

    #[test]
    fn concurrent_publish_subscribe_no_deadlock() {
        let hub = Arc::new(PubSubHub::new());
        let mut handles = Vec::new();
        for tid in 0..4u64 {
            let h = Arc::clone(&hub);
            handles.push(thread::spawn(move || {
                let sink = Arc::new(MockSink::new());
                let id = h.register_subscriber(sink);
                let ch = Bytes::from(format!("c:{tid}"));
                let pat = Bytes::from_static(b"c:*");
                for _ in 0..50 {
                    h.subscribe(id, std::slice::from_ref(&ch));
                    h.psubscribe(id, std::slice::from_ref(&pat));
                    h.publish(ch.as_ref(), b"p");
                    h.unsubscribe(id, std::slice::from_ref(&ch));
                }
                h.unregister_subscriber(id);
            }));
        }
        for handle in handles {
            handle.join().expect("join");
        }
        assert!(hub.active_channels(None).is_empty());
        assert_eq!(hub.num_pat(), 0);
    }
}
