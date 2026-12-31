use std::fs;
use std::path::Path;
use std::time::Duration;

use nix::sys::statvfs::statvfs;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum MetricsError {
    #[error("failed to read {path}: {source}")]
    ReadProc {
        path: &'static str,
        source: std::io::Error,
    },
    #[error("failed to parse {what}: {detail}")]
    Parse { what: &'static str, detail: String },
    #[error("failed to stat filesystem {mount}: {source}")]
    StatFs { mount: String, source: nix::Error },
}

#[derive(Debug, Clone, Copy, Default)]
pub struct CpuTimes {
    pub total: u64,
    pub idle: u64,
}

impl CpuTimes {
    pub fn usage_percent_since(self, previous: Self) -> f64 {
        let total_delta = self.total.saturating_sub(previous.total);
        let idle_delta = self.idle.saturating_sub(previous.idle);
        if total_delta == 0 {
            return 0.0;
        }
        let busy = total_delta.saturating_sub(idle_delta);
        (busy as f64 / total_delta as f64 * 100.0).clamp(0.0, 100.0)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct LoadAverage {
    pub one: f64,
    pub five: f64,
    pub fifteen: f64,
}

#[derive(Debug, Clone, Copy)]
pub struct MemoryStats {
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub swap_total_bytes: u64,
    pub swap_free_bytes: u64,
}

impl MemoryStats {
    pub fn used_bytes(self) -> u64 {
        self.total_bytes.saturating_sub(self.available_bytes)
    }

    pub fn used_percent(self) -> f64 {
        if self.total_bytes == 0 {
            return 0.0;
        }
        (self.used_bytes() as f64 / self.total_bytes as f64 * 100.0).clamp(0.0, 100.0)
    }

    pub fn swap_used_bytes(self) -> u64 {
        self.swap_total_bytes.saturating_sub(self.swap_free_bytes)
    }

    pub fn swap_used_percent(self) -> f64 {
        if self.swap_total_bytes == 0 {
            return 0.0;
        }
        (self.swap_used_bytes() as f64 / self.swap_total_bytes as f64 * 100.0).clamp(0.0, 100.0)
    }
}

#[derive(Debug, Clone)]
pub struct DiskStats {
    pub mount: String,
    pub total_bytes: u64,
    pub available_bytes: u64,
}

impl DiskStats {
    pub fn used_bytes(&self) -> u64 {
        self.total_bytes.saturating_sub(self.available_bytes)
    }

    pub fn used_percent(&self) -> f64 {
        if self.total_bytes == 0 {
            return 0.0;
        }
        (self.used_bytes() as f64 / self.total_bytes as f64 * 100.0).clamp(0.0, 100.0)
    }
}

#[derive(Debug, Clone)]
pub struct NetInterfaceStats {
    pub name: String,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct ProcessStats {
    pub pid: u32,
    pub name: String,
    pub rss_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct ServiceStats {
    pub name: String,
    pub rss_bytes: u64,
    pub process_count: usize,
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub server_name: String,
    pub uptime_secs: u64,
    pub cpu_percent: f64,
    pub load: LoadAverage,
    pub memory: MemoryStats,
    pub disks: Vec<DiskStats>,
    pub net: Vec<NetInterfaceStats>,
}

/// Read the system hostname safely without invoking any shell.
pub fn read_hostname(override_name: Option<&str>) -> String {
    if let Some(name) = override_name {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Ok(hostname) = nix::unistd::gethostname()
        && let Ok(s) = hostname.into_string()
    {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "unknown-host".to_string())
}

pub fn read_cpu_times() -> Result<CpuTimes, MetricsError> {
    let content = fs::read_to_string("/proc/stat").map_err(|source| MetricsError::ReadProc {
        path: "/proc/stat",
        source,
    })?;
    parse_proc_stat(&content)
}

pub async fn sample_cpu_percent(window: Duration) -> Result<f64, MetricsError> {
    let first = read_cpu_times()?;
    tokio::time::sleep(window).await;
    let second = read_cpu_times()?;
    Ok(second.usage_percent_since(first))
}

pub fn read_uptime_secs() -> Result<u64, MetricsError> {
    let content = fs::read_to_string("/proc/uptime").map_err(|source| MetricsError::ReadProc {
        path: "/proc/uptime",
        source,
    })?;
    parse_proc_uptime(&content)
}

pub fn read_load_average() -> Result<LoadAverage, MetricsError> {
    let content = fs::read_to_string("/proc/loadavg").map_err(|source| MetricsError::ReadProc {
        path: "/proc/loadavg",
        source,
    })?;
    parse_proc_loadavg(&content)
}

pub fn read_memory() -> Result<MemoryStats, MetricsError> {
    let content = fs::read_to_string("/proc/meminfo").map_err(|source| MetricsError::ReadProc {
        path: "/proc/meminfo",
        source,
    })?;
    parse_proc_meminfo(&content)
}

pub fn read_disk(mount: &str) -> Result<DiskStats, MetricsError> {
    let stat = statvfs(Path::new(mount)).map_err(|source| MetricsError::StatFs {
        mount: mount.to_string(),
        source,
    })?;
    let frsize = stat.fragment_size();
    let total_bytes = stat.blocks().saturating_mul(frsize);
    let available_bytes = stat.blocks_available().saturating_mul(frsize);
    Ok(DiskStats {
        mount: mount.to_string(),
        total_bytes,
        available_bytes,
    })
}

pub fn read_disks(mounts: &[String]) -> Vec<DiskStats> {
    let mut out = Vec::with_capacity(mounts.len());
    for mount in mounts {
        match read_disk(mount) {
            Ok(d) => out.push(d),
            Err(err) => {
                tracing::warn!(mount = %mount, error = %err, "failed to read disk stats");
            }
        }
    }
    out
}

pub fn read_network() -> Result<Vec<NetInterfaceStats>, MetricsError> {
    let content = fs::read_to_string("/proc/net/dev").map_err(|source| MetricsError::ReadProc {
        path: "/proc/net/dev",
        source,
    })?;
    Ok(parse_proc_net_dev(&content))
}

/// Safely scans `/proc/<pid>/comm` and `/proc/<pid>/status` to find top
/// processes by resident set size (RSS), without spawning `ps` or a shell.
pub fn read_top_processes(limit: usize) -> Vec<ProcessStats> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut procs = Vec::new();
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        let Ok(pid) = name_str.parse::<u32>() else {
            continue;
        };
        let proc_dir = entry.path();
        let Ok(status) = fs::read_to_string(proc_dir.join("status")) else {
            continue;
        };
        let Some(rss_kb) = parse_vm_rss_kb(&status) else {
            continue;
        };
        if rss_kb == 0 {
            continue;
        }
        let comm = fs::read_to_string(proc_dir.join("comm"))
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| format!("pid-{pid}"));
        procs.push(ProcessStats {
            pid,
            name: comm,
            rss_bytes: rss_kb.saturating_mul(1024),
        });
    }
    procs.sort_by_key(|a| std::cmp::Reverse(a.rss_bytes));
    procs.truncate(limit);
    procs
}

/// Aggregates resident memory (RSS) by systemd service unit (from `/proc/<pid>/cgroup`)
/// or falls back to process `comm`, returning the top `limit` entries.
pub fn read_top_services(limit: usize) -> Vec<ServiceStats> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut totals: std::collections::HashMap<String, (u64, usize)> =
        std::collections::HashMap::new();

    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        if name_str.parse::<u32>().is_err() {
            continue;
        }
        let proc_dir = entry.path();
        let Ok(status) = fs::read_to_string(proc_dir.join("status")) else {
            continue;
        };
        let Some(rss_kb) = parse_vm_rss_kb(&status) else {
            continue;
        };
        if rss_kb == 0 {
            continue;
        }
        let service_name = resolve_service_name(&proc_dir);

        let entry_val = totals.entry(service_name).or_insert((0, 0));
        entry_val.0 = entry_val.0.saturating_add(rss_kb.saturating_mul(1024));
        entry_val.1 = entry_val.1.saturating_add(1);
    }

    let mut services: Vec<ServiceStats> = totals
        .into_iter()
        .map(|(name, (rss_bytes, process_count))| ServiceStats {
            name,
            rss_bytes,
            process_count,
        })
        .collect();
    services.sort_by_key(|a| std::cmp::Reverse(a.rss_bytes));
    services.truncate(limit);
    services
}

/// Finds all active user-space PIDs whose resolved service/process name matches `target`,
/// excluding PID 1 and the current process.
pub fn find_pids_by_service_name(target: &str) -> Vec<u32> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let self_pid = std::process::id();
    let mut pids = Vec::new();

    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        let Ok(pid) = name_str.parse::<u32>() else {
            continue;
        };
        if pid <= 1 || pid == self_pid {
            continue;
        }
        let proc_dir = entry.path();
        let Ok(status) = fs::read_to_string(proc_dir.join("status")) else {
            continue;
        };
        if parse_vm_rss_kb(&status).is_none_or(|rss| rss == 0) {
            continue;
        }
        if resolve_service_name(&proc_dir) == target {
            pids.push(pid);
        }
    }
    pids.sort_unstable();
    pids
}

/// Reads `/proc/<pid>/comm` for a given PID if readable.
pub fn read_process_comm(pid: u32) -> Option<String> {
    fs::read_to_string(format!("/proc/{pid}/comm"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn service_name_of(pid: u32) -> String {
    resolve_service_name(Path::new(&format!("/proc/{pid}")))
}

/// ID container Docker tempat `pid` berjalan, bila ada.
pub fn container_id_of(pid: u32) -> Option<String> {
    let cgroup = fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    parse_container_id(&cgroup)
}

/// Mengenali `/docker/<id>` (cgroupfs) dan `docker-<id>.scope` (systemd).
pub fn parse_container_id(cgroup: &str) -> Option<String> {
    cgroup.lines().find_map(|line| {
        let mut segments = line.split('/').peekable();
        while let Some(segment) = segments.next() {
            let id = if segment == "docker" {
                segments.peek().copied()
            } else {
                segment
                    .strip_prefix("docker-")
                    .and_then(|s| s.strip_suffix(".scope"))
            };
            if let Some(id) = id
                && id.len() == 64
                && id.chars().all(|c| c.is_ascii_hexdigit())
            {
                return Some(id.to_string());
            }
        }
        None
    })
}

fn resolve_service_name(proc_dir: &Path) -> String {
    let cgroup = fs::read_to_string(proc_dir.join("cgroup")).ok();
    cgroup
        .as_deref()
        .and_then(parse_service_from_cgroup)
        .unwrap_or_else(|| {
            fs::read_to_string(proc_dir.join("comm"))
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "unknown".to_string())
        })
}

/// Extracts a systemd `.service` unit name from `/proc/<pid>/cgroup` when the
/// process belongs to `/system.slice/`. Processes under `/user.slice/` (such as
/// shell sessions or transient wrapper units like `hc-hold-*.service`) return
/// `None` so callers fall back to the real application `comm` name.
pub fn parse_service_from_cgroup(cgroup: &str) -> Option<String> {
    for line in cgroup.lines() {
        let Some((_hierarchy, rest)) = line.split_once(':') else {
            continue;
        };
        let Some((_controllers, path)) = rest.split_once(':') else {
            continue;
        };
        if !path.starts_with("/system.slice/") {
            continue;
        }
        // Walk from deepest path component upward so nested services
        // pick the closest `.service` unit.
        for segment in path.rsplit('/') {
            let trimmed = segment.trim();
            if trimmed.ends_with(".service") && trimmed.len() > ".service".len() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

pub async fn collect_snapshot(
    server_name: &str,
    mounts: &[String],
    cpu_sample_window: Duration,
) -> Result<Snapshot, MetricsError> {
    let cpu_percent = sample_cpu_percent(cpu_sample_window).await?;
    collect_snapshot_with_cpu(server_name, mounts, cpu_percent)
}

pub fn collect_snapshot_with_cpu(
    server_name: &str,
    mounts: &[String],
    cpu_percent: f64,
) -> Result<Snapshot, MetricsError> {
    let uptime_secs = read_uptime_secs()?;
    let load = read_load_average()?;
    let memory = read_memory()?;
    let disks = read_disks(mounts);
    let net = read_network().unwrap_or_default();
    Ok(Snapshot {
        server_name: server_name.to_string(),
        uptime_secs,
        cpu_percent,
        load,
        memory,
        disks,
        net,
    })
}

pub fn parse_proc_stat(content: &str) -> Result<CpuTimes, MetricsError> {
    let line = content
        .lines()
        .find(|l| l.starts_with("cpu "))
        .ok_or_else(|| MetricsError::Parse {
            what: "/proc/stat",
            detail: "missing aggregate 'cpu ' line".to_string(),
        })?;
    let mut parts = line.split_whitespace();
    let _label = parts.next();
    let values: Vec<u64> = parts
        .filter_map(|p| p.parse::<u64>().ok())
        .collect();
    if values.len() < 4 {
        return Err(MetricsError::Parse {
            what: "/proc/stat",
            detail: "insufficient CPU columns".to_string(),
        });
    }
    let idle = values[3].saturating_add(values.get(4).copied().unwrap_or(0));
    let total = values.iter().copied().fold(0u64, u64::saturating_add);
    Ok(CpuTimes { total, idle })
}

pub fn parse_proc_uptime(content: &str) -> Result<u64, MetricsError> {
    let first = content
        .split_whitespace()
        .next()
        .ok_or_else(|| MetricsError::Parse {
            what: "/proc/uptime",
            detail: "empty file".to_string(),
        })?;
    let secs: f64 = first.parse().map_err(|_| MetricsError::Parse {
        what: "/proc/uptime",
        detail: format!("invalid number: {first}"),
    })?;
    if !secs.is_finite() || secs < 0.0 {
        return Err(MetricsError::Parse {
            what: "/proc/uptime",
            detail: "negative or non-finite uptime".to_string(),
        });
    }
    Ok(secs as u64)
}

pub fn parse_proc_loadavg(content: &str) -> Result<LoadAverage, MetricsError> {
    let mut parts = content.split_whitespace();
    let parse_next = |iter: &mut std::str::SplitWhitespace<'_>| -> Result<f64, MetricsError> {
        let raw = iter.next().ok_or_else(|| MetricsError::Parse {
            what: "/proc/loadavg",
            detail: "missing field".to_string(),
        })?;
        raw.parse::<f64>().map_err(|_| MetricsError::Parse {
            what: "/proc/loadavg",
            detail: format!("invalid float: {raw}"),
        })
    };
    Ok(LoadAverage {
        one: parse_next(&mut parts)?,
        five: parse_next(&mut parts)?,
        fifteen: parse_next(&mut parts)?,
    })
}

pub fn parse_proc_meminfo(content: &str) -> Result<MemoryStats, MetricsError> {
    let mut total_kb = None;
    let mut available_kb = None;
    let mut free_kb = None;
    let mut swap_total_kb = 0u64;
    let mut swap_free_kb = 0u64;

    for line in content.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let value = rest
            .split_whitespace()
            .next()
            .and_then(|v| v.parse::<u64>().ok());
        let Some(kb) = value else {
            continue;
        };
        match key {
            "MemTotal" => total_kb = Some(kb),
            "MemAvailable" => available_kb = Some(kb),
            "MemFree" => free_kb = Some(kb),
            "SwapTotal" => swap_total_kb = kb,
            "SwapFree" => swap_free_kb = kb,
            _ => {}
        }
    }

    let total_kb = total_kb.ok_or_else(|| MetricsError::Parse {
        what: "/proc/meminfo",
        detail: "missing MemTotal".to_string(),
    })?;
    let available_kb = available_kb.or(free_kb).ok_or_else(|| MetricsError::Parse {
        what: "/proc/meminfo",
        detail: "missing MemAvailable and MemFree".to_string(),
    })?;

    Ok(MemoryStats {
        total_bytes: total_kb.saturating_mul(1024),
        available_bytes: available_kb.saturating_mul(1024),
        swap_total_bytes: swap_total_kb.saturating_mul(1024),
        swap_free_bytes: swap_free_kb.saturating_mul(1024),
    })
}

pub fn parse_proc_net_dev(content: &str) -> Vec<NetInterfaceStats> {
    let mut out = Vec::new();
    for line in content.lines().skip(2) {
        let Some((iface, rest)) = line.split_once(':') else {
            continue;
        };
        let name = iface.trim();
        if name.is_empty() || name == "lo" {
            continue;
        }
        let cols: Vec<u64> = rest
            .split_whitespace()
            .filter_map(|p| p.parse::<u64>().ok())
            .collect();
        if cols.len() < 9 {
            continue;
        }
        out.push(NetInterfaceStats {
            name: name.to_string(),
            rx_bytes: cols[0],
            tx_bytes: cols[8],
        });
    }
    out
}

fn parse_vm_rss_kb(status: &str) -> Option<u64> {
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            return rest.split_whitespace().next()?.parse::<u64>().ok();
        }
    }
    None
}

pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    const TIB: f64 = GIB * 1024.0;
    let b = bytes as f64;
    if b >= TIB {
        format!("{:.2} TiB", b / TIB)
    } else if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

pub fn format_duration(secs: u64) -> String {
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let mins = (secs % 3_600) / 60;
    let rem_secs = secs % 60;
    if days > 0 {
        format!("{days}d {hours}h {mins}m")
    } else if hours > 0 {
        format!("{hours}h {mins}m")
    } else if mins > 0 {
        format!("{mins}m {rem_secs}s")
    } else {
        format!("{rem_secs}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_stat_and_computes_usage() {
        let s1 = "cpu  100 0 100 800 0 0 0 0 0 0\ncpu0 50 0 50 400 0 0 0 0 0 0\n";
        let s2 = "cpu  150 0 150 900 0 0 0 0 0 0\ncpu0 75 0 75 450 0 0 0 0 0 0\n";
        let t1 = parse_proc_stat(s1).expect("valid stat 1");
        let t2 = parse_proc_stat(s2).expect("valid stat 2");
        let pct = t2.usage_percent_since(t1);
        assert!((pct - 50.0).abs() < 0.01, "expected 50%, got {pct}");
    }

    #[test]
    fn parses_meminfo() {
        let raw = "\
MemTotal:       16384000 kB
MemFree:         2048000 kB
MemAvailable:    8192000 kB
SwapTotal:       4096000 kB
SwapFree:        3072000 kB
";
        let mem = parse_proc_meminfo(raw).expect("valid meminfo");
        assert!((mem.used_percent() - 50.0).abs() < 0.01);
        assert!((mem.swap_used_percent() - 25.0).abs() < 0.01);
    }

    #[test]
    fn parses_net_dev_skips_loopback() {
        let raw = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo: 1000 10 0 0 0 0 0 0 1000 10 0 0 0 0 0 0
  eth0: 2048 20 0 0 0 0 0 0 4096 30 0 0 0 0 0 0
";
        let net = parse_proc_net_dev(raw);
        assert_eq!(net.len(), 1);
        assert_eq!(net[0].name, "eth0");
        assert_eq!(net[0].rx_bytes, 2048);
        assert_eq!(net[0].tx_bytes, 4096);
    }

    #[test]
    fn extracts_service_name_from_cgroup() {
        let cg_v2 = "0::/system.slice/nginx.service\n";
        assert_eq!(
            parse_service_from_cgroup(cg_v2).as_deref(),
            Some("nginx.service")
        );

        let cg_v1_system = "5:name=systemd:/system.slice/postgresql.service\n";
        assert_eq!(
            parse_service_from_cgroup(cg_v1_system).as_deref(),
            Some("postgresql.service")
        );

        let cg_user_wrapper =
            "5:name=systemd:/user.slice/user-0.slice/user@0.service/app.slice/hc-hold-a59d99ff.service\n";
        assert_eq!(parse_service_from_cgroup(cg_user_wrapper), None);

        let cg_none = "0::/user.slice/user-0.slice/session-1.scope\n";
        assert_eq!(parse_service_from_cgroup(cg_none), None);
    }

    #[test]
    fn extracts_container_id_from_cgroup() {
        let id = "2281b49ef7e15eab89ed154a27676af12d2c2709ff0167f2b3e101b43a35f87a";
        for cg in [
            format!("5:name=systemd:/docker/{id}\n"),
            format!("0::/system.slice/docker-{id}.scope\n"),
        ] {
            assert_eq!(parse_container_id(&cg).as_deref(), Some(id));
        }
        assert_eq!(parse_container_id("0::/system.slice/docker.service\n"), None);
    }

    #[test]
    fn formats_bytes_and_duration() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024 * 1024), "1.0 MiB");
        assert_eq!(format_bytes(2 * 1024 * 1024 * 1024), "2.00 GiB");
        assert_eq!(format_duration(90_061), "1d 1h 1m");
        assert_eq!(format_duration(3_720), "1h 2m");
        assert_eq!(format_duration(65), "1m 5s");
    }
}
