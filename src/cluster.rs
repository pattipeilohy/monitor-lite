//! Mode multi-server dengan satu bot Telegram.
//!
//! Hanya hub yang memanggil `getUpdates`. Agent melakukan long-poll ke hub
//! (koneksi keluar saja), menjalankan command dari allowlist yang sama, lalu
//! mengirim balasannya kembali ke hub.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::convert::Infallible;
use std::fmt::Write;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::{AUTHORIZATION, CONTENT_TYPE};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::net::TcpListener;
use tokio::sync::{Notify, RwLock, Semaphore, oneshot, watch};
use tokio::task::JoinSet;

use crate::commands::{Command, handle_command, split_command};
use crate::config::{Config, SecretString};
use crate::metrics::{self, format_duration};
use crate::monitor::AlertStateSnapshot;
use crate::telegram::{MAX_TELEGRAM_MESSAGE_LEN, curl_post, escape_html};
use crate::web::Web;

const POLL_HOLD: Duration = Duration::from_secs(25);
const POLL_TIMEOUT: Duration = Duration::from_secs(40);
const RESULT_TIMEOUT: Duration = Duration::from_secs(15);
/// Jeda wajar antara dua long-poll sebelum agent dianggap offline.
const ONLINE_GRACE: Duration = Duration::from_secs(15);
const READ_COMMAND_TIMEOUT: Duration = Duration::from_secs(15);
/// `/disk` menelusuri filesystem, yang lambat di disk tertentu.
const DISK_COMMAND_TIMEOUT: Duration = Duration::from_secs(40);
/// `/kill` pada service bisa menjalankan dua `systemctl` berurutan (15 detik masing-masing).
const STOP_COMMAND_TIMEOUT: Duration = Duration::from_secs(50);
const IO_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_BODY_BYTES: usize = 64 * 1024;
const MAX_CONNECTIONS: usize = 512;
const MAX_BACKOFF_SECS: u64 = 30;
/// Job internal untuk panel web. Tanpa `/`, jadi tidak bisa dipanggil dari Telegram.
pub const METRICS_JOB: &str = "metrics";

/// Sidik jari binary yang sedang berjalan (FNV-1a). Dua build dengan nomor versi
/// sama tetap bisa dibedakan. Kosong bila binary tidak bisa dibaca.
static BUILD_ID: LazyLock<String> = LazyLock::new(|| {
    let Ok(binary) = std::fs::read("/proc/self/exe") else {
        return String::new();
    };
    let hash = binary.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
    });
    format!("{:08x}", hash >> 32)
});

/// Semua yang dibutuhkan untuk menjalankan command di server ini.
#[derive(Debug)]
pub struct Local {
    pub config: Arc<Config>,
    pub server_name: Arc<String>,
    pub alert_states: Arc<RwLock<Vec<AlertStateSnapshot>>>,
}

impl Local {
    pub async fn run(&self, cmd: Command) -> String {
        let states = self.alert_states.read().await.clone();
        handle_command(
            cmd,
            &self.server_name,
            &self.config.monitor.disk_mounts,
            self.config.monitor.top_limit,
            &self.config.alerts,
            &states,
        )
        .await
    }

    /// Menjalankan job berbentuk teks; hanya command dari allowlist yang diterima.
    pub async fn execute(&self, job: &str) -> String {
        if job == METRICS_JOB {
            return self.metrics_json().await.unwrap_or_default();
        }
        match Command::parse(job) {
            Some(cmd) => self.run(cmd).await,
            None => "⚠️ Perintah dari hub tidak valid.".to_string(),
        }
    }

    async fn metrics_json(&self) -> Option<String> {
        let window = Duration::from_millis(250);
        let mounts = &self.config.monitor.disk_mounts;
        let snap = metrics::collect_snapshot(&self.server_name, mounts, window)
            .await
            .ok()?;
        let limits = &self.config.alerts;
        let states = self.alert_states.read().await;
        serde_json::to_string(&ServerMetrics {
            version: env!("CARGO_PKG_VERSION").to_string(),
            build: BUILD_ID.clone(),
            uptime_secs: snap.uptime_secs,
            cpu_percent: snap.cpu_percent,
            load: [snap.load.one, snap.load.five, snap.load.fifteen],
            memory_percent: snap.memory.used_percent(),
            memory_used: snap.memory.used_bytes(),
            memory_total: snap.memory.total_bytes,
            disk: snap
                .disks
                .iter()
                .max_by(|a, b| a.used_percent().total_cmp(&b.used_percent()))
                .map(|d| DiskMetrics {
                    mount: d.mount.clone(),
                    percent: d.used_percent(),
                    used: d.used_bytes(),
                    total: d.total_bytes,
                }),
            cpu_limit: limits.cpu_threshold_percent,
            memory_limit: limits.memory_threshold_percent,
            disk_limit: limits.disk_threshold_percent,
            alerts: states
                .iter()
                .filter(|s| s.in_alert)
                .map(|s| s.key.clone())
                .collect(),
        })
        .ok()
    }
}

/// Metrik terstruktur untuk panel web.
#[derive(Debug, Serialize, Deserialize)]
pub struct ServerMetrics {
    /// Kosong bila agent masih versi lama yang belum melaporkannya.
    #[serde(default)]
    version: String,
    #[serde(default)]
    build: String,
    uptime_secs: u64,
    cpu_percent: f64,
    load: [f64; 3],
    memory_percent: f64,
    memory_used: u64,
    memory_total: u64,
    /// Mount yang paling penuh.
    disk: Option<DiskMetrics>,
    cpu_limit: f64,
    memory_limit: f64,
    disk_limit: f64,
    alerts: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct DiskMetrics {
    mount: String,
    percent: f64,
    used: u64,
    total: u64,
}

#[derive(Debug)]
pub struct AgentInfo {
    pub name: String,
    pub online: bool,
    pub last_seen: Option<Duration>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Job {
    id: u64,
    command: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct PollRequest {
    server_name: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct PollResponse {
    jobs: Vec<Job>,
}

#[derive(Debug, Serialize, Deserialize)]
struct JobResult {
    id: u64,
    reply: String,
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Reply(String),
    /// Command tidak pernah sampai ke agent, jadi pasti tidak dijalankan.
    Offline,
    /// Command sudah diambil agent, tetapi balasannya tidak datang.
    NoReply,
}

#[derive(Debug)]
struct AgentState {
    token: SecretString,
    queue: VecDeque<Job>,
    notify: Arc<Notify>,
    active_polls: usize,
    last_seen: Option<Instant>,
}

impl AgentState {
    fn new(token: SecretString) -> Self {
        Self {
            token,
            queue: VecDeque::new(),
            notify: Arc::new(Notify::new()),
            active_polls: 0,
            last_seen: None,
        }
    }

    fn is_online(&self) -> bool {
        self.active_polls > 0 || self.last_seen.is_some_and(|t| t.elapsed() < ONLINE_GRACE)
    }
}

#[derive(Debug)]
struct Pending {
    agent: String,
    reply: oneshot::Sender<String>,
}

#[derive(Debug)]
struct HubState {
    agents: BTreeMap<String, AgentState>,
    pending: HashMap<u64, Pending>,
    next_id: u64,
}

#[derive(Debug)]
pub struct Hub {
    state: Mutex<HubState>,
}

struct PollGuard<'a> {
    hub: &'a Hub,
    agent: &'a str,
}

impl Drop for PollGuard<'_> {
    fn drop(&mut self) {
        if let Some(a) = self.hub.lock().agents.get_mut(self.agent) {
            a.active_polls = a.active_polls.saturating_sub(1);
            a.last_seen = Some(Instant::now());
        }
    }
}

impl Hub {
    pub fn new(agents: &BTreeMap<String, SecretString>) -> Self {
        let agents = agents
            .iter()
            .map(|(name, token)| (name.clone(), AgentState::new(token.clone())))
            .collect();
        // Berbasis waktu agar hasil terlambat dari sebelum restart tidak
        // tertukar dengan job baru.
        let next_id = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|d| u64::try_from(d.as_micros()).ok())
            .unwrap_or(1);
        Self {
            state: Mutex::new(HubState {
                agents,
                pending: HashMap::new(),
                next_id,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, HubState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn agent_names(&self) -> Vec<String> {
        self.lock().agents.keys().cloned().collect()
    }

    pub fn agents(&self) -> Vec<AgentInfo> {
        self.lock()
            .agents
            .iter()
            .map(|(name, a)| AgentInfo {
                name: name.clone(),
                online: a.is_online(),
                last_seen: a.last_seen.map(|t| t.elapsed()),
            })
            .collect()
    }

    pub fn has_agent(&self, name: &str) -> bool {
        self.lock()
            .agents
            .keys()
            .any(|n| n.eq_ignore_ascii_case(name))
    }

    /// Menyimpan ke berkas dulu; daftar di memori hanya berubah bila berhasil.
    pub fn add_agent(&self, name: &str, token: SecretString, file: &Path) -> std::io::Result<()> {
        let mut state = self.lock();
        let mut tokens = agent_tokens(&state.agents);
        tokens.insert(name, token.expose_secret());
        save_agents(file, &tokens)?;
        state.agents.insert(name.to_string(), AgentState::new(token));
        Ok(())
    }

    pub fn remove_agent(&self, name: &str, file: &Path) -> std::io::Result<()> {
        let mut state = self.lock();
        let mut tokens = agent_tokens(&state.agents);
        tokens.remove(name);
        save_agents(file, &tokens)?;
        if let Some(agent) = state.agents.remove(name) {
            // Lepaskan long-poll yang masih menunggu.
            agent.notify.notify_one();
        }
        Ok(())
    }

    /// Balasan agent, atau `None` bila offline/tidak merespons.
    pub async fn request(&self, agent: &str, job: &str, timeout: Duration) -> Option<String> {
        match self.dispatch(agent, job, timeout).await {
            Outcome::Reply(reply) => Some(reply),
            Outcome::Offline | Outcome::NoReply => None,
        }
    }

    fn authenticate(&self, token: &str) -> Option<String> {
        let state = self.lock();
        let mut found = None;
        for (name, agent) in &state.agents {
            if constant_time_eq(token.as_bytes(), agent.token.expose_secret().as_bytes()) {
                found = Some(name.clone());
            }
        }
        found
    }

    async fn poll(&self, agent: &str) -> Vec<Job> {
        let notify = {
            let mut state = self.lock();
            let Some(a) = state.agents.get_mut(agent) else {
                return Vec::new();
            };
            if !a.is_online() {
                // Jawab segera agar agent langsung tahu koneksinya berhasil.
                a.last_seen = Some(Instant::now());
                tracing::info!(agent, "agent connected");
                return Vec::new();
            }
            a.active_polls += 1;
            Arc::clone(&a.notify)
        };
        let _guard = PollGuard { hub: self, agent };
        let deadline = tokio::time::sleep(POLL_HOLD);
        tokio::pin!(deadline);
        loop {
            match self.lock().agents.get_mut(agent) {
                Some(a) if !a.queue.is_empty() => return a.queue.drain(..).collect(),
                Some(_) => {}
                None => return Vec::new(),
            }
            tokio::select! {
                () = notify.notified() => {}
                () = &mut deadline => return Vec::new(),
            }
        }
    }

    fn complete(&self, agent: &str, result: JobResult) {
        let mut state = self.lock();
        // Agent hanya boleh menjawab job miliknya sendiri.
        if state.pending.get(&result.id).is_some_and(|p| p.agent == agent)
            && let Some(p) = state.pending.remove(&result.id)
        {
            let _ = p.reply.send(result.reply);
        }
    }

    async fn dispatch(&self, agent: &str, command: &str, timeout: Duration) -> Outcome {
        let (id, rx) = {
            let mut state = self.lock();
            let id = state.next_id;
            let Some(a) = state.agents.get_mut(agent).filter(|a| a.is_online()) else {
                return Outcome::Offline;
            };
            a.queue.push_back(Job {
                id,
                command: command.to_string(),
            });
            a.notify.notify_one();
            state.next_id += 1;
            let (tx, rx) = oneshot::channel();
            state.pending.insert(
                id,
                Pending {
                    agent: agent.to_string(),
                    reply: tx,
                },
            );
            (id, rx)
        };

        if let Ok(Ok(reply)) = tokio::time::timeout(timeout, rx).await {
            return Outcome::Reply(reply);
        }

        // Job kedaluwarsa wajib dibuang: `/stop` lama tidak boleh berjalan
        // ketika agent tersambung lagi.
        let mut state = self.lock();
        state.pending.remove(&id);
        let Some(a) = state.agents.get_mut(agent) else {
            return Outcome::Offline;
        };
        let before = a.queue.len();
        a.queue.retain(|j| j.id != id);
        if a.queue.len() < before {
            Outcome::Offline
        } else {
            Outcome::NoReply
        }
    }

    fn format_servers(&self, hub_name: &str) -> String {
        let state = self.lock();
        let online = 1 + state.agents.values().filter(|a| a.is_online()).count();
        let mut out = format!(
            "🖥 <b>Server ({online}/{} online)</b>\n🟢 <code>{}</code> (hub)",
            state.agents.len() + 1,
            escape_html(hub_name)
        );
        for (name, a) in &state.agents {
            let name = escape_html(name);
            let _ = if a.is_online() {
                write!(out, "\n🟢 <code>{name}</code>")
            } else if let Some(seen) = a.last_seen {
                write!(
                    out,
                    "\n🔴 <code>{name}</code> — terakhir terlihat {} lalu",
                    format_duration(seen.elapsed().as_secs())
                )
            } else {
                write!(out, "\n⚪ <code>{name}</code> — belum terhubung sejak hub aktif")
            };
        }
        out
    }
}

fn agent_tokens(agents: &BTreeMap<String, AgentState>) -> BTreeMap<&str, &str> {
    agents
        .iter()
        .map(|(name, a)| (name.as_str(), a.token.expose_secret()))
        .collect()
}

/// Tulis lalu rename, agar berkas tidak pernah setengah jadi.
fn save_agents(file: &Path, tokens: &BTreeMap<&str, &str>) -> std::io::Result<()> {
    let tmp = file.with_extension("json.tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    out.write_all(&serde_json::to_vec_pretty(tokens)?)?;
    out.sync_all()?;
    std::fs::rename(&tmp, file)
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

// ---------------------------------------------------------------------------
// Hub: routing command Telegram
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
enum Route {
    Message(String),
    Servers,
    All(String),
    One { server: String, command: String },
}

fn route(text: &str, servers: &[String]) -> Option<Route> {
    let (word, args) = split_command(text)?;
    let (first, rest) = match args.split_once(char::is_whitespace) {
        Some((f, r)) => (f, r.trim()),
        None => (args, ""),
    };
    let server = servers.iter().find(|s| s.eq_ignore_ascii_case(first));

    Some(match Command::parse(text)? {
        Command::Help => Route::Message(format_hub_help()),
        Command::Servers => Route::Servers,
        Command::Unknown => Route::Message(
            "❓ Command tidak dikenal. Kirim /help untuk melihat daftar command.".to_string(),
        ),
        Command::Stop { .. } => match server {
            Some(server) if !rest.is_empty() => Route::One {
                server: server.clone(),
                command: format!("{word} {rest}"),
            },
            _ => Route::Message(format!(
                "⚠️ Sebutkan servernya: <code>{word} &lt;server&gt; &lt;nama|pid&gt;</code>\n\
                 Tidak ada yang dihentikan. Lihat daftar server: /servers"
            )),
        },
        cmd if first.is_empty() || first.eq_ignore_ascii_case("all") => {
            Route::All(if cmd == Command::Status {
                "/summary".to_string()
            } else {
                word
            })
        }
        _ => match server {
            Some(server) => Route::One {
                server: server.clone(),
                command: word,
            },
            None => Route::Message(format!(
                "⚠️ Server <code>{}</code> tidak dikenal. Lihat daftar server: /servers",
                escape_html(first)
            )),
        },
    })
}

fn format_hub_help() -> String {
    "🛡 <b>MonitorLite — Multi-server</b>\n\
     \n\
     <b>Semua server, atau satu server bila namanya disebut:</b>\n\
     /status [server] — Ringkasan server\n\
     /cpu [server] — Penggunaan CPU &amp; load average\n\
     /mem [server] — Penggunaan RAM &amp; Swap\n\
     /disk [server] — Penggunaan disk per mount\n\
     /net [server] — Statistik jaringan (RX/TX)\n\
     /security [server] — IP terhubung, port terbuka &amp; login SSH\n\
     /top [server] — Proses teratas berdasarkan RAM\n\
     /services [server] — 10 service/aplikasi terbesar (RAM)\n\
     /uptime [server] — Uptime server\n\
     /alerts [server] — Threshold &amp; status alert aktif\n\
     /ping [server] — Cek respons server\n\
     \n\
     <b>Wajib menyebut server:</b>\n\
     /stop &lt;server&gt; &lt;nama|pid&gt; — Hentikan proses atau service\n\
     /kill &lt;server&gt; &lt;nama|pid&gt; — Paksa hentikan (SIGKILL)\n\
     /stop &lt;server&gt; docker:&lt;nama&gt; — Hentikan container Docker\n\
     \n\
     /servers — Daftar server &amp; status koneksi\n\
     /help — Tampilkan pesan ini"
        .to_string()
}

/// Menjalankan satu command Telegram dan mengembalikan pesan-pesan balasannya.
pub async fn answer(hub: &Arc<Hub>, local: &Arc<Local>, text: &str) -> Vec<String> {
    let mut servers = vec![local.server_name.to_string()];
    servers.extend(hub.agent_names());

    match route(text, &servers) {
        None => Vec::new(),
        Some(Route::Message(msg)) => vec![msg],
        Some(Route::Servers) => vec![hub.format_servers(&local.server_name)],
        Some(Route::One { server, command }) => {
            vec![run_on(hub, local, &server, &command).await]
        }
        Some(Route::All(command)) => {
            let mut tasks = JoinSet::new();
            for (idx, server) in servers.into_iter().enumerate() {
                let (hub, local, command) = (Arc::clone(hub), Arc::clone(local), command.clone());
                tasks.spawn(async move { (idx, run_on(&hub, &local, &server, &command).await) });
            }
            let mut replies = Vec::new();
            while let Some(res) = tasks.join_next().await {
                match res {
                    Ok(r) => replies.push(r),
                    Err(err) => tracing::warn!(error = %err, "command task failed"),
                }
            }
            replies.sort_by_key(|(idx, _)| *idx);
            let separator = if command == "/summary" { "\n" } else { "\n\n" };
            join_messages(replies.into_iter().map(|(_, r)| r), separator)
        }
    }
}

pub async fn run_on(hub: &Hub, local: &Local, server: &str, command: &str) -> String {
    let Some(cmd) = Command::parse(command) else {
        return String::new();
    };
    let is_stop = matches!(cmd, Command::Stop { .. });
    let timeout = match cmd {
        Command::Stop { .. } => STOP_COMMAND_TIMEOUT,
        Command::Disk => DISK_COMMAND_TIMEOUT,
        _ => READ_COMMAND_TIMEOUT,
    };
    let outcome = if server == local.server_name.as_str() {
        Outcome::Reply(local.run(cmd).await)
    } else {
        hub.dispatch(server, command, timeout).await
    };
    let name = escape_html(server);
    match outcome {
        Outcome::Reply(reply) => qualify_hints(&reply, server),
        Outcome::Offline if is_stop => {
            format!("🔴 <b>{name}</b> — offline, perintah tidak dijalankan.")
        }
        Outcome::Offline => format!("🔴 <b>{name}</b> — offline"),
        Outcome::NoReply if is_stop => format!(
            "⏳ <b>{name}</b> — tidak ada balasan. Perintah mungkin sudah dijalankan, periksa dengan <code>/top {name}</code>."
        ),
        Outcome::NoReply => format!("⏳ <b>{name}</b> — tidak merespons"),
    }
}

/// Saran `/stop x` dari sebuah server harus menyertakan nama server itu agar
/// bisa langsung disalin.
fn qualify_hints(reply: &str, server: &str) -> String {
    let server = escape_html(server);
    reply
        .replace("<code>/stop ", &format!("<code>/stop {server} "))
        .replace("<code>/kill ", &format!("<code>/kill {server} "))
}

/// Menggabungkan balasan tanpa memotong di tengah balasan satu server.
fn join_messages(parts: impl Iterator<Item = String>, separator: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut len = 0;
    for part in parts {
        let part_len = part.chars().count();
        match out.last_mut() {
            Some(last) if len + separator.len() + part_len <= MAX_TELEGRAM_MESSAGE_LEN => {
                last.push_str(separator);
                last.push_str(&part);
                len += separator.len() + part_len;
            }
            _ => {
                out.push(part);
                len = part_len;
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Hub: endpoint HTTP untuk agent
// ---------------------------------------------------------------------------

pub type HttpResponse = Response<Full<Bytes>>;

pub async fn serve(
    listener: TcpListener,
    hub: Arc<Hub>,
    web: Option<Arc<Web>>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let accepted = tokio::select! {
            _ = shutdown_rx.changed() => break,
            res = listener.accept() => res,
        };
        let stream = match accepted {
            Ok((stream, _)) => stream,
            Err(err) => {
                tracing::warn!(error = %err, "hub failed to accept connection");
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        let Ok(slot) = Arc::clone(&slots).try_acquire_owned() else {
            tracing::warn!("hub connection limit reached, dropping connection");
            continue;
        };
        let (hub, web) = (Arc::clone(&hub), web.clone());
        tokio::spawn(async move {
            let _slot = slot;
            let service = service_fn(move |req| {
                let (hub, web) = (Arc::clone(&hub), web.clone());
                async move { Ok::<_, Infallible>(handle_http(&hub, web.as_deref(), req).await) }
            });
            // Bila agent terputus, hyper membatalkan handler sehingga job tidak
            // diserahkan ke koneksi yang sudah mati.
            let _ = hyper::server::conn::http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(IO_TIMEOUT)
                .keep_alive(false)
                .serve_connection(TokioIo::new(stream), service)
                .await;
        });
    }
}

async fn handle_http(hub: &Hub, web: Option<&Web>, req: Request<Incoming>) -> HttpResponse {
    if let Some(web) = web
        && !req.uri().path().starts_with("/v1/")
    {
        return web.handle(req).await;
    }
    let agent = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .and_then(|token| hub.authenticate(token));
    let Some(agent) = agent else {
        return text_response(StatusCode::UNAUTHORIZED, "invalid agent token");
    };
    if req.method() != Method::POST {
        return text_response(StatusCode::METHOD_NOT_ALLOWED, "POST only");
    }
    let path = req.uri().path().to_string();
    match path.as_str() {
        "/v1/poll" => {
            let Some(body) = read_json::<PollRequest>(req).await else {
                return text_response(StatusCode::BAD_REQUEST, "invalid body");
            };
            // Mencegah balasan berlabel nama yang berbeda dari tujuan command.
            if body.server_name != agent {
                return text_response(
                    StatusCode::FORBIDDEN,
                    &format!("token belongs to {agent:?}; set monitor.server_name to match"),
                );
            }
            if let Some(web) = web {
                web.agent_connected(&agent);
            }
            let jobs = hub.poll(&agent).await;
            match serde_json::to_vec(&PollResponse { jobs }) {
                Ok(json) => response(StatusCode::OK, "application/json", json),
                Err(_) => text_response(StatusCode::INTERNAL_SERVER_ERROR, "encode error"),
            }
        }
        "/v1/result" => {
            let Some(result) = read_json::<JobResult>(req).await else {
                return text_response(StatusCode::BAD_REQUEST, "invalid body");
            };
            hub.complete(&agent, result);
            response(StatusCode::OK, "application/json", b"{}".to_vec())
        }
        _ => text_response(StatusCode::NOT_FOUND, "not found"),
    }
}

pub async fn read_json<T: DeserializeOwned>(req: Request<Incoming>) -> Option<T> {
    let body = Limited::new(req.into_body(), MAX_BODY_BYTES).collect();
    let bytes = tokio::time::timeout(IO_TIMEOUT, body).await.ok()?.ok()?;
    serde_json::from_slice(&bytes.to_bytes()).ok()
}

pub fn text_response(status: StatusCode, msg: &str) -> HttpResponse {
    response(status, "text/plain; charset=utf-8", msg.as_bytes().to_vec())
}

pub fn response(status: StatusCode, content_type: &'static str, body: Vec<u8>) -> HttpResponse {
    let mut res = Response::new(Full::new(Bytes::from(body)));
    *res.status_mut() = status;
    res.headers_mut().insert(
        CONTENT_TYPE,
        hyper::header::HeaderValue::from_static(content_type),
    );
    res
}

// ---------------------------------------------------------------------------
// Agent
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct HubClient {
    url: String,
    token: SecretString,
}

impl HubClient {
    async fn post<Req: Serialize, Resp: DeserializeOwned>(
        &self,
        path: &str,
        payload: &Req,
        timeout: Duration,
    ) -> Result<Resp, String> {
        let body = serde_json::to_string(payload).map_err(|e| e.to_string())?;
        let url = format!("{}{path}", self.url);
        let (status, text) = curl_post(&url, &body, Some(&self.token), timeout)
            .await
            .map_err(|e| e.to_string())?;
        if status != 200 {
            let detail: String = text.trim().chars().take(200).collect();
            return Err(format!("hub returned HTTP {status}: {detail}"));
        }
        serde_json::from_str(&text).map_err(|e| format!("invalid hub response: {e}"))
    }
}

pub async fn run_agent(
    hub_url: String,
    token: SecretString,
    local: Arc<Local>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let client = Arc::new(HubClient {
        url: hub_url,
        token,
    });
    let poll = PollRequest {
        server_name: local.server_name.to_string(),
    };
    let mut backoff_secs = 2;
    let mut connected = false;

    while !*shutdown_rx.borrow() {
        let res = tokio::select! {
            _ = shutdown_rx.changed() => break,
            res = client.post::<_, PollResponse>("/v1/poll", &poll, POLL_TIMEOUT) => res,
        };
        match res {
            Ok(PollResponse { jobs }) => {
                backoff_secs = 2;
                if !connected {
                    connected = true;
                    tracing::info!("connected to hub");
                }
                for job in jobs {
                    // Terpisah dari polling agar `/stop` yang lama tidak
                    // membuat agent terlihat offline.
                    tokio::spawn(run_job(Arc::clone(&client), Arc::clone(&local), job));
                }
            }
            Err(err) => {
                connected = false;
                tracing::warn!(error = %err, retry_in_secs = backoff_secs, "hub polling failed");
                tokio::select! {
                    _ = shutdown_rx.changed() => break,
                    () = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
                }
                backoff_secs = (backoff_secs * 2).min(MAX_BACKOFF_SECS);
            }
        }
    }
}

async fn run_job(client: Arc<HubClient>, local: Arc<Local>, job: Job) {
    let reply = local.execute(&job.command).await;
    let result = JobResult { id: job.id, reply };
    if let Err(err) = client
        .post::<_, serde_json::Value>("/v1/result", &result, RESULT_TIMEOUT)
        .await
    {
        tracing::warn!(error = %err, "failed to send command result to hub");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AlertsConfig, ClusterMode, MonitorConfig, TelegramConfig};
    use std::collections::HashSet;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    fn local(name: &str) -> Arc<Local> {
        Arc::new(Local {
            config: Arc::new(Config {
                telegram: TelegramConfig {
                    bot_token: SecretString::new("unused".into()),
                    allowed_chat_ids: HashSet::new(),
                    allowed_user_ids: HashSet::new(),
                    poll_timeout_secs: 25,
                    http_timeout_secs: 35,
                    skip_pending_on_start: true,
                    notify_on_startup: false,
                    notify_on_shutdown: false,
                },
                monitor: MonitorConfig::default(),
                alerts: AlertsConfig::default(),
                cluster: ClusterMode::Standalone,
            }),
            server_name: Arc::new(name.to_string()),
            alert_states: Arc::new(RwLock::new(Vec::new())),
        })
    }

    fn hub() -> Arc<Hub> {
        let agents = [
            ("web1", TOKEN.to_string()),
            ("db1", TOKEN.replace('0', "x")),
        ];
        Arc::new(Hub::new(
            &agents
                .into_iter()
                .map(|(n, t)| (n.to_string(), SecretString::new(t)))
                .collect(),
        ))
    }

    fn servers() -> Vec<String> {
        ["hub", "web1", "db1"].map(String::from).to_vec()
    }

    #[test]
    fn routes_read_commands_to_all_or_one() {
        let s = servers();
        assert_eq!(route("/status", &s), Some(Route::All("/summary".into())));
        assert_eq!(route("/cpu@Bot all", &s), Some(Route::All("/cpu".into())));
        assert_eq!(
            route("/status@Bot WEB1", &s),
            Some(Route::One {
                server: "web1".into(),
                command: "/status".into()
            })
        );
        assert!(matches!(route("/cpu nope", &s), Some(Route::Message(_))));
        assert_eq!(route("/servers", &s), Some(Route::Servers));
        assert_eq!(route("halo", &s), None);
    }

    #[test]
    fn stop_requires_explicit_server() {
        let s = servers();
        for text in ["/stop", "/stop nginx", "/stop web1", "/kill all nginx", "/kill 123"] {
            assert!(matches!(route(text, &s), Some(Route::Message(_))), "{text}");
        }
        assert_eq!(
            route("/kill web1  npm exec x", &s),
            Some(Route::One {
                server: "web1".into(),
                command: "/kill npm exec x".into()
            })
        );
    }

    #[test]
    fn hints_include_server_name() {
        assert_eq!(
            qualify_hints("Gunakan <code>/kill nginx</code>", "web1"),
            "Gunakan <code>/kill web1 nginx</code>"
        );
    }

    #[test]
    fn joins_replies_without_splitting_one() {
        let parts = vec!["a".repeat(3000), "b".repeat(1000), "c".repeat(1000)];
        let msgs = join_messages(parts.into_iter(), "\n\n");
        assert_eq!(msgs.len(), 2);
        assert!(msgs[0].ends_with('b'));
        assert_eq!(msgs[1], "c".repeat(1000));
    }

    #[tokio::test]
    async fn offline_agent_gets_no_job() {
        let hub = hub();
        let out = hub.dispatch("web1", "/stop nginx", Duration::from_secs(5)).await;
        assert_eq!(out, Outcome::Offline);
        assert!(hub.lock().agents["web1"].queue.is_empty());
    }

    #[tokio::test]
    async fn expired_job_is_never_delivered_later() {
        let hub = hub();
        if let Some(a) = hub.lock().agents.get_mut("web1") {
            a.last_seen = Some(Instant::now());
        }
        let out = hub.dispatch("web1", "/stop nginx", Duration::from_millis(20)).await;
        assert_eq!(out, Outcome::Offline);
        let state = hub.lock();
        assert!(state.agents["web1"].queue.is_empty());
        assert!(state.pending.is_empty());
    }

    #[tokio::test]
    async fn agent_cannot_answer_for_another_agent() {
        let hub = hub();
        if let Some(a) = hub.lock().agents.get_mut("web1") {
            a.last_seen = Some(Instant::now());
        }
        let task = tokio::spawn({
            let hub = Arc::clone(&hub);
            async move { hub.dispatch("web1", "/ping", Duration::from_secs(5)).await }
        });
        let jobs = hub.poll("web1").await;
        let id = jobs[0].id;
        hub.complete("db1", JobResult { id, reply: "palsu".into() });
        hub.complete("web1", JobResult { id, reply: "asli".into() });
        assert_eq!(task.await.ok(), Some(Outcome::Reply("asli".into())));
    }

    /// Hub dan agent sungguhan lewat TCP + curl.
    #[tokio::test]
    async fn end_to_end_over_http() -> Result<(), Box<dyn std::error::Error>> {
        let hub = hub();
        let hub_local = local("hub");
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        let (_tx, rx) = watch::channel(false);
        let file = std::env::temp_dir().join(format!("monitorlite-test-{}.json", std::process::id()));
        let web = Arc::new(Web::new(
            SecretString::new("password-panel-uji".into()),
            file.clone(),
            "100.64.0.1:8787".parse()?,
            Arc::clone(&hub_local),
            Arc::clone(&hub),
        ));
        tokio::spawn(serve(listener, Arc::clone(&hub), Some(Arc::clone(&web)), rx.clone()));

        // Panel: tanpa sesi ditolak, dan tanpa header anti-CSRF juga ditolak.
        assert_eq!(curl_post(&format!("{url}/api/agents"), "{}", None, RESULT_TIMEOUT).await?.0, 400);

        hub.add_agent("baru", SecretString::new("z".repeat(32)), &file)?;
        let saved: BTreeMap<String, String> = serde_json::from_slice(&std::fs::read(&file)?)?;
        assert_eq!(saved.len(), 3);
        assert_eq!(saved["web1"], TOKEN);
        assert_eq!(hub.authenticate(&"z".repeat(32)).as_deref(), Some("baru"));
        hub.remove_agent("baru", &file)?;
        assert_eq!(hub.authenticate(&"z".repeat(32)), None);
        std::fs::remove_file(&file)?;

        let post = |token: &str, name: &str| {
            let (url, token) = (format!("{url}/v1/poll"), SecretString::new(token.into()));
            let body = format!("{{\"server_name\":\"{name}\"}}");
            async move { curl_post(&url, &body, Some(&token), RESULT_TIMEOUT).await }
        };
        assert_eq!(post("salah", "web1").await?.0, 401);
        assert_eq!(post(TOKEN, "db1").await?.0, 403);
        assert!(!hub.lock().agents["web1"].is_online());

        let code = web.test_update_code(&url)?;
        let fetch = |path: String| {
            std::process::Command::new("curl")
                .args(["-fsS", "--max-time", "5", &path])
                .output()
        };
        let link = format!("{url}/update/{code}");
        let script = tokio::task::spawn_blocking(move || fetch(link)).await??;
        let script = String::from_utf8(script.stdout)?;
        assert!(script.contains(&format!("{url}/update/{code}/monitorlite")), "{script}");
        assert!(!script.contains(TOKEN));
        let bad = format!("{url}/update/salah");
        let bad = tokio::task::spawn_blocking(move || fetch(bad)).await??;
        assert!(!bad.status.success());

        let agent = tokio::spawn(run_agent(
            url,
            SecretString::new(TOKEN.into()),
            local("web1"),
            rx,
        ));
        for _ in 0..100 {
            if hub.lock().agents["web1"].active_polls > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let msgs = answer(&hub, &hub_local, "/status").await;
        assert_eq!(msgs.len(), 1);
        let lines: Vec<&str> = msgs[0].lines().collect();
        assert_eq!(lines.len(), 3, "{msgs:?}");
        assert!(lines[0].contains("<b>hub</b>") && lines[0].contains("CPU"));
        assert!(lines[1].contains("<b>db1</b>") && lines[1].contains("offline"));
        assert!(lines[2].contains("<b>web1</b>") && lines[2].contains("CPU"));

        let msgs = answer(&hub, &hub_local, "/status web1").await;
        assert!(msgs[0].contains("Server Status — web1"), "{msgs:?}");

        let msgs = answer(&hub, &hub_local, "/stop web1 monitorlite").await;
        assert!(msgs[0].contains("dilindungi"), "{msgs:?}");

        let reply = hub.request("web1", METRICS_JOB, RESULT_TIMEOUT).await;
        let metrics: ServerMetrics = serde_json::from_str(&reply.unwrap_or_default())?;
        assert!(metrics.memory_total > 0);
        assert_eq!(metrics.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(metrics.build.len(), 8);

        // Agent mati: koneksi yang putus harus segera terdeteksi hub.
        agent.abort();
        let _ = agent.await;
        for _ in 0..100 {
            if hub.lock().agents["web1"].active_polls == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(hub.lock().agents["web1"].active_polls, 0);
        Ok(())
    }
}
