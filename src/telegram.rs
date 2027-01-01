use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::config::SecretString;

const TELEGRAM_API_BASE: &str = "https://api.telegram.org";
pub const MAX_TELEGRAM_MESSAGE_LEN: usize = 4096;

#[derive(Debug, Error)]
pub enum TelegramError {
    #[error("failed to start curl transport: {0}")]
    Spawn(std::io::Error),
    #[error("failed to write request config to curl stdin: {0}")]
    Stdin(std::io::Error),
    #[error("curl transport timed out after {0:?}")]
    Timeout(Duration),
    #[error("curl transport failed: {0}")]
    Transport(String),
    #[error("failed to serialize JSON payload: {0}")]
    Serialize(#[from] serde_json::Error),
    #[error("invalid Telegram API response JSON: {0}")]
    InvalidJson(String),
    #[error("Telegram API returned error (code {code:?}): {description}")]
    Api {
        code: Option<i64>,
        description: String,
    },
}

#[derive(Debug, Deserialize)]
struct ApiResponse<T> {
    ok: bool,
    result: Option<T>,
    error_code: Option<i64>,
    description: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Update {
    pub update_id: i64,
    pub message: Option<Message>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Message {
    pub chat: Chat,
    pub from: Option<User>,
    pub text: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Chat {
    pub id: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct User {
    pub id: i64,
}

#[derive(Debug, Serialize)]
struct GetUpdatesRequest {
    offset: Option<i64>,
    timeout: u64,
    allowed_updates: [&'static str; 1],
}

#[derive(Debug, Serialize)]
struct SendMessageRequest<'a> {
    chat_id: i64,
    text: &'a str,
    parse_mode: &'static str,
    disable_web_page_preview: bool,
}

#[derive(Debug, Clone)]
pub struct TelegramClient {
    token: SecretString,
    http_timeout_secs: u64,
}

impl TelegramClient {
    pub fn new(token: SecretString, http_timeout_secs: u64) -> Self {
        Self {
            token,
            http_timeout_secs,
        }
    }

    pub async fn get_updates(
        &self,
        offset: Option<i64>,
        poll_timeout_secs: u64,
    ) -> Result<Vec<Update>, TelegramError> {
        let req = GetUpdatesRequest {
            offset,
            timeout: poll_timeout_secs,
            allowed_updates: ["message"],
        };
        let timeout = Duration::from_secs(self.http_timeout_secs.max(poll_timeout_secs + 5));
        self.post_json("getUpdates", &req, timeout).await
    }

    pub async fn send_html(&self, chat_id: i64, text: &str) -> Result<(), TelegramError> {
        let truncated = truncate_for_telegram(text);
        let req = SendMessageRequest {
            chat_id,
            text: &truncated,
            parse_mode: "HTML",
            disable_web_page_preview: true,
        };
        let timeout = Duration::from_secs(self.http_timeout_secs.min(30));
        let _: serde_json::Value = self.post_json("sendMessage", &req, timeout).await?;
        Ok(())
    }

    pub async fn broadcast_html(&self, chat_ids: impl IntoIterator<Item = i64>, text: &str) {
        for chat_id in chat_ids {
            if let Err(err) = self.send_html(chat_id, text).await {
                tracing::warn!(chat_id, error = %err, "failed to send Telegram message");
            }
        }
    }

    /// Sends a JSON POST request using `curl --config -` so neither the bot
    /// token nor the request body ever appears in process argv (`/proc/<pid>/cmdline`).
    /// Strictly enforces HTTPS with TLS 1.2+ and certificate verification.
    async fn post_json<Req: Serialize, Resp: for<'de> Deserialize<'de>>(
        &self,
        method: &str,
        payload: &Req,
        timeout: Duration,
    ) -> Result<Resp, TelegramError> {
        let url = format!(
            "{TELEGRAM_API_BASE}/bot{}/{}",
            self.token.expose_secret(),
            method
        );
        let body = serde_json::to_string(payload)?;
        let (_, stdout) = curl_post(&url, &body, None, timeout)
            .await
            .map_err(|err| match err {
                TelegramError::Transport(msg) => TelegramError::Transport(self.redact(&msg)),
                other => other,
            })?;

        let parsed: ApiResponse<Resp> = serde_json::from_str(&stdout).map_err(|e| {
            TelegramError::InvalidJson(self.redact(&e.to_string()))
        })?;

        if !parsed.ok {
            return Err(TelegramError::Api {
                code: parsed.error_code,
                description: self.redact(
                    parsed
                        .description
                        .as_deref()
                        .unwrap_or("unknown Telegram API error"),
                ),
            });
        }

        parsed
            .result
            .ok_or_else(|| TelegramError::InvalidJson("missing 'result' field".to_string()))
    }

    fn redact(&self, input: &str) -> String {
        let token = self.token.expose_secret();
        if token.is_empty() {
            input.to_string()
        } else {
            input.replace(token, "[REDACTED]")
        }
    }
}

/// POST JSON lewat `curl --config -`; URL, body, dan token hanya melewati stdin.
/// Protokol dikunci sesuai skema URL dan redirect tidak diikuti.
/// Mengembalikan status HTTP dan isi respons.
pub async fn curl_post(
    url: &str,
    body: &str,
    bearer: Option<&SecretString>,
    timeout: Duration,
) -> Result<(u16, String), TelegramError> {
    let config_stdin = build_curl_config(url, body, bearer, timeout.as_secs());
    let proto = if url.starts_with("http://") {
        "=http"
    } else {
        "=https"
    };

    let mut child = Command::new("curl")
        .args([
            "-q",
            "--silent",
            "--show-error",
            "--no-buffer",
            "--proto",
            proto,
            "--tlsv1.2",
            "--config",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(TelegramError::Spawn)?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(config_stdin.as_bytes())
            .await
            .map_err(TelegramError::Stdin)?;
        stdin.shutdown().await.map_err(TelegramError::Stdin)?;
    }

    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| TelegramError::Timeout(timeout))?
        .map_err(|e| TelegramError::Transport(e.to_string()))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(TelegramError::Transport(if stderr.trim().is_empty() {
            format!("exit status {}", output.status)
        } else {
            stderr.trim().to_string()
        }));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .rsplit_once('\n')
        .and_then(|(text, code)| Some((code.trim().parse().ok()?, text.to_string())))
        .ok_or_else(|| TelegramError::Transport("missing HTTP status from curl".to_string()))
}

/// Builds a safe curl config block passed over stdin.
/// Escapes `\`, `"`, `\n`, and `\r` per curl's config parser rules.
fn build_curl_config(
    url: &str,
    json_body: &str,
    bearer: Option<&SecretString>,
    max_time_secs: u64,
) -> String {
    let auth = bearer.map_or_else(String::new, |token| {
        format!(
            "header = \"Authorization: Bearer {}\"\n",
            escape_curl_config_value(token.expose_secret())
        )
    });
    let escaped_url = escape_curl_config_value(url);
    let escaped_body = escape_curl_config_value(json_body);
    format!(
        "url = \"{escaped_url}\"\n\
         request = \"POST\"\n\
         header = \"Content-Type: application/json\"\n\
         {auth}\
         write-out = \"\\n%{{http_code}}\"\n\
         max-time = {max_time_secs}\n\
         connect-timeout = 10\n\
         data-raw = \"{escaped_body}\"\n"
    )
}

fn escape_curl_config_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out
}

/// Escapes dynamic text for Telegram `parse_mode = "HTML"`.
pub fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            other => out.push(other),
        }
    }
    out
}

fn truncate_for_telegram(text: &str) -> String {
    if text.chars().count() <= MAX_TELEGRAM_MESSAGE_LEN {
        return text.to_string();
    }
    let suffix = "\n…(truncated)";
    let keep = MAX_TELEGRAM_MESSAGE_LEN.saturating_sub(suffix.chars().count());
    let mut out: String = text.chars().take(keep).collect();
    // Tag HTML selalu dibuka dan ditutup di baris yang sama; memotong di tengah
    // tag membuat Telegram menolak seluruh pesan.
    if let Some(end) = out.rfind('\n') {
        out.truncate(end);
    }
    out.push_str(suffix);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_html_properly() {
        assert_eq!(
            escape_html("<script>alert(\"a&b\")</script>"),
            "&lt;script&gt;alert(&quot;a&amp;b&quot;)&lt;/script&gt;"
        );
    }

    #[test]
    fn escapes_curl_config_special_chars() {
        let escaped = escape_curl_config_value("a\"b\\c\nd\re\tf");
        assert_eq!(escaped, "a\\\"b\\\\c\\nd\\re\\tf");
    }

    #[test]
    fn redacts_token_from_errors() {
        let token = "123456:AAH_super_secret_token_99999";
        let client = TelegramClient::new(SecretString::new(token.to_string()), 30);
        let msg = format!("error fetching https://api.telegram.org/bot{token}/getUpdates");
        assert!(!client.redact(&msg).contains(token));
        assert!(client.redact(&msg).contains("[REDACTED]"));
    }

    #[test]
    fn truncates_oversized_messages() {
        let big = "x".repeat(5000);
        let truncated = truncate_for_telegram(&big);
        assert!(truncated.chars().count() <= MAX_TELEGRAM_MESSAGE_LEN);
        assert!(truncated.ends_with("(truncated)"));

        let lines = "<code>x</code>\n".repeat(1000);
        let truncated = truncate_for_telegram(&lines);
        assert_eq!(
            truncated.matches("<code>").count(),
            truncated.matches("</code>").count()
        );
    }
}
