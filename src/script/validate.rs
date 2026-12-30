//! Lua 脚本命令分类与声明式 KEYS 访问校验.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use bytes::Bytes;

use crate::common::{
    CommandFlags, CommandMeta, Error, KeySpec, Result, ScriptKeyValidation, ServerMetrics,
    lookup_bytes,
};

const WARN_LOG_INTERVAL_MS: u64 = 1000;

/// 无锁周期聚合告警限流器: 首次立即输出, 此后每个时间窗最多输出一条并携带期间抑制计数.
struct WarnLimiter {
    last_ms: AtomicU64,
    suppressed: AtomicU64,
    epoch: OnceLock<Instant>,
}

impl WarnLimiter {
    const fn new() -> Self {
        Self {
            last_ms: AtomicU64::new(u64::MAX),
            suppressed: AtomicU64::new(0),
            epoch: OnceLock::new(),
        }
    }

    fn observe_at(&self, now_ms: u64) -> Option<u64> {
        let last = self.last_ms.load(Ordering::Relaxed);
        let due = last == u64::MAX || now_ms.saturating_sub(last) >= WARN_LOG_INTERVAL_MS;
        if due
            && self
                .last_ms
                .compare_exchange(last, now_ms, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            Some(self.suppressed.swap(0, Ordering::AcqRel))
        } else {
            self.suppressed.fetch_add(1, Ordering::Relaxed);
            None
        }
    }

    fn observe(&self) -> Option<u64> {
        let now_ms = self.epoch.get_or_init(Instant::now).elapsed().as_millis() as u64;
        self.observe_at(now_ms)
    }
}

static WARN_LIMITER: WarnLimiter = WarnLimiter::new();

/// 周期聚合 warn 日志: 首次立即输出, 此后每 `WARN_LOG_INTERVAL_MS` 最多一条并携带期间抑制计数.
fn maybe_emit_warn(command: &'static str, key_len: usize) {
    if let Some(suppressed) = WARN_LIMITER.observe() {
        tracing::warn!(
            command,
            key_len,
            suppressed_warnings = suppressed,
            "script accessed undeclared key in warn mode (rate-limited)"
        );
    }
}

pub(crate) fn resolve_script_cmd(
    cmd_bytes: &[u8],
    read_only: bool,
) -> Result<&'static CommandMeta> {
    let Some(meta) = lookup_bytes(cmd_bytes) else {
        return Err(Error::Script(
            "Unknown Redis command called from script".into(),
        ));
    };
    if meta.flags.contains(CommandFlags::NOSCRIPT) || meta.flags.contains(CommandFlags::ADMIN) {
        return Err(Error::Script(
            "This Redis command is not allowed from script".into(),
        ));
    }
    if read_only && !meta.flags.contains(CommandFlags::READONLY) {
        return Err(Error::ReadOnly(
            "Write commands are not allowed from read-only scripts.".into(),
        ));
    }
    Ok(meta)
}

pub(crate) fn validate_command_access(
    meta: &CommandMeta,
    args: &[Bytes],
    declared_keys: &[Bytes],
    policy: ScriptKeyValidation,
    metrics: Option<&ServerMetrics>,
    warned: &mut bool,
) -> std::result::Result<(), String> {
    if matches!(meta.key_spec, KeySpec::Dynamic) {
        return Err(format!(
            "ERR script attempted to call dynamic-key command '{}'",
            meta.name
        ));
    }
    if matches!(meta.key_spec, KeySpec::None) {
        if matches!(meta.name, "TIME" | "PING" | "ECHO") {
            return Ok(());
        }
        return Err(format!(
            "ERR command '{}' is not allowed from script",
            meta.name
        ));
    }
    let mut check = |key: &[u8]| -> std::result::Result<(), String> {
        if matches!(policy, ScriptKeyValidation::Allow) {
            return Ok(());
        }
        if declared_keys
            .iter()
            .any(|declared| declared.as_ref() == key)
        {
            return Ok(());
        }
        match policy {
            ScriptKeyValidation::Allow => Ok(()),
            ScriptKeyValidation::Warn => {
                if let Some(metrics) = metrics {
                    metrics.record_script_key_warning();
                }
                if !*warned {
                    *warned = true;
                    maybe_emit_warn(meta.name, key.len());
                }
                Ok(())
            }
            ScriptKeyValidation::Reject => {
                if let Some(metrics) = metrics {
                    metrics.record_script_key_reject();
                }
                Err(format!(
                    "ERR script attempted to access undeclared key (command '{}', key_len {})",
                    meta.name,
                    key.len()
                ))
            }
        }
    };
    match meta.key_spec {
        KeySpec::Range { first, last, step } => {
            let argc = args.len() + 1;
            let end = if last >= 0 {
                last
            } else {
                argc as isize + last
            };
            if first == 0 || end < first as isize {
                return Ok(());
            }
            let mut pos = first;
            while (pos as isize) <= end {
                if let Some(arg) = args.get(pos - 1) {
                    check(arg.as_ref())?;
                }
                if step == 0 {
                    break;
                }
                pos += step;
            }
            Ok(())
        }
        KeySpec::Counted {
            count_arg,
            first_key,
        } => {
            let raw_count = args
                .get(count_arg.saturating_sub(1))
                .ok_or_else(|| format!("ERR invalid key count for command '{}'", meta.name))?;
            let count_str = std::str::from_utf8(raw_count)
                .map_err(|_| format!("ERR invalid key count for command '{}'", meta.name))?;
            let count: isize = count_str
                .parse()
                .map_err(|_| format!("ERR invalid key count for command '{}'", meta.name))?;
            if count < 0 {
                return Err(format!(
                    "ERR number of keys can't be negative for command '{}'",
                    meta.name
                ));
            }
            let count = count as usize;
            let start_idx = first_key.saturating_sub(1);
            if args.len() < start_idx.saturating_add(count) {
                return Err(format!(
                    "ERR number of keys exceeds arguments for command '{}'",
                    meta.name
                ));
            }
            for arg in &args[start_idx..start_idx + count] {
                check(arg.as_ref())?;
            }
            Ok(())
        }
        KeySpec::None | KeySpec::Dynamic => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warn_mode_records_metrics_and_reject_remains_fatal() {
        let metrics = ServerMetrics::new();
        let meta = lookup_bytes(b"GET").expect("command meta");
        let args = [Bytes::from_static(b"undeclared")];
        let declared: [Bytes; 0] = [];
        let mut warned = false;
        validate_command_access(
            meta,
            &args,
            &declared,
            ScriptKeyValidation::Warn,
            Some(&metrics),
            &mut warned,
        )
        .expect("warn allows undeclared key");
        assert!(warned);
        assert_eq!(metrics.snapshot().script_key_warnings, 1);

        let mut warned = false;
        let err = validate_command_access(
            meta,
            &args,
            &declared,
            ScriptKeyValidation::Reject,
            Some(&metrics),
            &mut warned,
        )
        .expect_err("reject must fail");
        assert!(err.contains("undeclared key"));
        assert!(!warned);
        assert_eq!(metrics.snapshot().script_key_rejects, 1);

        validate_command_access(
            meta,
            &args,
            &declared,
            ScriptKeyValidation::Allow,
            Some(&metrics),
            &mut warned,
        )
        .expect("allow short-circuits key check");
    }

    #[test]
    fn warn_rate_limiter_emits_first_and_interval_with_suppressed_count() {
        let limiter = WarnLimiter::new();
        assert_eq!(limiter.observe_at(0), Some(0));
        assert_eq!(limiter.observe_at(1), None);
        assert_eq!(limiter.observe_at(999), None);
        assert_eq!(limiter.observe_at(1000), Some(2));
        assert_eq!(limiter.observe_at(1001), None);
        assert_eq!(limiter.observe_at(2000), Some(1));
        assert_eq!(limiter.observe_at(3500), Some(0));
    }
}
