use std::fmt::Write;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use nix::sys::signal::{self, Signal};
use nix::unistd::Pid;
use tokio::process::Command as ProcessCommand;

use crate::config::AlertsConfig;
use crate::metrics::{
    self, DiskStats, LoadAverage, MemoryStats, Snapshot, format_bytes, format_duration,
};
use crate::monitor::AlertStateSnapshot;
use crate::telegram::escape_html;

const CPU_COMMAND_SAMPLE_WINDOW: Duration = Duration::from_millis(250);
const TOP_SERVICES_LIMIT: usize = 10;
const SYSTEMCTL_TIMEOUT: Duration = Duration::from_secs(15);
const STOP_VERIFY_DELAY: Duration = Duration::from_millis(400);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Help,
    Status,
    Cpu,
    Memory,
    Disk,
    Network,
    Top,
    Services,
    Stop { target: String, force: bool },
    Uptime,
    Alerts,
    Ping,
    Unknown,
}

impl Command {
    /// Parses a Telegram message text into a strict allowlisted command.
    /// Supports `@botname` suffixes (e.g. `/status@MyServerBot`).
    /// Returns `None` if the text is not a command (does not start with `/`).
    pub fn parse(text: &str) -> Option<Self> {
        let trimmed = text.trim();
        let (first_token, rest) = match trimmed.find(char::is_whitespace) {
            Some(idx) => (&trimmed[..idx], trimmed[idx..].trim()),
            None => (trimmed, ""),
        };
        if !first_token.starts_with('/') {
            return None;
        }
        let cmd = first_token
            .split_once('@')
            .map_or(first_token, |(base, _)| base)
            .to_ascii_lowercase();

        Some(match cmd.as_str() {
            "/start" | "/help" => Self::Help,
            "/status" => Self::Status,
            "/cpu" => Self::Cpu,
            "/mem" | "/memory" => Self::Memory,
            "/disk" => Self::Disk,
            "/net" | "/network" => Self::Network,
            "/top" => Self::Top,
            "/services" | "/apps" => Self::Services,
            "/stop" => Self::Stop {
                target: rest.to_string(),
                force: false,
            },
            "/kill" => Self::Stop {
                target: rest.to_string(),
                force: true,
            },
            "/uptime" => Self::Uptime,
            "/alerts" => Self::Alerts,
            "/ping" => Self::Ping,
            _ => Self::Unknown,
        })
    }
}

pub async fn handle_command(
    cmd: Command,
    server_name: &str,
    mounts: &[String],
    top_limit: usize,
    alerts_cfg: &AlertsConfig,
    alert_states: &[AlertStateSnapshot],
) -> String {
    match cmd {
        Command::Help => format_help(server_name),
        Command::Ping => format!("🏓 <b>pong</b> — {}", escape_html(server_name)),
        Command::Status => {
            match metrics::collect_snapshot(server_name, mounts, CPU_COMMAND_SAMPLE_WINDOW).await {
                Ok(snap) => format_snapshot_html(&snap),
                Err(err) => format_error("status", &err.to_string()),
            }
        }
        Command::Cpu => {
            let cpu = metrics::sample_cpu_percent(CPU_COMMAND_SAMPLE_WINDOW).await;
            let load = metrics::read_load_average();
            match (cpu, load) {
                (Ok(c), Ok(l)) => format_cpu_html(server_name, c, l),
                (Err(err), _) | (_, Err(err)) => format_error("cpu", &err.to_string()),
            }
        }
        Command::Memory => match metrics::read_memory() {
            Ok(mem) => format_memory_html(server_name, mem),
            Err(err) => format_error("memory", &err.to_string()),
        },
        Command::Disk => {
            let disks = metrics::read_disks(mounts);
            format_disks_html(server_name, &disks)
        }
        Command::Network => match metrics::read_network() {
            Ok(net) => format_network_html(server_name, &net),
            Err(err) => format_error("network", &err.to_string()),
        },
        Command::Top => {
            let procs = metrics::read_top_processes(top_limit);
            format_top_html(server_name, &procs)
        }
        Command::Services => {
            let services = metrics::read_top_services(TOP_SERVICES_LIMIT);
            let total_ram = metrics::read_memory().map(|m| m.total_bytes).unwrap_or(0);
            format_services_html(server_name, &services, total_ram)
        }
        Command::Stop { target, force } => stop_target(server_name, &target, force).await,
        Command::Uptime => {
            let up = metrics::read_uptime_secs();
            let load = metrics::read_load_average();
            match (up, load) {
                (Ok(u), Ok(l)) => format!(
                    "⏱ <b>{} — Uptime</b>\nUptime: <code>{}</code>\nLoad: <code>{:.2}, {:.2}, {:.2}</code>",
                    escape_html(server_name),
                    format_duration(u),
                    l.one,
                    l.five,
                    l.fifteen
                ),
                (Err(err), _) | (_, Err(err)) => format_error("uptime", &err.to_string()),
            }
        }
        Command::Alerts => format_alerts_html(server_name, alerts_cfg, alert_states),
        Command::Unknown => {
            "❓ Command tidak dikenal. Kirim /help untuk melihat daftar command.".to_string()
        }
    }
}

pub fn format_help(server_name: &str) -> String {
    format!(
        "🛡 <b>MonitorLite — {}</b>\n\
         \n\
         <b>Command tersedia:</b>\n\
         /status — Ringkasan lengkap server\n\
         /cpu — Penggunaan CPU &amp; load average\n\
         /mem — Penggunaan RAM &amp; Swap\n\
         /disk — Penggunaan disk per mount\n\
         /net — Statistik jaringan (RX/TX)\n\
         /top — Proses teratas berdasarkan RAM\n\
         /services — 10 service/aplikasi terbesar (RAM)\n\
         /stop &lt;nama|pid&gt; — Hentikan proses (SIGTERM) atau service\n\
         /kill &lt;nama|pid&gt; — Paksa hentikan proses (SIGKILL)\n\
         /uptime — Uptime server\n\
         /alerts — Threshold &amp; status alert aktif\n\
         /ping — Cek respons bot\n\
         /help — Tampilkan pesan ini",
        escape_html(server_name)
    )
}

pub fn format_snapshot_html(snap: &Snapshot) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "📊 <b>Server Status — {}</b>", escape_html(&snap.server_name));
    let _ = writeln!(out, "⏱ Uptime: <code>{}</code>", format_duration(snap.uptime_secs));
    let _ = writeln!(
        out,
        "🧠 CPU: <code>{:.1}%</code> (load <code>{:.2}, {:.2}, {:.2}</code>)",
        snap.cpu_percent, snap.load.one, snap.load.five, snap.load.fifteen
    );
    let _ = writeln!(
        out,
        "💾 RAM: <code>{:.1}%</code> ({} / {})",
        snap.memory.used_percent(),
        format_bytes(snap.memory.used_bytes()),
        format_bytes(snap.memory.total_bytes)
    );
    if snap.memory.swap_total_bytes > 0 {
        let _ = writeln!(
            out,
            "🔄 Swap: <code>{:.1}%</code> ({} / {})",
            snap.memory.swap_used_percent(),
            format_bytes(snap.memory.swap_used_bytes()),
            format_bytes(snap.memory.swap_total_bytes)
        );
    }
    if !snap.disks.is_empty() {
        let _ = writeln!(out, "\n<b>Disk:</b>");
        for d in &snap.disks {
            let _ = writeln!(
                out,
                "• <code>{}</code>: <code>{:.1}%</code> ({} / {})",
                escape_html(&d.mount),
                d.used_percent(),
                format_bytes(d.used_bytes()),
                format_bytes(d.total_bytes)
            );
        }
    }
    if !snap.net.is_empty() {
        let _ = writeln!(out, "\n<b>Network:</b>");
        for n in &snap.net {
            let _ = writeln!(
                out,
                "• <code>{}</code>: RX {} | TX {}",
                escape_html(&n.name),
                format_bytes(n.rx_bytes),
                format_bytes(n.tx_bytes)
            );
        }
    }
    out.trim_end().to_string()
}

pub fn format_snapshot_plain(snap: &Snapshot) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "Server Status - {}", snap.server_name);
    let _ = writeln!(out, "Uptime : {}", format_duration(snap.uptime_secs));
    let _ = writeln!(
        out,
        "CPU    : {:.1}% (load {:.2}, {:.2}, {:.2})",
        snap.cpu_percent, snap.load.one, snap.load.five, snap.load.fifteen
    );
    let _ = writeln!(
        out,
        "RAM    : {:.1}% ({} / {})",
        snap.memory.used_percent(),
        format_bytes(snap.memory.used_bytes()),
        format_bytes(snap.memory.total_bytes)
    );
    if snap.memory.swap_total_bytes > 0 {
        let _ = writeln!(
            out,
            "Swap   : {:.1}% ({} / {})",
            snap.memory.swap_used_percent(),
            format_bytes(snap.memory.swap_used_bytes()),
            format_bytes(snap.memory.swap_total_bytes)
        );
    }
    for d in &snap.disks {
        let _ = writeln!(
            out,
            "Disk {}: {:.1}% ({} / {})",
            d.mount,
            d.used_percent(),
            format_bytes(d.used_bytes()),
            format_bytes(d.total_bytes)
        );
    }
    for n in &snap.net {
        let _ = writeln!(
            out,
            "Net {} : RX {} | TX {}",
            n.name,
            format_bytes(n.rx_bytes),
            format_bytes(n.tx_bytes)
        );
    }
    out.trim_end().to_string()
}

fn format_cpu_html(server_name: &str, cpu_percent: f64, load: LoadAverage) -> String {
    format!(
        "🧠 <b>{} — CPU</b>\n\
         Usage: <code>{:.1}%</code>\n\
         Load 1m / 5m / 15m: <code>{:.2} / {:.2} / {:.2}</code>",
        escape_html(server_name),
        cpu_percent,
        load.one,
        load.five,
        load.fifteen
    )
}

fn format_memory_html(server_name: &str, mem: MemoryStats) -> String {
    let mut out = format!(
        "💾 <b>{} — Memory</b>\n\
         RAM: <code>{:.1}%</code>\n\
         Used: {} | Available: {} | Total: {}",
        escape_html(server_name),
        mem.used_percent(),
        format_bytes(mem.used_bytes()),
        format_bytes(mem.available_bytes),
        format_bytes(mem.total_bytes)
    );
    if mem.swap_total_bytes > 0 {
        let _ = write!(
            out,
            "\nSwap: <code>{:.1}%</code> ({} / {})",
            mem.swap_used_percent(),
            format_bytes(mem.swap_used_bytes()),
            format_bytes(mem.swap_total_bytes)
        );
    }
    out
}

fn format_disks_html(server_name: &str, disks: &[DiskStats]) -> String {
    if disks.is_empty() {
        return format!(
            "💽 <b>{} — Disk</b>\nTidak ada mount disk yang bisa dibaca.",
            escape_html(server_name)
        );
    }
    let mut out = format!("💽 <b>{} — Disk</b>\n", escape_html(server_name));
    for d in disks {
        let _ = writeln!(
            out,
            "• <code>{}</code>: <code>{:.1}%</code>\n  Used: {} | Free: {} | Total: {}",
            escape_html(&d.mount),
            d.used_percent(),
            format_bytes(d.used_bytes()),
            format_bytes(d.available_bytes),
            format_bytes(d.total_bytes)
        );
    }
    out.trim_end().to_string()
}

fn format_network_html(server_name: &str, net: &[metrics::NetInterfaceStats]) -> String {
    if net.is_empty() {
        return format!(
            "🌐 <b>{} — Network</b>\nTidak ada interface aktif (selain loopback).",
            escape_html(server_name)
        );
    }
    let mut out = format!("🌐 <b>{} — Network</b>\n", escape_html(server_name));
    for n in net {
        let _ = writeln!(
            out,
            "• <code>{}</code>: RX {} | TX {}",
            escape_html(&n.name),
            format_bytes(n.rx_bytes),
            format_bytes(n.tx_bytes)
        );
    }
    out.trim_end().to_string()
}

fn format_top_html(server_name: &str, procs: &[metrics::ProcessStats]) -> String {
    if procs.is_empty() {
        return format!(
            "📋 <b>{} — Top Processes</b>\nTidak ada data proses.",
            escape_html(server_name)
        );
    }
    let mut out = format!("📋 <b>{} — Top Processes (RSS)</b>\n", escape_html(server_name));
    for (idx, p) in procs.iter().enumerate() {
        let _ = writeln!(
            out,
            "{}. <code>{}</code> (pid {}) — {}",
            idx + 1,
            escape_html(&p.name),
            p.pid,
            format_bytes(p.rss_bytes)
        );
    }
    out.trim_end().to_string()
}

fn format_services_html(
    server_name: &str,
    services: &[metrics::ServiceStats],
    total_ram_bytes: u64,
) -> String {
    if services.is_empty() {
        return format!(
            "🧩 <b>{} — Top 10 Services</b>\nTidak ada data service.",
            escape_html(server_name)
        );
    }
    let mut out = format!(
        "🧩 <b>{} — Top {} Services (RAM)</b>\n",
        escape_html(server_name),
        services.len()
    );
    for (idx, s) in services.iter().enumerate() {
        let proc_label = if s.process_count == 1 {
            "1 proc".to_string()
        } else {
            format!("{} procs", s.process_count)
        };
        if total_ram_bytes > 0 {
            let pct = (s.rss_bytes as f64 / total_ram_bytes as f64 * 100.0).clamp(0.0, 100.0);
            let _ = writeln!(
                out,
                "{}. <code>{}</code> ({}) — {} (<code>{:.1}%</code>)",
                idx + 1,
                escape_html(&s.name),
                proc_label,
                format_bytes(s.rss_bytes),
                pct
            );
        } else {
            let _ = writeln!(
                out,
                "{}. <code>{}</code> ({}) — {}",
                idx + 1,
                escape_html(&s.name),
                proc_label,
                format_bytes(s.rss_bytes)
            );
        }
    }
    let _ = write!(
        out,
        "\n💡 Gunakan <code>/stop &lt;nama&gt;</code> untuk menghentikan proses/service."
    );
    out.trim_end().to_string()
}

async fn stop_target(server_name: &str, raw_target: &str, force: bool) -> String {
    let target = raw_target.trim();
    if target.is_empty() {
        let cmd = if force { "/kill" } else { "/stop" };
        return format!(
            "⚠️ Gunakan: <code>{cmd} &lt;nama_service_atau_proses&gt;</code> atau <code>{cmd} &lt;pid&gt;</code>\n\
             Contoh: <code>{cmd} ruby</code>, <code>{cmd} docker.service</code>, <code>{cmd} 1234</code>"
        );
    }

    if target.chars().all(|c| c.is_ascii_digit()) {
        return stop_by_pid(server_name, target, force).await;
    }

    if target.ends_with(".service") {
        return stop_systemd_service(server_name, target).await;
    }

    stop_by_name(server_name, target, force).await
}

async fn stop_by_pid(server_name: &str, target: &str, force: bool) -> String {
    let Ok(pid) = target.parse::<u32>() else {
        return format!("⚠️ PID tidak valid: <code>{}</code>", escape_html(target));
    };
    if pid <= 1 || pid == std::process::id() {
        return format!(
            "🚫 PID <code>{}</code> dilindungi dan tidak dapat dihentikan.",
            pid
        );
    }
    let proc_path = format!("/proc/{pid}");
    if !Path::new(&proc_path).exists() {
        return format!(
            "⚠️ <b>{}</b> — Proses PID <code>{}</code> tidak ditemukan.",
            escape_html(server_name),
            pid
        );
    }
    let Ok(raw_pid) = i32::try_from(pid) else {
        return format!("⚠️ PID di luar jangkauan: <code>{}</code>", pid);
    };
    let comm = metrics::read_process_comm(pid).unwrap_or_else(|| "unknown".to_string());
    let sig = if force { Signal::SIGKILL } else { Signal::SIGTERM };
    let sig_label = if force { "SIGKILL" } else { "SIGTERM" };

    if let Err(err) = signal::kill(Pid::from_raw(raw_pid), sig) {
        return format!(
            "⚠️ <b>{}</b> — Gagal menghentikan PID <code>{}</code> ({}): <code>{}</code>",
            escape_html(server_name),
            pid,
            escape_html(&comm),
            escape_html(&err.to_string())
        );
    }

    tokio::time::sleep(STOP_VERIFY_DELAY).await;
    if Path::new(&proc_path).exists() {
        if force {
            format!(
                "⚠️ <b>{}</b> — <code>{}</code> (PID <code>{}</code>) masih berjalan setelah <code>{}</code>.",
                escape_html(server_name),
                escape_html(&comm),
                pid,
                sig_label
            )
        } else {
            format!(
                "⚠️ <b>{}</b> — <code>{}</code> (PID <code>{}</code>) masih berjalan setelah <code>SIGTERM</code>. Gunakan <code>/kill {}</code> untuk paksa.",
                escape_html(server_name),
                escape_html(&comm),
                pid,
                pid
            )
        }
    } else {
        format!(
            "🛑 <b>{}</b> — <code>{}</code> (PID <code>{}</code>) berhasil dihentikan (<code>{}</code>).",
            escape_html(server_name),
            escape_html(&comm),
            pid,
            sig_label
        )
    }
}

async fn stop_systemd_service(server_name: &str, unit: &str) -> String {
    if !is_valid_systemd_unit(unit) {
        return format!(
            "⚠️ Nama service tidak valid: <code>{}</code>",
            escape_html(unit)
        );
    }
    if unit == "monitorlite.service" {
        return "🚫 Service <code>monitorlite.service</code> dilindungi dan tidak dapat dihentikan lewat bot."
            .to_string();
    }

    let fut = ProcessCommand::new("systemctl")
        .arg("stop")
        .arg(unit)
        .stdin(Stdio::null())
        .output();

    match tokio::time::timeout(SYSTEMCTL_TIMEOUT, fut).await {
        Ok(Ok(output)) if output.status.success() => format!(
            "🛑 <b>{}</b> — Service <code>{}</code> berhasil dihentikan.",
            escape_html(server_name),
            escape_html(unit)
        ),
        Ok(Ok(output)) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr.trim();
            if detail.is_empty() {
                format!(
                    "⚠️ <b>{}</b> — Gagal menghentikan <code>{}</code> (exit code {:?}).",
                    escape_html(server_name),
                    escape_html(unit),
                    output.status.code()
                )
            } else {
                let short: String = detail.chars().take(180).collect();
                format!(
                    "⚠️ <b>{}</b> — Gagal menghentikan <code>{}</code>: <code>{}</code>",
                    escape_html(server_name),
                    escape_html(unit),
                    escape_html(&short)
                )
            }
        }
        Ok(Err(err)) => format!(
            "⚠️ <b>{}</b> — Gagal menjalankan <code>systemctl</code>: <code>{}</code>",
            escape_html(server_name),
            escape_html(&err.to_string())
        ),
        Err(_) => format!(
            "⚠️ <b>{}</b> — Timeout menghentikan service <code>{}</code>.",
            escape_html(server_name),
            escape_html(unit)
        ),
    }
}

async fn stop_by_name(server_name: &str, target: &str, force: bool) -> String {
    if target == "monitorlite" {
        return "🚫 Proses <code>monitorlite</code> dilindungi dan tidak dapat dihentikan lewat bot."
            .to_string();
    }
    let pids = metrics::find_pids_by_service_name(target);
    if pids.is_empty() {
        return format!(
            "⚠️ <b>{}</b> — Proses/service <code>{}</code> tidak ditemukan.",
            escape_html(server_name),
            escape_html(target)
        );
    }

    let sig = if force { Signal::SIGKILL } else { Signal::SIGTERM };
    let sig_label = if force { "SIGKILL" } else { "SIGTERM" };
    let mut signaled = Vec::new();
    let mut failed = 0usize;
    for &pid in &pids {
        let Ok(raw_pid) = i32::try_from(pid) else {
            failed += 1;
            continue;
        };
        match signal::kill(Pid::from_raw(raw_pid), sig) {
            Ok(()) => signaled.push(pid),
            Err(_) => failed += 1,
        }
    }

    if signaled.is_empty() {
        return format!(
            "⚠️ <b>{}</b> — Gagal mengirim <code>{}</code> ke <code>{}</code> ({} gagal, cek permission).",
            escape_html(server_name),
            sig_label,
            escape_html(target),
            failed
        );
    }

    tokio::time::sleep(STOP_VERIFY_DELAY).await;

    let still_alive = signaled
        .iter()
        .filter(|pid| Path::new(&format!("/proc/{pid}")).exists())
        .count();
    let current_pids = metrics::find_pids_by_service_name(target);
    let respawned = current_pids
        .iter()
        .filter(|pid| !signaled.contains(pid))
        .count();

    if still_alive > 0 {
        if force {
            format!(
                "⚠️ <b>{}</b> — <code>{}</code>: {}/{} proses masih berjalan setelah <code>{}</code>.",
                escape_html(server_name),
                escape_html(target),
                still_alive,
                signaled.len(),
                sig_label
            )
        } else {
            format!(
                "⚠️ <b>{}</b> — <code>{}</code>: {}/{} proses masih berjalan setelah <code>SIGTERM</code>. Gunakan <code>/kill {}</code> untuk paksa.",
                escape_html(server_name),
                escape_html(target),
                still_alive,
                signaled.len(),
                escape_html(target)
            )
        }
    } else if respawned > 0 {
        format!(
            "🔄 <b>{}</b> — <code>{}</code> sempat dihentikan ({} proses), namun otomatis dijalankan ulang oleh supervisor/container ({} proses baru).",
            escape_html(server_name),
            escape_html(target),
            signaled.len(),
            respawned
        )
    } else if failed > 0 {
        format!(
            "⚠️ <b>{}</b> — <code>{}</code>: {} proses dihentikan (<code>{}</code>), {} gagal.",
            escape_html(server_name),
            escape_html(target),
            signaled.len(),
            sig_label,
            failed
        )
    } else {
        format!(
            "🛑 <b>{}</b> — <code>{}</code> berhasil dihentikan ({} proses, <code>{}</code>).",
            escape_html(server_name),
            escape_html(target),
            signaled.len(),
            sig_label
        )
    }
}

fn is_valid_systemd_unit(name: &str) -> bool {
    name.ends_with(".service")
        && name.len() > ".service".len()
        && name.len() <= 256
        && !name.starts_with('.')
        && !name.contains("..")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@'))
}

fn format_alerts_html(
    server_name: &str,
    cfg: &AlertsConfig,
    states: &[AlertStateSnapshot],
) -> String {
    let mut out = format!(
        "🚨 <b>{} — Alert Config</b>\n\
         CPU &gt;= <code>{:.0}%</code> | RAM &gt;= <code>{:.0}%</code> | Disk &gt;= <code>{:.0}%</code>\n\
         Hysteresis: <code>{:.0}%</code> | Cooldown: <code>{}</code> | Breaches: <code>{}</code>\n",
        escape_html(server_name),
        cfg.cpu_threshold_percent,
        cfg.memory_threshold_percent,
        cfg.disk_threshold_percent,
        cfg.recovery_hysteresis_percent,
        format_duration(cfg.cooldown_secs),
        cfg.consecutive_breaches
    );
    let active: Vec<&AlertStateSnapshot> = states.iter().filter(|s| s.in_alert).collect();
    if active.is_empty() {
        out.push_str("\n✅ Tidak ada alert aktif.");
    } else {
        out.push_str("\n<b>Alert aktif:</b>\n");
        for s in active {
            let _ = writeln!(out, "• 🔴 <code>{}</code>", escape_html(&s.key));
        }
    }
    out.trim_end().to_string()
}

fn format_error(what: &str, _err: &str) -> String {
    // Avoid exposing internal filesystem/OS details over Telegram.
    format!("⚠️ Gagal membaca metrik <code>{}</code>. Cek log server.", escape_html(what))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_commands_with_and_without_bot_suffix() {
        assert_eq!(Command::parse("/status"), Some(Command::Status));
        assert_eq!(Command::parse("/STATUS@MyBot"), Some(Command::Status));
        assert_eq!(Command::parse("/help extra args"), Some(Command::Help));
        assert_eq!(Command::parse("/mem"), Some(Command::Memory));
        assert_eq!(Command::parse("/memory"), Some(Command::Memory));
        assert_eq!(Command::parse("/services"), Some(Command::Services));
        assert_eq!(Command::parse("/apps@MyBot"), Some(Command::Services));
        assert_eq!(
            Command::parse("/stop"),
            Some(Command::Stop {
                target: String::new(),
                force: false
            })
        );
        assert_eq!(
            Command::parse("/stop@MyBot ruby"),
            Some(Command::Stop {
                target: "ruby".to_string(),
                force: false
            })
        );
        assert_eq!(
            Command::parse("/stop   npm exec @upsta "),
            Some(Command::Stop {
                target: "npm exec @upsta".to_string(),
                force: false
            })
        );
        assert_eq!(
            Command::parse("/kill docker.service"),
            Some(Command::Stop {
                target: "docker.service".to_string(),
                force: true
            })
        );
        assert_eq!(Command::parse("/exec ls"), Some(Command::Unknown));
        assert_eq!(Command::parse("hello world"), None);
    }

    #[test]
    fn validates_systemd_unit_names() {
        assert!(is_valid_systemd_unit("docker.service"));
        assert!(is_valid_systemd_unit("user@1000.service"));
        assert!(is_valid_systemd_unit("ssh.service"));
        assert!(!is_valid_systemd_unit(".service"));
        assert!(!is_valid_systemd_unit("../bad.service"));
        assert!(!is_valid_systemd_unit("bad/unit.service"));
        assert!(!is_valid_systemd_unit("bad unit.service"));
        assert!(!is_valid_systemd_unit("ruby"));
    }

    #[tokio::test]
    async fn protects_critical_targets_on_stop() {
        let pid_one = stop_target("srv", "1", false).await;
        assert!(pid_one.contains("dilindungi"));

        let self_pid = stop_target("srv", &std::process::id().to_string(), false).await;
        assert!(self_pid.contains("dilindungi"));

        let self_svc = stop_target("srv", "monitorlite.service", false).await;
        assert!(self_svc.contains("dilindungi"));

        let self_name = stop_target("srv", "monitorlite", true).await;
        assert!(self_name.contains("dilindungi"));

        let empty = stop_target("srv", "   ", false).await;
        assert!(empty.contains("/stop"));

        let empty_kill = stop_target("srv", "   ", true).await;
        assert!(empty_kill.contains("/kill"));
    }
}
