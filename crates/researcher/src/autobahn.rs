//! A client for autobahn's `/mcp` endpoint: the tools `match post` and
//! `match feedback` call (`create_task`, `get_task`, `search_tasks`,
//! `update_task`).
//!
//! autobahn serves MCP over streamable HTTP with sessions
//! (`tests/fixtures/autobahn/README.md`). The client sends `initialize`,
//! keeps the `Mcp-Session-Id` the response sets, sends
//! `notifications/initialized`, then one `tools/call` per request. Each
//! response is a `text/event-stream` body holding one JSON-RPC message, or
//! an `application/json` body; both are read.

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::fmt;
use std::time::Duration;

/// The protocol version sent in `initialize`: the one the fixtures were
/// captured with.
const PROTOCOL_VERSION: &str = "2025-06-18";

/// Per-request timeout.
const TIMEOUT: Duration = Duration::from_secs(60);

/// Why [`Client::connect`] or a tool call failed. The split between
/// [`Unreachable`](CallError::Unreachable) and the rest is
/// docs/design-realtime.md, section 2, "autobahn down or slow".
///
/// Except for `Tool`, the variants display as the error they hold, and `{:#}`
/// includes its causes.
#[derive(Debug)]
pub enum CallError {
    /// The tool ran and returned an error (`isError: true`), e.g.
    /// `not found: task "X-1"`.
    Tool { tool: String, message: String },
    /// A failure that would apply to every call: the connection failed or
    /// closed before a response, the request timed out, or the status was
    /// 5xx, 401 (a refused token), 404 (an expired session, or no `/mcp` at
    /// the url) or 429.
    Unreachable(anyhow::Error),
    /// Any other HTTP status that is not a success.
    Http { status: u16, error: anyhow::Error },
    /// Anything else: a JSON-RPC error, a body that could not be read or
    /// parsed (e.g. a connection closed partway through it), or a local
    /// error.
    Transport(anyhow::Error),
}

impl CallError {
    /// A request that got no response. `is_request` is how reqwest reports a
    /// connection closed before the response head, as by a server being
    /// restarted; it is neither `is_connect` nor `is_timeout`.
    fn send(e: reqwest::Error) -> Self {
        if e.is_connect() || e.is_timeout() || e.is_request() {
            CallError::Unreachable(e.into())
        } else {
            CallError::Transport(e.into())
        }
    }

    /// A failed read of a response body.
    fn body(e: reqwest::Error) -> Self {
        if e.is_connect() || e.is_timeout() {
            CallError::Unreachable(e.into())
        } else {
            CallError::Transport(e.into())
        }
    }

    /// A response whose status is not a success.
    fn status(status: reqwest::StatusCode, body: &str) -> Self {
        let error = anyhow!("HTTP {status}: {}", body.trim());
        match status.as_u16() {
            401 | 404 | 429 | 500..=599 => CallError::Unreachable(error),
            status => CallError::Http { status, error },
        }
    }

    /// The same variant with `context` added to the error it holds. A `Tool`
    /// error is returned unchanged.
    fn context(self, context: String) -> Self {
        match self {
            CallError::Tool { .. } => self,
            CallError::Unreachable(e) => CallError::Unreachable(e.context(context)),
            CallError::Http { status, error } => CallError::Http {
                status,
                error: error.context(context),
            },
            CallError::Transport(e) => CallError::Transport(e.context(context)),
        }
    }
}

impl fmt::Display for CallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CallError::Tool { tool, message } => write!(f, "{tool}: {message}"),
            CallError::Unreachable(e)
            | CallError::Http { error: e, .. }
            | CallError::Transport(e) => fmt::Display::fmt(e, f),
        }
    }
}

impl std::error::Error for CallError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            CallError::Tool { .. } => None,
            CallError::Unreachable(e)
            | CallError::Http { error: e, .. }
            | CallError::Transport(e) => e.source(),
        }
    }
}

impl From<anyhow::Error> for CallError {
    fn from(e: anyhow::Error) -> Self {
        CallError::Transport(e)
    }
}

/// One session with an autobahn server.
pub struct Client {
    http: reqwest::blocking::Client,
    endpoint: String,
    token: String,
    session: Option<String>,
    next_id: u64,
}

impl Client {
    /// Open a session with the server at `base_url` (requests go to
    /// `<base_url>/mcp`), authenticating with the bearer `token`.
    pub fn connect(base_url: &str, token: &str) -> Result<Self, CallError> {
        Self::connect_with_timeout(base_url, token, TIMEOUT)
    }

    /// [`Client::connect`] with `timeout` for each request in place of 60
    /// seconds.
    pub fn connect_with_timeout(
        base_url: &str,
        token: &str,
        timeout: Duration,
    ) -> Result<Self, CallError> {
        let http = reqwest::blocking::Client::builder()
            .timeout(timeout)
            .user_agent(concat!("researcher/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(anyhow::Error::from)?;
        let mut c = Client {
            http,
            endpoint: format!("{}/mcp", base_url.trim_end_matches('/')),
            token: token.to_string(),
            session: None,
            next_id: 1,
        };
        let id = c.take_id();
        let (session, body, content_type) = c
            .post(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "initialize",
                "params": {
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {"name": "researcher", "version": env!("CARGO_PKG_VERSION")},
                },
            }))
            .map_err(|e| e.context(format!("initializing an MCP session with {}", c.endpoint)))?;
        response(&body, content_type.as_deref(), id)
            .with_context(|| format!("initialize at {}", c.endpoint))?;
        c.session = session;
        c.post(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .map_err(|e| e.context(format!("notifications/initialized at {}", c.endpoint)))?;
        Ok(c)
    }

    fn take_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// POST one JSON-RPC message. Returns the session id header, the body
    /// and the content type. An HTTP error status is an error.
    fn post(&self, msg: &Value) -> Result<(Option<String>, String, Option<String>), CallError> {
        let mut req = self
            .http
            .post(&self.endpoint)
            .bearer_auth(&self.token)
            .header("Accept", "application/json, text/event-stream")
            .header("Content-Type", "application/json")
            .body(msg.to_string());
        if let Some(s) = &self.session {
            req = req
                .header("Mcp-Session-Id", s)
                .header("MCP-Protocol-Version", PROTOCOL_VERSION);
        }
        let resp = req.send().map_err(CallError::send)?;
        let status = resp.status();
        let header = |name: &str| {
            resp.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        let session = header("mcp-session-id");
        let content_type = header("content-type");
        if !status.is_success() {
            // The status decides the variant even if the body cannot be read.
            let body = resp.text().unwrap_or_default();
            return Err(CallError::status(status, &body));
        }
        let body = resp.text().map_err(CallError::body)?;
        Ok((session, body, content_type))
    }

    /// Call a tool and return its structured result. A session the server
    /// has expired (HTTP 404) is not re-initialized; the call fails and the
    /// next run opens a new session.
    pub fn call(&mut self, tool: &str, arguments: Value) -> Result<Value, CallError> {
        let id = self.take_id();
        let (_, body, content_type) = self
            .post(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": {"name": tool, "arguments": arguments},
            }))
            .map_err(|e| e.context(format!("{tool} at {}", self.endpoint)))?;
        let result = response(&body, content_type.as_deref(), id)
            .with_context(|| format!("{tool} at {}", self.endpoint))?;
        tool_result(tool, result)
    }
}

/// The `result` of the JSON-RPC response with id `id` in a response body.
fn response(body: &str, content_type: Option<&str>, id: u64) -> Result<Value> {
    let messages = if content_type.is_some_and(|t| t.starts_with("application/json")) {
        vec![serde_json::from_str::<Value>(body).context("response is not JSON")?]
    } else {
        sse_messages(body)?
    };
    for m in messages {
        if m.get("id").and_then(Value::as_u64) != Some(id) {
            continue;
        }
        if let Some(e) = m.get("error") {
            bail!("JSON-RPC error: {e}");
        }
        return m
            .get("result")
            .cloned()
            .with_context(|| format!("response {id} has neither result nor error"));
    }
    bail!(
        "no response with id {id} in the body: {}",
        body.chars().take(500).collect::<String>()
    )
}

/// The JSON messages in a `text/event-stream` body: each event's `data:`
/// lines joined with newlines. Events with no data (the priming event
/// and the empty one that ends the stream) are skipped.
pub fn sse_messages(body: &str) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    let mut data: Vec<&str> = Vec::new();
    let mut flush = |data: &mut Vec<&str>| -> Result<()> {
        let joined = data.join("\n");
        data.clear();
        if !joined.trim().is_empty() {
            out.push(
                serde_json::from_str(&joined)
                    .with_context(|| format!("event data is not JSON: {joined}"))?,
            );
        }
        Ok(())
    };
    for line in body.lines() {
        if line.is_empty() {
            flush(&mut data)?;
        } else if let Some(d) = line.strip_prefix("data:") {
            data.push(d.strip_prefix(' ').unwrap_or(d));
        }
    }
    flush(&mut data)?;
    Ok(out)
}

/// A `tools/call` result: `structuredContent`, else the JSON in the first
/// text content. `isError: true` is a [`CallError::Tool`].
fn tool_result(tool: &str, result: Value) -> Result<Value, CallError> {
    let text = result
        .get("content")
        .and_then(Value::as_array)
        .and_then(|c| c.iter().find_map(|i| i.get("text").and_then(Value::as_str)))
        .map(str::to_string);
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        return Err(CallError::Tool {
            tool: tool.to_string(),
            message: text.unwrap_or_else(|| result.to_string()),
        });
    }
    if let Some(v) = result.get("structuredContent") {
        return Ok(v.clone());
    }
    let text = text.with_context(|| format!("{tool}: result has no content: {result}"))?;
    Ok(serde_json::from_str(&text)
        .with_context(|| format!("{tool}: result is not JSON: {text}"))?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn fixture(name: &str) -> String {
        let p = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/autobahn")
            .join(name);
        std::fs::read_to_string(&p).unwrap()
    }

    #[test]
    fn reads_a_tool_result_from_a_captured_stream() {
        let body = fixture("create_task.sse");
        let id = sse_messages(&body).unwrap()[0]["id"].as_u64().unwrap();
        let r = tool_result("create_task", response(&body, None, id).unwrap()).unwrap();
        assert_eq!(r["ref"], "NET-1");
        assert_eq!(r["proposed"], false);
    }

    #[test]
    fn a_tool_error_is_a_tool_error() {
        let body = fixture("get_task_missing.sse");
        let id = sse_messages(&body).unwrap()[0]["id"].as_u64().unwrap();
        match tool_result("get_task", response(&body, None, id).unwrap()) {
            Err(CallError::Tool { message, .. }) => {
                assert_eq!(message, "not found: task \"NET-99999\"")
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_response_with_another_id_is_not_taken() {
        let body = fixture("create_task.sse");
        assert!(response(&body, None, 999).is_err());
    }

    #[test]
    fn a_json_body_and_the_text_content_are_read() {
        let body =
            r#"{"jsonrpc":"2.0","id":7,"result":{"content":[{"type":"text","text":"{\"a\":1}"}]}}"#;
        let r = response(body, Some("application/json"), 7).unwrap();
        assert_eq!(tool_result("t", r).unwrap(), json!({"a": 1}));
        let err = r#"{"jsonrpc":"2.0","id":7,"error":{"code":-32602,"message":"bad"}}"#;
        assert!(response(err, Some("application/json"), 7).is_err());
    }
}
