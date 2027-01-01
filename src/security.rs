//! Pemantauan keamanan baca-saja: koneksi TCP dari `/proc/net` dan login SSH dari journal.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::process::Command as ProcessCommand;

use crate::telegram::escape_html;

const JOURNAL_TIMEOUT: Duration = Duration::from_secs(8);
const JOURNAL_MAX_LINES: usize = 5000;
const LIST_LIMIT: usize = 5;
const MAX_PORTS_SHOWN: usize = 20;
const BRUTE_FORCE_ATTEMPTS: usize = 10;
const BRUTE_FORCE_WINDOW: Duration = Duration::from_secs(600);
const ALERT_COOLDOWN: Duration = Duration::from_secs(3600);
const TCP_ESTABLISHED: &str = "01";
const TCP_LISTEN: &str = "0A";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Socket<'a> {
    local_ip: IpAddr,
    local_port: u16,
    remote_ip: IpAddr,
    state: &'a str,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Connections {
    /// Port TCP yang bisa dijangkau dari luar mesin ini.
    open_ports: BTreeSet<u16>,
    /// IP luar -> (jumlah koneksi, port tujuan).
    inbound: BTreeMap<IpAddr, (usize, BTreeSet<u16>)>,
}

/// Alamat di `/proc/net/tcp*` berupa kata 32-bit heksadesimal dalam urutan byte host.
fn parse_address(field: &str) -> Option<(IpAddr, u16)> {
    let (ip, port) = field.split_once(':')?;
    let port = u16::from_str_radix(port, 16).ok()?;
    let word = |i: usize| {
        let hex = ip.get(i * 8..i * 8 + 8)?;
        u32::from_str_radix(hex, 16).ok().map(u32::to_ne_bytes)
    };
    let ip = match ip.len() {
        8 => IpAddr::V4(Ipv4Addr::from(word(0)?)),
        32 => {
            let mut bytes = [0u8; 16];
            for (i, chunk) in bytes.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                chunk.copy_from_slice(&word(i)?);
            }
            IpAddr::V6(Ipv6Addr::from(bytes)).to_canonical()
        }
        _ => return None,
    };
    Some((ip, port))
}

fn parse_proc_tcp(content: &str) -> impl Iterator<Item = Socket<'_>> {
    content.lines().skip(1).filter_map(|line| {
        let mut fields = line.split_whitespace().skip(1);
        let (local_ip, local_port) = parse_address(fields.next()?)?;
        let (remote_ip, _) = parse_address(fields.next()?)?;
        Some(Socket {
            local_ip,
            local_port,
            remote_ip,
            state: fields.next()?,
        })
    })
}

fn summarize(sockets: &[Socket<'_>]) -> Connections {
    let listeners: HashSet<u16> = sockets
        .iter()
        .filter(|s| s.state == TCP_LISTEN)
        .map(|s| s.local_port)
        .collect();
    let mut out = Connections::default();
    for s in sockets {
        if s.state == TCP_LISTEN && !s.local_ip.is_loopback() {
            out.open_ports.insert(s.local_port);
        } else if s.state == TCP_ESTABLISHED
            && listeners.contains(&s.local_port)
            && !s.remote_ip.is_loopback()
        {
            let entry = out.inbound.entry(s.remote_ip).or_default();
            entry.0 += 1;
            entry.1.insert(s.local_port);
        }
    }
    out
}

fn read_connections() -> Connections {
    let tcp4 = fs::read_to_string("/proc/net/tcp").unwrap_or_default();
    let tcp6 = fs::read_to_string("/proc/net/tcp6").unwrap_or_default();
    let sockets: Vec<_> = parse_proc_tcp(&tcp4).chain(parse_proc_tcp(&tcp6)).collect();
    summarize(&sockets)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AuthKind {
    Failed,
    Accepted { user: String, method: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AuthEvent {
    kind: AuthKind,
    ip: IpAddr,
    /// Proses sshd; satu koneksi bisa menulis beberapa baris gagal.
    pid: u32,
    time_us: u64,
}

/// Username dikendalikan penyerang, jadi IP selalu diambil dari akhir baris.
fn parse_message(message: &str) -> Option<(AuthKind, IpAddr)> {
    let (head, tail) = message.rsplit_once(" port ")?;
    let (head, ip) = head.rsplit_once(' ')?;
    let ip: IpAddr = ip.parse().ok()?;

    let kind = if let Some(rest) = head.strip_prefix("Accepted ") {
        let (method, rest) = rest.split_once(" for ")?;
        let user = rest.strip_suffix(" from")?;
        AuthKind::Accepted {
            user: user.chars().take(32).collect(),
            method: method.to_string(),
        }
    } else if head.starts_with("Failed ")
        || head.starts_with("Invalid user ")
        || (tail.ends_with("[preauth]") && head.contains("authenticating user "))
    {
        AuthKind::Failed
    } else {
        return None;
    };
    Some((kind, ip))
}

fn parse_journal_line(line: &str) -> Option<AuthEvent> {
    let entry: serde_json::Value = serde_json::from_str(line).ok()?;
    let field = |name: &str| entry.get(name)?.as_str();
    let (kind, ip) = parse_message(field("MESSAGE")?)?;
    Some(AuthEvent {
        kind,
        ip,
        pid: field("_PID")?.parse().ok()?,
        time_us: field("__REALTIME_TIMESTAMP")?.parse().ok()?,
    })
}

#[derive(Debug, Default)]
struct AuthLog {
    events: Vec<AuthEvent>,
    /// Hanya baris terbaru yang terbaca.
    truncated: bool,
}

/// `_COMM` diisi journald, jadi tidak bisa dipalsukan lewat `logger`.
async fn read_auth_events(since: &str) -> Result<AuthLog, String> {
    let output = ProcessCommand::new("journalctl")
        .args(["_COMM=sshd", "_COMM=sshd-session", "--output=json"])
        .args(["--no-pager", "--since", since])
        .arg(format!("--lines={JOURNAL_MAX_LINES}"))
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(JOURNAL_TIMEOUT, output)
        .await
        .map_err(|_| "journalctl terlalu lama".to_string())?
        .map_err(|err| format!("journalctl gagal dijalankan: {err}"))?;

    // Tanpa izin, journalctl tetap sukses tetapi hasilnya kosong.
    let stderr = String::from_utf8_lossy(&output.stderr);
    if stderr.contains("insufficient permissions") || stderr.contains("not seeing messages") {
        return Err("user service tidak punya izin membaca journal".to_string());
    }
    if !output.status.success() {
        return Err("journalctl mengembalikan error".to_string());
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(AuthLog {
        events: stdout.lines().filter_map(parse_journal_line).collect(),
        truncated: stdout.lines().count() >= JOURNAL_MAX_LINES,
    })
}

/// Percobaan gagal per IP, dihitung per koneksi, terbanyak dulu.
fn failed_by_ip(events: &[AuthEvent]) -> Vec<(IpAddr, usize)> {
    let mut attempts: HashMap<IpAddr, HashSet<u32>> = HashMap::new();
    for e in events.iter().filter(|e| e.kind == AuthKind::Failed) {
        attempts.entry(e.ip).or_default().insert(e.pid);
    }
    let mut out: Vec<_> = attempts.into_iter().map(|(ip, p)| (ip, p.len())).collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out
}

fn join_ports(ports: &BTreeSet<u16>) -> String {
    let mut out = ports
        .iter()
        .take(MAX_PORTS_SHOWN)
        .map(u16::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    if ports.len() > MAX_PORTS_SHOWN {
        out.push_str(", …");
    }
    out
}

fn format_report(
    server_name: &str,
    conns: &Connections,
    auth: Result<&AuthLog, &str>,
) -> String {
    let mut out = format!("🔐 <b>{} — Keamanan</b>\n", escape_html(server_name));
    let _ = writeln!(
        out,
        "Port TCP terbuka: <code>{}</code>",
        join_ports(&conns.open_ports)
    );

    let mut inbound: Vec<_> = conns.inbound.iter().collect();
    inbound.sort_by(|a, b| b.1.0.cmp(&a.1.0).then_with(|| a.0.cmp(b.0)));
    let _ = writeln!(out, "\n<b>IP terhubung sekarang ({}):</b>", inbound.len());
    for (ip, (count, ports)) in inbound.iter().take(LIST_LIMIT * 2) {
        let _ = writeln!(
            out,
            "• <code>{ip}</code> — {count} koneksi ke port {}",
            join_ports(ports)
        );
    }

    let log = match auth {
        Ok(log) => log,
        Err(reason) => {
            let _ = write!(
                out,
                "\n⚠️ Log SSH tidak terbaca: {}. Lihat README bagian Keamanan.",
                escape_html(reason)
            );
            return out;
        }
    };

    let events = &log.events;
    let failed = failed_by_ip(events);
    let total: usize = failed.iter().map(|(_, n)| n).sum();
    let _ = writeln!(
        out,
        "\n<b>SSH gagal, 24 jam:</b> {total} percobaan dari {} IP",
        failed.len()
    );
    for (ip, n) in failed.iter().take(LIST_LIMIT) {
        let _ = writeln!(out, "• <code>{ip}</code> — {n}x");
    }

    let _ = writeln!(out, "\n<b>SSH berhasil, terbaru:</b>");
    let accepted = events.iter().rev().filter_map(|e| match &e.kind {
        AuthKind::Accepted { user, method } => Some((user, method, e.ip)),
        AuthKind::Failed => None,
    });
    for (user, method, ip) in accepted.take(LIST_LIMIT) {
        let _ = writeln!(
            out,
            "• <code>{}</code> dari <code>{ip}</code> ({})",
            escape_html(user),
            escape_html(method)
        );
    }
    if log.truncated {
        let _ = writeln!(
            out,
            "\n⚠️ Log sangat ramai; hanya baris terbaru yang dihitung."
        );
    }
    out.trim_end().to_string()
}

pub async fn report(server_name: &str) -> String {
    let conns = read_connections();
    let auth = read_auth_events("-24h").await;
    let auth = auth.as_ref().map_err(String::as_str);
    format_report(server_name, &conns, auth)
}

/// Mengubah event SSH baru menjadi alert, tanpa membanjiri chat.
#[derive(Debug)]
pub struct SecurityWatch {
    last_time_us: u64,
    failures: HashMap<IpAddr, HashMap<u32, Instant>>,
    alerted: HashMap<String, Instant>,
    warned: bool,
}

impl SecurityWatch {
    pub fn new() -> Self {
        let now_us = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|d| u64::try_from(d.as_micros()).ok())
            .unwrap_or(0);
        Self {
            last_time_us: now_us,
            failures: HashMap::new(),
            alerted: HashMap::new(),
            warned: false,
        }
    }

    pub async fn check(&mut self, server_name: &str) -> Option<String> {
        let since = format!("@{}", self.last_time_us / 1_000_000);
        match read_auth_events(&since).await {
            Ok(log) => self.evaluate(server_name, &log.events, Instant::now()),
            Err(reason) => {
                if !self.warned {
                    tracing::warn!(%reason, "SSH login alerts are disabled");
                    self.warned = true;
                }
                None
            }
        }
    }

    fn evaluate(
        &mut self,
        server_name: &str,
        events: &[AuthEvent],
        now: Instant,
    ) -> Option<String> {
        self.alerted
            .retain(|_, t| now.duration_since(*t) < ALERT_COOLDOWN);
        let mut lines = Vec::new();
        let since = self.last_time_us;
        for e in events.iter().filter(|e| e.time_us > since) {
            self.last_time_us = self.last_time_us.max(e.time_us);
            match &e.kind {
                AuthKind::Failed => {
                    self.failures.entry(e.ip).or_default().insert(e.pid, now);
                }
                AuthKind::Accepted { user, method } => {
                    let key = format!("login:{user}@{}", e.ip);
                    if self.alerted.insert(key, now).is_none() {
                        lines.push(format!(
                            "🔓 Login SSH: <code>{}</code> dari <code>{}</code> ({})",
                            escape_html(user),
                            e.ip,
                            escape_html(method)
                        ));
                    }
                }
            }
        }

        self.failures.retain(|_, attempts| {
            attempts.retain(|_, t| now.duration_since(*t) < BRUTE_FORCE_WINDOW);
            !attempts.is_empty()
        });
        let mut attackers: Vec<_> = self
            .failures
            .iter()
            .filter(|(ip, a)| {
                a.len() >= BRUTE_FORCE_ATTEMPTS && !self.alerted.contains_key(&format!("bf:{ip}"))
            })
            .map(|(ip, a)| (*ip, a.len()))
            .collect();
        attackers.sort_by_key(|a| std::cmp::Reverse(a.1));
        for (i, (ip, n)) in attackers.iter().enumerate() {
            self.alerted.insert(format!("bf:{ip}"), now);
            if i < LIST_LIMIT {
                lines.push(format!(
                    "🚨 Brute force SSH: <code>{ip}</code>, {n} percobaan dalam 10 menit"
                ));
            }
        }

        (!lines.is_empty()).then(|| {
            format!(
                "🔐 <b>{} — Keamanan</b>\n{}",
                escape_html(server_name),
                lines.join("\n")
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_only_inbound_connections_from_outside() {
        // Port 22 (0x16) terbuka, port 53 (0x35) hanya di loopback.
        let table = "header\n\
            0: 00000000:0016 00000000:0000 0A\n\
            1: 0100007F:0035 00000000:0000 0A\n\
            2: 0A00000A:0016 08080808:D431 01\n\
            3: 0A00000A:C000 01010101:01BB 01\n";
        let sockets: Vec<_> = parse_proc_tcp(table).collect();
        let conns = summarize(&sockets);
        assert_eq!(conns.open_ports, BTreeSet::from([22]));
        assert_eq!(conns.inbound.len(), 1);
        assert!(conns.inbound.contains_key(&IpAddr::from([8, 8, 8, 8])));
    }

    #[test]
    fn ip_comes_from_the_end_of_the_message() {
        let (kind, ip) = parse_message(
            "Failed password for invalid user a from 1.1.1.1 port 1 from 9.9.9.9 port 22 ssh2",
        )
        .map_or((None, None), |(k, i)| (Some(k), Some(i)));
        assert_eq!(kind, Some(AuthKind::Failed));
        assert_eq!(ip, Some(IpAddr::from([9, 9, 9, 9])));
        assert_eq!(
            parse_message("Accepted publickey for dev from 10.0.0.2 port 5 ssh2: ED25519 x")
                .map(|(k, _)| k),
            Some(AuthKind::Accepted {
                user: "dev".into(),
                method: "publickey".into()
            })
        );
        assert_eq!(parse_message("Server listening on 0.0.0.0 port 22."), None);
    }

    #[test]
    fn brute_force_alerts_once_per_ip() {
        let mut watch = SecurityWatch::new();
        let events: Vec<_> = (0..10)
            .map(|pid| AuthEvent {
                kind: AuthKind::Failed,
                ip: IpAddr::from([9, 9, 9, 9]),
                pid,
                time_us: u64::MAX - 10 + u64::from(pid),
            })
            .collect();
        let now = Instant::now();
        assert!(
            watch
                .evaluate("s", &events, now)
                .is_some_and(|m| m.contains("9.9.9.9"))
        );
        assert_eq!(watch.evaluate("s", &events, now), None);
    }
}
