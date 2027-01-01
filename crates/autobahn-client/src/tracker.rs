//! Connection to autobahn-server's MCP endpoint and HTTP API, authenticated
//! as one actor. The connection is made on first use and remade after a try
//! that gets no response. A call that gets no response, or that the server
//! answers as not applied because its database was busy, is retried with
//! exponential backoff until its budget runs out (docs/design.md, "Retrying
//! server calls"), so a server restart or a reboot of its host does not fail
//! the call; a refusal is never retried.

use anyhow::{Context, Result, anyhow};
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, CallToolResult, ClientConfig};
use rmcp::service::{ClientInitializeError, RunningService, ServiceError};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransportConfig, StreamableHttpError,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::Instant;

type Peer = RunningService<rmcp::RoleClient, ClientConfig>;

/// Total time allowed for one HTTP API request, upload included. A job stays
/// running through each try of its attempt upload, so this bounds each try.
const POST_TIMEOUT: Duration = Duration::from_secs(120);
/// How long a connection attempt may take before it counts as not sent.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// An HTTP API request the server answered with a non-success status. Kept as a typed
/// error so a caller can tell a refusal that a retry will not change (a
/// 4xx) from one that it may.
#[derive(Debug)]
pub struct PostRejected {
    pub status: reqwest::StatusCode,
    /// The response had a `Retry-After` header.
    pub retry_after: bool,
    message: String,
}

impl std::fmt::Display for PostRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PostRejected {}

impl PostRejected {
    /// A rejection with `status` and no `Retry-After`, for tests.
    #[cfg(test)]
    pub(crate) fn for_test(status: u16) -> Self {
        PostRejected {
            status: reqwest::StatusCode::from_u16(status).unwrap(),
            retry_after: false,
            message: format!("HTTP {status}"),
        }
    }

    /// Whether sending the same request again cannot succeed: a client
    /// error other than a timeout, a rate limit or a 401 (a rotated or stale
    /// token, which an operator can fix).
    pub fn is_permanent(&self) -> bool {
        self.status.is_client_error()
            && self.status != reqwest::StatusCode::REQUEST_TIMEOUT
            && self.status != reqwest::StatusCode::TOO_MANY_REQUESTS
            && self.status != reqwest::StatusCode::UNAUTHORIZED
    }
}

/// A tool call the server answered with an error: a refusal, as opposed to
/// a call that got no response.
#[derive(Debug)]
pub struct ToolError(pub String);

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ToolError {}

/// Whether `e` is a server's answer (a [`ToolError`]) rather than a call
/// that got no response.
pub fn is_refusal(e: &anyhow::Error) -> bool {
    e.downcast_ref::<ToolError>().is_some()
}

/// Whether the server answered the call with an error of any kind: a
/// [`ToolError`], or a JSON-RPC or HTTP error such as an older server's
/// "tool not found". The call then changed nothing.
pub fn is_answered(e: &anyhow::Error) -> bool {
    classify(e) == Failure::Refused
}

/// Whether the server refused the call's token: a 401, for a token that
/// expired, was revoked or was never valid. Nothing was applied.
pub fn is_unauthorized(e: &anyhow::Error) -> bool {
    e.chain().any(unauthorized_one)
}

/// [`is_unauthorized`] for one error of a chain, following the inner errors
/// rmcp keeps in fields that `source()` does not return, as [`classify_one`]
/// does.
fn unauthorized_one(cause: &(dyn std::error::Error + 'static)) -> bool {
    const CODE: reqwest::StatusCode = reqwest::StatusCode::UNAUTHORIZED;
    if let Some(r) = cause.downcast_ref::<PostRejected>() {
        return r.status == CODE;
    }
    if let Some(ServiceError::TransportSend(e)) = cause.downcast_ref::<ServiceError>() {
        return unauthorized_one(e.error.as_ref());
    }
    if let Some(ClientInitializeError::TransportError { error, .. }) =
        cause.downcast_ref::<ClientInitializeError>()
    {
        return unauthorized_one(error.error.as_ref());
    }
    if let Some(e) = cause.downcast_ref::<rmcp::transport::DynamicTransportError>() {
        return unauthorized_one(e.error.as_ref());
    }
    match cause.downcast_ref::<StreamableHttpError<reqwest::Error>>() {
        Some(StreamableHttpError::AuthRequired(_)) => true,
        Some(StreamableHttpError::HttpStatus(s)) => s.status == CODE.as_u16(),
        Some(StreamableHttpError::UnexpectedServerResponse(m)) => m.starts_with("HTTP 401"),
        Some(StreamableHttpError::Client(e)) => e.status() == Some(CODE),
        _ => false,
    }
}

/// Whether the server answered that what the call named does not exist.
pub fn is_not_found(e: &anyhow::Error) -> bool {
    e.downcast_ref::<ToolError>()
        .is_some_and(|t| t.0.contains(": not found: "))
}

/// Whether the server answered that the call conflicts with the state of
/// what it names, such as an ask on a closed task.
pub fn is_conflict(e: &anyhow::Error) -> bool {
    e.downcast_ref::<ToolError>()
        .is_some_and(|t| t.0.contains(": conflict: "))
}

/// How long a call that gets no response is retried, and how far apart.
/// The wait before try `n + 1` is `first_delay * 2^(n-1)`, capped at
/// `max_delay`, with jitter: a random point in its upper half. Tries stop
/// once `budget` has passed since the first one; the last wait is cut short
/// so that one try lands at the end of the budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    pub first_delay: Duration,
    pub max_delay: Duration,
    pub budget: Duration,
}

impl RetryPolicy {
    /// For calls a session is waiting on: MCP tool calls such as pickup,
    /// checkpoint and dispatch.
    pub const INTERACTIVE: Self = Self {
        first_delay: Duration::from_secs(1),
        max_delay: Duration::from_secs(30),
        budget: Duration::from_secs(60),
    };
    /// For a job's supervisor and background uploads: long enough for a
    /// host reboot.
    pub const SUPERVISOR: Self = Self {
        first_delay: Duration::from_secs(1),
        max_delay: Duration::from_secs(30),
        budget: Duration::from_secs(15 * 60),
    };

    pub fn with_budget(self, budget: Duration) -> Self {
        Self { budget, ..self }
    }

    /// The wait before the try after `tries` failed ones, before jitter
    /// and before it is cut to the budget left.
    fn backoff(&self, tries: u32) -> Duration {
        let factor = 1u32
            .checked_shl(tries.saturating_sub(1).min(20))
            .unwrap_or(u32::MAX);
        self.first_delay.saturating_mul(factor).min(self.max_delay)
    }
}

/// A random point in the upper half of `d`.
fn jitter(d: Duration) -> Duration {
    use std::hash::{BuildHasher, Hasher};
    let r = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    let half = d / 2;
    let nanos = half.as_nanos() as u64;
    half + Duration::from_nanos(if nanos == 0 { 0 } else { r % (nanos + 1) })
}

/// A call that was not answered with a result for its whole retry budget.
/// Each try failed without an answer from the server (connection refused, a
/// connect timeout, a DNS failure, a 502, 503 or 504, or a transport error)
/// or with the server's not-applied answer for a busy database (a 503 with
/// `Retry-After`, or a tool error starting
/// [`autobahn_types::BUSY_NOT_APPLIED`]).
#[derive(Debug)]
pub struct Unreachable {
    pub url: String,
    pub elapsed: Duration,
    pub tries: u32,
    /// Whether any try may have been applied (a try that got neither a
    /// connect failure nor a busy answer). Only a call that is safe to repeat
    /// is retried after such a try, so for any other call this is false.
    pub may_have_applied: bool,
    last: String,
}

impl std::fmt::Display for Unreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "autobahn at {} unreachable for {} ({} tries): {}",
            self.url,
            seconds(self.elapsed),
            self.tries,
            self.last
        )
    }
}

impl std::error::Error for Unreachable {}

/// `60 s`, or `1.5 s` under ten seconds.
fn seconds(d: Duration) -> String {
    if d >= Duration::from_secs(10) {
        format!("{} s", d.as_secs())
    } else {
        format!("{:.1} s", d.as_secs_f64())
    }
}

/// Whether `e` is a call that ran out of retry budget without an answer, or
/// with only not-applied answers ([`Unreachable`]).
pub fn is_unreachable(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Unreachable>().is_some()
}

/// What a failed try says about the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failure {
    /// The request was not applied: it did not leave this machine (the
    /// connection was refused or timed out, or the name did not resolve), or
    /// the server answered 503 with `Retry-After` or a tool error starting
    /// [`autobahn_types::BUSY_NOT_APPLIED`]. Always safe to repeat.
    NotSent,
    /// The request may have reached the server and been applied: a
    /// timeout after connecting, a lost connection, a 502, a 503 without
    /// `Retry-After`, or a 504.
    Unknown,
    /// The server answered: a [`ToolError`] other than a busy one, a 4xx, a
    /// 500 or a JSON-RPC error. Never retried.
    Refused,
}

/// Whether a call may be sent again after a try whose request may have
/// been applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Repeat {
    /// A repeat changes nothing a reader relies on.
    Safe,
    /// Only a try that was never sent is repeated.
    UnsentOnly,
}

/// Which tools are safe to send twice (docs/design.md, "Retrying server
/// calls"). Reads are. `log_progress` adds a second progress note and moves
/// the expiry to `MAX(lease_expires_at, now + 30 min)`, never earlier than
/// the first call left it. `write_handoff` stores a second handoff
/// with the same body and code, so the latest handoff a reader takes is the
/// same. `create_group`, `abandon_group` and `add_group_jobs` (by its
/// `request`) answer a repeat without writing anything. A repeated
/// `mint_job_token` replaces the supervisor token the first one made, and a
/// repeated `revoke_job_token` finds nothing left. Everything else,
/// `release_task` and `claim_task` among them, is repeated only when its
/// request was never sent.
fn repeat_for_tool(tool: &str) -> Repeat {
    match tool {
        "whoami" | "get_task" | "list_handoffs" | "list_attempts" | "search_tasks"
        | "project_brief" | "list_projects" | "list_workstreams" | "list_docs" | "read_doc"
        | "search_knowledge" | "get_memory" | "attention" | "catch_up" | "list_groups"
        | "get_group" | "log_progress" | "write_handoff" | "create_group" | "abandon_group"
        | "add_group_jobs" | "mint_job_token" | "revoke_job_token" => Repeat::Safe,
        _ => Repeat::UnsentOnly,
    }
}

/// Which HTTP API paths are safe to send twice. An attempt carries an
/// idempotency key, and the server returns the stored attempt for a key it
/// has seen. A journal sync names the commit it makes the stored journal equal
/// to, and changes nothing when that is already the stored one.
fn repeat_for_path(path: &str) -> Repeat {
    match path {
        "/api/attempts" => Repeat::Safe,
        p if p.starts_with("/api/projects/") && p.ends_with("/journal") => Repeat::Safe,
        _ => Repeat::UnsentOnly,
    }
}

/// Classify an HTTP error status. A 503 with `Retry-After` (the server sends
/// `autobahn_types::BUSY_RETRY_AFTER_SECS`) is its answer to SQLITE_BUSY,
/// which did not write, so it counts as not sent. Any other 502, 503 or 504
/// may come from an intermediary after the server applied the request.
fn status_failure(status: u16, retry_after: bool) -> Failure {
    match status {
        503 if retry_after => Failure::NotSent,
        502..=504 => Failure::Unknown,
        _ => Failure::Refused,
    }
}

fn reqwest_failure(e: &reqwest::Error) -> Failure {
    if e.is_connect() {
        Failure::NotSent
    } else if let Some(s) = e.status() {
        status_failure(s.as_u16(), false)
    } else {
        Failure::Unknown
    }
}

/// Classify a failed try by the first error in its chain that says.
fn classify(e: &anyhow::Error) -> Failure {
    e.chain().find_map(classify_one).unwrap_or(Failure::Unknown)
}

/// What `cause` says about the request, or `None` to look further down the
/// chain. rmcp keeps some inner errors in fields that `source()` does not
/// return, so those are followed here.
fn classify_one(cause: &(dyn std::error::Error + 'static)) -> Option<Failure> {
    type HttpError = StreamableHttpError<reqwest::Error>;
    if cause.downcast_ref::<ToolError>().is_some() {
        return Some(Failure::Refused);
    }
    if let Some(r) = cause.downcast_ref::<PostRejected>() {
        return Some(status_failure(r.status.as_u16(), r.retry_after));
    }
    if let Some(se) = cause.downcast_ref::<ServiceError>() {
        return match se {
            ServiceError::McpError(_) => Some(Failure::Refused),
            ServiceError::TransportSend(_) => None,
            _ => Some(Failure::Unknown),
        };
    }
    if let Some(ie) = cause.downcast_ref::<ClientInitializeError>() {
        return match ie {
            ClientInitializeError::JsonRpcError(_) => Some(Failure::Refused),
            ClientInitializeError::TransportError { error, .. } => {
                classify_one(error.error.as_ref())
            }
            _ => None,
        };
    }
    if let Some(he) = cause.downcast_ref::<HttpError>() {
        return match he {
            StreamableHttpError::AuthRequired(_) | StreamableHttpError::InsufficientScope(_) => {
                Some(Failure::Refused)
            }
            StreamableHttpError::HttpStatus(s) => {
                Some(status_failure(s.status, s.retry_after.is_some()))
            }
            // An HTTP error without a challenge, e.g. "HTTP 401 Unauthorized: ...".
            StreamableHttpError::UnexpectedServerResponse(m) => m
                .strip_prefix("HTTP ")
                .and_then(|r| r.get(..3))
                .and_then(|c| c.parse::<u16>().ok())
                .map(|c| status_failure(c, false)),
            StreamableHttpError::SessionExpired => Some(Failure::NotSent),
            StreamableHttpError::Client(re) => Some(reqwest_failure(re)),
            StreamableHttpError::Io(io) => Some(io_failure(io)),
            _ => None,
        };
    }
    if let Some(de) = cause.downcast_ref::<rmcp::transport::DynamicTransportError>() {
        return classify_one(de.error.as_ref());
    }
    if let Some(re) = cause.downcast_ref::<reqwest::Error>() {
        return Some(reqwest_failure(re));
    }
    if let Some(io) = cause.downcast_ref::<std::io::Error>() {
        return Some(io_failure(io));
    }
    None
}

fn io_failure(e: &std::io::Error) -> Failure {
    match e.kind() {
        std::io::ErrorKind::ConnectionRefused => Failure::NotSent,
        _ => Failure::Unknown,
    }
}

/// How long each step of a tool call's try (connecting, then the call) may
/// take: the budget left, at least 30 s and at most 120 s. So a tool call can
/// end up to 120 s after its budget, plus any wait for another try on the
/// same connection, which holds `peer` for its whole length.
fn try_timeout(left: Duration) -> Duration {
    left.clamp(Duration::from_secs(30), Duration::from_secs(120))
}

/// How a tracker that acts for a dispatched role job gets a new supervisor
/// token when its own is refused (docs/design.md, "Tokens and authorization
/// by role").
struct Remint {
    /// Connects with the role's own token, which may only mint and revoke.
    role: Box<Tracker>,
    task: String,
    job: String,
    /// The job's control directory, which holds its tokens
    /// ([`crate::roles::TOKENS_FILE`]).
    ctl: std::path::PathBuf,
    /// Held while the token is replaced.
    replacing: Mutex<()>,
}

pub struct Tracker {
    base: String,
    uri: String,
    /// Replaced only through `remint`.
    token: std::sync::RwLock<String>,
    remint: Option<Remint>,
    policy: RetryPolicy,
    peer: Mutex<Option<Peer>>,
    retries: AtomicU64,
    /// A test hook (debug builds): while this path exists, every try fails
    /// as if the request never left this machine.
    unreachable_while: Option<std::path::PathBuf>,
}

impl Tracker {
    /// A tracker for `base` (e.g. `http://127.0.0.1:7400`) with a bearer
    /// token, retrying under [`RetryPolicy::INTERACTIVE`]. Nothing is sent
    /// until the first call.
    pub fn new(base: &str, token: &str) -> Self {
        Self::with_policy(base, token, RetryPolicy::INTERACTIVE)
    }

    /// Like `new`, with the retry policy given.
    pub fn with_policy(base: &str, token: &str, policy: RetryPolicy) -> Self {
        let base = base.trim_end_matches('/').to_string();
        Self {
            uri: format!("{base}/mcp"),
            base,
            token: std::sync::RwLock::new(token.to_string()),
            remint: None,
            policy,
            peer: Mutex::new(None),
            retries: AtomicU64::new(0),
            unreachable_while: None,
        }
    }

    /// Act for job `job` on `task`, dispatched with a role: when the server
    /// answers that this tracker's token is not valid, mint a new supervisor
    /// token with `role_token`, store it in `ctl` and send the call again. An
    /// empty token of this tracker's is replaced before the first call.
    pub fn with_remint(mut self, role_token: &str, task: &str, job: &str, ctl: &Path) -> Self {
        let mut role = Self::with_policy(&self.base, role_token, self.policy);
        role.unreachable_while = self.unreachable_while.clone();
        self.remint = Some(Remint {
            role: Box::new(role),
            task: task.to_string(),
            job: job.to_string(),
            ctl: ctl.to_path_buf(),
            replacing: Mutex::new(()),
        });
        self
    }

    fn token(&self) -> String {
        self.token.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Run `call`, and again with another token each time the server answers
    /// that the one used is not valid: first with the one stored in the job's
    /// control directory, when that differs (another client minted it), then
    /// with a new one. Without `remint`, one run.
    async fn reminting<T, Fut>(&self, budget: Duration, call: impl Fn() -> Fut) -> Result<T>
    where
        Fut: std::future::Future<Output = Result<T>>,
    {
        let Some(r) = &self.remint else {
            return Box::pin(call()).await;
        };
        let mut replaced = 0;
        loop {
            let used = self.token();
            let refused = if used.is_empty() {
                None
            } else {
                match Box::pin(call()).await {
                    Err(e) if replaced < 2 && is_unauthorized(&e) => Some(e),
                    other => return other,
                }
            };
            Box::pin(self.replace_token(r, &used, budget))
                .await
                .map_err(|e| {
                    // The job's call was not refused, only its token, so a
                    // refused mint must not read as a refusal of the call.
                    let e = match is_refusal(&e) {
                        true => anyhow!("{e:#}"),
                        false => e,
                    };
                    let why = match refused {
                        Some(_) => "the job's token is no longer valid",
                        None => "the job has no stored token",
                    };
                    e.context(format!("{why}, and minting a new one failed"))
                })?;
            replaced += 1;
        }
    }

    /// Put another token in place of `used`, unless a concurrent call has.
    async fn replace_token(&self, r: &Remint, used: &str, budget: Duration) -> Result<()> {
        let _one = r.replacing.lock().await;
        if self.token() != used {
            return Ok(());
        }
        let stored = crate::roles::read_tokens(&r.ctl);
        let next = match &stored {
            Some(s) if s.supervisor_token != used && !s.supervisor_token.is_empty() => {
                s.supervisor_token.clone()
            }
            _ => {
                let t: autobahn_types::JobTokens = Box::pin(r.role.call_within(
                    "mint_job_token",
                    serde_json::json!({ "task": r.task, "job": r.job }),
                    budget,
                ))
                .await?;
                tracing::info!("job {}: minted a new supervisor token", r.job);
                let new = crate::roles::StoredTokens {
                    supervisor_token: t.supervisor_token,
                    // Null when the job's worker token is still there.
                    worker_token: t.worker_token.or(stored.and_then(|s| s.worker_token)),
                };
                if let Err(e) = crate::roles::write_tokens(&r.ctl, &new) {
                    tracing::warn!("job {}: could not store its new token: {e:#}", r.job);
                }
                new.supervisor_token
            }
        };
        *self.token.write().unwrap_or_else(|e| e.into_inner()) = next;
        // The connection sends the old token.
        *self.peer.lock().await = None;
        Ok(())
    }

    /// A test hook, honoured in debug builds only: while `path` exists,
    /// every call is treated as getting no response (`server_unreachable_while`,
    /// docs/design.md "Stage 2", S13).
    pub fn with_unreachable_while(mut self, path: Option<std::path::PathBuf>) -> Self {
        self.unreachable_while = path.filter(|_| cfg!(debug_assertions));
        self
    }

    /// Whether the `unreachable_while` hook applies now.
    fn hook_unreachable(&self) -> bool {
        self.unreachable_while.as_ref().is_some_and(|p| p.exists())
    }

    /// A tracker for another server with this one's token and retry policy.
    pub fn for_server(&self, base: &str) -> Self {
        Self::with_policy(base, &self.token(), self.policy)
    }

    pub fn policy(&self) -> RetryPolicy {
        self.policy
    }

    /// The server's base URL, without a trailing slash.
    pub fn base(&self) -> &str {
        &self.base
    }

    /// How many tries this tracker has made after a failed one, over its
    /// life.
    pub fn retries(&self) -> u64 {
        self.retries.load(Ordering::Relaxed)
    }

    async fn connect(&self) -> Result<Peer> {
        let client = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .context("building the HTTP client")?;
        let cfg = StreamableHttpClientTransportConfig::with_uri(self.uri.clone())
            .auth_header(self.token());
        ClientConfig::default()
            .serve(StreamableHttpClientTransport::with_client(client, cfg))
            .await
            .with_context(|| format!("could not connect to autobahn at {}", self.uri))
    }

    /// One try of a tool call. A tool error comes back as a [`ToolError`].
    async fn try_call(
        &self,
        params: &CallToolRequestParams,
        timeout: Duration,
    ) -> std::result::Result<CallToolResult, (anyhow::Error, Failure)> {
        if self.hook_unreachable() {
            return Err((
                anyhow!("connection refused (test hook: server unreachable)"),
                Failure::NotSent,
            ));
        }
        let mut guard = self.peer.lock().await;
        if guard.as_ref().is_none_or(|p| p.is_closed()) {
            *guard = None;
            let connected = tokio::time::timeout(timeout, self.connect())
                .await
                .unwrap_or_else(|_| {
                    Err(anyhow!(
                        "connecting to autobahn at {} timed out after {}",
                        self.uri,
                        seconds(timeout)
                    ))
                });
            match connected {
                Ok(p) => *guard = Some(p),
                Err(e) => {
                    // The tool call itself was not sent.
                    let f = match classify(&e) {
                        Failure::Refused => Failure::Refused,
                        _ => Failure::NotSent,
                    };
                    return Err((e, f));
                }
            }
        }
        let peer = guard.as_ref().expect("connected above");
        let result = match tokio::time::timeout(timeout, peer.call_tool(params.clone())).await {
            Ok(r) => r.map_err(anyhow::Error::from),
            Err(_) => Err(anyhow!("no response after {}", seconds(timeout))),
        };
        match result {
            Ok(r) if r.is_error == Some(true) => {
                let msg: Vec<String> = r
                    .content
                    .iter()
                    .filter_map(|c| c.as_text().map(|t| t.text.clone()))
                    .collect();
                // The server says a busy database stopped the call before it
                // wrote. Only the start of the first text counts, so a message
                // that quotes the marker (a task reference, say) is a refusal.
                let busy = msg
                    .first()
                    .is_some_and(|t| t.starts_with(autobahn_types::BUSY_NOT_APPLIED));
                let e = ToolError(format!("autobahn {}: {}", params.name, msg.join(" ")));
                let e = anyhow::Error::from(e);
                let f = if busy { Failure::NotSent } else { classify(&e) };
                Err((e, f))
            }
            Ok(r) => Ok(r),
            Err(e) => {
                let f = classify(&e);
                if f != Failure::Refused {
                    // Reconnect on the next try.
                    *guard = None;
                }
                Err((e, f))
            }
        }
    }

    /// Run `try_once` under the retry policy with `budget`. `what` names
    /// the call in logs and errors.
    async fn retrying<T, F, Fut>(
        &self,
        what: &str,
        repeat: Repeat,
        budget: Duration,
        mut try_once: F,
    ) -> Result<T>
    where
        F: FnMut(Duration) -> Fut,
        Fut: std::future::Future<Output = std::result::Result<T, (anyhow::Error, Failure)>>,
    {
        let start = Instant::now();
        let mut tries = 0u32;
        let mut may_have_applied = false;
        loop {
            let left = budget.saturating_sub(start.elapsed());
            tries += 1;
            let (err, failure) = match try_once(try_timeout(left)).await {
                Ok(v) => return Ok(v),
                Err(e) => e,
            };
            match (failure, repeat) {
                (Failure::Refused, _) => return Err(err),
                (Failure::Unknown, Repeat::UnsentOnly) => {
                    return Err(err.context(format!(
                        "{what} got no response and is not sent again, because the server may \
                         have applied it"
                    )));
                }
                (Failure::Unknown, Repeat::Safe) => may_have_applied = true,
                (Failure::NotSent, _) => {}
            }
            let left = budget.saturating_sub(start.elapsed());
            if left.is_zero() {
                return Err(Unreachable {
                    url: self.base.clone(),
                    elapsed: start.elapsed(),
                    tries,
                    may_have_applied,
                    last: format!("{err:#}"),
                }
                .into());
            }
            let delay = jitter(self.policy.backoff(tries)).min(left);
            tracing::warn!(
                "{what} got no response from autobahn at {} (try {tries}, {} spent of {}); \
                 retrying in {delay:?}: {err:#}",
                self.base,
                seconds(start.elapsed()),
                seconds(budget),
            );
            self.retries.fetch_add(1, Ordering::Relaxed);
            tokio::time::sleep(delay).await;
        }
    }

    async fn call_raw(
        &self,
        params: CallToolRequestParams,
        budget: Duration,
    ) -> Result<CallToolResult> {
        let what = format!("autobahn {}", params.name);
        let repeat = repeat_for_tool(&params.name);
        self.reminting(budget, || {
            self.retrying(&what, repeat, budget, |timeout| {
                let params = &params;
                async move { self.try_call(params, timeout).await }
            })
        })
        .await
    }

    /// POST a JSON body to the server's HTTP API (`path` like
    /// `/api/attempts`), for payloads too large for an MCP call. Retried
    /// under the tracker's policy.
    pub async fn post<T: DeserializeOwned>(&self, path: &str, body: &impl Serialize) -> Result<T> {
        self.http(
            reqwest::Method::POST,
            path,
            Some(body),
            repeat_for_path(path),
        )
        .await
    }

    /// GET `path` from the server's HTTP API, retried like `post`.
    pub async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        self.http(reqwest::Method::GET, path, None::<&()>, Repeat::Safe)
            .await
    }

    /// GET `path` with query parameters under a hard wall-clock `total_timeout`,
    /// retrying transient failures (connection errors, timeouts, 5xx) at most
    /// `max_retries` times within that budget. A 4xx response (such as 404 on
    /// an older server) returns a [`PostRejected`] error immediately without
    /// retrying.
    pub async fn get_with_timeout<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
        total_timeout: Duration,
        max_retries: u32,
    ) -> Result<T> {
        let deadline = Instant::now() + total_timeout;
        let mut url = format!("{}{path}", self.base);
        if !query.is_empty() {
            url.push('?');
            for (i, (k, v)) in query.iter().enumerate() {
                if i > 0 {
                    url.push('&');
                }
                push_percent_encoded(&mut url, k);
                url.push('=');
                push_percent_encoded(&mut url, v);
            }
        }
        let what = format!("GET {path}");
        let mut last_err = None;
        for attempt in 0..=max_retries {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            if self.hook_unreachable() {
                last_err = Some(anyhow!(
                    "connection refused (test hook: server unreachable)"
                ));
            } else {
                let client = reqwest::Client::builder()
                    .connect_timeout(left)
                    .timeout(left)
                    .build()
                    .context("building the HTTP client")?;
                let req = client.get(&url).bearer_auth(self.token());
                let step = async {
                    let resp = req.send().await.with_context(|| format!("GET {url}"))?;
                    let status = resp.status();
                    let retry_after = resp.headers().contains_key(reqwest::header::RETRY_AFTER);
                    let text = resp.text().await.with_context(|| format!("GET {url}"))?;
                    if !status.is_success() {
                        let msg = serde_json::from_str::<Value>(&text)
                            .ok()
                            .and_then(|v| v["error"].as_str().map(String::from))
                            .unwrap_or(text);
                        return Err(anyhow::Error::from(PostRejected {
                            status,
                            retry_after,
                            message: format!("{what}: {status}: {msg}"),
                        }));
                    }
                    serde_json::from_str::<T>(&text)
                        .with_context(|| format!("unexpected {what} result shape"))
                };
                match tokio::time::timeout(left, step).await {
                    Ok(Ok(v)) => return Ok(v),
                    Ok(Err(e)) => {
                        // A 4xx is permanent (404 on an older server, 400/401/403);
                        // return immediately without retrying.
                        if e.downcast_ref::<PostRejected>()
                            .is_some_and(|r| r.status.is_client_error())
                        {
                            return Err(e);
                        }
                        // Bad JSON from a 200 response will not fix itself on retry.
                        if e.downcast_ref::<serde_json::Error>().is_some() {
                            return Err(e);
                        }
                        last_err = Some(e);
                    }
                    Err(_) => {
                        last_err =
                            Some(anyhow!("{what} timed out after {}", seconds(total_timeout)));
                    }
                }
            }
            if attempt < max_retries {
                let left = deadline.saturating_duration_since(Instant::now());
                if left <= Duration::from_millis(50) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(250).min(left / 2)).await;
            }
        }
        Err(last_err
            .unwrap_or_else(|| anyhow!("{what} timed out after {}", seconds(total_timeout))))
    }

    async fn http<T: DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&impl Serialize>,
        repeat: Repeat,
    ) -> Result<T> {
        let url = format!("{}{path}", self.base);
        let client = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(POST_TIMEOUT)
            .build()
            .context("building the HTTP client")?;
        let what = format!("{method} {path}");
        let text = self
            .reminting(self.policy.budget, || {
                self.retrying(&what, repeat, self.policy.budget, |_| {
                    let (client, url, method, what) = (&client, &url, &method, &what);
                    async move {
                        if self.hook_unreachable() {
                            return Err((
                                anyhow!("connection refused (test hook: server unreachable)"),
                                Failure::NotSent,
                            ));
                        }
                        let fail = |e: anyhow::Error| {
                            let f = classify(&e);
                            (e, f)
                        };
                        let mut req = client
                            .request(method.clone(), url)
                            .bearer_auth(self.token());
                        if let Some(b) = body {
                            req = req.json(b);
                        }
                        let resp = req
                            .send()
                            .await
                            .with_context(|| format!("{method} {url}"))
                            .map_err(fail)?;
                        let status = resp.status();
                        let retry_after = resp.headers().contains_key(reqwest::header::RETRY_AFTER);
                        let text = resp
                            .text()
                            .await
                            .with_context(|| format!("{method} {url}"))
                            .map_err(fail)?;
                        if !status.is_success() {
                            let msg = serde_json::from_str::<Value>(&text)
                                .ok()
                                .and_then(|v| v["error"].as_str().map(String::from))
                                .unwrap_or(text);
                            return Err(fail(
                                PostRejected {
                                    status,
                                    retry_after,
                                    message: format!("{what}: {status}: {msg}"),
                                }
                                .into(),
                            ));
                        }
                        Ok(text)
                    }
                })
            })
            .await?;
        serde_json::from_str(&text).with_context(|| format!("unexpected {what} result shape"))
    }

    /// Whether the server's tool list has `tool`.
    pub async fn has_tool(&self, tool: &str) -> Result<bool> {
        self.retrying(
            "autobahn tools/list",
            Repeat::Safe,
            self.policy.budget,
            |timeout| async move {
                if self.hook_unreachable() {
                    return Err((
                        anyhow!("connection refused (test hook: server unreachable)"),
                        Failure::NotSent,
                    ));
                }
                let listed = async {
                    let mut guard = self.peer.lock().await;
                    if guard.as_ref().is_none_or(|p| p.is_closed()) {
                        *guard = Some(self.connect().await?);
                    }
                    let peer = guard.as_ref().expect("connected above");
                    peer.list_all_tools().await.map_err(anyhow::Error::from)
                };
                match tokio::time::timeout(timeout, listed).await {
                    Ok(Ok(tools)) => Ok(tools.iter().any(|t| t.name == tool)),
                    Ok(Err(e)) => {
                        let f = classify(&e);
                        Err((e, f))
                    }
                    Err(_) => Err((
                        anyhow!("no response after {}", seconds(timeout)),
                        Failure::Unknown,
                    )),
                }
            },
        )
        .await
    }

    /// Call a server tool and deserialize its structured result, retrying
    /// under the tracker's policy. A tool error comes back as `Err` carrying
    /// the server's message (a [`ToolError`]).
    pub async fn call<T: DeserializeOwned>(&self, tool: &str, args: Value) -> Result<T> {
        self.call_within(tool, args, self.policy.budget).await
    }

    /// `call` with a retry budget other than the policy's.
    pub async fn call_within<T: DeserializeOwned>(
        &self,
        tool: &str,
        args: Value,
        budget: Duration,
    ) -> Result<T> {
        let Value::Object(args) = args else {
            return Err(anyhow!("tool arguments must be a JSON object"));
        };
        let args: Map<String, Value> = args;
        let params = CallToolRequestParams::new(tool.to_string()).with_arguments(args);
        let r = self.call_raw(params, budget).await.map_err(|e| {
            if is_refusal(&e) {
                e
            } else {
                e.context(format!("autobahn {tool} call failed"))
            }
        })?;
        let v = r.structured_content.ok_or_else(|| {
            anyhow::Error::new(Unstructured {
                tool: tool.to_string(),
            })
        })?;
        serde_json::from_value(v).with_context(|| format!("unexpected {tool} result shape"))
    }
}

/// A tool result with no structured content: the server answered, but not
/// with what [`Tracker::call`] reads.
#[derive(Debug)]
pub struct Unstructured {
    pub tool: String,
}

impl std::fmt::Display for Unstructured {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "autobahn {} returned no structured content", self.tool)
    }
}

impl std::error::Error for Unstructured {}

/// Percent-encode a query key or value (RFC 3986 unreserved characters stay
/// literal; every other byte becomes `%XX`).
fn push_percent_encoded(out: &mut String, s: &str) {
    use std::fmt::Write;
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
}
