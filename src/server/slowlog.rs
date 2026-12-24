//! 服务端慢日志 (`SLOWLOG`) 环形缓冲区与参数截断模块.

use std::collections::VecDeque;
use std::io::{BufWriter, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use parking_lot::Mutex;

use crate::protocol::RespValue;

const SLOWLOG_MAX_ARGC: usize = 32;
const SLOWLOG_MAX_ARG_BYTES: usize = 128;
const SLOWLOG_DEFAULT_GET_COUNT: usize = 10;
const MAX_ERROR_LOGS_PER_SEC: u64 = 20;
const MAX_SLOWLOG_EMITS_PER_SEC: u64 = 200;
const ERROR_MSG_MAX_BYTES: usize = 256;
const SLOWLOG_IO_QUEUE_CAP: usize = 1024;

enum SlowLogSinkMessage {
    SlowLog(Arc<SlowLogEntry>),
    ErrorLine(String),
}

struct AsyncStderrSink {
    tx: Option<SyncSender<SlowLogSinkMessage>>,
    handle: Option<JoinHandle<()>>,
    dropped: AtomicU64,
}

impl AsyncStderrSink {
    fn start(instance: String) -> Self {
        let (tx, rx) = mpsc::sync_channel::<SlowLogSinkMessage>(SLOWLOG_IO_QUEUE_CAP);
        let handle = thread::Builder::new()
            .name("aikv-slowlog".into())
            .spawn(move || stderr_writer_loop(rx, instance))
            .ok();
        Self {
            tx: handle.is_some().then_some(tx),
            handle,
            dropped: AtomicU64::new(0),
        }
    }

    fn try_emit(&self, message: SlowLogSinkMessage) -> bool {
        let Some(tx) = &self.tx else {
            return false;
        };
        match tx.try_send(message) {
            Ok(()) => true,
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    }

    fn record_drop(&self) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
    }

    #[cfg(test)]
    fn dropped_count(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

impl Drop for AsyncStderrSink {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn stderr_writer_loop(rx: mpsc::Receiver<SlowLogSinkMessage>, instance: String) {
    let mut batch = String::with_capacity(4096);
    while let Ok(first) = rx.recv() {
        batch.clear();
        write_sink_message(&mut batch, &instance, first);
        while batch.len() < 64 * 1024 {
            match rx.try_recv() {
                Ok(next) => write_sink_message(&mut batch, &instance, next),
                Err(_) => break,
            }
        }
        let stderr = std::io::stderr();
        let mut writer = BufWriter::new(stderr.lock());
        let _ = writer.write_all(batch.as_bytes());
        let _ = writer.flush();
    }
}

fn write_sink_message(out: &mut String, instance: &str, message: SlowLogSinkMessage) {
    match message {
        SlowLogSinkMessage::SlowLog(entry) => {
            entry.write_json_line(instance, out);
            out.push('\n');
        }
        SlowLogSinkMessage::ErrorLine(line) => {
            out.push_str(&line);
            out.push('\n');
        }
    }
}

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

    /// 序列化为单行结构化 JSON, 供测试与外部日志采集器消费.
    #[cfg(test)]
    pub(crate) fn to_json_line(&self, instance: &str) -> String {
        let mut out = String::with_capacity(256);
        self.write_json_line(instance, &mut out);
        out
    }

    fn write_json_line(&self, instance: &str, out: &mut String) {
        use std::fmt::Write as _;
        out.push_str("{\"event\":\"aikv_slowlog\",\"instance\":");
        push_json_str(out, instance);
        out.push_str(",\"id\":");
        let _ = write!(out, "{}", self.id);
        out.push_str(",\"timestamp\":");
        let _ = write!(out, "{}", self.timestamp_secs);
        out.push_str(",\"duration_us\":");
        let _ = write!(out, "{}", self.duration_us);
        out.push_str(",\"cmd\":");
        let cmd = self.argv.first().map_or(&[][..], Bytes::as_ref);
        push_json_bytes(out, cmd);
        out.push_str(",\"argc\":");
        let _ = write!(out, "{}", self.argv.len());
        out.push_str(",\"argv\":[");
        for (idx, arg) in self.argv.iter().enumerate() {
            if idx > 0 {
                out.push(',');
            }
            push_json_bytes(out, arg);
        }
        out.push_str("],\"client_addr\":");
        push_json_str(out, &self.client_addr);
        out.push_str(",\"client_name\":");
        push_json_str(out, &self.client_name);
        out.push('}');
    }
}

fn push_json_bytes(out: &mut String, raw: &[u8]) {
    push_json_str(out, &String::from_utf8_lossy(raw));
}

fn push_json_str(out: &mut String, value: &str) {
    use std::fmt::Write as _;
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// 并发安全的慢日志环形缓冲区 (`SlowLog`).
pub(crate) struct SlowLog {
    instance: String,
    slower_than_us: AtomicI64,
    max_len: AtomicUsize,
    next_id: AtomicU64,
    error_sample_state: AtomicU64,
    slowlog_emit_state: AtomicU64,
    entries: Mutex<VecDeque<Arc<SlowLogEntry>>>,
    sink: AsyncStderrSink,
}

impl SlowLog {
    pub(crate) fn with_instance(
        slower_than_us: i64,
        max_len: usize,
        instance: impl Into<String>,
    ) -> Self {
        let instance: String = instance.into();
        let sink = AsyncStderrSink::start(instance.clone());
        Self {
            instance,
            slower_than_us: AtomicI64::new(slower_than_us),
            max_len: AtomicUsize::new(max_len),
            next_id: AtomicU64::new(0),
            error_sample_state: AtomicU64::new(0),
            slowlog_emit_state: AtomicU64::new(0),
            entries: Mutex::new(VecDeque::with_capacity(max_len.min(256))),
            sink,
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
        cmd: &'static str,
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
        let timestamp_secs = unix_now_secs();
        let entry = Arc::new(SlowLogEntry {
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            timestamp_secs,
            duration_us,
            argv: format_argv(cmd, args),
            client_addr: client_addr.to_owned(),
            client_name: client_name.unwrap_or("").to_owned(),
        });
        {
            let mut guard = self.entries.lock();
            guard.push_front(Arc::clone(&entry));
            while guard.len() > max_len {
                guard.pop_back();
            }
        }
        if self.try_acquire_slowlog_emit(timestamp_secs) {
            if !self.sink.try_emit(SlowLogSinkMessage::SlowLog(entry)) {
                self.sink.record_drop();
            }
        } else {
            self.sink.record_drop();
        }
    }

    pub(crate) fn get(&self, count: Option<usize>) -> Vec<SlowLogEntry> {
        let limit = count.unwrap_or(SLOWLOG_DEFAULT_GET_COUNT);
        if limit == 0 {
            return Vec::new();
        }
        let guard = self.entries.lock();
        guard.iter().take(limit).map(|e| (**e).clone()).collect()
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.lock().len()
    }

    pub(crate) fn reset(&self) {
        self.entries.lock().clear();
    }

    fn try_acquire_slowlog_emit(&self, now_sec: u64) -> bool {
        let mut cur = self.slowlog_emit_state.load(Ordering::Relaxed);
        loop {
            let cur_sec = cur >> 16;
            let cur_cnt = cur & 0xFFFF;
            let next = if cur_sec != now_sec {
                (now_sec << 16) | 1
            } else if cur_cnt >= MAX_SLOWLOG_EMITS_PER_SEC {
                return false;
            } else {
                (now_sec << 16) | (cur_cnt + 1)
            };
            match self.slowlog_emit_state.compare_exchange_weak(
                cur,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
    }

    pub(crate) fn try_acquire_error_sample(&self, now_sec: u64) -> bool {
        let mut cur = self.error_sample_state.load(Ordering::Relaxed);
        loop {
            let cur_sec = cur >> 16;
            let cur_cnt = cur & 0xFFFF;
            let next = if cur_sec != now_sec {
                (now_sec << 16) | 1
            } else if cur_cnt >= MAX_ERROR_LOGS_PER_SEC {
                return false;
            } else {
                (now_sec << 16) | (cur_cnt + 1)
            };
            match self.error_sample_state.compare_exchange_weak(
                cur,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
    }

    pub(crate) fn format_error_json_line(
        &self,
        now_sec: u64,
        kind: &str,
        cmd: &str,
        error_msg: &str,
        client_addr: &str,
    ) -> String {
        let truncated = truncate_utf8(error_msg, ERROR_MSG_MAX_BYTES);
        serde_json::json!({
            "event": "aikv_error",
            "instance": self.instance,
            "timestamp": now_sec,
            "kind": kind,
            "cmd": cmd,
            "error": truncated,
            "client_addr": client_addr,
        })
        .to_string()
    }

    /// 无锁秒级限速采样输出结构化错误日志至后台异步 `stderr` 队列 (每秒至多 20 条, 绝不阻塞 `WorkerRuntime`).
    pub(crate) fn maybe_log_error(
        &self,
        kind: &str,
        cmd: &str,
        error_msg: &str,
        client_addr: &str,
    ) {
        let now_sec = unix_now_secs();
        if !self.try_acquire_error_sample(now_sec) {
            return;
        }
        let line = self.format_error_json_line(now_sec, kind, cmd, error_msg, client_addr);
        let _ = self.sink.try_emit(SlowLogSinkMessage::ErrorLine(line));
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn format_argv(cmd: &'static str, args: &[Bytes]) -> Vec<Bytes> {
    let total_argc = 1 + args.len();
    let keep_args = args.len().min(SLOWLOG_MAX_ARGC.saturating_sub(1));
    let has_more_args = total_argc > SLOWLOG_MAX_ARGC;
    let cap = 1 + keep_args + usize::from(has_more_args);
    let mut out = Vec::with_capacity(cap);
    let cmd_bytes = if cmd.len() <= SLOWLOG_MAX_ARG_BYTES {
        Bytes::from_static(cmd.as_bytes())
    } else {
        let raw = Bytes::copy_from_slice(cmd.as_bytes());
        truncate_arg_bytes(&raw)
    };
    out.push(cmd_bytes);
    for arg in args.iter().take(keep_args) {
        out.push(truncate_arg_bytes(arg));
    }
    if has_more_args {
        let omitted = total_argc - SLOWLOG_MAX_ARGC;
        out.push(Bytes::from(format!("... ({omitted} more arguments)")));
    }
    out
}

fn truncate_arg_bytes(raw: &Bytes) -> Bytes {
    if raw.len() <= SLOWLOG_MAX_ARG_BYTES {
        return raw.clone();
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

    #[test]
    fn error_log_sampler_caps_per_second_and_formats_json() {
        let log = SlowLog::with_instance(1_000, 16, "0.0.0.0:6379");
        let passed_sec1 = (0..30)
            .filter(|_| log.try_acquire_error_sample(100))
            .count();
        assert_eq!(passed_sec1, MAX_ERROR_LOGS_PER_SEC as usize);
        // 进入下一秒后自动重置配额
        assert!(log.try_acquire_error_sample(101));

        let line = log.format_error_json_line(
            101,
            "WRONGTYPE",
            "HGET",
            "WRONGTYPE Operation against a key holding the wrong kind of value",
            "127.0.0.1:12345",
        );
        let val: serde_json::Value = serde_json::from_str(&line).expect("valid error json");
        assert_eq!(val["event"], "aikv_error");
        assert_eq!(val["instance"], "0.0.0.0:6379");
        assert_eq!(val["kind"], "WRONGTYPE");
        assert_eq!(val["cmd"], "HGET");
        assert_eq!(val["client_addr"], "127.0.0.1:12345");
    }

    #[test]
    fn slowlog_async_sink_burst_is_nonblocking_and_drops_cleanly() {
        let log = SlowLog::with_instance(0, 64, "async-sink-test");
        for i in 0..2_048u32 {
            log.maybe_record(
                "SET",
                &[Bytes::from(format!("k{i}")), Bytes::from_static(b"v")],
                100,
                "127.0.0.1:9000",
                None,
            );
        }
        assert_eq!(log.len(), 64);
        let _ = log.sink.dropped_count();
    }
}
