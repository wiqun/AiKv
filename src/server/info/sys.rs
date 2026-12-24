//! 纯 Safe Rust 进程与宿主机资源采样 (`/proc` + 环境元信息).

#[cfg(target_os = "linux")]
use std::fs;

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct CpuTimesSec {
    pub(crate) sys: f64,
    pub(crate) user: f64,
    pub(crate) sys_children: f64,
    pub(crate) user_children: f64,
}

pub(crate) fn read_process_rss_bytes() -> u64 {
    #[cfg(target_os = "linux")]
    {
        read_proc_status_kb("VmRSS:")
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}

pub(crate) fn read_process_rss_peak_bytes() -> u64 {
    #[cfg(target_os = "linux")]
    {
        let hwm = read_proc_status_kb("VmHWM:");
        if hwm > 0 {
            hwm
        } else {
            read_process_rss_bytes()
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}

pub(crate) fn read_total_system_memory_bytes() -> u64 {
    #[cfg(target_os = "linux")]
    {
        let host = read_proc_meminfo_total_bytes();
        match read_cgroup_memory_limit_bytes() {
            Some(limit) if host > 0 => host.min(limit),
            Some(limit) => limit,
            None => host,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}

pub(crate) fn read_cgroup_memory_bytes() -> u64 {
    #[cfg(target_os = "linux")]
    {
        read_cgroup_file_u64("/sys/fs/cgroup/memory.current")
            .or_else(read_cgroup_v2_nested_memory_bytes)
            .or_else(|| read_cgroup_file_u64("/sys/fs/cgroup/memory/memory.usage_in_bytes"))
            .unwrap_or(0)
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}

#[cfg(target_os = "linux")]
fn read_cgroup_file_u64(path: &str) -> Option<u64> {
    let raw = fs::read_to_string(path).ok()?;
    raw.trim().parse::<u64>().ok()
}

#[cfg(target_os = "linux")]
fn read_cgroup_v2_nested_memory_bytes() -> Option<u64> {
    let raw = fs::read_to_string("/proc/self/cgroup").ok()?;
    for line in raw.lines() {
        let Some(rel) = line.strip_prefix("0::") else {
            continue;
        };
        let rel = rel.trim().trim_start_matches('/');
        let path = if rel.is_empty() {
            "/sys/fs/cgroup/memory.current".to_string()
        } else {
            format!("/sys/fs/cgroup/{rel}/memory.current")
        };
        if let Some(v) = read_cgroup_file_u64(&path) {
            return Some(v);
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn read_proc_meminfo_total_bytes() -> u64 {
    let Ok(meminfo) = fs::read_to_string("/proc/meminfo") else {
        return 0;
    };
    for line in meminfo.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            let kb = rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            return kb.saturating_mul(1024);
        }
    }
    0
}

#[cfg(target_os = "linux")]
fn read_cgroup_memory_limit_bytes() -> Option<u64> {
    if let Ok(raw) = fs::read_to_string("/sys/fs/cgroup/memory.max")
        && let Ok(v) = raw.trim().parse::<u64>()
        && v > 0
    {
        return Some(v);
    }
    if let Ok(raw) = fs::read_to_string("/sys/fs/cgroup/memory/memory.limit_in_bytes")
        && let Ok(v) = raw.trim().parse::<u64>()
        && v > 0
        && v < (1u64 << 60)
    {
        return Some(v);
    }
    None
}

#[cfg(target_os = "linux")]
fn read_proc_status_kb(prefix: &str) -> u64 {
    let Ok(status) = fs::read_to_string("/proc/self/status") else {
        return 0;
    };
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix(prefix) {
            let kb = rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            return kb.saturating_mul(1024);
        }
    }
    0
}

pub(crate) fn read_process_cpu_times() -> CpuTimesSec {
    #[cfg(target_os = "linux")]
    {
        const USER_HZ: f64 = 100.0;
        let Ok(stat) = fs::read_to_string("/proc/self/stat") else {
            return CpuTimesSec::default();
        };
        let Some(rparen) = stat.rfind(')') else {
            return CpuTimesSec::default();
        };
        let fields: Vec<&str> = stat[rparen + 1..].split_whitespace().collect();
        // 字段索引自 state (index 0, 原第3字段) 起: utime=11, stime=12, cutime=13, cstime=14
        let parse_f = |idx: usize| -> f64 {
            fields
                .get(idx)
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0) as f64
                / USER_HZ
        };
        CpuTimesSec {
            user: parse_f(11),
            sys: parse_f(12),
            user_children: parse_f(13),
            sys_children: parse_f(14),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        CpuTimesSec::default()
    }
}

pub(crate) fn read_os_string() -> String {
    #[cfg(target_os = "linux")]
    {
        let ostype = fs::read_to_string("/proc/sys/kernel/ostype")
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "Linux".to_string());
        let release = fs::read_to_string("/proc/sys/kernel/osrelease")
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "unknown".to_string());
        format!("{ostype} {release} {}", std::env::consts::ARCH)
    }
    #[cfg(not(target_os = "linux"))]
    {
        format!("{} {}", std::env::consts::OS, std::env::consts::ARCH)
    }
}

pub(crate) fn read_executable_path() -> String {
    std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

pub(crate) const fn multiplexing_api_name() -> &'static str {
    #[cfg(target_os = "linux")]
    {
        "epoll"
    }
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    ))]
    {
        "kqueue"
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    )))]
    {
        "mio"
    }
}

pub(crate) const fn mem_allocator_name() -> &'static str {
    #[cfg(not(target_env = "msvc"))]
    {
        "jemalloc"
    }
    #[cfg(target_env = "msvc")]
    {
        "system"
    }
}

pub(crate) fn format_bytes_human(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const TIB: f64 = 1024.0 * 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if bytes < 1024 {
        format!("{bytes}B")
    } else if b < MIB {
        format!("{:.2}K", b / KIB)
    } else if b < GIB {
        format!("{:.2}M", b / MIB)
    } else if b < TIB {
        format!("{:.2}G", b / GIB)
    } else {
        format!("{:.2}T", b / TIB)
    }
}
