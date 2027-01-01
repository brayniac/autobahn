//! The stdio MCP server agents connect to. Each tool is a thin wrapper over
//! [`Client`].

use std::path::PathBuf;
use std::sync::Arc;

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::service::RequestContext;
use rmcp::{RoleServer, ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use autobahn_types::{Detail, SelectionAck, TaskState};

use crate::brief::JobView;

use crate::dispatch::{Dispatcher, Job, JobOptions, WorkerList};
use crate::groups::{GroupArgs, GroupView, HandoffChoice, JobOrGroup};
use crate::{
    CheckpointArgs, CheckpointResult, Client, CompleteArgs, CompleteResult, PickupArgs,
    PickupResult, SelectAttemptArgs,
};

const INSTRUCTIONS: &str = "autobahn-client couples git with the autobahn tracker on this machine.

To start or resume a task, call pickup. It claims the task and, if the task has a handoff, checks out the pushed commit the handoff points at; with no handoff commit, it puts the repository on the task branch task/<ref in lowercase>. Read latest_handoff before doing anything else. If checkout_skipped is set, the code was not checked out; it says why.

To save your state, call checkpoint with a handoff body. It commits the working tree, pushes the branch, and records the handoff against the pushed commit. Set release=true when you are stopping, so someone else can pick the task up. It refuses, with nothing committed or pushed, if you do not hold the task; call pickup first. Never commit to main or master.

To finish a task whose work is in a git repository, call complete, not the server's complete_task. It completes the task, then deletes task/<ref> on the remote when its changes are in the remote's default branch, local task/<ref> and task/<ref>-* branches whose commits are on the remote or in the default branch, and job worktrees with no uncommitted or untracked files; for an attempt group, once a selection exists and the chosen branch is in the default branch, it deletes the chosen branch and the not-chosen group branches (task/<ref>-<group id>-<job id>) on the remote and locally (keeping them when no selection exists, or when the chosen branch is not yet in the default branch); anything kept is named in git.warnings. Open the pull request from task/<ref> itself (or the chosen attempt's branch for a group).

Every tool is safe to interrupt: if this client is reconnected or stopped during a call, call it again with the same arguments. A repeated pickup or checkpoint finishes what the first one started and does not record a second handoff; a dispatch interrupted before its worker started is released, and a repeated dispatch makes one job. A repeated dispatch refused with \"already has a job\" means the first one made its job; the refusal names it, so check it with job_status.

The handoff body is markdown with these sections: Goal, Done, Decisions (and why), Ruled out, Left to do, Open questions, How to verify. Write it for a reader with none of your context, who may be a different agent on a different machine. Pass your model and session id on both calls; with Codex, the request metadata's values take precedence over the arguments.

To hand a task to a headless worker, call list_workers to see which are configured and allowed to run headless (and what each is good at), then dispatch. It returns a job id once the job is queued or its worker has started; a failure to start before then is returned as an error; the worker runs in its own git worktree on this machine, in a supervisor process that outlives this client. Use wait_job to wait for it (up to 10 minutes per call) or job_status to check. When the job finishes, the task is in review if the worker succeeded (blocked if it was an experiment task whose worker parked it on SystemsLab experiments; this client dispatches it again when they finish if its project is in client.toml's [resume.projects], else dispatch it yourself then); otherwise it is back in the state it was dispatched from (review or blocked), else ready, with a handoff saying what happened; review the work, record the review with this server's review_attempt (the job's attempt id, the verdict, each handoff claim checked, and reviewer_agent_id, the Claude Code subagent that reviewed, so the review gets its usage), then complete the task or send it back. To compare workers on one task, dispatch with workers (an attempt group; with group and workers it adds slots, and with replaces too it re-runs a job that failed for a reason outside the worker) and pass the group id it returns to wait_job, job_status and cancel_job; review each attempt and choose one with select_attempt. Use the autobahn server's review_attempt only for a reviewer that is not a Claude Code subagent on this machine, passing its usage.

If you are a headless worker started by dispatch, the job's supervisor holds the task's lease and records your handoff. Do not call pickup, checkpoint, complete, dispatch, review_attempt or select_attempt, or the server's claim_task, write_handoff, release_task, complete_task, review_attempt or select_attempt; the lead reviews and selects attempts when your job is finished.";

/// Appended for a process that is not a headless worker. It names no
/// worker and no policy: a client reads the instructions when it chooses
/// (the `initialize` result, or from protocol 2026-07-28 the
/// `server/discover` result) and no server notification asks it to read
/// them again, so `list_workers` returns the current list and
/// `dispatch_policy` (docs/design.md, "Config reload").
const DISPATCH_GUIDANCE: &str = "When to dispatch: a task that is small, says what to change, and whose acceptance criteria name a test command that must pass is a candidate for dispatch to a headless worker, unless the user asked you to do it in this session. Before dispatching, call list_workers: it returns the workers configured on this machine, which of them dispatch will accept, what each is good at, and the user's dispatch_policy (free text on how to choose one). Read it on each use; client.toml can change while this session runs. Review the result before completing the task (complete for a task in a git repository, else complete_task), and record the review with this server's review_attempt with reviewer_agent_id; use the autobahn server's review_attempt only for a reviewer that is not a Claude Code subagent.";

#[derive(Clone)]
pub struct Mcp {
    /// Replaced when client.toml's `server` changes; read it through
    /// `Mcp::client`.
    client: Arc<std::sync::Mutex<Arc<Client>>>,
    dispatcher: Arc<Dispatcher>,
    /// The job id from `AUTOBAHN_WORKER`, when dispatch started this
    /// process's agent. Such a process may not take the task's lease.
    worker_job: Option<String>,
    /// The sessions this process records on a cadence
    /// (`lead_usage::LEAD_USAGE_INTERVAL`), each started by the session's
    /// first record_lead_usage call, with the project of its latest one.
    lead_cadence: Arc<crate::lead_usage::LeadCadence>,
    tool_router: ToolRouter<Self>,
}

impl Mcp {
    pub fn new(client: Client, dispatcher: Arc<Dispatcher>, worker_job: Option<String>) -> Self {
        Self {
            client: Arc::new(std::sync::Mutex::new(Arc::new(client))),
            dispatcher,
            worker_job: worker_job.filter(|j| !j.is_empty()),
            lead_cadence: Default::default(),
            tool_router: Self::tool_router(),
        }
    }

    /// The client for the server URL now (`Dispatcher::server`): a change
    /// to `server` in client.toml takes effect at the next call. A call
    /// already running keeps the client it started with.
    fn client(&self) -> Arc<Client> {
        let server = self.dispatcher.server();
        let mut cur = self.client.lock().unwrap();
        if cur.tracker.base() != server {
            *cur = Arc::new(cur.for_server(&server));
        }
        cur.clone()
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct DispatchParams {
    /// Task reference, e.g. "WEB-12". It must be claimable (no live lease).
    pub task: String,
    /// Worker name from list_workers, for one job. Pass worker alone, workers
    /// alone, group alone, or group with workers (and optional replaces).
    pub worker: Option<String>,
    /// Make an attempt group: one job per entry, all from one base commit
    /// with one prompt, run one after another. Two or more names, or one
    /// with samples of 2 or more. At most 32 jobs. With group: add one slot
    /// per entry to that open or unselected finished group.
    pub workers: Option<Vec<String>>,
    /// With workers: run each listed worker this many times. Default 1.
    pub samples: Option<u32>,
    /// With workers: the commit id every job starts from. It must be on a
    /// branch of the task's remote. Default: what a single dispatch would
    /// start from, resolved once.
    pub base: Option<String>,
    /// With workers: `latest` (default) puts the task's latest handoff in
    /// the prompt, `none` leaves it out. Required to be `none` when base
    /// differs from the latest handoff's commit.
    pub handoff: Option<HandoffChoice>,
    /// Dispatch the next planned slot of this attempt group, and let this
    /// client go on with the group if it had stopped. For a slot whose
    /// start failed, or with `[resume] interval_minutes = 0`.
    pub group: Option<String>,
    /// With group and workers: the id of a job of the group that failed for
    /// a reason outside the worker; the one worker listed re-runs it as a
    /// new slot that replaces it. Without it, group with workers adds one
    /// slot per entry.
    pub replaces: Option<String>,
    /// Repository directory to make the worktree from. Default: the
    /// directory the server started in.
    pub repo_path: Option<PathBuf>,
    /// URL of the repository the task's work is in, when it is not the
    /// project's `repo` (an AB task whose work is in brayniac/infra). Only
    /// for a task with no handoff: dispatch pushes such a task only to a
    /// remote of repo_path that fetches from this URL, else from the
    /// project's `repo`, and refuses when no remote does. A task with a
    /// handoff pushes to the handoff's repository, and dispatch refuses a
    /// repo_url that differs from it.
    pub repo_url: Option<String>,
    /// With worker: the factory role the job runs with, e.g. "integrator".
    /// Needs `[roles.<role>].token_env` in client.toml and a Claude Code
    /// worker; the job gets tokens of its own, limited to this task and
    /// role. Omit it for a job that uses its worker's own token. Not with
    /// workers or group.
    pub role: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct SubagentUsageParams {
    /// The subagent's agent id, from the Agent tool's result.
    pub agent_id: String,
    /// The Claude Code session that started it; needed only if two sessions
    /// have a subagent with this id.
    pub session_id: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct RecordLeadUsageParams {
    /// Project key the lead session works on, e.g. "WEB".
    pub project: String,
    /// The lead's Claude Code or pi session id, recorded as given. Required
    /// under pi: run `echo $PI_SESSION_ID` with the shell tool and pass the
    /// result. Default, for Claude Code: the session whose transcript holds
    /// this call (Claude Code sends the call's tool-use id), else this
    /// process's CLAUDE_CODE_SESSION_ID, the session that started this
    /// server (AB-179).
    pub session_id: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct JobParams {
    /// A job id, or an attempt group's id.
    pub job: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct JobStatusParams {
    /// A job id, or an attempt group's id. Omit to list every job on this
    /// machine that has not finished, plus jobs that finished in the last 24
    /// hours.
    pub job: Option<String>,
    /// `brief`: state, phase, end, attempt, code, base_commit, warnings, error,
    /// and for one job the Left to do and Open questions sections of its
    /// handoff. `full`: the whole job with its handoff body. Default: `full`
    /// for one job, `brief` for the list (which has no handoff).
    pub detail: Option<Detail>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ExtendParams {
    /// A job id. A dispatched worker may omit it, or pass its own job's id;
    /// it may not extend another job.
    pub job: Option<String>,
    /// Keep the worker running for at least this many more minutes, 1-1440.
    /// The job's max_minutes cap still applies.
    pub minutes: u64,
}

#[derive(Deserialize, JsonSchema)]
pub struct WaitParams {
    /// A job id, or an attempt group's id.
    pub job: String,
    /// Seconds to wait, 1-600. Default 300.
    pub timeout_seconds: Option<u64>,
}

/// What `job_status` returns.
#[derive(serde::Serialize, JsonSchema)]
pub struct JobStatus {
    /// The job asked for, or every job. For an attempt group, its jobs in
    /// this state directory.
    pub items: Vec<JobView>,
    /// The attempt group, when its id was asked for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<GroupView>,
}

#[derive(Deserialize, JsonSchema)]
pub struct CheckpointParams {
    /// Task reference, e.g. "WEB-12".
    pub task: String,
    /// Handoff markdown: Goal, Done, Decisions, Ruled out, Left to do, Open
    /// questions, How to verify.
    pub body: String,
    /// Your model identifier, e.g. "claude-opus-5-5". Ignored when the
    /// call carries a non-empty `x-codex-turn-metadata.model` (Codex sends
    /// it). For Antigravity, the id from `agy models`
    /// ("gemini-4-neon-high"), not the name agy shows.
    pub model: Option<String>,
    /// Your session id, so a same-agent pickup can resume it. Ignored when
    /// the call carries Codex's `x-codex-turn-metadata.session_id`.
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
pub struct CompleteParams {
    /// Task reference, e.g. "WEB-12".
    pub task: String,
    /// What was done, where the change is (PR, commit, doc), anything left over.
    pub summary: String,
    /// done (default) or review. Branches are cleaned up only for done.
    pub state: Option<TaskState>,
    /// Your model identifier. For Antigravity, the id from `agy models`
    /// ("gemini-4-neon-high"), not the name agy shows.
    pub model: Option<String>,
    /// Your session id.
    pub session_id: Option<String>,
    /// Repository directory. Default: the directory the server started in.
    pub repo_path: Option<PathBuf>,
}

#[derive(Deserialize, JsonSchema)]
pub struct SelectAttemptParams {
    /// The group id.
    pub group: String,
    /// The attempt that goes forward, or null for none, which sends the task
    /// to ready.
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
    #[schemars(with = "serde_json::Value", extend("type" = ["string", "null"]))]
    pub chosen: Option<String>,
    /// Tiers of accepted attempt ids, best first; a tier with more than one
    /// id is a tie. Lists every accepted attempt, with `chosen` in the first
    /// tier. Required when three or more attempts are accepted; omitted, it
    /// is `[[chosen], [every other accepted attempt]]`.
    #[serde(default)]
    pub ranking: Option<Vec<Vec<String>>>,
    /// Why, at most 4 KiB. For a tie, why `chosen` is the one of them that
    /// goes forward.
    pub reason: String,
    /// Your agent name. Default: this client's configured agent.
    pub agent: Option<String>,
    /// Your model identifier, e.g. "claude-opus-5-5". Ignored when the call
    /// carries a non-empty `x-codex-turn-metadata.model` (Codex sends it).
    pub model: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct PickupParams {
    /// Task reference, e.g. "WEB-12".
    pub task: String,
    /// Your model identifier. Ignored when the call carries a non-empty
    /// `x-codex-turn-metadata.model` (Codex sends it). For Antigravity, the
    /// id from `agy models` ("gemini-4-neon-high"), not the name agy shows.
    pub model: Option<String>,
    /// Your session id. Ignored when the call carries Codex's
    /// `x-codex-turn-metadata.session_id`.
    pub session_id: Option<String>,
    /// Lease length, 1-480 minutes. Default 30.
    pub lease_minutes: Option<i64>,
    /// Repository directory. Default: the directory the server started in.
    pub repo_path: Option<PathBuf>,
    /// `brief` (default): the full latest handoff and the task without its
    /// creator and timestamps. `full`: the claim's task unchanged.
    pub detail: Option<Detail>,
    /// Claim the task even though another session of your actor holds its
    /// live lease; pickup refuses that otherwise, naming the session and its
    /// latest progress note. Pass it only once that session has stopped, or
    /// is this one before /clear. Records a progress note saying so.
    pub take_over: Option<bool>,
}

/// The session id Codex sends with each tool call, in the request's
/// `_meta["x-codex-turn-metadata"].session_id` (codex-cli 0.173.0). In a
/// top-level `codex exec` thread it equals the `thread.started` id that
/// `codex exec resume` takes; sub-agent threads were not checked. The key
/// is Codex's own (the `x-codex-` prefix), so it is read whatever `--agent`
/// says.
pub fn codex_session_id(meta: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    meta.get("x-codex-turn-metadata")?
        .get("session_id")?
        .as_str()
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// The session id Codex sent in the request's metadata, else the caller's
/// `session_id`. The metadata comes first because Codex models have passed
/// ids they guessed (one from a directory name); the metadata is set by
/// Codex itself.
fn session_id(given: Option<String>, ctx: &RequestContext<RoleServer>) -> Option<String> {
    codex_session_id(&ctx.meta).or_else(|| given.filter(|s| !s.is_empty()))
}

/// The tool-use id Claude Code sends with each tool call, in the request's
/// `_meta["claudecode/toolUseId"]` (Claude Code 2.1.346, captured in
/// `tests/fixtures/claude-code-mcp-tool-call.json`). The caller's
/// transcript holds an assistant `tool_use` block with this id by the time
/// the call arrives.
pub fn claude_tool_use_id(meta: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    meta.get("claudecode/toolUseId")?
        .as_str()
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// The model Codex sends with each tool call, in the request's
/// `_meta["x-codex-turn-metadata"].model` (codex-cli 0.173.0; captured as
/// `gpt-6.1-sol`). It is read whatever `--agent` says, for the same reason
/// as [`codex_session_id`].
pub fn codex_model(meta: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    meta.get("x-codex-turn-metadata")?
        .get("model")?
        .as_str()
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// The model to record for a call: what Codex sent in the request's
/// metadata, else the caller's `model`. The metadata comes first because
/// Codex sets it; the `model` argument is whatever the model writes. For an
/// Antigravity session, an `agy` display name is then replaced with the id
/// agy gives that model ([`crate::agy_models`]), so a claim and a handoff
/// record an id, which is what every other agent records.
async fn model(
    agent: &str,
    given: Option<String>,
    ctx: &RequestContext<RoleServer>,
) -> Option<String> {
    let m = codex_model(&ctx.meta).or_else(|| given.filter(|s| !s.is_empty()))?;
    Some(crate::agy_models::model_id(agent, &m).await)
}

fn out<T>(r: anyhow::Result<T>) -> Result<Json<T>, String> {
    r.map(Json).map_err(|e| format!("{e:#}"))
}

impl Mcp {
    /// Refuse a tool that takes, gives up or records the task's lease, or
    /// that records a review or selection of a worker's attempt, when this
    /// process was started by dispatch. A check on this process only: the
    /// worker can still call the HTTP server's tools.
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

    /// Record `session` every `LEAD_USAGE_INTERVAL`, for the project of the
    /// latest call that recorded it, until this process exits or a call
    /// without a session id switches away from `asked` (the session it
    /// asked for) to another session
    /// ([`crate::lead_usage::LeadCadence::follow`]). Each recording renews
    /// the session's lead lease while the latest message of the session or
    /// of one of its subagents is within `LEAD_QUIET_LIMIT`. One timer per
    /// session. Runs in its own task, so no tool call waits on it; a failed
    /// recording is reported on stderr and tried again at the next
    /// interval, and the next call sends what it missed.
    fn start_lead_cadence(&self, profile: PathBuf, project: String, asked: &str, session: String) {
        let Some(generation) = self.lead_cadence.follow(asked, &session, &project) else {
            return;
        };
        let this = self.clone();
        tokio::spawn(async move {
            crate::lead_usage::record_on_cadence(
                &this.lead_cadence,
                &session,
                generation,
                crate::lead_usage::LEAD_USAGE_INTERVAL,
                crate::lead_usage::now_ms,
                &profile,
                || this.client(),
                |project, r| {
                    if let Err(e) = r {
                        eprintln!(
                            "autobahn-client: recording lead usage of {session} for {project}: \
                             {e:#}"
                        );
                    }
                },
            )
            .await
        });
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
        description = "Commit and push the working tree, then record a handoff pointing at the pushed commit. With release=true, also release the task. Returns the pushed code, the handoff's id and the task's state and lease, not the handoff body or the task body. Refused, with nothing committed or pushed, if you do not hold the task."
    )]
    async fn checkpoint(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<CheckpointParams>,
    ) -> Result<Json<CheckpointResult>, String> {
        self.refuse_in_worker("checkpoint")?;
        out(self
            .client()
            .checkpoint(CheckpointArgs {
                task: p.task,
                body: p.body,
                model: model(&self.client().agent, p.model, &ctx).await,
                session_id: session_id(p.session_id, &ctx),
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
        description = "Complete a task (the server's complete_task), then delete the task's branches in the repository: task/<ref> on the remote and task/<ref> and task/<ref>-* locally, only when their changes are in the remote's default branch (or, for local ones, on the remote), and job worktrees under the jobs directory that have no uncommitted changes. For a task with attempt groups, once the newest counting group has a selection and the chosen attempt's branch is in the default branch (or the selection chose no attempt), also deletes the chosen branch and the not-chosen group branches (task/<ref>-<group id>-<job id>) on the remote (with --force-with-lease against each attempt's recorded commit) and locally, and their clean job worktrees. Keeps all group branches when no selection exists or while the chosen branch is not yet in the default branch. Any branch kept is named in git.warnings with its tip. Returns the task's identity, state and lease, not its body. Use it instead of complete_task for a task whose work is in a git repository."
    )]
    async fn complete(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<CompleteParams>,
    ) -> Result<Json<CompleteResult>, String> {
        self.refuse_in_worker("complete")?;
        out(self
            .client()
            .complete(CompleteArgs {
                task: p.task,
                summary: p.summary,
                state: p.state,
                model: model(&self.client().agent, p.model, &ctx).await,
                session_id: session_id(p.session_id, &ctx),
                repo_path: p.repo_path,
            })
            .await)
    }

    #[tool(
        description = "Headless workers configured on this machine, read from client.toml now: agent, model, billing, whether dispatch will accept each, and notes on what each is good at. Also the user's dispatch_policy, free text on how to choose a worker, when client.toml has one. Call it before dispatching."
    )]
    async fn list_workers(&self) -> Result<Json<WorkerList>, String> {
        Ok(Json(self.dispatcher.current_workers()))
    }

    #[tool(
        description = "Start a headless worker on a task. The worker claims the task under its own identity and runs in a new git worktree, supervised by a process that outlives this client; returns a job id once the job is queued or its worker has started. If dispatch returns while the job is queued (a worker with max_jobs passes through the queue, and dispatch can return there even with a slot free), a later failure to start it is reported by wait_job and job_status; otherwise a failure to start is a dispatch error. Refused if the worker is interactive-only or would bill per token. With role, the job runs with that factory role under tokens of its own. A task with no handoff pushes to the remote of repo_path whose fetch URL is the project's repository URL; dispatch refuses it when no remote fetches from that URL, so a remote URL or insteadOf rule an earlier worker left in the repository does not receive the push. For a task whose work is in another repository, pass repo_url with that repository's URL. With workers instead of worker, makes an attempt group to compare workers on one task: every job starts from the same commit with the same prompt and pushes to a branch of its own, and the jobs run one after another. The first job starts now; this client starts each next one when the last has ended (at its [resume] interval). Returns the group, with its id, jobs and planned slots; pass that id to wait_job, job_status and cancel_job. With group and workers, adds a slot per worker to an open or unselected finished group, or with replaces re-runs a failed job as a new slot that replaces it. Review each job's attempt, then choose one with select_attempt."
    )]
    async fn dispatch(
        &self,
        Parameters(p): Parameters<DispatchParams>,
    ) -> Result<Json<JobOrGroup>, String> {
        self.refuse_in_worker("dispatch")?;
        let client = self.client();
        let dir = p.repo_path.unwrap_or_else(|| client.default_dir.clone());
        let repo_url = p.repo_url.filter(|u| !u.trim().is_empty());
        let role = dispatch_role(p.role)?;
        if role.is_some() && (p.workers.is_some() || p.group.is_some()) {
            return Err("an attempt group takes no role; pass role with worker".into());
        }
        let group_only = p.samples.is_some() || p.base.is_some() || p.handoff.is_some();
        match (p.worker, p.workers, p.group) {
            (Some(worker), None, None) => {
                if p.replaces.is_some() {
                    return Err("replaces needs group and workers".into());
                }
                if group_only {
                    return Err(
                        "samples, base and handoff are for an attempt group; pass them \
                                with workers, not worker"
                            .into(),
                    );
                }
                let opts = JobOptions {
                    repo_url,
                    role,
                    ..Default::default()
                };
                out(self
                    .dispatcher
                    .dispatch_opts(&p.task, &worker, &dir, opts)
                    .await
                    .map(|j| JobOrGroup::Job(Box::new(j))))
            }
            (None, Some(workers), None) => {
                if p.replaces.is_some() {
                    return Err("replaces needs group".into());
                }
                let args = GroupArgs {
                    workers,
                    samples: p.samples,
                    base: p.base,
                    handoff: p.handoff.unwrap_or_default(),
                    repo_url,
                };
                out(self
                    .dispatcher
                    .dispatch_group(&client.tracker, &p.task, &dir, args)
                    .await
                    .map(|g| JobOrGroup::Group(Box::new(g))))
            }
            (None, None, Some(group)) => {
                if p.replaces.is_some() {
                    return Err("replaces needs workers".into());
                }
                if group_only || repo_url.is_some() {
                    return Err(
                        "samples, base, handoff and repo_url are set when a group is \
                                made; pass group alone"
                            .into(),
                    );
                }
                out(self
                    .dispatcher
                    .dispatch_slot(&client.tracker, &p.task, &group)
                    .await
                    .map(|g| JobOrGroup::Group(Box::new(g))))
            }
            (None, Some(workers), Some(group)) => {
                if group_only || repo_url.is_some() {
                    return Err(
                        "samples, base, handoff and repo_url are set when a group is \
                                made; pass group with workers (and optional replaces) alone"
                            .into(),
                    );
                }
                out(self
                    .dispatcher
                    .add_slots(&client.tracker, &p.task, &group, workers, p.replaces)
                    .await
                    .map(|g| JobOrGroup::Group(Box::new(g))))
            }
            (None, None, None) => Err(
                "pass worker for one job, workers for an attempt group, or group for a \
                     group's next slot, or group with workers to add slots"
                    .into(),
            ),
            _ => Err(
                "worker cannot be combined with workers or group; to add slots or re-run a \
                 job in a group, pass group with workers"
                    .into(),
            ),
        }
    }

    #[tool(
        description = "A job's state, an attempt group's (pass its id: its state, jobs, planned slots, the newest dispatch error and, in needs_lead, why no next job will start), or every job on this machine (unfinished, or finished in the last 24 hours) if job is omitted. Jobs run in their own supervisor processes, so this sees jobs dispatched by any session and after a restart. phase says where the job is (queued, starting, running, finishing, uploading, done, ...) and end why it ended. A job stays running after the worker exits while its work is pushed and handed off and its attempt is uploaded. The upload alone can take about nine minutes, and while the server does not answer, each server call during that time is retried for up to 15 minutes, and the release and the upload can each make several such calls. The task is released by then, unless the release ran out of retries, in which case the job's error says so and the next client start completes it."
    )]
    async fn job_status(
        &self,
        Parameters(p): Parameters<JobStatusParams>,
    ) -> Result<Json<JobStatus>, String> {
        // A dispatched worker's own client reads the state files but starts
        // no recovery.
        let find = self.worker_job.is_none();
        if let Some(id) = p.job.as_deref().filter(|j| autobahn_types::is_group_id(j)) {
            let group = self
                .dispatcher
                .group_view(&self.client().tracker, id, Vec::new())
                .await
                .map_err(|e| format!("{e:#}"))?;
            let mut jobs = Vec::new();
            for j in group.jobs.iter().filter(|j| j.phase != "absent") {
                if let Ok(j) = self.dispatcher.job_with(&j.id, find).await {
                    jobs.push(j);
                }
            }
            return Ok(Json(JobStatus {
                items: crate::brief::job_views(jobs, false, p.detail),
                group: Some(group),
            }));
        }
        let single = p.job.is_some();
        let jobs = match p.job {
            Some(id) => vec![
                self.dispatcher
                    .job_with(&id, find)
                    .await
                    .map_err(|e| format!("{e:#}"))?,
            ],
            None => self.dispatcher.jobs_with(find).await,
        };
        let items = crate::brief::job_views(jobs, single, p.detail);
        Ok(Json(JobStatus { items, group: None }))
    }

    #[tool(
        description = "Wait for a job on this machine to finish, up to timeout_seconds (max 600), then return its state. With an attempt group's id, waits until one of its jobs ends, the group is no longer open, or it needs the lead; returned says which. Works for a job dispatched by any session. A job stays running after the worker exits while its work is pushed and handed off and its attempt is uploaded. The upload alone can take about nine minutes, and while the server does not answer, each server call during that time is retried for up to 15 minutes, and the release and the upload can each make several such calls. The task is released by then, unless the release ran out of retries, in which case the job's error says so and the next client start completes it."
    )]
    async fn wait_job(
        &self,
        Parameters(p): Parameters<WaitParams>,
    ) -> Result<Json<JobOrGroup>, String> {
        let secs = p.timeout_seconds.unwrap_or(300).clamp(1, 600);
        let timeout = std::time::Duration::from_secs(secs);
        let find = self.worker_job.is_none();
        if autobahn_types::is_group_id(&p.job) {
            return out(self
                .dispatcher
                .wait_group(&self.client().tracker, &p.job, timeout, find)
                .await
                .map(|g| JobOrGroup::Group(Box::new(g))));
        }
        out(self
            .dispatcher
            .wait_with(&p.job, timeout, find)
            .await
            .map(|j| JobOrGroup::Job(Box::new(j))))
    }

    #[tool(
        description = "Stop a job on this machine, whichever session dispatched it. A queued job is removed from its queue and its task released; a running worker and its process group are killed, and what the worker left is still pushed and handed off. It has no effect once the worker has exited. Waits up to 60 s for the job to end. With an attempt group's id: abandons the group on the server, so no later slot starts, then stops its running job. To end one job of a group and go on with the next slot, pass the job's id."
    )]
    async fn cancel_job(
        &self,
        Parameters(p): Parameters<JobParams>,
    ) -> Result<Json<JobOrGroup>, String> {
        self.refuse_in_worker("cancel_job")?;
        if autobahn_types::is_group_id(&p.job) {
            return out(self
                .dispatcher
                .cancel_group(&self.client().tracker, &p.job)
                .await
                .map(|g| JobOrGroup::Group(Box::new(g))));
        }
        out(self
            .dispatcher
            .cancel(&p.job)
            .await
            .map(|j| JobOrGroup::Job(Box::new(j))))
    }

    #[tool(
        description = "Keep a running job's worker from being stopped for at least `minutes` more (1-1440), within its max_minutes cap. The supervisor stops a worker that shows no progress (output, a commit, a change to its handoff file, or a running tool call) for its idle_timeout_minutes, and any worker at its max_minutes. Use it before a step that will print nothing for longer than the idle timeout, such as waiting on a long remote test run. A dispatched worker may call it for its own job and omit job. Returns the job with its new deadline_ms; a warning says when the cap cut the extension or the supervisor did not apply it."
    )]
    async fn extend_job(
        &self,
        Parameters(p): Parameters<ExtendParams>,
    ) -> Result<Json<Job>, String> {
        let id = extend_target(self.worker_job.as_deref(), p.job)?;
        out(self.dispatcher.extend(&id, p.minutes).await)
    }

    #[tool(
        description = "The cumulative token usage of a Claude Code subagent on this machine (an agent started with the Agent tool), read from its whole transcript under the Claude Code profile (CLAUDE_CONFIG_DIR, else ~/.claude). To record a review, call this server's review_attempt with reviewer_agent_id instead: it counts only the agent's messages since its last recorded review, where this tool counts every round again. cost_usd is notional, from list prices, and absent for a model whose price is not known."
    )]
    async fn subagent_usage(
        &self,
        Parameters(p): Parameters<SubagentUsageParams>,
    ) -> Result<Json<crate::review_usage::SubagentUsage>, String> {
        let profile = claude_profile()?;
        out(tokio::task::spawn_blocking(move || {
            crate::review_usage::subagent_usage(
                std::path::Path::new(&profile),
                &p.agent_id,
                p.session_id.as_deref(),
            )
        })
        .await
        .map_err(anyhow::Error::from)
        .and_then(|r| r))
    }

    #[tool(
        description = "Record a review of a worker's attempt (the server's review_attempt) with the reviewer's token usage. Pass reviewer_agent_id, the Claude Code subagent that reviewed (the agent id in the Agent tool's result): the usage recorded is that agent's messages since its last recorded review, read from its transcript under CLAUDE_CONFIG_DIR (else ~/.claude), so a re-review by the same agent through SendMessage counts only the new round. With a held token the review is refused when lead usage of that agent was recorded since its last review, as recording it removes that lead usage; a trusted actor must record it. A reviewer that is not a subagent on this machine: pass usage. A review with no reviewer usage to record (the lead reviewed in its own turns): pass no_usage_reason. One of the three is required. The other arguments are the server's review_attempt's: verdict, findings, claims (every Done and Decisions claim in the worker's handoff, checked), agent with model, and so on. Returns the server's acknowledgement, the usage and the transcript window recorded."
    )]
    async fn review_attempt(
        &self,
        Parameters(p): Parameters<crate::review_usage::ReviewArgs>,
    ) -> Result<Json<crate::review_usage::ReviewRecorded>, String> {
        self.refuse_in_worker("review_attempt")?;
        let profile = claude_profile()?;
        out(self
            .client()
            .review_attempt(std::path::Path::new(&profile), p)
            .await)
    }

    #[tool(
        description = "Record which attempt of a finished (or abandoned) attempt group goes forward (the server's select_attempt). chosen is an attempt id, or null for none. Review every succeeded attempt first (review_attempt); only attempts that succeeded, were not replaced and whose newest review is accept can be chosen or ranked. ranking is tiers of attempt ids, best first, listing every accepted attempt with chosen in the first tier; it is required when three or more are accepted. With a chosen attempt, its commit and handoff become the task's current handoff, so pickup and dispatch start from it; with null the task goes to ready, and if the handoff of this group's earlier selection is still the current one, a handoff at the group's base replaces it. Deletes nothing (complete deletes the group's branches once the chosen one is merged); calling again records a new selection that replaces the last. Refused while the task has a lease or another open group, on a group older than the task's newest group (ignoring a newer group abandoned with no attempt and every slot canceled), and for an actor that cannot accept or that ran a job of the group."
    )]
    async fn select_attempt(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<SelectAttemptParams>,
    ) -> Result<Json<SelectionAck>, String> {
        self.refuse_in_worker("select_attempt")?;
        let given = codex_model(&ctx.meta).unwrap_or(p.model);
        let model = crate::agy_models::model_id(&self.client().agent, &given).await;
        out(self
            .client()
            .select_attempt(SelectAttemptArgs {
                group: p.group,
                chosen: p.chosen,
                ranking: p.ranking,
                reason: p.reason,
                agent: p.agent,
                model,
            })
            .await)
    }

    #[tool(
        description = "How deep the review of a worker's attempt should be, from its diff and the task's reviews (docs/design.md, \"Review tiers\"). Diffs base (the job's base_commit) to head (default HEAD). T2 (full: every cs:review mandate) when head does not contain base, a changed path matches an always-full glob, a changed line of a file that is not a doc contains an always-full identifier (push, delete, lock, token code), the changed lines of a text file could not be read, a test file is deleted, the repository's .autobahn/review-tiers.toml changes, or an earlier attempt of the task was rejected (or the task has 100 attempts, the most list_attempts returns); else T0 (mechanical: lockfiles, manifest version lines, the changelog; waived only with the owner's agreement, else reviewed at T1); else T1 (light: claims against the diff, a mutation check of every changed test, merge and gates) when only docs and tests outside src/ changed; else T2. The rules are built-in defaults plus .autobahn/review-tiers.toml read at base. use_tier is the tier to review at: tier when client.toml's [review] tiers is on, else T2. Pass prompt_template (or tier) to review_attempt. Returns the tier, use_tier, the reasons and each file's class."
    )]
    async fn review_tier(
        &self,
        Parameters(p): Parameters<crate::review_tier::TierArgs>,
    ) -> Result<Json<crate::review_tier::TierResult>, String> {
        let cfg = self.dispatcher.current_config().review.clone();
        out(self.client().review_tier(p, &cfg).await)
    }

    #[tool(
        description = "Record this lead session's token usage for a project: reads the session's transcript - Claude Code's under the profile (CLAUDE_CONFIG_DIR, else ~/.claude), or, for a lead running under pi, pi's session file (*_<session id>.jsonl in PI_CODING_AGENT_SESSION_DIR or one level down when that is set, else in <agent dir>/sessions/*/ with the agent dir from PI_CODING_AGENT_DIR, else ~/.pi/agent; a session stored elsewhere with pi's --session-dir or sessionDir setting is not found) - after the last message already recorded, and the transcripts of its subagents (<session>/subagents/agent-*.jsonl: reviewers, watchers, searches), each after its own mark, and sends counts only, one window per UTC day and model, as project-level rows. A subagent's messages already counted on one of its reviews are not counted again, and a review recorded later takes back the agent's windows it covers. Calling it again sends only newer messages, so it never counts a message twice; in a forked pi session, the messages copied from its parent are not counted (they count when the session they came from is recorded, by a call with its id). After the first call, this server records the session again every 10 minutes in the background until it exits, for the project of the latest call. Each recording renews the session's lead lease (lease_renewed says whether it held one), also with no new message, but the background one only while the session or one of its subagents has a message from the last 2 hours. A session_id given is recorded as given. Under pi, session_id is required: run `echo $PI_SESSION_ID` with the shell tool and pass the result, because pi does not give its MCP servers the session id. With none, the default session is CLAUDE_CODE_SESSION_ID, and the session recorded is the one whose transcript holds this call (Claude Code sends the call's tool-use id), and when that is not the default (after /clear), the default's new messages are recorded first and the result names it in switched_from. With no tool-use id, or no single transcript holding it, the default is recorded and the note says so. Under pi there is no default, and a call without session_id fails. The background recorder follows the session recorded. Call it at the start of a lead session and at lead-suspend. cost_usd is notional, from list prices; for a pi transcript it is the cost pi reports."
    )]
    async fn record_lead_usage(
        &self,
        meta: rmcp::model::RequestMetaObject,
        Parameters(p): Parameters<RecordLeadUsageParams>,
    ) -> Result<Json<crate::lead_usage::LeadUsageResult>, String> {
        if let Some(job) = &self.worker_job {
            return Err(format!(
                "record_lead_usage is refused: this process was started by dispatch (job {job}); \
                 a worker's usage is recorded with its attempt"
            ));
        }
        let profile = PathBuf::from(claude_profile()?);
        // Not PI_SESSION_ID: pi sets it for the commands its shell tool
        // runs, not for the MCP servers it starts, so one set here was
        // inherited from another pi session (AB-2241).
        //
        // A pi started from a Claude Code shell also inherits that session's
        // CLAUDE_CODE_SESSION_ID, so a call from pi has no default session.
        // It is from pi when the client is registered with `--agent pi`, or
        // when PI_CODING_AGENT, which pi sets for its children, is set and
        // the call lacks the tool-use id Claude Code sends.
        let set = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let from_pi = self.client().agent == "pi"
            || (set("PI_CODING_AGENT").is_some() && claude_tool_use_id(&meta).is_none());
        let env_session = set("CLAUDE_CODE_SESSION_ID").filter(|_| !from_pi);
        self.record_lead_usage_with(profile, env_session, &meta, p)
            .await
    }

    #[tool(
        description = "Claim a task and check out the commit its latest handoff points at; with no handoff commit, put the repository on the task branch task/<ref in lowercase>. Returns the full latest handoff (read it first) and the task; detail full keeps the task's creator and timestamps."
    )]
    async fn pickup(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<PickupParams>,
    ) -> Result<Json<PickupResult>, String> {
        self.refuse_in_worker("pickup")?;
        let detail = p.detail.unwrap_or(Detail::Brief);
        let memory_enabled = self.dispatcher.current_config().memory.enabled;
        out(self
            .client()
            .pickup(PickupArgs {
                task: p.task,
                model: model(&self.client().agent, p.model, &ctx).await,
                session_id: session_id(p.session_id, &ctx),
                lease_minutes: p.lease_minutes,
                repo_path: p.repo_path,
                memory_enabled,
                take_over: p.take_over.unwrap_or(false),
            })
            .await
            .map(|mut r| {
                if detail == Detail::Brief {
                    r.task = crate::brief::brief_claim_task(&r.task);
                }
                r
            }))
    }
}

impl Mcp {
    /// [`Mcp::record_lead_usage`] with the profile directory and the
    /// session id from the environment (`CLAUDE_CODE_SESSION_ID`) passed
    /// in, so a test sets neither in the process environment.
    async fn record_lead_usage_with(
        &self,
        profile: PathBuf,
        env_session: Option<String>,
        meta: &serde_json::Map<String, serde_json::Value>,
        p: RecordLeadUsageParams,
    ) -> Result<Json<crate::lead_usage::LeadUsageResult>, String> {
        let given = p.session_id.filter(|s| !s.is_empty());
        let session = given
            .clone()
            .or_else(|| env_session.filter(|s| !s.is_empty()))
            .ok_or(
                "no session_id given, and there is no Claude Code session to default to; under \
                 pi, run `echo $PI_SESSION_ID` with the shell tool and pass the result as session_id",
            )?;
        // A session id from the environment is the session this process
        // started with, which stops being the one Claude Code writes after
        // /clear: the client records the transcript holding this call's
        // tool-use id when that is another session's (AB-179). A session_id
        // the caller passed is recorded as given.
        let r = if given.is_some() {
            self.client()
                .record_lead_usage(&profile, &p.project, &session)
                .await
        } else {
            let tool_use = claude_tool_use_id(meta);
            self.client()
                .record_lead_usage_default(&profile, &p.project, &session, tool_use.as_deref())
                .await
        };
        if let Ok(r) = &r {
            self.start_lead_cadence(profile, p.project, &session, r.session_id.clone());
        }
        out(r)
    }
}

/// The Claude Code profile directory: CLAUDE_CONFIG_DIR, else ~/.claude.
fn claude_profile() -> Result<String, String> {
    let get = |k: &str| std::env::var(k).ok();
    crate::jobfiles::profile_dir(get("CLAUDE_CONFIG_DIR").as_deref(), get("HOME").as_deref())
        .ok_or_else(|| "neither CLAUDE_CONFIG_DIR nor HOME is set".to_string())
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
        .with_instructions(build_instructions(self.worker_job.is_some()))
    }
}

/// The instructions: static text only. A process that is not a headless
/// worker also gets the dispatch guidance, which refers to `list_workers`
/// for the live worker list and policy.
fn build_instructions(is_worker: bool) -> String {
    let mut out = INSTRUCTIONS.to_string();
    if !is_worker {
        out.push_str("\n\n");
        out.push_str(DISPATCH_GUIDANCE);
    }
    out
}

/// The job `extend_job` acts on. A process started by dispatch
/// (`worker_job` set) may extend only its own job, and may omit the id; any
/// other caller must name one. A check on this process only, as in
/// `refuse_in_worker`: a worker running as the same user can still write a
/// request file into a control directory itself.
fn extend_target(worker_job: Option<&str>, job: Option<String>) -> Result<String, String> {
    match (worker_job, job) {
        (Some(own), None) => Ok(own.to_string()),
        (Some(own), Some(j)) if own == j => Ok(j),
        (Some(own), Some(j)) => Err(format!(
            "extend_job is refused: this process was started by dispatch for job {own} and may \
             extend only that job, not {j}"
        )),
        (None, Some(j)) => Ok(j),
        (None, None) => Err("extend_job needs a job id".to_string()),
    }
}

/// A dispatch's `role`, trimmed. A blank one is refused: read as no role, it
/// would run the job with its worker's own token.
fn dispatch_role(role: Option<String>) -> Result<Option<String>, String> {
    match role.map(|r| r.trim().to_string()) {
        Some(r) if r.is_empty() => Err("role is blank; name a role or omit it".into()),
        r => Ok(r),
    }
}

#[cfg(test)]
mod tests {
    use super::{INSTRUCTIONS, build_instructions, dispatch_role, extend_target};
    use crate::config::{Billing, Config, WorkerConfig};
    use crate::dispatch::Dispatcher;

    fn dispatcher_with(cfg: Config, env: Vec<(String, String)>) -> std::sync::Arc<Dispatcher> {
        Dispatcher::new(cfg, "http://x".into(), "/tmp/x".into(), env, None)
    }

    fn worker(notes: Option<&str>) -> WorkerConfig {
        WorkerConfig {
            agent: "pi".into(),
            model: Some("qwen".into()),
            billing: Billing::Local,
            subscription: None,
            api_credit: None,
            headless: true,
            command: vec!["SECRETCMD".into(), "{prompt}".into()],
            token: Some("SECRETTOKEN".into()),
            token_env: None,
            env: vec!["SECRETENV".into()],
            set_env: Default::default(),
            set_env_from_file: Default::default(),
            max_minutes: None,
            idle_timeout_minutes: None,
            result_grace_seconds: None,
            max_jobs: None,
            gateway: false,
            needs_lease: false,
            notes: notes.map(String::from),
            trajectory_format: None,
            trajectory_stdout: false,
            attribution: None,
            model_name: None,
            autobahn_mcp_servers: None,
        }
    }

    fn dispatcher() -> std::sync::Arc<Dispatcher> {
        let mut cfg = Config {
            dispatch_policy: Some("after one rejection, dispatch to claude".into()),
            ..Default::default()
        };
        cfg.workers
            .insert("pi-local".into(), worker(Some("good at small edits")));
        let mut refused = worker(Some("REFUSEDNOTE"));
        refused.headless = false;
        cfg.workers.insert("interactive".into(), refused);
        Dispatcher::new(cfg, "http://x".into(), "/tmp/x".into(), vec![], None)
    }

    #[test]
    fn a_blank_role_is_refused() {
        assert_eq!(dispatch_role(None), Ok(None));
        assert_eq!(
            dispatch_role(Some(" lead ".into())),
            Ok(Some("lead".into()))
        );
        for r in ["", "  "] {
            assert!(dispatch_role(Some(r.into())).unwrap_err().contains("blank"));
        }
    }

    #[test]
    fn a_worker_may_extend_only_its_own_job() {
        assert_eq!(extend_target(Some("j1"), None).unwrap(), "j1");
        assert_eq!(extend_target(Some("j1"), Some("j1".into())).unwrap(), "j1");
        let e = extend_target(Some("j1"), Some("j2".into())).unwrap_err();
        assert!(e.contains("only that job"), "{e}");
        assert_eq!(extend_target(None, Some("j2".into())).unwrap(), "j2");
        assert!(extend_target(None, None).is_err());
    }

    /// A client may never read the instructions again, so they hold no
    /// config: no worker, model, note or policy text, however client.toml
    /// reads.
    #[test]
    fn instructions_hold_no_client_toml_content() {
        for is_worker in [false, true] {
            let s = build_instructions(is_worker);
            for fact in [
                "pi-local",
                "qwen",
                "good at small edits",
                "after one rejection, dispatch to claude",
                "REFUSEDNOTE",
                "interactive",
            ] {
                assert!(!s.contains(fact), "{fact} in {s}");
            }
        }
    }

    #[test]
    fn instructions_send_a_dispatcher_to_list_workers() {
        let s = build_instructions(false);
        assert!(s.contains("small, says what to change"), "{s}");
        assert!(
            s.contains("call list_workers") && s.contains("dispatch_policy"),
            "{s}"
        );
    }

    #[test]
    fn worker_process_gets_static_instructions_only() {
        let s = build_instructions(true);
        assert_eq!(s, INSTRUCTIONS);
        assert!(!s.contains("When to dispatch"), "{s}");
    }

    #[test]
    fn list_workers_returns_workers_and_policy() {
        let l = dispatcher().current_workers();
        let pi = l.items.iter().find(|w| w.name == "pi-local").unwrap();
        assert!(pi.dispatchable);
        assert_eq!(pi.notes.as_deref(), Some("good at small edits"));
        assert_eq!(
            l.dispatch_policy.as_deref(),
            Some("after one rejection, dispatch to claude")
        );
        let refused = l.items.iter().find(|w| w.name == "interactive").unwrap();
        assert!(!refused.dispatchable);
        let json = serde_json::to_string(&l).unwrap();
        for secret in ["SECRETTOKEN", "SECRETENV", "SECRETCMD"] {
            assert!(!json.contains(secret), "{secret} in {json}");
        }
    }

    #[test]
    fn a_blank_dispatch_policy_is_left_out_of_list_workers() {
        for p in ["", "  \n\t "] {
            let cfg = Config {
                dispatch_policy: Some(p.into()),
                ..Default::default()
            };
            let l = dispatcher_with(cfg, vec![]).current_workers();
            assert_eq!(l.dispatch_policy, None, "{p:?}");
            let json = serde_json::to_string(&l).unwrap();
            assert!(!json.contains("dispatch_policy"), "{json}");
        }
    }

    /// `pickup` and `checkpoint` go to the server named in client.toml now.
    #[test]
    fn the_tools_use_the_current_server() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("client.toml");
        std::fs::write(&path, "server = \"http://a.example:1\"\n").unwrap();
        let d = Dispatcher::with_options(
            Config::load(&path).unwrap(),
            "http://a.example:1".into(),
            dir.path().join("state"),
            vec![],
            None,
            crate::dispatch::Options {
                config_path: Some(path.clone()),
                ..Default::default()
            },
        );
        let client = crate::Client {
            tracker: crate::tracker::Tracker::new("http://a.example:1", "t"),
            agent: "claude-code".into(),
            default_dir: dir.path().to_path_buf(),
            machine: None,
            state_dir: None,
        };
        let mcp = super::Mcp::new(client, d, None);
        assert_eq!(mcp.client().tracker.base(), "http://a.example:1");
        std::fs::write(&path, "server = \"http://b.example:2/\"\n").unwrap();
        assert_eq!(mcp.client().tracker.base(), "http://b.example:2");
        assert_eq!(mcp.client().agent, "claude-code");
    }

    /// A process started by dispatch refuses record_lead_usage before it
    /// reads a transcript or calls the server: a worker's usage is stored
    /// with its attempt.
    #[tokio::test]
    async fn a_worker_process_refuses_record_lead_usage() {
        let dir = tempfile::tempdir().unwrap();
        let client = crate::Client {
            tracker: crate::tracker::Tracker::new("http://127.0.0.1:9", "t"),
            agent: "claude-code".into(),
            default_dir: dir.path().to_path_buf(),
            machine: None,
            state_dir: None,
        };
        let mcp = super::Mcp::new(
            client,
            dispatcher_with(Config::default(), vec![]),
            Some("job-1".into()),
        );
        let e = mcp
            .record_lead_usage(
                rmcp::model::RequestMetaObject::default(),
                rmcp::handler::server::wrapper::Parameters(super::RecordLeadUsageParams {
                    project: "WEB".into(),
                    session_id: Some("s1".into()),
                }),
            )
            .await
            .err()
            .expect("refused");
        assert!(e.contains("started by dispatch (job job-1)"), "{e}");
    }

    /// A process started by dispatch refuses review_attempt before it reads
    /// a reviewer's transcript or calls the server: the lead reviews the
    /// attempt, not the worker that wrote it.
    #[tokio::test]
    async fn a_worker_process_refuses_review_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let client = crate::Client {
            tracker: crate::tracker::Tracker::new("http://127.0.0.1:9", "t"),
            agent: "claude-code".into(),
            default_dir: dir.path().to_path_buf(),
            machine: None,
            state_dir: None,
        };
        let mcp = super::Mcp::new(
            client,
            dispatcher_with(Config::default(), vec![]),
            Some("job-1".into()),
        );
        let e = mcp
            .review_attempt(rmcp::handler::server::wrapper::Parameters(
                crate::review_usage::ReviewArgs {
                    task: "WEB-1".into(),
                    attempt: "6b000000-1-0".into(),
                    verdict: autobahn_types::Verdict::Accept,
                    findings: vec![],
                    claims: vec![],
                    corrected_handoff: None,
                    corrected_by: None,
                    agent: None,
                    prompt_template: None,
                    tier: None,
                    prompt_template_version: None,
                    reviewer_agent_id: Some("no-such-agent".into()),
                    reviewer_session_id: None,
                    usage: None,
                    no_usage_reason: None,
                },
            ))
            .await
            .err()
            .expect("refused");
        assert!(e.contains("started by dispatch (job job-1)"), "{e}");
    }

    /// One Claude Code assistant line: a tool call with `usage`, as the
    /// client's own tests read them back.
    fn claude_tool_use_line(id: &str, ts: &str) -> String {
        let mut s = format!(
            r#"{{"type":"assistant","timestamp":"{ts}","message":{{"id":"msg-1","model":"claude-opus-5-5","content":[{{"type":"tool_use","id":"{id}","name":"mcp__autobahn-client__record_lead_usage","input":{{"project":"WEB"}}}}],"usage":{{"input_tokens":1,"output_tokens":2,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}}"#
        );
        s.push_str("}\n");
        s
    }

    /// AB-190: the handler wires the background timer to the session the
    /// call *recorded*, not the one the environment named. A call whose
    /// `_meta` tool-use id is another session's switches away from the
    /// default and stops the default's timer, so nothing is left recording
    /// the session after /clear; the new session gets its own timer. A
    /// handler that called [`crate::lead_usage::LeadCadence::set`] instead
    /// of `follow` keeps the default's timer and this test is red.
    #[tokio::test]
    async fn a_call_that_switches_moves_the_timer_off_the_default() {
        // A live server, so the recording behind each call lands.
        let svc = autobahn_server::service::Service::open("sqlite::memory:")
            .await
            .unwrap();
        let alice = svc.create_user("alice", "Alice", false).await.unwrap();
        svc.create_customer(None, "acme", "Acme").await.unwrap();
        svc.add_member("acme", "alice").await.unwrap();
        svc.create_project(&alice, "acme", "WEB", "Website", "", None)
            .await
            .unwrap();
        let (_lead, tok) = svc
            .create_token("alice", Some("claude-code"), "")
            .await
            .unwrap();
        let app = autobahn_server::api::router(
            svc.clone(),
            autobahn_server::api::Config {
                allowed_hosts: vec![],
                metrics_exclude_projects: vec![],
                ui_exclude_projects: vec![],
                researcher_url: None,
                researcher_token: None,
                web_auth: None,
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        // The profile the handler reads, with the two sessions' transcripts.
        let profile = tempfile::tempdir().unwrap();
        let dir = profile.path().join("projects/-Users-x-repo");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("lead-1.jsonl"),
            claude_tool_use_line("toolu_default", "2026-12-10T01:00:00Z"),
        )
        .unwrap();
        std::fs::write(
            dir.join("lead-2.jsonl"),
            claude_tool_use_line("toolu_other", "2026-12-10T01:00:01Z"),
        )
        .unwrap();

        let client = crate::Client {
            tracker: crate::tracker::Tracker::new(&base, &tok),
            agent: "claude-code".into(),
            default_dir: profile.path().to_path_buf(),
            machine: None,
            state_dir: None,
        };
        // The dispatcher's server is what the client calls.
        let dispatcher = Dispatcher::new(Config::default(), base, "/tmp/x".into(), vec![], None);
        let mcp = super::Mcp::new(client, dispatcher, None);
        // The profile and the session this process started with are passed
        // in, as the tool handler reads them from the environment.
        let call = |tool_use_id: &str| {
            let (mcp, meta) = (&mcp, meta_of(tool_use_id));
            let profile = profile.path().to_path_buf();
            async move {
                mcp.record_lead_usage_with(
                    profile,
                    Some("lead-1".into()),
                    &meta,
                    super::RecordLeadUsageParams {
                        project: "WEB".into(),
                        session_id: None,
                    },
                )
                .await
            }
        };

        // The first call is held by the default: it records the default, and
        // its timer follows the default (generation 1).
        let r = call("toolu_default").await.unwrap();
        assert_eq!(r.0.session_id, "lead-1", "{}", r.0.note);
        assert_eq!(r.0.switched_from, None);
        assert_eq!(
            mcp.lead_cadence.project("lead-1", 1).as_deref(),
            Some("WEB")
        );

        // The second is held by another session: the default's timer stops.
        let r = call("toolu_other").await.unwrap();
        assert_eq!(r.0.session_id, "lead-2", "{}", r.0.note);
        assert_eq!(r.0.switched_from.as_deref(), Some("lead-1"));
        assert_eq!(
            mcp.lead_cadence.project("lead-1", 1),
            None,
            "the default's timer stopped after the switch"
        );
        assert_eq!(
            mcp.lead_cadence.project("lead-2", 2).as_deref(),
            Some("WEB")
        );
    }

    /// A request `_meta` holding Claude Code's tool-use id, as it arrives.
    fn meta_of(tool_use_id: &str) -> rmcp::model::RequestMetaObject {
        serde_json::from_value(serde_json::json!({"claudecode/toolUseId": tool_use_id})).unwrap()
    }

    #[test]
    fn instructions_keep_a_headless_worker_off_the_lease() {
        assert!(
            INSTRUCTIONS.contains("If you are a headless worker started by dispatch")
                && INSTRUCTIONS.contains(
                    "Do not call pickup, checkpoint, complete, dispatch, review_attempt or select_attempt"
                ),
            "{INSTRUCTIONS}"
        );
    }

    #[test]
    fn select_attempt_params_require_chosen_key() {
        let missing = serde_json::from_value::<super::SelectAttemptParams>(serde_json::json!({
            "group": "g19a2b3c4-100-1-0a1b2c3d",
            "reason": "because",
            "model": "claude-opus-5-5",
        }));
        assert!(missing.is_err(), "missing chosen must be rejected");

        let null_chosen = serde_json::from_value::<super::SelectAttemptParams>(serde_json::json!({
            "group": "g19a2b3c4-100-1-0a1b2c3d",
            "chosen": null,
            "reason": "neither",
            "model": "claude-opus-5-5",
        }))
        .unwrap();
        assert_eq!(null_chosen.chosen, None);
        assert_eq!(null_chosen.agent, None);

        let some_chosen = serde_json::from_value::<super::SelectAttemptParams>(serde_json::json!({
            "group": "g19a2b3c4-100-1-0a1b2c3d",
            "chosen": "att-1",
            "ranking": [["att-1"], ["att-2"]],
            "reason": "att-1 wins",
            "agent": "codex",
            "model": "gpt-6.1-sol",
        }))
        .unwrap();
        assert_eq!(some_chosen.chosen.as_deref(), Some("att-1"));
        assert_eq!(some_chosen.agent.as_deref(), Some("codex"));
        assert_eq!(
            some_chosen.ranking,
            Some(vec![vec!["att-1".to_string()], vec!["att-2".to_string()]])
        );
    }
}
