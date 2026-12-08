//! 服务端慢日志 (`SLOWLOG`) 环形缓冲区与参数截断模块.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use parking_lot::Mutex;

use crate::protocol::RespValue;

const SLOWLOG_MAX_ARGC: usize = 32;
const SLOWLOG_MAX_ARG_BYTES: usize = 128;
const SLOWLOG_DEFAULT_GET_COUNT: usize = 10;

/// 单条慢日志记录.
#[derive(Debug, Clone)]
pub(crate) struct SlowLogEntry {
    pub(crate) id: u64,
    pub(crate) timestamp_secs: u64,
    pub(crate) duration_us: u64,
    pub(crate) argv: Vec<Bytes>,
    pub(crate) client_addr: String,
    pub(crate) client_name: String,
}

impl SlowLogEntry {
    /// 编码为 Redis 标准 6 元组 RESP 数组.
    pub(crate) fn to_resp(&self) -> RespValue {
        let argv = self
            .argv
            .iter()
            .cloned()
            .map(|b| RespValue::BulkString(Some(b)))
            .collect();
        RespValue::Array(Some(vec![
            RespValue::Integer(self.id as i64),
            RespValue::Integer(self.timestamp_secs as i64),
            RespValue::Integer(self.duration_us as i64),
            RespValue::Array(Some(argv)),
            RespValue::BulkString(Some(Bytes::from(self.client_addr.clone()))),
            RespValue::BulkString(Some(Bytes::from(self.client_name.clone()))),
        ]))
    }

    /// 序列化为单行结构化 JSON, 供外部日志采集器消费.
    pub(crate) fn to_json_line(&self, instance: &str) -> String {
        let argv: Vec<String> = self
            .argv
            .iter()
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .collect();
        let cmd = argv.first().cloned().unwrap_or_default();
        serde_json::json!({
            "event": "aikv_slowlog",
            "instance": instance,
            "id": self.id,
            "timestamp": self.timestamp_secs,
            "duration_us": self.duration_us,
            "cmd": cmd,
            "argc": argv.len(),
            "argv": argv,
            "client_addr": self.client_addr,
            "client_name": self.client_name,
        })
        .to_string()
    }
}

/// 并发安全的慢日志环形缓冲区 (`SlowLog`).
pub(crate) struct SlowLog {
    instance: String,
    slower_than_us: AtomicI64,
    max_len: AtomicUsize,
    next_id: AtomicU64,
    entries: Mutex<VecDeque<SlowLogEntry>>,
}

impl SlowLog {
    pub(crate) fn with_instance(
        slower_than_us: i64,
        max_len: usize,
        instance: impl Into<String>,
    ) -> Self {
        Self {
            instance: instance.into(),
            slower_than_us: AtomicI64::new(slower_than_us),
            max_len: AtomicUsize::new(max_len),
            next_id: AtomicU64::new(0),
            entries: Mutex::new(VecDeque::with_capacity(max_len.min(256))),
        }
    }

    pub(crate) fn is_enabled(&self) -> bool {
        self.slower_than_us.load(Ordering::Relaxed) >= 0 && self.max_len.load(Ordering::Relaxed) > 0
    }

    pub(crate) fn slower_than_us(&self) -> i64 {
        self.slower_than_us.load(Ordering::Relaxed)
    }

    pub(crate) fn set_slower_than_us(&self, val: i64) {
        self.slower_than_us.store(val, Ordering::Relaxed);
    }

    pub(crate) fn max_len(&self) -> usize {
        self.max_len.load(Ordering::Relaxed)
    }

    pub(crate) fn set_max_len(&self, new_max: usize) {
        self.max_len.store(new_max, Ordering::Relaxed);
        let mut guard = self.entries.lock();
        while guard.len() > new_max {
            guard.pop_back();
        }
    }

    /// 仅当耗时达到阈值且队列容量大于 0 时才拷贝参数并写入.
    pub(crate) fn maybe_record(
        &self,
        cmd: &str,
        args: &[Bytes],
        duration_us: u64,
        client_addr: &str,
        client_name: Option<&str>,
    ) {
        let threshold = self.slower_than_us.load(Ordering::Relaxed);
        if threshold < 0 || duration_us < threshold as u64 {
            return;
        }
        let max_len = self.max_len.load(Ordering::Relaxed);
        if max_len == 0 {
            return;
        }
        let entry = SlowLogEntry {
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            timestamp_secs: unix_now_secs(),
            duration_us,
            argv: format_argv(cmd, args),
            client_addr: client_addr.to_owned(),
            client_name: client_name.unwrap_or("").to_owned(),
        };
        eprintln!("{}", entry.to_json_line(&self.instance));
        let mut guard = self.entries.lock();
        guard.push_front(entry);
        while guard.len() > max_len {
            guard.pop_back();
        }
    }

    pub(crate) fn get(&self, count: Option<usize>) -> Vec<SlowLogEntry> {
        let limit = count.unwrap_or(SLOWLOG_DEFAULT_GET_COUNT);
        if limit == 0 {
            return Vec::new();
        }
        let guard = self.entries.lock();
        guard.iter().take(limit).cloned().collect()
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.lock().len()
    }

    pub(crate) fn reset(&self) {
        self.entries.lock().clear();
    }
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn format_argv(cmd: &str, args: &[Bytes]) -> Vec<Bytes> {
    let total_argc = 1 + args.len();
    let keep_args = args.len().min(SLOWLOG_MAX_ARGC.saturating_sub(1));
    let has_more_args = total_argc > SLOWLOG_MAX_ARGC;
    let cap = 1 + keep_args + usize::from(has_more_args);
    let mut out = Vec::with_capacity(cap);
    out.push(truncate_arg(cmd.as_bytes()));
    for arg in args.iter().take(keep_args) {
        out.push(truncate_arg(arg));
    }
    if has_more_args {
        let omitted = total_argc - SLOWLOG_MAX_ARGC;
        out.push(Bytes::from(format!("... ({omitted} more arguments)")));
    }
    out
}

fn truncate_arg(raw: &[u8]) -> Bytes {
    if raw.len() <= SLOWLOG_MAX_ARG_BYTES {
        return Bytes::copy_from_slice(raw);
    }
    let omitted = raw.len() - SLOWLOG_MAX_ARG_BYTES;
    let suffix = format!("... ({omitted} more bytes)");
    let mut buf = Vec::with_capacity(SLOWLOG_MAX_ARG_BYTES + suffix.len());
    buf.extend_from_slice(&raw[..SLOWLOG_MAX_ARG_BYTES]);
    buf.extend_from_slice(suffix.as_bytes());
    Bytes::from(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slowlog_entry_to_json_line_contains_expected_fields() {
        let log = SlowLog::with_instance(1_000, 16, "node-1-0.0.0.0:6379");
        log.maybe_record(
            "SET",
            &[Bytes::from_static(b"mykey"), Bytes::from_static(b"myval")],
            2_500,
            "127.0.0.1:50000",
            Some("bench"),
        );
        let entries = log.get(Some(1));
        assert_eq!(entries.len(), 1);
        let val: serde_json::Value =
            serde_json::from_str(&entries[0].to_json_line("node-1-0.0.0.0:6379"))
                .expect("valid json");
        assert_eq!(val["event"], "aikv_slowlog");
        assert_eq!(val["instance"], "node-1-0.0.0.0:6379");
        assert_eq!(val["cmd"], "SET");
        assert_eq!(val["duration_us"], 2_500);
        assert_eq!(val["argc"], 3);
        assert_eq!(val["client_addr"], "127.0.0.1:50000");
        assert_eq!(val["client_name"], "bench");
    }
}
