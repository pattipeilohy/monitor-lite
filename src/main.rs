mod cluster;
mod commands;
mod config;
mod metrics;
mod monitor;
mod security;
mod telegram;
mod usage;
mod web;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::Parser;
use tokio::sync::{RwLock, watch};

use crate::security::SecurityWatch;
use crate::cluster::{Hub, Local};
use crate::commands::{Command, format_snapshot_html, format_snapshot_plain};
use crate::config::{ClusterMode, Config, validate_server_name};
use crate::monitor::{AlertEngine, AlertStateSnapshot, format_alert_event_html};
use crate::telegram::{TelegramClient, escape_html};

#[derive(Debug, Parser)]
#[command(
    name = "monitorlite",
    version,
    about = "Secure, lightweight Rust server monitor with Telegram alerts and commands"
)]
struct Cli {
    /// Path to JSON configuration file.
    #[arg(short, long, env = "MONITORLITE_CONFIG", default_value = "config.json")]
    config: PathBuf,

    /// Validate configuration and exit without connecting to Telegram.
    #[arg(long)]
    check_config: bool,

    /// Print a single server metrics snapshot locally and exit.
    #[arg(long)]
    snapshot: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_target(false)
        .init();

    let cli = Cli::parse();

    if cli.snapshot {
        let server_name = metrics::read_hostname(None);
        let mounts = vec!["/".to_string()];
        let snap = metrics::collect_snapshot(&server_name, &mounts, Duration::from_millis(250)).await?;
        println!("{}", format_snapshot_plain(&snap));
        return Ok(());
    }

    let config = Arc::new(Config::load(&cli.config)?);
    let server_name = Arc::new(metrics::read_hostname(config.monitor.server_name.as_deref()));

    let mode = match &config.cluster {
        ClusterMode::Standalone => "standalone".to_string(),
        ClusterMode::Hub {
            listen,
            agents,
            web_password,
            ..
        } => {
            validate_server_name("monitor.server_name", &server_name)?;
            if agents.keys().any(|n| n.eq_ignore_ascii_case(&server_name)) {
                bail!("agents_file must not contain the hub's own name {server_name:?}");
            }
            let web = if web_password.is_some() { "on" } else { "off" };
            format!("hub {listen}, agents={}, web={web}", agents.len())
        }
        ClusterMode::Agent { hub_url, .. } => {
            validate_server_name("monitor.server_name", &server_name)?;
            format!("agent of {hub_url}")
        }
    };

    if cli.check_config {
        println!(
            "OK: config valid (server={server_name}, mode={mode}, allowed_chats={}, check_interval={}s)",
            config.telegram.allowed_chat_ids.len(),
            config.monitor.check_interval_secs
        );
        return Ok(());
    }

    let client = TelegramClient::new(
        config.telegram.bot_token.clone(),
        config.telegram.http_timeout_secs,
    );
    let alert_states: Arc<RwLock<Vec<AlertStateSnapshot>>> = Arc::new(RwLock::new(Vec::new()));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let local = Arc::new(Local {
        config: Arc::clone(&config),
        server_name: Arc::clone(&server_name),
        alert_states: Arc::clone(&alert_states),
    });
    // Bind sebelum mengirim notifikasi agar port yang gagal dibuka langsung fatal.
    let hub = match &config.cluster {
        ClusterMode::Hub {
            listen,
            agents,
            agents_file,
            web_password,
        } => {
            let listener = tokio::net::TcpListener::bind(listen)
                .await
                .with_context(|| format!("hub failed to listen on {listen}"))?;
            let hub = Arc::new(Hub::new(agents));
            let web = web_password.as_ref().map(|password| {
                Arc::new(web::Web::new(
                    password.clone(),
                    agents_file.clone(),
                    *listen,
                    Arc::clone(&local),
                    Arc::clone(&hub),
                ))
            });
            tokio::spawn(cluster::serve(
                listener,
                Arc::clone(&hub),
                web,
                shutdown_rx.clone(),
            ));
            Some(hub)
        }
        _ => None,
    };

    tracing::info!(
        server = %server_name,
        %mode,
        allowed_chats = config.telegram.allowed_chat_ids.len(),
        check_interval_secs = config.monitor.check_interval_secs,
        "monitorlite starting"
    );

    if config.telegram.notify_on_startup {
        let msg = format!(
            "🟢 <b>{} — MonitorLite aktif</b>\nKirim /help untuk daftar command.",
            escape_html(&server_name)
        );
        client
            .broadcast_html(config.telegram.allowed_chat_ids.iter().copied(), &msg)
            .await;
    }

    let monitor_handle = tokio::spawn(run_monitor_loop(
        Arc::clone(&config),
        Arc::clone(&server_name),
        client.clone(),
        Arc::clone(&alert_states),
        shutdown_rx.clone(),
    ));

    let bot_handle = match &config.cluster {
        // Agent tidak memanggil getUpdates: Telegram hanya mengizinkan satu per bot.
        ClusterMode::Agent { hub_url, token } => tokio::spawn(cluster::run_agent(
            hub_url.clone(),
            token.clone(),
            local,
            shutdown_rx,
        )),
        _ => tokio::spawn(run_telegram_loop(local, hub, client.clone(), shutdown_rx)),
    };

    wait_for_shutdown_signal().await;
    tracing::info!("shutdown signal received, stopping monitorlite");
    let _ = shutdown_tx.send(true);

    let _ = tokio::join!(monitor_handle, bot_handle);

    if config.telegram.notify_on_shutdown {
        let msg = format!("🔴 <b>{} — MonitorLite berhenti</b>", escape_html(&server_name));
        client
            .broadcast_html(config.telegram.allowed_chat_ids.iter().copied(), &msg)
            .await;
    }

    Ok(())
}

async fn run_monitor_loop(
    config: Arc<Config>,
    server_name: Arc<String>,
    client: TelegramClient,
    alert_states: Arc<RwLock<Vec<AlertStateSnapshot>>>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut engine = AlertEngine::new();
    let mut security = SecurityWatch::new();
    let mut prev_cpu = metrics::read_cpu_times().ok();
    let interval = Duration::from_secs(config.monitor.check_interval_secs);
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let report_interval = (config.monitor.report_interval_secs > 0)
        .then(|| Duration::from_secs(config.monitor.report_interval_secs));
    let mut last_report = Instant::now();

    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => break,
            _ = ticker.tick() => {
                let cpu_percent = match (prev_cpu, metrics::read_cpu_times()) {
                    (Some(prev), Ok(curr)) => {
                        prev_cpu = Some(curr);
                        curr.usage_percent_since(prev)
                    }
                    (None, Ok(curr)) => {
                        prev_cpu = Some(curr);
                        continue;
                    }
                    (_, Err(err)) => {
                        tracing::warn!(error = %err, "failed to read /proc/stat");
                        continue;
                    }
                };

                let snap = match metrics::collect_snapshot_with_cpu(
                    &server_name,
                    &config.monitor.disk_mounts,
                    cpu_percent,
                ) {
                    Ok(s) => s,
                    Err(err) => {
                        tracing::warn!(error = %err, "failed to collect metrics snapshot");
                        continue;
                    }
                };

                let events = engine.evaluate(&snap, &config.alerts, Instant::now());
                {
                    let mut guard = alert_states.write().await;
                    *guard = engine.snapshots();
                }

                for event in events {
                    let msg = format_alert_event_html(&server_name, &event);
                    client
                        .broadcast_html(config.telegram.allowed_chat_ids.iter().copied(), &msg)
                        .await;
                }

                if let Some(msg) = security.check(&server_name).await {
                    client
                        .broadcast_html(config.telegram.allowed_chat_ids.iter().copied(), &msg)
                        .await;
                }

                if let Some(rep_every) = report_interval
                    && last_report.elapsed() >= rep_every
                {
                    last_report = Instant::now();
                    let msg = format_snapshot_html(&snap);
                    client
                        .broadcast_html(config.telegram.allowed_chat_ids.iter().copied(), &msg)
                        .await;
                }
            }
        }
    }
}

async fn run_telegram_loop(
    local: Arc<Local>,
    hub: Option<Arc<Hub>>,
    client: TelegramClient,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let config = &local.config;
    let mut offset: Option<i64> = None;

    if config.telegram.skip_pending_on_start {
        match client.get_updates(Some(-1), 1).await {
            Ok(updates) => {
                if let Some(last) = updates.last() {
                    offset = Some(last.update_id + 1);
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, "failed to flush pending Telegram updates on start");
            }
        }
    }

    let mut backoff_secs = 2u64;
    let mut last_unauth_warn: Option<Instant> = None;

    loop {
        if *shutdown_rx.borrow() {
            break;
        }

        let updates = tokio::select! {
            _ = shutdown_rx.changed() => break,
            res = client.get_updates(offset, config.telegram.poll_timeout_secs) => res,
        };

        let updates = match updates {
            Ok(u) => {
                backoff_secs = 2;
                u
            }
            Err(err) => {
                tracing::warn!(error = %err, retry_in_secs = backoff_secs, "Telegram polling failed");
                tokio::select! {
                    _ = shutdown_rx.changed() => break,
                    _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
                }
                backoff_secs = (backoff_secs * 2).min(60);
                continue;
            }
        };

        for update in updates {
            offset = Some(update.update_id.saturating_add(1));
            let Some(msg) = update.message else {
                continue;
            };
            let chat_id = msg.chat.id;
            let user_id = msg.from.as_ref().map(|u| u.id);

            if !config.is_authorized(chat_id, user_id) {
                let should_log = last_unauth_warn
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(30));
                if should_log {
                    last_unauth_warn = Some(Instant::now());
                    tracing::warn!(chat_id, ?user_id, "ignored message from unauthorized sender");
                }
                continue;
            }

            let Some(text) = msg.text.as_deref() else {
                continue;
            };
            if let Some(hub) = &hub {
                // Agent yang lambat tidak boleh menahan command berikutnya.
                let (hub, local, client) = (Arc::clone(hub), Arc::clone(&local), client.clone());
                let text = text.to_string();
                tokio::spawn(async move {
                    for reply in cluster::answer(&hub, &local, &text).await {
                        if let Err(err) = client.send_html(chat_id, &reply).await {
                            tracing::warn!(chat_id, error = %err, "failed to reply to command");
                        }
                    }
                });
                continue;
            }

            let Some(cmd) = Command::parse(text) else {
                continue;
            };
            let reply = local.run(cmd).await;
            if let Err(err) = client.send_html(chat_id, &reply).await {
                tracing::warn!(chat_id, error = %err, "failed to reply to command");
            }
        }
    }
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sigterm) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = sigterm.recv() => {}
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, "failed to register SIGTERM handler; listening for Ctrl+C only");
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
