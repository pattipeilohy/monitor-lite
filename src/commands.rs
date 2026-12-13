use std::fmt::Write;
use std::time::Duration;

use crate::config::AlertsConfig;
use crate::metrics::{
    self, DiskStats, LoadAverage, MemoryStats, Snapshot, format_bytes, format_duration,
};
use crate::monitor::AlertStateSnapshot;
use crate::telegram::escape_html;

const CPU_COMMAND_SAMPLE_WINDOW: Duration = Duration::from_millis(250);
const TOP_SERVICES_LIMIT: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Help,
    Status,
    Cpu,
    Memory,
    Disk,
    Network,
    Top,
    Services,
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
        let first_token = text.split_whitespace().next()?;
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
    out.trim_end().to_string()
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
        assert_eq!(Command::parse("/exec ls"), Some(Command::Unknown));
        assert_eq!(Command::parse("hello world"), None);
    }
}
