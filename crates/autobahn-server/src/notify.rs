//! Delivery of the notification outbox (AB-2530;
//! `service::notifications`): `--notify-command` and `--notify-url`,
//! either or both, run by [`drain`] from `serve`'s 60 s background loop.
//!
//! - The command is run with no shell: the program is executed directly,
//!   with no arguments, the payload as JSON on stdin, a
//!   [`DELIVERY_TIMEOUT`] limit and its stdout and stderr logged. Exit 0
//!   means sent.
//! - The URL gets a `POST` of the payload as `application/json`, with the
//!   same timeout. A 2xx status means sent.
//! - A row is sent once every configured channel has taken it; a channel
//!   that took it is not tried again when another fails and the row is
//!   retried.
//! - With neither configured, due rows are marked unsent (recorded and
//!   shown in the inbox only).

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncWriteExt;

use crate::error::Result;
use crate::service::Service;
use crate::service::notifications::{Notification, PayloadMode};

/// How long one command run or one POST may take.
pub const DELIVERY_TIMEOUT: Duration = Duration::from_secs(10);
/// Most rows delivered per drain, so a backlog of failing deliveries
/// cannot hold the background loop for long.
pub const DRAIN_BATCH: i64 = 20;
/// Most bytes of command output kept in a log line or an error.
const MAX_OUTPUT_BYTES: usize = 4_000;

pub const CHANNEL_COMMAND: &str = "command";
pub const CHANNEL_URL: &str = "url";

/// Where and how to deliver notifications. Built by `serve` from its flags.
#[derive(Debug, Clone, Default)]
pub struct NotifyConfig {
    /// `--notify-command`: a program, run without a shell.
    pub command: Option<PathBuf>,
    /// `--notify-url`: an http(s) URL to POST to.
    pub url: Option<String>,
    /// `--public-url`: the base for links, with no trailing slash.
    pub public_url: Option<String>,
    /// `--notify-payload`.
    pub payload: PayloadMode,
}

impl NotifyConfig {
    /// Whether any delivery channel is configured.
    pub fn enabled(&self) -> bool {
        self.command.is_some() || self.url.is_some()
    }

    fn channels(&self) -> Vec<&'static str> {
        let mut c = Vec::new();
        if self.command.is_some() {
            c.push(CHANNEL_COMMAND);
        }
        if self.url.is_some() {
            c.push(CHANNEL_URL);
        }
        c
    }
}

/// Check an http(s) URL given as `--notify-url` or `--public-url` and
/// return it with any trailing slash removed.
pub fn validate_url(what: &str, raw: &str) -> std::result::Result<String, String> {
    let raw = raw.trim();
    let url = reqwest::Url::parse(raw).map_err(|e| format!("{what} {raw:?}: {e}"))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(format!("{what} {raw:?} must be an http or https URL"));
    }
    Ok(raw.trim_end_matches('/').to_string())
}

/// What one [`drain`] did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DrainReport {
    pub sent: usize,
    /// Failed attempts that will be retried.
    pub retrying: usize,
    /// Rows that failed their last attempt.
    pub failed: usize,
    /// Rows marked unsent because no delivery is configured.
    pub unsent: u64,
}

/// Deliver every due notification, at most [`DRAIN_BATCH`]. Call it from
/// the background loop; tests call it with a manual clock.
pub async fn drain(svc: &Service, cfg: &NotifyConfig) -> Result<DrainReport> {
    let mut report = DrainReport::default();
    if !cfg.enabled() {
        report.unsent = svc.mark_due_notifications_unsent().await?;
        return Ok(report);
    }
    let http = reqwest::Client::builder()
        .timeout(DELIVERY_TIMEOUT)
        .build()
        .map_err(|e| crate::error::Error::Other(e.into()))?;
    for n in svc.due_notifications(DRAIN_BATCH).await? {
        let (delivered, error) = deliver(&http, cfg, &n).await;
        match svc
            .record_notification_attempt(&n.id, &delivered, error.as_deref())
            .await?
            .as_str()
        {
            "sent" => {
                tracing::info!(id = %n.id, kind = %n.kind, project = %n.project, "notification sent");
                report.sent += 1;
            }
            "failed" => {
                tracing::error!(id = %n.id, project = %n.project, error = ?error,
                    "notification failed after its last retry");
                report.failed += 1;
            }
            _ => {
                tracing::warn!(id = %n.id, project = %n.project, error = ?error,
                    "notification delivery failed; will retry");
                report.retrying += 1;
            }
        }
    }
    Ok(report)
}

/// Try every configured channel that has not taken `n` yet. Returns the
/// channels that have now taken it and, if any failed, the errors.
async fn deliver(
    http: &reqwest::Client,
    cfg: &NotifyConfig,
    n: &Notification,
) -> (Vec<String>, Option<String>) {
    let body = n.payload.render(cfg.public_url.as_deref(), cfg.payload);
    let body = serde_json::to_vec(&body).expect("payload serializes");
    let mut delivered = n.delivered.clone();
    let mut errors = Vec::new();
    for channel in cfg.channels() {
        if delivered.iter().any(|d| d == channel) {
            continue;
        }
        let r = match channel {
            CHANNEL_COMMAND => run_command(cfg.command.as_ref().expect("set"), &body, &n.id).await,
            _ => post(http, cfg.url.as_deref().expect("set"), &body).await,
        };
        match r {
            Ok(()) => delivered.push(channel.to_string()),
            Err(e) => errors.push(format!("{channel}: {e}")),
        }
    }
    let error = (!errors.is_empty()).then(|| errors.join("; "));
    (delivered, error)
}

fn clip(bytes: &[u8]) -> String {
    let s = String::from_utf8_lossy(bytes);
    let s = s.trim();
    if s.len() <= MAX_OUTPUT_BYTES {
        return s.to_string();
    }
    let mut end = MAX_OUTPUT_BYTES;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

/// Run `program` directly (no shell, no arguments) with `body` on stdin.
async fn run_command(
    program: &PathBuf,
    body: &[u8],
    id: &str,
) -> std::result::Result<(), String> {
    let mut child = tokio::process::Command::new(program)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("could not run {}: {e}", program.display()))?;
    let mut stdin = child.stdin.take().expect("stdin piped");
    let body = body.to_vec();
    let run = async move {
        // A command that does not read its stdin closes the pipe; that is
        // not a delivery failure by itself, so the write error is ignored
        // and the exit status decides.
        let _ = stdin.write_all(&body).await;
        drop(stdin);
        child.wait_with_output().await
    };
    let out = match tokio::time::timeout(DELIVERY_TIMEOUT, run).await {
        Err(_) => {
            return Err(format!(
                "{} timed out after {}s",
                program.display(),
                DELIVERY_TIMEOUT.as_secs()
            ));
        }
        Ok(Err(e)) => return Err(format!("{}: {e}", program.display())),
        Ok(Ok(out)) => out,
    };
    let stdout = clip(&out.stdout);
    let stderr = clip(&out.stderr);
    tracing::info!(id, status = %out.status, stdout = %stdout, stderr = %stderr,
        "notify command finished");
    if out.status.success() {
        Ok(())
    } else {
        let mut e = format!("{} exited with {}", program.display(), out.status);
        if !stderr.is_empty() {
            e.push_str(": ");
            e.push_str(&stderr);
        }
        Err(e)
    }
}

/// POST `body` as JSON; a 2xx status is success.
async fn post(http: &reqwest::Client, url: &str, body: &[u8]) -> std::result::Result<(), String> {
    let resp = http
        .post(url)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body.to_vec())
        .send()
        .await
        .map_err(|e| format!("POST {url}: {e}"))?;
    let status = resp.status();
    if status.is_success() {
        Ok(())
    } else {
        let text = resp.text().await.unwrap_or_default();
        Err(format!("POST {url}: {status} {}", clip(text.as_bytes())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_are_checked_and_trimmed() {
        assert_eq!(
            validate_url("u", "https://ab.example/").unwrap(),
            "https://ab.example"
        );
        assert_eq!(
            validate_url("u", "http://127.0.0.1:9/hook").unwrap(),
            "http://127.0.0.1:9/hook"
        );
        assert!(validate_url("u", "ftp://x").is_err());
        assert!(validate_url("u", "not a url").is_err());
    }

    #[test]
    fn channels_follow_the_config() {
        let mut c = NotifyConfig::default();
        assert!(!c.enabled());
        c.url = Some("http://x".into());
        assert_eq!(c.channels(), [CHANNEL_URL]);
        c.command = Some("/bin/true".into());
        assert_eq!(c.channels(), [CHANNEL_COMMAND, CHANNEL_URL]);
    }
}
