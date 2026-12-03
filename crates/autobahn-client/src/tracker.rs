//! Connection to autobahn-server's MCP endpoint, authenticated as one actor.
//! The connection is made on first use and remade once if a call fails at
//! the transport level, so a server restart does not leave the client
//! unusable for the rest of the agent's session.

use anyhow::{Context, Result, anyhow};
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, CallToolResult, ClientConfig};
use rmcp::service::RunningService;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use tokio::sync::Mutex;

type Peer = RunningService<rmcp::RoleClient, ClientConfig>;

/// Total time allowed for one HTTP API request, upload included. A job stays
/// running through each try of its attempt upload, so this bounds each try.
const POST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// A POST the server answered with a non-success status. Kept as a typed
/// error so a caller can tell a refusal that a retry will not change (a
/// 4xx) from one that it may.
#[derive(Debug)]
pub struct PostRejected {
    pub status: reqwest::StatusCode,
    message: String,
}

impl std::fmt::Display for PostRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PostRejected {}

impl PostRejected {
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

pub struct Tracker {
    base: String,
    uri: String,
    token: String,
    peer: Mutex<Option<Peer>>,
}

impl Tracker {
    /// A tracker for `base` (e.g. `http://127.0.0.1:7400`) with a bearer
    /// token. Nothing is sent until the first call.
    pub fn new(base: &str, token: &str) -> Self {
        let base = base.trim_end_matches('/').to_string();
        Self {
            uri: format!("{base}/mcp"),
            base,
            token: token.to_string(),
            peer: Mutex::new(None),
        }
    }

    async fn connect(&self) -> Result<Peer> {
        let cfg = StreamableHttpClientTransportConfig::with_uri(self.uri.clone())
            .auth_header(self.token.clone());
        ClientConfig::default()
            .serve(StreamableHttpClientTransport::from_config(cfg))
            .await
            .with_context(|| format!("could not connect to autobahn at {}", self.uri))
    }

    async fn call_raw(&self, params: CallToolRequestParams) -> Result<CallToolResult> {
        let mut guard = self.peer.lock().await;
        for attempt in 0..2 {
            if guard.is_none() {
                *guard = Some(self.connect().await?);
            }
            let peer = guard.as_ref().expect("connected above");
            match peer.call_tool(params.clone()).await {
                Ok(r) => return Ok(r),
                Err(e) if attempt == 0 => {
                    tracing::warn!("autobahn call failed, reconnecting: {e}");
                    *guard = None;
                }
                Err(e) => return Err(e.into()),
            }
        }
        unreachable!("the loop returns on its second attempt")
    }

    /// POST a JSON body to the server's HTTP API (`path` like
    /// `/api/attempts`), for payloads too large for an MCP call.
    pub async fn post<T: DeserializeOwned>(&self, path: &str, body: &impl Serialize) -> Result<T> {
        let url = format!("{}{path}", self.base);
        let client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(POST_TIMEOUT)
            .build()
            .context("building the HTTP client")?;
        let resp = client
            .post(&url)
            .bearer_auth(&self.token)
            .json(body)
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;
        let status = resp.status();
        let text = resp.text().await.with_context(|| format!("POST {url}"))?;
        if !status.is_success() {
            let msg = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v["error"].as_str().map(String::from))
                .unwrap_or(text);
            return Err(PostRejected {
                status,
                message: format!("POST {path}: {status}: {msg}"),
            }
            .into());
        }
        serde_json::from_str(&text).with_context(|| format!("unexpected POST {path} result shape"))
    }

    /// Call a server tool and deserialize its structured result. A tool
    /// error comes back as `Err` carrying the server's message.
    pub async fn call<T: DeserializeOwned>(&self, tool: &str, args: Value) -> Result<T> {
        let Value::Object(args) = args else {
            return Err(anyhow!("tool arguments must be a JSON object"));
        };
        let args: Map<String, Value> = args;
        let params = CallToolRequestParams::new(tool.to_string()).with_arguments(args);
        let r = self
            .call_raw(params)
            .await
            .with_context(|| format!("autobahn {tool} call failed"))?;
        if r.is_error == Some(true) {
            let msg: Vec<String> = r
                .content
                .iter()
                .filter_map(|c| c.as_text().map(|t| t.text.clone()))
                .collect();
            return Err(ToolError(format!("autobahn {tool}: {}", msg.join(" "))).into());
        }
        let v = r
            .structured_content
            .ok_or_else(|| anyhow!("autobahn {tool} returned no structured content"))?;
        serde_json::from_value(v).with_context(|| format!("unexpected {tool} result shape"))
    }
}
