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

use crate::dispatch::{Dispatcher, Job, WorkerInfo};
use crate::{CheckpointArgs, CheckpointResult, Client, PickupArgs, PickupResult};

const INSTRUCTIONS: &str = "autobahn-client couples git with the autobahn tracker on this machine.

To start or resume a task, call pickup. It claims the task and, if the task has a handoff, checks out the pushed commit the handoff points at. Read latest_handoff before doing anything else. If checkout_skipped is set, the code was not checked out; it says why.

To save your state, call checkpoint with a handoff body. It commits the working tree, pushes the branch, and records the handoff against the pushed commit. Set release=true when you are stopping, so someone else can pick the task up. Never commit to main or master; create a branch for the task first.

The handoff body is markdown with these sections: Goal, Done, Decisions (and why), Ruled out, Left to do, Open questions, How to verify. Write it for a reader with none of your context, who may be a different agent on a different machine. Pass your model and session id on both calls.

To hand a task to a headless worker, call list_workers to see which are configured and allowed to run headless (and what each is good at), then dispatch. It returns a job id at once; the worker runs in its own git worktree on this machine. Use wait_job to wait for it (up to 10 minutes per call) or job_status to check. When the job finishes, the task is in review (or ready, if the worker failed) with the worker's handoff and pushed commit; review the work, record the review with the server's review_attempt (the job's attempt id, the verdict, and each handoff claim checked), then complete the task or send it back.

If you are a headless worker started by dispatch, the dispatching process holds the task's lease and records your handoff. Do not call pickup, checkpoint or dispatch, or the server's claim_task, write_handoff, release_task or complete_task.";

#[derive(Clone)]
pub struct Mcp {
    client: Arc<Client>,
    dispatcher: Arc<Dispatcher>,
    /// The job id from `AUTOBAHN_WORKER`, when dispatch started this
    /// process's agent. Such a process may not take the task's lease.
    worker_job: Option<String>,
    tool_router: ToolRouter<Self>,
}

impl Mcp {
    pub fn new(client: Client, dispatcher: Arc<Dispatcher>, worker_job: Option<String>) -> Self {
        Self {
            client: Arc::new(client),
            dispatcher,
            worker_job: worker_job.filter(|j| !j.is_empty()),
            tool_router: Self::tool_router(),
        }
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct DispatchParams {
    /// Task reference, e.g. "WEB-12". It must be claimable (no live lease).
    pub task: String,
    /// Worker name from list_workers.
    pub worker: String,
    /// Repository directory to make the worktree from. Default: the
    /// directory the server started in.
    pub repo_path: Option<PathBuf>,
}

#[derive(Deserialize, JsonSchema)]
pub struct JobParams {
    pub job: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct JobStatusParams {
    /// A job id. Omit to list every job in this session.
    pub job: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct WaitParams {
    pub job: String,
    /// Seconds to wait, 1-600. Default 300.
    pub timeout_seconds: Option<u64>,
}

#[derive(serde::Serialize, JsonSchema)]
pub struct Items<T> {
    pub items: Vec<T>,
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

impl Mcp {
    /// Refuse a tool that takes, gives up or records the task's lease when
    /// this process was started by dispatch. A check on this process only:
    /// the worker can still call the HTTP server's tools.
    fn refuse_in_worker(&self, tool: &str) -> Result<(), String> {
        match &self.worker_job {
            Some(job) => Err(format!(
                "{tool} is refused: this process was started by dispatch (job {job}) and the \
                 dispatcher holds the task's lease. Write your handoff to the file named in \
                 your prompt instead."
            )),
            None => Ok(()),
        }
    }

    /// The names of the tools this server exposes. Used by the test that
    /// keeps the autobahn-skills plugin in step with the servers.
    pub fn tool_names() -> Vec<String> {
        Self::tool_router()
            .list_all()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect()
    }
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
        self.refuse_in_worker("checkpoint")?;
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
        description = "Headless workers configured on this machine: agent, model, billing, whether policy allows dispatching them, and notes on what each is good at."
    )]
    async fn list_workers(&self) -> Result<Json<Items<WorkerInfo>>, String> {
        Ok(Json(Items {
            items: self.dispatcher.workers(),
        }))
    }

    #[tool(
        description = "Start a headless worker on a task. The worker claims the task under its own identity and runs in a new git worktree; returns a job id immediately. Refused if the worker is interactive-only or would bill per token."
    )]
    async fn dispatch(
        &self,
        Parameters(p): Parameters<DispatchParams>,
    ) -> Result<Json<Job>, String> {
        self.refuse_in_worker("dispatch")?;
        let dir = p
            .repo_path
            .unwrap_or_else(|| self.client.default_dir.clone());
        out(self.dispatcher.dispatch(&p.task, &p.worker, &dir).await)
    }

    #[tool(description = "A job's state, or every job in this session if job is omitted.")]
    async fn job_status(
        &self,
        Parameters(p): Parameters<JobStatusParams>,
    ) -> Result<Json<Items<Job>>, String> {
        let items = match p.job {
            Some(id) => vec![
                self.dispatcher
                    .job(&id)
                    .await
                    .map_err(|e| format!("{e:#}"))?,
            ],
            None => self.dispatcher.jobs().await,
        };
        Ok(Json(Items { items }))
    }

    #[tool(
        description = "Wait for a job to finish, up to timeout_seconds (max 600), then return its state."
    )]
    async fn wait_job(&self, Parameters(p): Parameters<WaitParams>) -> Result<Json<Job>, String> {
        let secs = p.timeout_seconds.unwrap_or(300).clamp(1, 600);
        out(self
            .dispatcher
            .wait(&p.job, std::time::Duration::from_secs(secs))
            .await)
    }

    #[tool(
        description = "Stop a running job. What the worker left is still pushed and handed off."
    )]
    async fn cancel_job(&self, Parameters(p): Parameters<JobParams>) -> Result<Json<Job>, String> {
        out(self.dispatcher.cancel(&p.job).await)
    }

    #[tool(
        description = "Claim a task and check out the commit its latest handoff points at. Returns the handoff; read it first."
    )]
    async fn pickup(
        &self,
        Parameters(p): Parameters<PickupParams>,
    ) -> Result<Json<PickupResult>, String> {
        self.refuse_in_worker("pickup")?;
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

#[cfg(test)]
mod tests {
    use super::INSTRUCTIONS;

    #[test]
    fn instructions_keep_a_headless_worker_off_the_lease() {
        assert!(
            INSTRUCTIONS.contains("If you are a headless worker started by dispatch")
                && INSTRUCTIONS.contains("Do not call pickup, checkpoint or dispatch"),
            "{INSTRUCTIONS}"
        );
    }
}
