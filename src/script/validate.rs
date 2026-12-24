//! Lua 脚本命令分类与声明式 KEYS 访问校验.

use bytes::Bytes;

use crate::common::{
    CommandFlags, CommandMeta, Error, KeySpec, Result, ScriptKeyValidation, ServerMetrics,
    lookup_bytes,
};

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
                    tracing::warn!(
                        command = meta.name,
                        key_len = key.len(),
                        "script accessed undeclared key in warn mode"
                    );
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
