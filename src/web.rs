//! Panel web di hub: pantau semua server, serta tambah dan update agent dengan satu perintah.
//!
//! Sengaja tidak menyediakan `/stop` dan `/kill`; keduanya hanya lewat Telegram.

use std::collections::HashMap;
use std::fmt::Write;
use std::fs::File;
use std::io::Read;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use hyper::body::Incoming;
use hyper::header::{COOKIE, HeaderValue, SET_COOKIE};
use hyper::{HeaderMap, Method, Request, StatusCode};
use serde::Deserialize;
use serde_json::json;
use tokio::task::JoinSet;

use crate::cluster::{
    HttpResponse, Hub, Local, METRICS_JOB, ServerMetrics, constant_time_eq, read_json, response,
    run_on, text_response,
};
use crate::config::{SecretString, validate_hub_url, validate_server_name};

const SESSION_COOKIE: &str = "monitorlite_session";
const SESSION_TTL: Duration = Duration::from_secs(12 * 3600);
const INSTALL_TTL: Duration = Duration::from_secs(15 * 60);
const UPDATE_TTL: Duration = Duration::from_secs(15 * 60);
const METRICS_CACHE: Duration = Duration::from_secs(4);
const METRICS_TIMEOUT: Duration = Duration::from_secs(6);
const LOGIN_FAILURE_DELAY: Duration = Duration::from_secs(1);
const VIEWS: [&str; 5] = ["services", "top", "disk", "net", "alerts"];
const JSON: &str = "application/json";

struct Install {
    agent: String,
    script: String,
    expires: Instant,
}

type MetricsCache = Option<(Instant, HashMap<String, ServerMetrics>)>;

pub struct Web {
    password: SecretString,
    agents_file: PathBuf,
    listen: SocketAddr,
    local: Arc<Local>,
    hub: Arc<Hub>,
    sessions: Mutex<HashMap<String, Instant>>,
    installs: Mutex<HashMap<String, Install>>,
    /// Kode update -> (skrip, kedaluwarsa). Tanpa rahasia, dan bisa dipakai banyak agent.
    updates: Mutex<HashMap<String, (String, Instant)>>,
    /// Dikunci selama pengambilan agar banyak tab tidak menggandakan beban agent.
    metrics: tokio::sync::Mutex<MetricsCache>,
}

#[derive(Deserialize)]
struct LoginBody {
    password: String,
}

#[derive(Deserialize)]
struct ViewBody {
    server: String,
    view: String,
}

#[derive(Deserialize)]
struct AddBody {
    name: String,
    origin: String,
}

#[derive(Deserialize)]
struct UpdateBody {
    origin: String,
}

#[derive(Deserialize)]
struct RemoveBody {
    name: String,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn random_hex() -> std::io::Result<String> {
    let mut buf = [0u8; 32];
    File::open("/dev/urandom")?.read_exact(&mut buf)?;
    Ok(buf.iter().fold(String::with_capacity(64), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    }))
}

fn error(status: StatusCode, msg: &str) -> HttpResponse {
    response(status, JSON, json!({ "error": msg }).to_string().into_bytes())
}

fn ok(body: &serde_json::Value) -> HttpResponse {
    response(StatusCode::OK, JSON, body.to_string().into_bytes())
}

fn bad_request() -> HttpResponse {
    error(StatusCode::BAD_REQUEST, "Permintaan tidak valid.")
}

fn internal(err: &dyn std::fmt::Display) -> HttpResponse {
    tracing::warn!(error = %err, "web panel error");
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Gagal di sisi hub. Cek log hub.",
    )
}

impl Web {
    pub fn new(
        password: SecretString,
        agents_file: PathBuf,
        listen: SocketAddr,
        local: Arc<Local>,
        hub: Arc<Hub>,
    ) -> Self {
        Self {
            password,
            agents_file,
            listen,
            local,
            hub,
            sessions: Mutex::new(HashMap::new()),
            installs: Mutex::new(HashMap::new()),
            updates: Mutex::new(HashMap::new()),
            metrics: tokio::sync::Mutex::new(None),
        }
    }

    /// Link pemasangan hangus begitu agent-nya tersambung.
    pub fn agent_connected(&self, agent: &str) {
        lock(&self.installs).retain(|_, i| i.agent != agent);
    }

    pub async fn handle(&self, req: Request<Incoming>) -> HttpResponse {
        let mut res = self.route(req).await;
        let headers = res.headers_mut();
        for (name, value) in [
            (
                "content-security-policy",
                "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; \
                 img-src data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
            ),
            ("x-content-type-options", "nosniff"),
            ("x-frame-options", "DENY"),
            ("referrer-policy", "no-referrer"),
            ("cache-control", "no-store"),
        ] {
            headers.insert(name, HeaderValue::from_static(value));
        }
        res
    }

    async fn route(&self, req: Request<Incoming>) -> HttpResponse {
        let path = req.uri().path().to_string();
        let page = |kind, body: &str| response(StatusCode::OK, kind, body.as_bytes().to_vec());

        if req.method() == Method::GET {
            return match path.as_str() {
                "/" => page("text/html; charset=utf-8", include_str!("web/index.html")),
                "/app.css" => page("text/css; charset=utf-8", include_str!("web/app.css")),
                "/app.js" => page("text/javascript; charset=utf-8", include_str!("web/app.js")),
                "/api/servers" if self.session(req.headers()).is_some() => self.servers().await,
                "/api/servers" => error(StatusCode::UNAUTHORIZED, "Silakan masuk."),
                _ => match path.strip_prefix("/install/") {
                    Some(rest) => self.install(rest).await,
                    None => match path.strip_prefix("/update/") {
                        Some(rest) => self.update(rest).await,
                        None => text_response(StatusCode::NOT_FOUND, "not found"),
                    },
                },
            };
        }
        // Header khusus tidak bisa dikirim lintas situs tanpa izin CORS (anti-CSRF).
        if req.method() != Method::POST || !req.headers().contains_key("x-monitorlite") {
            return bad_request();
        }
        if path == "/api/login" {
            return self.login(req).await;
        }
        let Some(session) = self.session(req.headers()) else {
            return error(StatusCode::UNAUTHORIZED, "Silakan masuk.");
        };
        match path.as_str() {
            "/api/logout" => {
                lock(&self.sessions).remove(&session);
                ok(&json!({}))
            }
            "/api/view" => match read_json(req).await {
                Some(body) => self.view(body).await,
                None => bad_request(),
            },
            "/api/agents" => match read_json(req).await {
                Some(body) => self.add(&body),
                None => bad_request(),
            },
            "/api/update" => match read_json::<UpdateBody>(req).await {
                Some(body) => self.create_update(&body.origin),
                None => bad_request(),
            },
            "/api/agents/remove" => match read_json(req).await {
                Some(body) => self.remove(&body),
                None => bad_request(),
            },
            _ => error(StatusCode::NOT_FOUND, "Tidak ditemukan."),
        }
    }

    fn session(&self, headers: &HeaderMap) -> Option<String> {
        let id = headers
            .get_all(COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(';'))
            .find_map(|c| c.trim().strip_prefix(SESSION_COOKIE)?.strip_prefix('='))?;
        lock(&self.sessions)
            .get(id)
            .is_some_and(|expires| *expires > Instant::now())
            .then(|| id.to_string())
    }

    async fn login(&self, req: Request<Incoming>) -> HttpResponse {
        let https = req
            .headers()
            .get("x-forwarded-proto")
            .is_some_and(|v| v == "https");
        let Some(body) = read_json::<LoginBody>(req).await else {
            return bad_request();
        };
        if !constant_time_eq(
            body.password.as_bytes(),
            self.password.expose_secret().as_bytes(),
        ) {
            tracing::warn!("web panel login failed");
            tokio::time::sleep(LOGIN_FAILURE_DELAY).await;
            return error(StatusCode::UNAUTHORIZED, "Password salah.");
        }
        let id = match random_hex() {
            Ok(id) => id,
            Err(err) => return internal(&err),
        };
        let cookie = format!(
            "{SESSION_COOKIE}={id}; Path=/; HttpOnly; SameSite=Strict; Max-Age={}{}",
            SESSION_TTL.as_secs(),
            if https { "; Secure" } else { "" }
        );
        let now = Instant::now();
        {
            let mut sessions = lock(&self.sessions);
            sessions.retain(|_, expires| *expires > now);
            sessions.insert(id, now + SESSION_TTL);
        }
        let mut res = ok(&json!({}));
        match HeaderValue::from_str(&cookie) {
            Ok(value) => {
                res.headers_mut().insert(SET_COOKIE, value);
                res
            }
            Err(err) => internal(&err),
        }
    }

    async fn servers(&self) -> HttpResponse {
        let mut cache = self.metrics.lock().await;
        if cache.as_ref().is_none_or(|(at, _)| at.elapsed() > METRICS_CACHE) {
            *cache = Some((Instant::now(), self.collect().await));
        }
        let metrics = cache.as_ref().map(|(_, m)| m);
        let get = |name: &str| metrics.and_then(|m| m.get(name));

        let hub_name = self.local.server_name.as_str();
        let mut servers = vec![json!({
            "name": hub_name, "hub": true, "online": true,
            "last_seen_secs": null, "metrics": get(hub_name),
        })];
        for a in self.hub.agents() {
            servers.push(json!({
                "name": a.name, "hub": false, "online": a.online,
                "last_seen_secs": a.last_seen.map(|d| d.as_secs()),
                "metrics": if a.online { get(&a.name) } else { None },
            }));
        }
        ok(&json!({ "servers": servers }))
    }

    async fn collect(&self) -> HashMap<String, ServerMetrics> {
        let mut tasks = JoinSet::new();
        let local = Arc::clone(&self.local);
        tasks.spawn(async move {
            (local.server_name.to_string(), local.execute(METRICS_JOB).await)
        });
        for a in self.hub.agents().into_iter().filter(|a| a.online) {
            let hub = Arc::clone(&self.hub);
            tasks.spawn(async move {
                let reply = hub.request(&a.name, METRICS_JOB, METRICS_TIMEOUT).await;
                (a.name, reply.unwrap_or_default())
            });
        }
        let mut out = HashMap::new();
        while let Some(res) = tasks.join_next().await {
            if let Ok((name, reply)) = res
                && let Ok(metrics) = serde_json::from_str(&reply)
            {
                out.insert(name, metrics);
            }
        }
        out
    }

    async fn view(&self, body: ViewBody) -> HttpResponse {
        let known = body.server == *self.local.server_name
            || self.hub.agents().iter().any(|a| a.name == body.server);
        if !known || !VIEWS.contains(&body.view.as_str()) {
            return bad_request();
        }
        let command = format!("/{}", body.view);
        let html = run_on(&self.hub, &self.local, &body.server, &command).await;
        ok(&json!({ "html": html }))
    }

    fn add(&self, body: &AddBody) -> HttpResponse {
        let name = body.name.trim();
        if validate_server_name("name", name).is_err() {
            return error(
                StatusCode::BAD_REQUEST,
                "Nama hanya boleh huruf, angka, titik, garis bawah, dan tanda hubung, dan bukan \"all\".",
            );
        }
        let Some(url) = self.public_url(&body.origin) else {
            return error(
                StatusCode::BAD_REQUEST,
                "Buka panel lewat IP Tailscale hub, bukan localhost, agar alamatnya bisa dipakai server lain.",
            );
        };
        let (token, code) = match (random_hex(), random_hex()) {
            (Ok(t), Ok(c)) => (t, c),
            (Err(err), _) | (_, Err(err)) => return internal(&err),
        };
        let script = match self.install_script(name, &url, &token, &code) {
            Ok(s) => s,
            Err(err) => return internal(&err),
        };
        if name.eq_ignore_ascii_case(&self.local.server_name) || self.hub.has_agent(name) {
            return error(StatusCode::CONFLICT, "Nama itu sudah dipakai.");
        }
        if let Err(err) = self
            .hub
            .add_agent(name, SecretString::new(token), &self.agents_file)
        {
            tracing::warn!(error = %err, path = %self.agents_file.display(), "failed to save agents_file");
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "agents_file tidak bisa ditulis. Letakkan di /var/lib/monitorlite/agents.json.",
            );
        }
        tracing::info!(agent = name, "agent added from web panel");
        let now = Instant::now();
        {
            let mut installs = lock(&self.installs);
            installs.retain(|_, i| i.expires > now && i.agent != name);
            installs.insert(
                code.clone(),
                Install {
                    agent: name.to_string(),
                    script,
                    expires: now + INSTALL_TTL,
                },
            );
        }
        ok(&json!({ "command": format!("curl -fsS {url}/install/{code} | sudo sh") }))
    }

    fn remove(&self, body: &RemoveBody) -> HttpResponse {
        if !self.hub.has_agent(&body.name) {
            return error(StatusCode::NOT_FOUND, "Server tidak ditemukan.");
        }
        if let Err(err) = self.hub.remove_agent(&body.name, &self.agents_file) {
            return internal(&err);
        }
        self.agent_connected(&body.name);
        tracing::info!(agent = %body.name, "agent removed from web panel");
        ok(&json!({}))
    }

    /// Alamat hub untuk agent: alamat yang dipakai browser bila layak, selain itu `listen`.
    fn public_url(&self, origin: &str) -> Option<String> {
        let loopback = ["http://127.", "http://[::1]", "https://127.", "https://localhost"];
        if let Ok(url) = validate_hub_url(origin)
            && !loopback.iter().any(|l| url.starts_with(l))
        {
            return Some(url);
        }
        let ip = self.listen.ip();
        (!ip.is_loopback() && !ip.is_unspecified()).then(|| format!("http://{}", self.listen))
    }

    fn install_script(
        &self,
        name: &str,
        url: &str,
        token: &str,
        code: &str,
    ) -> serde_json::Result<String> {
        let telegram = &self.local.config.telegram;
        let config = serde_json::to_string_pretty(&json!({
            "telegram": {
                "bot_token_file": "/etc/monitorlite/bot.token",
                "allowed_chat_ids": telegram.allowed_chat_ids,
                "allowed_user_ids": telegram.allowed_user_ids,
            },
            "monitor": { "server_name": name, "disk_mounts": ["/"] },
            "alerts": self.local.config.alerts,
            "cluster": {
                "mode": "agent",
                "hub_url": url,
                "token_file": "/etc/monitorlite/agent.token",
            },
        }))?;
        // Semua nilai sudah divalidasi ke karakter aman, jadi tidak bisa keluar dari kutip shell.
        Ok(include_str!("web/install.sh")
            .replace("@ARCH@", std::env::consts::ARCH)
            .replace("@URL@", url)
            .replace("@CODE@", code)
            .replace("@NAME@", name)
            .replace("@AGENT_TOKEN@", token)
            .replace("@BOT_TOKEN@", telegram.bot_token.expose_secret())
            .replace("@CONFIG@", &config)
            .replace(
                "@SERVICE@",
                include_str!("../deploy/monitorlite.service").trim_end(),
            ))
    }

    fn create_update(&self, origin: &str) -> HttpResponse {
        let Some(url) = self.public_url(origin) else {
            return error(
                StatusCode::BAD_REQUEST,
                "Buka panel lewat IP Tailscale hub, bukan localhost, agar alamatnya bisa dipakai server lain.",
            );
        };
        match self.add_update(&url) {
            Ok(code) => ok(&json!({ "command": format!("curl -fsS {url}/update/{code} | sudo sh") })),
            Err(err) => internal(&err),
        }
    }

    fn add_update(&self, url: &str) -> std::io::Result<String> {
        let code = random_hex()?;
        let script = include_str!("web/update.sh")
            .replace("@ARCH@", std::env::consts::ARCH)
            .replace("@URL@", url)
            .replace("@CODE@", &code);
        let now = Instant::now();
        let mut updates = lock(&self.updates);
        updates.retain(|_, (_, expires)| *expires > now);
        updates.insert(code.clone(), (script, now + UPDATE_TTL));
        Ok(code)
    }

    async fn update(&self, rest: &str) -> HttpResponse {
        let (code, file) = rest.split_once('/').unwrap_or((rest, ""));
        let script = lock(&self.updates)
            .get(code)
            .filter(|(_, expires)| *expires > Instant::now())
            .map(|(script, _)| script.clone());
        download(script, file).await
    }

    async fn install(&self, rest: &str) -> HttpResponse {
        let (code, file) = rest.split_once('/').unwrap_or((rest, ""));
        let script = lock(&self.installs)
            .get(code)
            .filter(|i| i.expires > Instant::now())
            .map(|i| i.script.clone());
        download(script, file).await
    }

    #[cfg(test)]
    pub fn test_update_code(&self, url: &str) -> std::io::Result<String> {
        self.add_update(url)
    }
}

/// `script` hanya ada bila kodenya masih berlaku.
async fn download(script: Option<String>, file: &str) -> HttpResponse {
    match (script, file) {
        (Some(script), "") => response(StatusCode::OK, "text/x-shellscript", script.into_bytes()),
        // Hub membagikan binary-nya sendiri, jadi versinya selalu sama.
        (Some(_), "monitorlite") => match tokio::fs::read("/proc/self/exe").await {
            Ok(bin) => response(StatusCode::OK, "application/octet-stream", bin),
            Err(err) => internal(&err),
        },
        _ => text_response(StatusCode::NOT_FOUND, "link expired or unknown"),
    }
}
