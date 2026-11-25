//! The stdio MCP server agents connect to. Each tool is a thin wrapper over
//! [`Client`].

use std::path::PathBuf;
use std::sync::Arc;

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::{ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use autobahn_types::TaskState;

use crate::{CheckpointArgs, CheckpointResult, Client, PickupArgs, PickupResult};

const INSTRUCTIONS: &str = "autobahn-client couples git with the autobahn tracker on this machine.

To start or resume a task, call pickup. It claims the task and, if the task has a handoff, checks out the pushed commit the handoff points at. Read latest_handoff before doing anything else. If checkout_skipped is set, the code was not checked out; it says why.

To save your state, call checkpoint with a handoff body. It commits the working tree, pushes the branch, and records the handoff against the pushed commit. Set release=true when you are stopping, so someone else can pick the task up. Never commit to main or master; create a branch for the task first.

The handoff body is markdown with these sections: Goal, Done, Decisions (and why), Ruled out, Left to do, Open questions, How to verify. Write it for a reader with none of your context, who may be a different agent on a different machine. Pass your model and session id on both calls.";

#[derive(Clone)]
pub struct Mcp {
    client: Arc<Client>,
    tool_router: ToolRouter<Self>,
}

impl Mcp {
    pub fn new(client: Client) -> Self {
        Self {
            client: Arc::new(client),
            tool_router: Self::tool_router(),
        }
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct CheckpointParams {
    /// Task reference, e.g. "WEB-12".
    pub task: String,
    /// Handoff markdown: Goal, Done, Decisions, Ruled out, Left to do, Open
    /// questions, How to verify.
    pub body: String,
    /// Your model identifier, e.g. "claude-opus-5-5".
    pub model: Option<String>,
    /// Your session id, so a same-agent pickup can resume it.
    pub session_id: Option<String>,
    /// Commit message for uncommitted changes. Default "wip(TASK): checkpoint".
    pub commit_message: Option<String>,
    /// Commit untracked files too. Without this, untracked files are an error.
    #[serde(default)]
    pub include_untracked: bool,
    /// Release the task after recording the handoff.
    #[serde(default)]
    pub release: bool,
    /// State to release into. Default ready.
    pub release_state: Option<TaskState>,
    /// One line on why you stopped (with release).
    pub note: Option<String>,
    /// Repository directory. Default: the directory the server started in.
    pub repo_path: Option<PathBuf>,
}

#[derive(Deserialize, JsonSchema)]
pub struct PickupParams {
    /// Task reference, e.g. "WEB-12".
    pub task: String,
    /// Your model identifier.
    pub model: Option<String>,
    /// Your session id.
    pub session_id: Option<String>,
    /// Lease length, 1-480 minutes. Default 30.
    pub lease_minutes: Option<i64>,
    /// Repository directory. Default: the directory the server started in.
    pub repo_path: Option<PathBuf>,
}

fn out<T>(r: anyhow::Result<T>) -> Result<Json<T>, String> {
    r.map(Json).map_err(|e| format!("{e:#}"))
}

#[tool_router]
impl Mcp {
    #[tool(
        description = "Commit and push the working tree, then record a handoff pointing at the pushed commit. With release=true, also release the task."
    )]
    async fn checkpoint(
        &self,
        Parameters(p): Parameters<CheckpointParams>,
    ) -> Result<Json<CheckpointResult>, String> {
        out(self
            .client
            .checkpoint(CheckpointArgs {
                task: p.task,
                body: p.body,
                model: p.model,
                session_id: p.session_id,
                commit_message: p.commit_message,
                include_untracked: p.include_untracked,
                release: p.release,
                release_state: p.release_state,
                note: p.note,
                repo_path: p.repo_path,
            })
            .await)
    }

    #[tool(
        description = "Claim a task and check out the commit its latest handoff points at. Returns the handoff; read it first."
    )]
    async fn pickup(
        &self,
        Parameters(p): Parameters<PickupParams>,
    ) -> Result<Json<PickupResult>, String> {
        out(self
            .client
            .pickup(PickupArgs {
                task: p.task,
                model: p.model,
                session_id: p.session_id,
                lease_minutes: p.lease_minutes,
                repo_path: p.repo_path,
            })
            .await)
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Mcp {
    fn get_info(&self) -> rmcp::model::ServerConfig {
        rmcp::model::ServerConfig::new(
            rmcp::model::ServerCapabilities::builder()
                .enable_tools()
                .build(),
        )
        .with_server_info(rmcp::model::Implementation::new(
            "autobahn-client",
            env!("CARGO_PKG_VERSION"),
        ))
        .with_instructions(INSTRUCTIONS.to_string())
    }
}
