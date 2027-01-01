//! Headless workers. `dispatch` claims a task as the worker's actor and
//! starts a detached supervisor process for the job (`run-job`, see
//! [`crate::supervisor`]), which puts a git worktree for it under the state
//! directory, starts the worker there, renews the lease while it runs, then
//! commits and pushes what the worker left and releases the task with the
//! worker's handoff. `dispatch` returns once the job is queued, its worker
//! started, or its start failed.
//!
//! Each worker runs in its own process group, and cancel, timeout and exit
//! all kill the whole group, so a wrapper script's children do not keep
//! running (and keep using the subscription) after the job ends.
//!
//! Jobs live in their supervisor processes, not in this one, and their
//! state is in `<state_dir>/supervisors/<id>/state.json`, so any client on
//! the state directory can see, wait on and cancel them, and they survive
//! the client that dispatched them. A supervisor that dies is found by the
//! next client that looks; a recovery process kills what is left of the job
//! and may release the task. The state it releases into depends on the
//! phase the supervisor died in and on the state the task was dispatched
//! from (`docs/design.md`, "Job supervisors", subsection 2).

use std::collections::BTreeMap;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use autobahn_types::memory::{DeliveredMemory, MemoryArm, MemoryFetchStatus, MemorySurface};
use autobahn_types::{
    AgentInfo, Attempt, CodeRef, Handoff, HandoffReview, NewAttempt, NewHandoff, REVIEW_MAX_ITEMS,
    TextSource, Verdict, cut_review_text, redact_repo_url, served, usage,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::{Billing, Config, PushConfig, WorkerConfig};
use crate::git::{HandoffCommit, PushTarget, Repo, ScopedValue, normalize_url};
use crate::groups::GroupFile;
use crate::jobfiles::{self, CANCEL_FILE, LOCK_FILE, Layout, Owner, Phase, Spec, State};
use crate::procs;
use crate::roles::{self, JobAuth, RoleDispatch, StoredTokens};
use crate::shared_state::{self, Isolation};
use crate::supervisor::{self, Hooks, Payload};
use crate::tracker::{RetryPolicy, Tracker};

/// How to fix a refusal for a worker `env` variable the client lacks.
const MISSING_ENV_FIX: &str = "set them in the environment this command runs in (for a \
     timer, its EnvironmentFile or EnvironmentVariables), or remove them from the worker's \
     env in client.toml";

/// Environment variables every worker gets, if set in the client process.
/// Everything else is dropped unless the worker config names it.
pub const BASE_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TERM",
    "TMPDIR",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
];

/// Where an attempt that could not be uploaded is kept, in its job directory.
pub const PENDING_ATTEMPT_FILE: &str = "attempt.pending.json";
/// A role job's pending attempt. Clients 0.1.34 and earlier do not read this
/// name, so they cannot upload it with the worker's own token, which the
/// server refuses, and set it aside.
pub const ROLE_PENDING_ATTEMPT_FILE: &str = "role-attempt.pending.json";

/// The name of a pending attempt, for a job with a role or without.
pub fn pending_attempt_name(role: bool) -> &'static str {
    match role {
        true => ROLE_PENDING_ATTEMPT_FILE,
        false => PENDING_ATTEMPT_FILE,
    }
}

/// The pending attempt in `dir` under the name it has, or
/// [`PENDING_ATTEMPT_FILE`] when there is none.
pub fn pending_attempt_in(dir: &Path) -> PathBuf {
    let role = dir.join(ROLE_PENDING_ATTEMPT_FILE);
    match role.is_file() {
        true => role,
        false => dir.join(PENDING_ATTEMPT_FILE),
    }
}
/// Where a pending attempt the server refused for good is moved, so later
/// client starts do not send it again.
pub const REJECTED_ATTEMPT_FILE: &str = "attempt.rejected.json";
/// Waits between the retries of an attempt upload, after the first try.
const DEFAULT_UPLOAD_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(2),
    Duration::from_secs(10),
    Duration::from_secs(30),
];

/// Lease taken for a worker; renewed while it runs.
pub(crate) const LEASE_MINUTES: i64 = 60;
/// How long a retried dispatch waits for the recovery of the interrupted
/// dispatch it found on the task. That recovery makes one `get_task` and at
/// most one `release_task`, each with the 15-minute supervisor budget, so a
/// slow server can outlast this; the retry then refuses as before.
const INTERRUPTED_DISPATCH_WAIT: Duration = Duration::from_secs(30);
/// How long `dispatch` retries a held task lock when no unfinished job is
/// on the task (`Dispatcher::take_task_lock`).
const TASK_LOCK_WAIT: Duration = Duration::from_secs(5);
pub(crate) const RENEW_EVERY: Duration = Duration::from_secs(10 * 60);
/// How much of the worker's log is used as the handoff when it wrote none.
const LOG_TAIL_BYTES: usize = 8 * 1024;
/// The server's limit on a handoff body.
const MAX_HANDOFF_BODY: usize = 64 * 1024;
/// Handoff bodies are cut to this, under the server's limit.
const MAX_BODY: usize = 62 * 1024;
/// How much of `stdout.jsonl` is read looking for the worker's last result
/// line. Claude Code writes its result line last; if more than a MiB follows
/// it, it is not found and the caller uses the tail of the file.
const STREAM_RESULT_TAIL_BYTES: u64 = 1024 * 1024;
/// A handoff file up to this size is used and cut to MAX_BODY; a longer one
/// is not used and the fallback body is written instead.
pub(crate) const HANDOFF_FILE_BYTES: u64 = 4 * MAX_HANDOFF_BODY as u64;
/// Largest prompt passed as a command-line argument. Linux limits a single
/// argument to 128 KiB; a longer prompt needs a stdin-mode command.
pub(crate) const MAX_ARG_PROMPT: usize = 96 * 1024;
/// Where the worker writes its handoff, relative to the worktree root. The
/// supervisor reads it and deletes it before committing, so it never lands
/// in the task's branch. A relative name, because a model given an absolute
/// path outside its working directory has written it as a relative one.
pub const HANDOFF_FILE: &str = ".autobahn-handoff.md";

/// What the worktree's path is replaced with in a recorded trajectory.
pub const WORKDIR_PLACEHOLDER: &str = "/workspace";

/// What the job directory's path (`AUTOBAHN_JOB_DIR`, which holds the
/// worktree and the trajectory directory) is replaced with in a recorded
/// trajectory.
pub const JOBDIR_PLACEHOLDER: &str = "/job";
/// Set in a worker's environment to [`JOB_TARGET_DIR`] in its job
/// directory, unless the worker's `env` passes a value through.
pub const CARGO_TARGET_DIR_ENV: &str = "CARGO_TARGET_DIR";

/// Whether `env` is a dispatched worker's: `AUTOBAHN_WORKER` is set and not
/// empty. Such a client does not recover, resume or sweep other jobs.
pub fn in_worker<K: AsRef<str>, V: AsRef<str>>(env: &[(K, V)]) -> bool {
    env.iter()
        .any(|(k, v)| k.as_ref() == WORKER_ENV && !v.as_ref().is_empty())
}
/// The worker's cargo build directory, in the job directory.
pub const JOB_TARGET_DIR: &str = "target";
/// The rendered prompt, in the job directory.
pub const PROMPT_FILE: &str = "prompt.txt";
/// Directory in the job directory for the agent's own session record; the
/// worker command gets it as `{trajectory_dir}`.
pub const TRAJECTORY_DIR: &str = "trajectory";
/// The file in [`TRAJECTORY_DIR`] that holds the worker's stdout when its
/// config sets `trajectory_stdout`.
pub const TRAJECTORY_STDOUT_FILE: &str = "stdout.jsonl";

/// The start of the job warning written when the worker parked its task on
/// SystemsLab experiments.
pub const PARK_NOTE: &str = "the worker parked the task on SystemsLab experiment(s)";
/// How every job warning starts that says the trajectory did not go up with
/// the attempt. `gc` keeps the trajectory of a job with such a warning
/// until `job_dir_retention_days`, since the server has no copy.
pub const TRAJECTORY_LEFT_OUT: &str = "the trajectory was left out of the attempt";
/// Largest diff uploaded with an attempt.
const MAX_ATTEMPT_DIFF: usize = 2 * 1024 * 1024;
/// Largest trajectory uploaded with an attempt.
const MAX_ATTEMPT_TRAJECTORY: usize = 16 * 1024 * 1024;

/// Largest attempt request body, under the server's 48 MiB limit.
const MAX_ATTEMPT_BODY: usize = 44 * 1024 * 1024;
/// Longest trajectory line read for usage. A longer line is skipped, so
/// reading usage holds at most this much of a file.
const MAX_USAGE_LINE: usize = 16 * 1024 * 1024;
/// How long `dispatch` waits for the supervisor to report the job queued,
/// its worker started, or its start failed: the 300 s git timeout of `git
/// worktree add` plus a margin.
const DISPATCH_WAIT: Duration = Duration::from_secs(360);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Running,
    /// The worker exited 0 and its work was pushed and handed off.
    Succeeded,
    /// The worker failed, timed out or was canceled; what it left was still
    /// pushed and handed off where possible.
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Job {
    pub id: String,
    pub task: String,
    pub worker: String,
    pub agent: String,
    pub model: Option<String>,
    pub billing: Billing,
    pub state: JobState,
    /// Local branch in the worktree.
    pub branch: String,
    /// What the worktree started from: the handoff commit, or the remote's
    /// default branch when there was no handoff (HEAD, with a warning, if the
    /// default branch could not be found).
    pub base: String,
    /// Things the dispatching session should know, such as uncommitted
    /// changes that the worker does not see.
    pub warnings: Vec<String>,
    /// The job's worktree. Removed, with its local branch, once the job
    /// succeeds and its work is pushed (see `cleaned_up`); kept when the job
    /// fails, for inspection.
    pub worktree: PathBuf,
    /// Whether the worktree and local branch were removed.
    pub cleaned_up: bool,
    /// The repository the worktree belongs to.
    pub repo: PathBuf,
    pub log: PathBuf,
    pub exit_code: Option<i32>,
    /// Why the job failed, if it did.
    pub error: Option<String>,
    /// The pushed commit, once finished.
    pub code: Option<CodeRef>,
    /// The handoff recorded when the job finished.
    pub handoff: Option<Handoff>,
    /// The commit the worktree started from: diff from here to review.
    pub base_commit: String,
    /// The attempt recorded on the server, for `review_attempt`. The job
    /// stays running until the upload succeeds or its tries end: at most
    /// 42 s of waits plus four requests of up to 120 s each while the
    /// server answers, and up to 15 minutes of retries for each of the four
    /// while it does not. So a job that is no longer running has its
    /// attempt id, or a warning saying why not.
    pub attempt: Option<String>,
    /// Where the job is: `dispatching`, `queued`, `starting`, `running`,
    /// `finishing`, `stopping`, `uploading`, `recovering` or `done`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    /// The attempt group the job belongs to, and the slot it fills.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_slot: Option<i64>,
    /// The factory role the job was dispatched with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Why the job ended, once `done`: `succeeded`, `failed`, `timed_out`,
    /// `canceled`, `start_failed`, `terminated` or `supervisor_lost`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<String>,
    /// For a queued job, its place in its worker's queue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<QueueView>,
    /// While the worker runs: when the supervisor stops it, in ms since the
    /// epoch. It is the last progress plus the worker's
    /// `idle_timeout_minutes`, or a later `extend_job` deadline, and never
    /// later than `max_deadline_ms`; with `idle_timeout_minutes = 0` it is
    /// `max_deadline_ms`. Progress moves it later.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_ms: Option<u64>,
    /// While the worker runs: the hard cap, its start plus `max_minutes`,
    /// in ms since the epoch. `extend_job` cannot move the deadline past it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_deadline_ms: Option<u64>,
    /// When the supervisor last saw the worker make progress, in ms since
    /// the epoch, checked every 10 s.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_progress_ms: Option<u64>,
    /// What that progress was: `started`, `output` (the log or the
    /// trajectory grew), `commit`, `handoff` (the handoff file changed) or
    /// `tool_call` (a child of the worker in another process group is
    /// running). `extend_job` moves `deadline_ms` and is not progress.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_progress: Option<String>,
    /// Whether the supervisor stopped the worker after its final `result`
    /// event because the process had not exited within its
    /// `result_grace_seconds` (a `claude-stream-json` worker only). The
    /// job's end then comes from that event, and a warning says how the
    /// worker was stopped.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stopped_after_result: bool,
}

/// A queued job's place in its worker's queue.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct QueueView {
    /// 1 for the next job to start.
    pub position: u32,
    /// The queued jobs of the same worker ahead of this one.
    pub ahead: Vec<String>,
    /// The worker's `max_jobs`; 0 for a worker without one, whose job is
    /// queued only by the host gate.
    pub slots: u32,
    /// The jobs of the same worker holding a slot.
    pub running: Vec<String>,
    /// Why the host gate (`[host]`, AB-4231) holds the job, naming the gate
    /// and its reading; absent when it does not hold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_by: Option<String>,
}

/// `Ok(job)` for a job that ended, or its error for a failed start.
fn done_result(st: &State) -> Result<Job> {
    if st.end == Some(jobfiles::End::StartFailed) {
        bail!(
            "{}",
            st.job
                .error
                .clone()
                .unwrap_or_else(|| "the job's start failed".into())
        );
    }
    Ok(st.job_view())
}

/// Create `<path>.paused` and wait until `<path>` exists (a test hook).
///
/// `what` names the hook and what it holds, and goes into the error when
/// the release file never appears ([`crate::faults::HOOK_DEADLINE`]).
pub(crate) async fn pause_at(path: &Path, what: &str) -> Result<()> {
    crate::faults::wait_for_release(path, what).await
}

/// What `list_workers` shows: the config entry and whether policy lets it
/// run headless.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct WorkerInfo {
    pub name: String,
    pub agent: String,
    pub model: Option<String>,
    pub billing: Billing,
    pub dispatchable: bool,
    /// Why it cannot be dispatched, if it cannot.
    pub refused: Option<String>,
    pub notes: Option<String>,
}

pub mod scope;

/// Set in a dispatched worker's environment to the job id.
pub const WORKER_ENV: &str = "AUTOBAHN_WORKER";
/// Set in a `gateway = true` worker's environment to `[gateway].url`
/// (docs/inference-gateway.md, A2).
pub const GATEWAY_URL_ENV: &str = "AUTOBAHN_GATEWAY_URL";
/// Set in a `gateway = true` worker's environment to the token read from
/// `[gateway].token_file` when the task is dispatched
/// (docs/inference-gateway.md, A2).
pub const GATEWAY_TOKEN_ENV: &str = "AUTOBAHN_GATEWAY_TOKEN";
/// Set in every dispatched worker's environment to the server's ref for
/// the task (docs/inference-gateway.md, A3).
pub const TASK_ENV: &str = "AUTOBAHN_TASK";
/// Set in a dispatched worker's environment to the dispatching client's
/// state directory; `autobahn-client` reads it as `--state-dir`.
pub const STATE_DIR_ENV: &str = "AUTOBAHN_STATE_DIR";
/// Where `autobahn-client` reads its client.toml when set. Dispatch sets it
/// for a sandboxed worker to a copy without tokens (AB-2361).
pub const CONFIG_ENV: &str = "AUTOBAHN_CONFIG";

/// Test hooks that stay in the `dispatch` process (subsection 8). Honoured
/// only in debug builds.
#[derive(Debug, Clone, Default)]
pub struct DispatchHooks {
    /// After the lease check and before the control directory is created,
    /// create `<path>.paused` and wait until `<path>` exists.
    pub pause_before_claim: Option<PathBuf>,
    /// Return an error after the control directory is created, without
    /// releasing or cleaning up.
    pub stop_before_claim: bool,
    /// Return an error after the claim, without releasing or cleaning up.
    pub stop_after_claim: bool,
    /// The wait's first poll happens only once this path exists.
    pub dispatch_first_poll_after: Option<PathBuf>,
    /// Overrides the 360 s wait.
    pub dispatch_wait_ms: Option<u64>,
    /// Debug builds only: environment added to the Linux sandbox's checks
    /// and self-test (`AUTOBAHN_SANDBOX_RUN_MUTANT`, AB-2518).
    pub sandbox_env: Vec<(String, String)>,
    /// Debug builds only: a mutation of the Linux self-test's ruleset
    /// ([`crate::sandbox::mutate_selftest_spec`]).
    pub sandbox_selftest_mutant: Option<String>,
    /// Debug builds only: stands in for the subscription usage endpoint of
    /// the automatic-work budget (AB-2514).
    pub fake_usage: Option<crate::budget::FakeUsage>,
    /// Debug builds only: stands in for the cost endpoint of the API-credit
    /// guard (AB-3041).
    pub fake_credit: Option<crate::credit::FakeCredit>,
    /// Debug builds only: a group job's `list_projects` lookup, made for
    /// the warning about a repository none of the project's (AB-188),
    /// fails.
    pub project_lookup_fails: bool,
}

/// The client.toml a [`Dispatcher`] was built from.
struct ConfigSource {
    path: PathBuf,
    /// The file's text when the process started; `None` if it did not exist.
    text: Option<String>,
}

/// Options for one job ([`Dispatcher::dispatch_opts`]).
#[derive(Debug, Clone, Default)]
pub struct JobOptions {
    /// Commit and push nothing the worker leaves (`Spec::no_push`).
    pub no_push: bool,
    /// Refuse, before claiming the task, when a name in the worker's `env`
    /// is absent from the client's environment. Unset, such a name is a job
    /// warning. `resume` and `maintain` set it: they run from a shell or a
    /// timer, whose environment often lacks the session's variables (AB-154).
    pub require_env: bool,
    /// Record the dispatcher's profile but not its session or socket, so
    /// `notices` tells every session of the profile at once instead of the
    /// dispatching session first and the rest after
    /// `notices::FALLBACK_DELAY`. Set by `resume`: the client that runs a
    /// pass is whichever took the project's lock, often not the project's
    /// lead (AB-183).
    pub no_session: bool,
    /// The repository URL the job's remote must fetch from, in place of the
    /// project's `repo`, for a task with no handoff whose work is in another
    /// repository (an AB task in brayniac/infra). Set by the lead's dispatch
    /// call; recorded as `Spec::remote_url` and checked at spawn. A task with
    /// a handoff is refused when it differs from the handoff's `code.repo`
    /// (AB-192).
    pub repo_url: Option<String>,
    /// The attempt group slot the job fills: the base, the repository, the
    /// prompt and its sources come from the group file
    /// (docs/design.md, "What a group job takes from the group").
    pub group: Option<GroupJob>,
    /// Override `[memory] enabled` from `client.toml` for this job (used by
    /// the Stage 1 replay harness and tests without enabling live delivery).
    pub memory_enabled: Option<bool>,
    /// The factory role the job runs with (docs/design.md, "Tokens and
    /// authorization by role"): its two tokens are minted with
    /// `[roles.<role>].token_env`'s token. Unset: the job uses its worker's
    /// own token. Refused for an attempt group and for a worker that is not
    /// Claude Code.
    pub role: Option<String>,
}

/// A slot of an attempt group to dispatch, with the group's file.
#[derive(Debug, Clone)]
pub struct GroupJob {
    pub file: Arc<GroupFile>,
    pub slot: i64,
}

/// Refuse a dispatch with no role of `task` (`t`, as `get_task` returns it)
/// when its handoffs say a role job parked it
/// ([`crate::experiment::parked_role`]); docs/design.md, "Resuming a parked
/// role job". Such a dispatch would run the task under the worker's own
/// token, which is not limited to the job. A full window of handoffs that
/// says neither is refused for a task labelled `experiment`, the only kind a
/// job parks.
pub(crate) async fn refuse_without_parked_role(
    tracker: &Tracker,
    task: &str,
    t: &Value,
) -> Result<()> {
    use crate::experiment::{DROP_ROLE_LINE, ParkedRole, ROLE_LOOKBACK, parked_role};
    let h: Value = tracker
        .call(
            "list_handoffs",
            json!({ "task": task, "limit": ROLE_LOOKBACK }),
        )
        .await?;
    let items: Vec<autobahn_types::Handoff> = serde_json::from_value(h["items"].clone())
        .with_context(|| format!("reading the handoffs of {task}"))?;
    let how = format!(
        "dispatch it with that role, or, to let the role go on purpose, have a trusted actor \
         that is not a worker write a handoff with the line `{DROP_ROLE_LINE}` without a job \
         token"
    );
    match parked_role(&items) {
        ParkedRole::None => Ok(()),
        ParkedRole::Role { role, handoff } => Err(Refusal::of(anyhow!(
            "{task} was parked by a job with role {role} (handoff {handoff}), and a dispatch \
             with no role would run it under the worker's own token; {how}"
        ))),
        ParkedRole::Unknown { read } if crate::experiment::is_experiment(t) => {
            Err(Refusal::of(anyhow!(
                "none of the latest {read} handoffs of {task} says whether a job with a role \
                 parked it, and a dispatch with no role would run it under the worker's own \
                 token; {how}"
            )))
        }
        ParkedRole::Unknown { .. } => Ok(()),
    }
}

/// A refusal of a group job that repeats until someone changes something:
/// the resume pass stops for the group ([`crate::groups`]). Any other error
/// is tried again at the next interval.
#[derive(Debug)]
pub struct Refusal {
    pub msg: String,
    /// The unfinished job on the task that the refusal names, if any.
    pub job: Option<String>,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.msg)
    }
}

impl std::error::Error for Refusal {}

impl Refusal {
    pub(crate) fn of(e: anyhow::Error) -> anyhow::Error {
        Refusal {
            msg: format!("{e:#}"),
            job: None,
        }
        .into()
    }

    fn has_job(task: &str, id: &str, phase: &Phase) -> anyhow::Error {
        Refusal {
            msg: format!("{task} already has a job on this machine (job {id}, phase {phase})"),
            job: Some(id.to_string()),
        }
        .into()
    }
}

/// How a [`Dispatcher`] is built beyond its config.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Waits between retries of an attempt upload. Default 2 s, 10 s, 30 s.
    pub retry_delays: Option<Vec<Duration>>,
    /// The binary supervisors are started from. Default: this binary.
    pub supervisor_program: Option<PathBuf>,
    /// Hooks passed to supervisor and recovery processes.
    pub hooks: Hooks,
    /// Hooks for `dispatch` itself.
    pub dispatch_hooks: DispatchHooks,
    /// The client.toml the config was read from. `dispatch` and
    /// `list_workers` re-read it on each call (see `Dispatcher::refresh`).
    /// Unset: the config never changes.
    pub config_path: Option<PathBuf>,
    /// The server URL was given on the command line or in AUTOBAHN_URL,
    /// which win over client.toml: a later change to the file's `server`
    /// is then ignored.
    pub server_pinned: bool,
    /// The client's own token (`--token` or AUTOBAHN_TOKEN). A role's worker
    /// is refused when its configuration holds it.
    pub own_token: Option<String>,
}

/// What `list_workers` returns.
#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema)]
pub struct WorkerList {
    pub items: Vec<WorkerInfo>,
    /// The user's free-text guidance on choosing a worker; absent when
    /// client.toml has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dispatch_policy: Option<String>,
    /// Present when client.toml could not be loaded and the last good one
    /// is in use.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

pub struct Dispatcher {
    /// The config the process started with. The last resort for a worker
    /// that the current file no longer has (recovery needs its token).
    config: Config,
    /// Where `config` came from, and the file's text when it was read.
    config_source: Option<ConfigSource>,
    /// The last config that parsed. `dispatch` and `list_workers` use it
    /// after `refresh`.
    live: std::sync::Mutex<Arc<Config>>,
    /// The server URL at start. After that it is `live`'s `server`, unless
    /// `server_pinned`.
    start_server: String,
    /// The URL came from `--server` or AUTOBAHN_URL, which win over the
    /// file, so a change to the file's `server` is ignored.
    server_pinned: bool,
    /// The client's own token, for [`crate::roles::Held`].
    own_token: Option<String>,
    state_dir: PathBuf,
    /// The client process's environment, captured once. Workers get a
    /// filtered copy.
    pub(crate) parent_env: Vec<(String, String)>,
    machine: Option<String>,
    /// Waits between retries of an attempt upload.
    retry_delays: Vec<Duration>,
    supervisor_program: PathBuf,
    hooks: Hooks,
    dispatch_hooks: DispatchHooks,
    /// `(group_id, current_server)` pairs already logged as skipped by
    /// `groups::resume_groups` because the group file's server differs.
    skipped_server_groups: std::sync::Mutex<std::collections::HashSet<(String, String)>>,
    /// The automatic-work budget's usage readings (AB-2514), shared with
    /// the service's leads loop through [`Self::budget`].
    budget: crate::budget::Budget,
    /// The monthly API-credit readings of the credit guard (AB-3041).
    credit: crate::credit::CreditBudget,
}

#[derive(Deserialize)]
struct Claim {
    task: Value,
    latest_handoff: Option<Handoff>,
}

/// A lease a dispatch may claim over (AB-3995): the holding job has
/// recorded a failed attempt at the task, so the lease protects nothing.
pub(crate) struct DeadLease {
    /// The job in the lease's session id.
    job: String,
    /// The job's failed attempt, for the takeover note.
    attempt: String,
}

/// The dead lease on the task `t` (a `get_task` response's `task`), if its
/// holder is a dispatched job whose newest attempt at the task, recorded by
/// the lease's actor, has outcome `failed` — a canceled worker's attempt
/// is `failed` too. None for any other lease: a holder without a recorded
/// terminal outcome may be alive and mid-upload (a release retries for up
/// to 15 minutes), so only the server's 60-minute expiry ends its lease.
/// The claim re-verifies on the server, atomically, so a stale read here
/// breaks nothing.
pub(crate) async fn dead_lease(
    tracker: &Tracker,
    task: &str,
    t: &Value,
) -> Result<Option<DeadLease>> {
    let Some(job) = t["lease_session_id"]
        .as_str()
        .filter(|s| autobahn_types::is_job_id(s))
    else {
        return Ok(None);
    };
    let attempts: Value = tracker
        .call("list_attempts", json!({ "task": task }))
        .await?;
    // Newest first; the job's newest attempt by the lease's own actor
    // decides, as on the server: another actor's attempt naming the job is
    // no evidence.
    let newest = attempts["items"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|a| a["job_id"].as_str() == Some(job) && a["recorded_by"] == t["lease_holder"]);
    Ok(newest
        .filter(|a| a["outcome"].as_str() == Some("failed"))
        .and_then(|a| a["id"].as_str())
        .map(|attempt| DeadLease {
            job: job.to_string(),
            attempt: attempt.to_string(),
        }))
}

/// Where a job starts and what it pushes to ([`Dispatcher::choose_base`]).
pub(crate) struct Base {
    /// A commit, or `HEAD`.
    pub rev: String,
    pub desc: String,
    pub remote: String,
    pub remote_branch: String,
    /// The URL the job's remote must fetch from, checked again at spawn
    /// (`Spec::remote_url`).
    pub remote_url: Option<String>,
    /// The code of the job's failure handoffs.
    pub code: Option<CodeRef>,
    pub warnings: Vec<String>,
    /// When the latest handoff's repository is none of the project's, a
    /// sentence naming the handoff and both (AB-188). The caller makes it a
    /// warning, with the fix that applies once its job or group exists.
    pub foreign: Option<String>,
    /// When the latest handoff's commit is on no branch of its repository
    /// but may have been (a branch deleted after a squash merge, or
    /// force-pushed), a sentence naming the handoff, the commit and the
    /// repository (AB-4705). The caller makes it a warning, as `foreign`.
    pub unpushed: Option<String>,
    /// When the latest handoff's commit was not pushed to its repository
    /// (AB-4705), why the job may not start from it. The caller refuses
    /// when the job pushes and starts from that commit: not for `no_push`,
    /// nor for a group whose `base` is another commit.
    pub unpushed_refusal: Option<String>,
}

/// Who wrote the parts of the prompt `render_prompt` makes.
pub(crate) fn prompt_sources_of(task: &Value, handoff: Option<&Handoff>) -> Vec<TextSource> {
    let mut out = Vec::new();
    if let Some(author) = task["created_by"].as_str() {
        out.push(TextSource {
            author: author.to_string(),
            model: None,
        });
    }
    if let Some(h) = handoff {
        out.push(TextSource {
            author: h.author.clone(),
            model: h.agent.as_ref().and_then(|a| a.model.clone()),
        });
        // The reject block quotes the reviewer's findings (AB-5332).
        if let Some(r) = h.review.as_ref().filter(|r| r.verdict == Verdict::Reject) {
            out.push(TextSource {
                author: r.reviewer.clone(),
                model: r.reviewer_model.clone(),
            });
        }
    }
    out
}

/// What `dispatch` decides before the supervisor runs (its steps 6 and 7).
struct Prepared {
    base_rev: String,
    base_desc: String,
    branch: String,
    remote: String,
    remote_branch: String,
    warnings: Vec<String>,
    prompt: String,
    prompt_sources: Vec<TextSource>,
    delivered_memories: Vec<DeliveredMemory>,
    memory_arm: Option<MemoryArm>,
    memory_fetch_status: Option<MemoryFetchStatus>,
    program: String,
    args: Vec<String>,
    stdin_prompt: bool,
    isolation_env: Vec<(String, String)>,
    base_code: Option<CodeRef>,
    remote_url: Option<String>,
}

impl Dispatcher {
    pub fn new(
        config: Config,
        server: String,
        state_dir: PathBuf,
        parent_env: Vec<(String, String)>,
        machine: Option<String>,
    ) -> Arc<Self> {
        Self::with_options(
            config,
            server,
            state_dir,
            parent_env,
            machine,
            Options::default(),
        )
    }

    /// Like `new`, with the waits between attempt upload retries given.
    pub fn with_retry_delays(
        config: Config,
        server: String,
        state_dir: PathBuf,
        parent_env: Vec<(String, String)>,
        machine: Option<String>,
        retry_delays: Vec<Duration>,
    ) -> Arc<Self> {
        Self::with_options(
            config,
            server,
            state_dir,
            parent_env,
            machine,
            Options {
                retry_delays: Some(retry_delays),
                ..Options::default()
            },
        )
    }

    pub fn with_options(
        config: Config,
        server: String,
        state_dir: PathBuf,
        parent_env: Vec<(String, String)>,
        machine: Option<String>,
        opts: Options,
    ) -> Arc<Self> {
        let config_source = opts.config_path.map(|path| ConfigSource {
            // Read here, apart from the caller's parse; a write in between
            // is reported as a change on the first call.
            text: std::fs::read_to_string(&path).ok(),
            path,
        });
        Arc::new(Self {
            live: std::sync::Mutex::new(Arc::new(config.clone())),
            config,
            config_source,
            // Compared with the server a pending file names, so one spelling.
            start_server: server.trim_end_matches('/').to_string(),
            server_pinned: opts.server_pinned,
            own_token: opts.own_token.filter(|t| !t.is_empty()),
            state_dir,
            parent_env,
            machine,
            retry_delays: opts
                .retry_delays
                .unwrap_or_else(|| DEFAULT_UPLOAD_RETRY_DELAYS.to_vec()),
            supervisor_program: opts
                .supervisor_program
                .unwrap_or_else(supervisor::own_program),
            budget: crate::budget::Budget::with_fake(if cfg!(debug_assertions) {
                opts.dispatch_hooks.fake_usage.clone()
            } else {
                None
            }),
            credit: crate::credit::CreditBudget::with_fake(if cfg!(debug_assertions) {
                opts.dispatch_hooks.fake_credit.clone()
            } else {
                None
            }),
            hooks: opts.hooks,
            dispatch_hooks: opts.dispatch_hooks,
            skipped_server_groups: std::sync::Mutex::new(std::collections::HashSet::new()),
        })
    }

    /// The automatic-work budget (AB-2514). Clones share this dispatcher's
    /// usage readings; the service's leads loop takes one.
    pub fn budget(&self) -> crate::budget::Budget {
        self.budget.clone()
    }

    /// Record that `groups::resume_groups` skipped `group` for `server`;
    /// returns `true` the first time for this `(group, server)` pair so the
    /// caller logs it once.
    pub(crate) fn note_skipped_server_group(&self, group: &str, server: &str) -> bool {
        self.skipped_server_groups
            .lock()
            .unwrap()
            .insert((group.to_string(), server.to_string()))
    }

    pub(crate) fn layout(&self) -> Layout {
        Layout::new(&self.state_dir)
    }

    fn env_var(&self, name: &str) -> Option<&str> {
        self.parent_env
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    /// The machine label recorded in jobs (`--machine` or the host name).
    pub(crate) fn machine(&self) -> Option<String> {
        self.machine.clone()
    }

    /// This client's Claude Code profile, as [`jobfiles::profile_dir`] names
    /// it.
    pub(crate) fn profile(&self) -> Option<String> {
        jobfiles::profile_dir(self.env_var("CLAUDE_CONFIG_DIR"), self.env_var("HOME"))
    }

    /// The dispatcher identity recorded in a new job (AB-123): this
    /// client's Claude Code profile and its config file. `None` when the
    /// profile cannot be told (`CLAUDE_CONFIG_DIR` and `HOME` both unset);
    /// `notices` then never reports the job without `--any-profile`.
    pub(crate) fn dispatcher_id(&self) -> Option<jobfiles::DispatcherId> {
        let get = |k: &str| self.env_var(k);
        Some(jobfiles::DispatcherId {
            profile: self.profile()?,
            client_config: self.config_source.as_ref().map(|c| c.path.clone()),
            session: get("CLAUDE_CODE_SESSION_ID")
                .filter(|v| !v.is_empty())
                .map(String::from),
            socket: get("CLAUDE_CODE_MESSAGING_SOCKET")
                .filter(|v| !v.is_empty())
                .map(String::from),
        })
    }

    /// Whether this process may act as a finder: never in a dispatched
    /// worker's own client.
    pub(crate) fn may_find(&self) -> bool {
        !in_worker(&self.parent_env)
    }

    /// Re-read client.toml and make it the config `dispatch` and
    /// `list_workers` use. Returns warnings: the file cannot be loaded (it
    /// does not parse, is unreadable, was deleted after a start with it, or
    /// was emptied after a non-empty start; the last good config stays in
    /// use). The server URL is re-read too (`server`).
    /// Recovery and pending-upload resumption take a worker's token from
    /// the current config and fall back to the start-up one
    /// (`worker_config`).
    ///
    /// The lock on `live` is held from the read to the store, so two
    /// concurrent calls cannot store an older parse over a newer one. It is
    /// never held across an await: this function is synchronous.
    pub fn refresh(&self) -> Vec<String> {
        let Some(src) = &self.config_source else {
            return Vec::new();
        };
        let mut warnings = Vec::new();
        let mut live = self.live.lock().unwrap();
        let read = std::fs::read_to_string(&src.path);
        // A file that held config at start and is now missing or empty is a
        // failure, not an empty config. The text from this one read is what
        // gets parsed.
        let started_non_empty = src.text.as_deref().is_some_and(|t| !t.trim().is_empty());
        let loaded = match &read {
            Ok(t) if started_non_empty && t.trim().is_empty() => {
                Err(anyhow::anyhow!("{} is empty", src.path.display()))
            }
            Ok(t) => Config::parse(&src.path, t),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && src.text.is_none() => {
                Ok(Config::default())
            }
            Err(e) => Err(anyhow::anyhow!("reading {}: {e}", src.path.display())),
        };
        match loaded {
            Ok(cfg) => *live = Arc::new(cfg),
            Err(e) => warnings.push(format!(
                "client.toml could not be loaded, so the last good config is in use: {e:#}"
            )),
        }
        warnings
    }

    pub(crate) fn current(&self) -> Arc<Config> {
        self.live.lock().unwrap().clone()
    }

    /// The current client.toml, re-read first; the last good parse if it
    /// cannot be read now (the warnings are logged).
    pub fn current_config(&self) -> Arc<Config> {
        for w in self.refresh() {
            tracing::warn!("{w}");
        }
        self.current()
    }

    /// The refusal [`scope::check`] gives this process for `worker`, if any:
    /// set only in an unattended lead's client, for a worker off the
    /// subscription its launch recorded (AB-3126). A background pass asks
    /// first and leaves the work for a caller that may dispatch it, so a
    /// refusal there writes no `stopped` and counts no try. `None` for a
    /// worker not in the config: the dispatch itself says so.
    pub fn scope_refusal(&self, worker: &str) -> Option<String> {
        let cfg = self.current_config();
        let w = cfg.workers.get(worker)?;
        match scope::check(&cfg, &self.parent_env, worker, w) {
            scope::Scope::Refuse(m) => Some(m),
            _ => None,
        }
    }

    /// A worker's entry: the current client.toml's, else the start-up one's,
    /// so a worker added after start and a rotated token are both found.
    /// Re-reads the file first; recovery and resumption run without a
    /// preceding `dispatch`.
    fn worker_config(&self, name: &str) -> Option<WorkerConfig> {
        for w in self.refresh() {
            tracing::warn!("{w}");
        }
        self.current()
            .workers
            .get(name)
            .or_else(|| self.config.workers.get(name))
            .cloned()
    }

    /// The server URL now: the command line's or AUTOBAHN_URL's, else the
    /// current client.toml's `server`, else the one at start (removing the
    /// key returns to the URL the client started with). A job already
    /// running keeps the URL it started with.
    pub fn server(&self) -> String {
        if self.server_pinned {
            return self.start_server.clone();
        }
        // The warnings are reported by the caller's own refresh.
        let _ = self.refresh();
        self.server_of(&self.current())
    }

    /// `server` for a config already read, so a caller that holds a
    /// snapshot takes the URL from it rather than re-reading the file.
    pub(crate) fn server_of(&self, cfg: &Config) -> String {
        if self.server_pinned {
            return self.start_server.clone();
        }
        cfg.server
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .map(|u| u.trim_end_matches('/').to_string())
            .unwrap_or_else(|| self.start_server.clone())
    }

    /// The user's free-text guidance on choosing a worker, in the current
    /// client.toml, if any.
    fn policy_of(config: &Config) -> Option<String> {
        config
            .dispatch_policy
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(String::from)
    }

    /// The workers and the dispatch policy in the current client.toml, and
    /// warnings from `refresh`.
    pub fn current_workers(&self) -> WorkerList {
        let warnings = self.refresh();
        let cfg = self.current();
        WorkerList {
            items: Self::worker_infos(&cfg),
            dispatch_policy: Self::policy_of(&cfg),
            warnings,
        }
    }

    fn worker_infos(config: &Config) -> Vec<WorkerInfo> {
        config
            .workers
            .iter()
            .map(|(name, w)| {
                let refused = w
                    .check(name, config.allow_api_billing)
                    .err()
                    .map(|e| format!("{e:#}"));
                WorkerInfo {
                    name: name.clone(),
                    agent: w.agent.clone(),
                    model: w.model.clone(),
                    billing: w.billing,
                    dispatchable: refused.is_none(),
                    refused,
                    notes: w.notes.clone(),
                }
            })
            .collect()
    }

    /// The environment a worker runs with: the base allowlist plus the
    /// names its config lists, and never a billing variable unless the
    /// worker bills through an API.
    pub fn worker_env(&self, w: &WorkerConfig) -> Vec<(String, String)> {
        self.parent_env
            .iter()
            .filter(|(k, _)| BASE_ENV.contains(&k.as_str()) || w.env.contains(k))
            .filter(|(k, _)| w.billing == Billing::Api || !crate::config::is_billing_var(k))
            .cloned()
            .collect()
    }

    /// The names in the worker's `env` that the client's environment does
    /// not have, in config order. [`Self::worker_env`] passes nothing for
    /// them, so the worker starts without them.
    pub fn missing_env(&self, w: &WorkerConfig) -> Vec<String> {
        w.env
            .iter()
            .filter(|n| !self.parent_env.iter().any(|(k, _)| k == *n))
            .cloned()
            .collect()
    }

    /// A sentence naming worker `name`'s `env` variables that the client's
    /// environment does not set, or `None` when it sets them all.
    pub(crate) fn missing_env_message(&self, name: &str, w: &WorkerConfig) -> Option<String> {
        let missing = self.missing_env(w);
        if missing.is_empty() {
            return None;
        }
        let names = missing.join(", ");
        let profile = if missing.iter().any(|n| n == "CLAUDE_CONFIG_DIR") {
            " (a Claude Code worker without CLAUDE_CONFIG_DIR runs in the default profile)"
        } else {
            ""
        };
        Some(format!(
            "worker {name} lists {names} in env, which this client's environment does not \
             set, so the worker starts without them{profile}"
        ))
    }

    /// Fails, naming the variables, when worker `name` lists in `env` a
    /// variable the client's environment does not set. `resume` and
    /// `maintain` call it before taking a project lock or reading any task,
    /// so a refusal touches no task, retry count or cursor.
    pub fn require_env(&self, name: &str) -> Result<()> {
        let cfg = self.current();
        let w = cfg.check_dispatch(name)?;
        match self.missing_env_message(name, w) {
            Some(m) => bail!("{m}; {MISSING_ENV_FIX}"),
            None => Ok(()),
        }
    }

    /// Jobs on `task` that are not `done`, as (id, phase).
    pub(crate) fn unfinished_on_task(&self, task: &str) -> Vec<(String, Phase)> {
        let layout = self.layout();
        layout
            .job_ids()
            .into_iter()
            .filter_map(|id| {
                let s = jobfiles::read_state(&layout.ctl(&id)).ok()?;
                (s.job.task.eq_ignore_ascii_case(task) && s.phase != Phase::Done)
                    .then_some((id, s.phase))
            })
            .collect()
    }

    /// As [`Self::unfinished_on_task`], with `task` the server's current ref,
    /// and also jobs recorded under a former ref of the same task (a job
    /// dispatched as AB-12 before AB was renamed, or before it was merged
    /// into another project, which changes the number too). A recorded ref
    /// with another key than `task`'s is resolved with `get_task`; one that
    /// cannot be resolved is not counted.
    pub(crate) async fn unfinished_on_resolved_task(
        &self,
        task: &str,
        tracker: &Tracker,
    ) -> Vec<(String, Phase)> {
        let key = |r: &str| r.rsplit_once('-').map(|(k, _)| k.to_ascii_uppercase());
        let layout = self.layout();
        let mut out = Vec::new();
        for id in layout.job_ids() {
            let Ok(s) = jobfiles::read_state(&layout.ctl(&id)) else {
                continue;
            };
            if s.phase == Phase::Done {
                continue;
            }
            let same = if s.job.task.eq_ignore_ascii_case(task) {
                true
            } else if key(&s.job.task) != key(task) {
                match tracker
                    .call::<Value>("get_task", json!({ "task": s.job.task, "detail": "full" }))
                    .await
                {
                    Ok(v) => v["task"]["ref"]
                        .as_str()
                        .is_some_and(|r| r.eq_ignore_ascii_case(task)),
                    Err(_) => false,
                }
            } else {
                false
            };
            if same {
                out.push((id, s.phase));
            }
        }
        out
    }

    /// Claim `task` as `worker` and start its supervisor, which makes a
    /// worktree of the repository at `repo_dir` and runs the worker there.
    /// Returns once the job is queued, its worker started, or its start
    /// failed.
    ///
    /// Uses the current client.toml (see `refresh`); the job's warnings
    /// include any `refresh` returned. On failure they are in the error's
    /// message, after the cause and `warnings:`.
    pub async fn dispatch(
        self: &Arc<Self>,
        task: &str,
        worker: &str,
        repo_dir: &Path,
    ) -> Result<Job> {
        self.dispatch_opts(task, worker, repo_dir, JobOptions::default())
            .await
    }

    /// [`Dispatcher::dispatch`] with per-job options.
    pub async fn dispatch_opts(
        self: &Arc<Self>,
        task: &str,
        worker: &str,
        repo_dir: &Path,
        opts: JobOptions,
    ) -> Result<Job> {
        let warnings = self.refresh();
        let cfg = self.current();
        let server = self.server_of(&cfg);
        match Box::pin(self.dispatch_with(&cfg, &server, task, worker, repo_dir, opts)).await {
            Ok(mut job) => {
                job.warnings.extend(warnings);
                Ok(job)
            }
            // A failed dispatch has no job, so the warnings go in the error.
            Err(e) if !warnings.is_empty() => {
                let msg = format!("{e:#} (warnings: {})", warnings.join("; "));
                Err(match e.downcast_ref::<Refusal>() {
                    Some(r) => Refusal {
                        msg,
                        job: r.job.clone(),
                    }
                    .into(),
                    None => anyhow!(msg),
                })
            }
            Err(e) => Err(e),
        }
    }

    async fn dispatch_with(
        self: &Arc<Self>,
        cfg: &Config,
        server: &str,
        task: &str,
        worker: &str,
        repo_dir: &Path,
        opts: JobOptions,
    ) -> Result<Job> {
        // 1. On Linux, a kernel whose workers recovery could not watch
        // (docs/design.md, "Stage 2", S11).
        crate::procs::check_kernel()?;
        let w = cfg.check_dispatch(worker)?.clone();
        // An unattended lead is confined to its own subscription's workers
        // and local ones (AB-3126): refused here, before the claim and a
        // role's tokens, so the task is left as it was and the error says
        // why nothing ran. Another caller's warning is added to the job in
        // `dispatch_job`.
        if let scope::Scope::Refuse(m) = scope::check(cfg, &self.parent_env, worker, &w) {
            return Err(Refusal::of(anyhow!(m)));
        }
        // `set_env` and the files of `set_env_from_file`, read before the
        // claim, so a file that cannot be read leaves the task unchanged.
        let fixed_env = w.fixed_env(worker).map_err(Refusal::of)?;
        let id = new_job_id();
        let Some(role) = opts.role.clone() else {
            // Boxed, here and below: the future is large, and a caller's
            // frame would hold it twice.
            return Box::pin(self.dispatch_job(
                cfg, server, task, worker, w, repo_dir, opts, id, fixed_env, None,
            ))
            .await;
        };
        if opts.group.is_some() {
            return Err(Refusal::of(anyhow!(
                "an attempt group takes no role; dispatch {task} to one worker"
            )));
        }
        let checked = self
            .check_role(cfg, server, worker, &w, &fixed_env, &role)
            .map_err(Refusal::of)?;
        // The role's token may only mint and revoke, so the job's tokens
        // come before every other call.
        let minter = Tracker::new(server, &checked.role_token);
        if !minter.has_tool(roles::MINT_TOOL).await? {
            bail!(
                "the server at {server} has no {} tool, so it cannot limit a job to role {role}; \
                 upgrade it",
                roles::MINT_TOOL
            );
        }
        let tokens = roles::mint(&minter, task, &id)
            .await
            .with_context(|| format!("minting the tokens of a job with role {role}"))?;
        let auth = JobAuth {
            token: Some(tokens.supervisor_token.clone()),
            role_token: Some(checked.role_token.clone()),
        };
        let job = RoleJob { checked, tokens };
        let r = Box::pin(self.dispatch_job(
            cfg,
            server,
            task,
            worker,
            w,
            repo_dir,
            opts,
            id.clone(),
            fixed_env,
            Some(job),
        ))
        .await;
        // With its control directory gone, the job is over and nothing will
        // revoke its tokens later. A directory that is still there belongs
        // to a supervisor or a recovery, which does.
        let ctl = self.layout().ctl(&id);
        if r.is_err() && !ctl.exists() {
            roles::revoke(server, &auth, RetryPolicy::INTERACTIVE, &id, &ctl, None).await;
        }
        r
    }

    /// The checks of a dispatch of `worker` with `role` that need no request
    /// ([`RoleDispatch::check`]). `fixed_env` is the worker's `set_env` and
    /// `set_env_from_file` values.
    fn check_role(
        &self,
        cfg: &Config,
        server: &str,
        worker: &str,
        w: &WorkerConfig,
        fixed_env: &[(String, String)],
        role: &str,
    ) -> Result<RoleDispatch> {
        let mut passed = self.worker_env(w);
        passed.extend(fixed_env.iter().cloned());
        RoleDispatch::check(
            cfg,
            worker,
            role,
            server,
            &self.parent_env,
            &passed,
            self.own_token.as_deref(),
        )
    }

    /// Why a dispatch of `worker` with `role` would be refused before
    /// anything is minted or claimed, if it would: the role has no token in
    /// this client's environment, or the worker does not meet the role's
    /// requirements. The experiment resume pass asks before it counts a try
    /// (docs/design.md, "Resuming a parked role job").
    pub fn role_refusal(&self, worker: &str, role: &str) -> Option<String> {
        for w in self.refresh() {
            tracing::warn!("{w}");
        }
        let cfg = self.current();
        let server = self.server_of(&cfg);
        let r = cfg.check_dispatch(worker).and_then(|w| {
            let fixed_env = w.fixed_env(worker)?;
            self.check_role(&cfg, &server, worker, w, &fixed_env, role)
        });
        r.err().map(|e| format!("{e:#}"))
    }

    /// [`Self::dispatch_with`] once a role's tokens are minted, or with no
    /// role. `id` is the job's, `fixed_env` its worker's `set_env` and
    /// `set_env_from_file` values.
    #[allow(clippy::too_many_arguments)]
    async fn dispatch_job(
        self: &Arc<Self>,
        cfg: &Config,
        server: &str,
        task: &str,
        worker: &str,
        w: WorkerConfig,
        repo_dir: &Path,
        opts: JobOptions,
        id: String,
        fixed_env: Vec<(String, String)>,
        role: Option<RoleJob>,
    ) -> Result<Job> {
        let missing_env_msg = self.missing_env_message(worker, &w);
        if opts.require_env
            && let Some(m) = &missing_env_msg
        {
            return Err(Refusal::of(anyhow!("{m}; {MISSING_ENV_FIX}")));
        }
        // The API-credit guard (AB-3041): a worker whose key spends a
        // monthly credit (`api_credit = "<name>"`) is refused while that
        // credit is exhausted or unreadable — API billing past the credit
        // charges real money, so unlike the weekly budget's warning below
        // this guard is mandatory and fails closed. It runs before the
        // claim, so a refused task is left as it was. The explicit
        // `allow_over_credit` override proceeds; it is logged here and
        // warns on the job below.
        let credit_warning = match cfg.credit_of(&w) {
            None => None,
            Some((sub_name, _, credit)) => {
                let now = chrono::Utc::now().timestamp_millis();
                // Every worker whose key spends this credit, not only this
                // one: the credit is the account's.
                let backed: std::collections::HashSet<&str> = cfg
                    .workers
                    .iter()
                    .filter(|(_, o)| cfg.credit_of(o).is_some_and(|(n, _, _)| n == sub_name))
                    .map(|(n, _)| n.as_str())
                    .collect();
                let (cycle_start, _) = crate::credit::cycle(credit.cycle_day, now);
                let standing = match credit_jobs(&self.state_dir, sub_name, &backed, cycle_start) {
                    Ok(jobs) => self.credit.standing(sub_name, credit, &jobs, now).await,
                    Err(e) => crate::credit::CreditStanding::Unknown {
                        message: format!(
                            "the API credit of subscription {sub_name} could not be read: the \
                             client's records of its jobs could not be read: {e:#}"
                        ),
                    },
                };
                match standing {
                    crate::credit::CreditStanding::Under { .. } => None,
                    crate::credit::CreditStanding::Exhausted { message, .. }
                    | crate::credit::CreditStanding::Unknown { message } => {
                        if !credit.allow_over_credit {
                            return Err(Refusal::of(anyhow!(
                                "{message}; set allow_over_credit = true on \
                                 [subscriptions.{sub_name}.api_credit] to dispatch anyway"
                            )));
                        }
                        let m = format!(
                            "{message}; allow_over_credit is set, so this job runs anyway and \
                             may bill money past the credit"
                        );
                        tracing::warn!("dispatching {task} to worker {worker}: {m}");
                        Some(m)
                    }
                }
            }
        };
        // The job's supervisor token for a role, else the worker's own.
        let own_token = w.resolve_token(worker, &self.parent_env);
        let token = match &role {
            Some(r) => r.tokens.supervisor_token.clone(),
            None => own_token
                .as_ref()
                .map_err(|e| Refusal::of(anyhow!("{e:#}")))?
                .clone(),
        };
        // A `gateway = true` worker's inference goes to the `[gateway]`
        // endpoint. Resolve the URL and read the token file here, before
        // the claim, so a missing or unreadable token file fails the
        // dispatch with the task unchanged (docs/inference-gateway.md, A2).
        let (gateway_env, gateway_job) = if w.gateway {
            let env = cfg.gateway.resolve(worker).map_err(Refusal::of)?;
            // `resolve` checked both are set. The job's end sends the
            // gateway's job-end call with them (docs/inference-gateway.md,
            // A1 item 10).
            let job = match (&cfg.gateway.url, &cfg.gateway.token_file) {
                (Some(url), Some(token_file)) => Some(crate::gateway::GatewayJob {
                    url: url.trim().to_string(),
                    token_file: token_file.clone(),
                }),
                _ => None,
            };
            (env, job)
        } else {
            (Vec::new(), None)
        };
        let tracker = Arc::new(Tracker::new(server, &token));
        let repo = Repo::open(repo_dir).await?;
        let who: Value = tracker.call("whoami", json!({})).await?;
        let worker_actor = who["actor"]["display"]
            .as_str()
            .context("whoami returned no actor display name")?
            .to_string();
        // Close the first-run window (docs/memory.md Section 3): a headless
        // worker whose actor still has can_accept = true is refused before
        // taking a lease.
        crate::memory::check_worker_can_accept(worker, &who).map_err(Refusal::of)?;
        roles::check_role(worker, &who, role.as_ref().map(|r| r.checked.role.as_str()))
            .map_err(Refusal::of)?;
        let memory_enabled = opts.memory_enabled.unwrap_or(cfg.memory.enabled);
        let layout = self.layout();
        std::fs::create_dir_all(layout.locks())
            .with_context(|| format!("creating {}", layout.locks().display()))?;
        std::fs::create_dir_all(layout.supervisors())?;
        // The server's ref for the task. It differs from `task` when `task`
        // uses a former project key (after `project-rename`) or other case;
        // the task lock, the job, the prompt and a new branch's name use the
        // current one, so two spellings of one task take the same lock.
        let resolved: Value = tracker
            .call("get_task", json!({ "task": task, "detail": "full" }))
            .await?;
        let task = resolved["task"]["ref"].as_str().unwrap_or(task).to_string();
        let task = task.as_str();
        // A dispatch that was interrupted (its client killed or exited
        // before the supervisor started) left a job in `dispatching`. Its
        // recovery only releases the claim, so a retry of the dispatch waits
        // for it and then goes on (docs/design.md, "Interrupted tool
        // calls"). This runs before the task lock is taken, because the
        // recovery takes it.
        for (id, _) in self.unfinished_on_task(task) {
            self.settle_interrupted_dispatch(&id).await?;
        }
        // 2.
        let task_lock = self.take_task_lock(task, TASK_LOCK_WAIT).await?;
        // 3.
        for (id, phase) in self.unfinished_on_resolved_task(task, &tracker).await {
            let ctl = layout.ctl(&id);
            match procs::try_lock_existing(&ctl.join(LOCK_FILE))? {
                Some(lock) => {
                    let st = jobfiles::read_state(&ctl)?;
                    if st.phase == Phase::Done {
                        continue;
                    }
                    if matches!(st.phase, Phase::Unknown(_)) || st.schema > jobfiles::SCHEMA {
                        return Err(Refusal::has_job(task, &id, &phase));
                    }
                    self.find(&id, lock, Some(task_lock.try_clone()?), st)
                        .await?;
                    bail!("job {id} on {task} is being recovered; dispatch again when it is done");
                }
                None => {
                    return Err(Refusal::has_job(task, &id, &phase));
                }
            }
        }
        // 4.
        let current: Value = tracker
            .call("get_task", json!({ "task": task, "detail": "full" }))
            .await?;
        // A lease whose holding job has recorded a failed attempt protects
        // nothing: the job is over, and only its skipped release kept the
        // lease (AB-3995). The claim below breaks it, naming the job, and
        // the server verifies the attempt again inside the claim. Any other
        // lease still protects work — its holder may be alive and
        // mid-upload — so the dispatch is refused as before.
        let over = match current["task"]["lease_holder"].as_str() {
            None => None,
            Some(holder) => match dead_lease(&tracker, task, &current["task"]).await? {
                Some(d) => Some(d),
                None => {
                    bail!("{task} is leased by {holder}; it can be dispatched once released")
                }
            },
        };
        // A dispatch with no role of a task a role job parked would run it
        // under the worker's own token (AB-4670).
        if role.is_none() {
            refuse_without_parked_role(&tracker, task, &current["task"]).await?;
        }
        if let Some(g) = &opts.group {
            let now = crate::groups::task_text_sha256(&current["task"]);
            if now != g.file.task_text_sha256 {
                return Err(Refusal::of(anyhow!(
                    "the title, body or acceptance criteria of {task} changed since group {} was \
                     made, and every job of a group runs the same prompt; restore the text, or \
                     abandon the group with cancel_job {}",
                    g.file.id,
                    g.file.id
                )));
            }
        }
        // Over a dead lease the task is `in_progress` with the dead job's
        // claim, and `in_progress_from` is where that claim took it from.
        // The claim breaks the lease first, as an expiry would (AB-3995):
        // a task claimed from `review` goes back to `review`, any other to
        // `ready`. This job keeps that origin as its prior state. After a
        // failed worker `lost_state` maps it as the break did, so a task
        // claimed from `backlog` goes to `ready`; only a job that never
        // started (`release_prior`) returns it to `backlog`.
        let prior_state = match (&over, current["task"]["in_progress_from"].as_str()) {
            (Some(_), Some(from)) if current["task"]["state"] == "in_progress" => from,
            _ => current["task"]["state"].as_str().unwrap_or("ready"),
        }
        .to_string();
        if cfg!(debug_assertions)
            && let Some(p) = &self.dispatch_hooks.pause_before_claim
        {
            // No job yet: this is before the claim, so the message names
            // the task and the machine.
            pause_at(
                p,
                &format!(
                    "the dispatch of {task} on {}",
                    self.machine.as_deref().unwrap_or("this machine")
                ),
            )
            .await?;
        }
        // 5.
        let job_dir = layout.job_dir(&id);
        let worktree = job_dir.join("worktree");
        let handoff_path = worktree.join(HANDOFF_FILE);
        let log = job_dir.join("worker.log");
        let job = Job {
            id: id.clone(),
            task: task.to_string(),
            worker: worker.to_string(),
            agent: w.agent.clone(),
            model: w.model.clone(),
            billing: w.billing,
            state: JobState::Running,
            branch: String::new(),
            base: String::new(),
            base_commit: String::new(),
            warnings: Vec::new(),
            worktree: worktree.clone(),
            cleaned_up: false,
            repo: repo.root.clone(),
            log: log.clone(),
            exit_code: None,
            error: None,
            code: None,
            handoff: None,
            attempt: None,
            phase: None,
            end: None,
            queue: None,
            deadline_ms: None,
            max_deadline_ms: None,
            last_progress_ms: None,
            last_progress: None,
            stopped_after_result: false,
            group: None,
            group_slot: None,
            role: None,
        };
        let mut st = State::new(job, prior_state.clone(), worker_actor.clone());
        st.dispatcher = self.dispatcher_id().map(|mut d| {
            if opts.no_session {
                d.session = None;
                d.socket = None;
            }
            d
        });
        if let Some(g) = &opts.group {
            st.set_group(&g.file.id, g.slot);
        }
        if let Some(r) = &role {
            st.set_role(&r.checked.role);
        }
        let ctl_lock = self.create_ctl(&id, &mut st, role.as_ref().map(|r| &r.tokens))?;
        let ctl = layout.ctl(&id);
        let abandon = |id: &str| {
            let _ = std::fs::remove_dir_all(layout.job_dir(id));
            layout.remove_ctl(id);
        };
        if let Err(e) = std::fs::create_dir_all(&job_dir) {
            abandon(&id);
            return Err(e).with_context(|| format!("creating {}", job_dir.display()));
        }
        // The command as the worker runs it, and the token its MCP servers
        // have: for a role, those of the job's own MCP file.
        let (run, worker_token) = match &role {
            None => (w.clone(), token.clone()),
            Some(r) => {
                let t = r.tokens.worker_token.clone().unwrap_or_default();
                match r.checked.mcp.write(&ctl, &t, &w.command) {
                    Ok(command) => (
                        WorkerConfig {
                            command,
                            ..w.clone()
                        },
                        t,
                    ),
                    Err(e) => {
                        abandon(&id);
                        return Err(e);
                    }
                }
            }
        };
        if cfg!(debug_assertions) && self.dispatch_hooks.stop_before_claim {
            bail!("dispatch stopped before its claim (test hook)");
        }
        // 6.
        let agent = AgentInfo {
            agent: w.agent.clone(),
            model: w.model.clone(),
            session_id: Some(id.clone()),
            machine: self.machine.clone(),
        };
        let mut claim_args =
            json!({ "task": task, "lease_minutes": LEASE_MINUTES, "agent": agent });
        if let Some(g) = &opts.group {
            claim_args["group"] = json!(g.file.id);
            claim_args["slot"] = json!(g.slot);
        }
        if let Some(d) = &over {
            claim_args["over_failed_job"] = json!(d.job);
        }
        let claim: Claim = match tracker.call("claim_task", claim_args).await {
            Ok(c) => c,
            Err(e) => {
                abandon(&id);
                return Err(e);
            }
        };
        if cfg!(debug_assertions) && self.dispatch_hooks.stop_after_claim {
            bail!("dispatch stopped after its claim (test hook)");
        }
        if let Some(d) = &over {
            tracing::info!(
                "job {id}: took the lease of {task} over from failed job {} (attempt {})",
                d.job,
                d.attempt
            );
        }
        crate::faults::pause("dispatch_after_claim").await?;
        let release_prior = |e: &anyhow::Error| {
            let state = match prior_state.as_str() {
                "backlog" | "ready" | "review" | "blocked" => prior_state.clone(),
                _ => "ready".to_string(),
            };
            let note = crate::lease::release_note_with(&id, &format!("dispatch failed: {e:#}"));
            let tracker = tracker.clone();
            let task = task.to_string();
            let job = id.clone();
            async move {
                // Give the task back, in the state it was in, so it does
                // not sit leased by a worker that never started.
                let _: Result<Value> = tracker
                    .call(
                        "release_task",
                        json!({
                            "task": task,
                            "state": state,
                            "note": note,
                            "job": job,
                            "job_outcome": "not_started",
                        }),
                    )
                    .await;
            }
        };
        // 7. The project's repository URL anchors the remote of a task with
        // no handoff (AB-192), unless the dispatch names one (`repo_url`). A
        // `no_push` job (a maintainer sweep's triage) runs in `maintain`'s
        // `--repo` directory, which need not be a clone of the project's
        // repository, and pushes nothing, so it is not anchored.
        let prepared = async {
            // The project's repositories also decide whether a handoff from
            // another repository gets a warning (AB-188); a dispatch that
            // names its repository has chosen it, and so has a group made
            // with `repo_url`. A group job makes this call only for the
            // warning, so a failure leaves the check out and the job starts:
            // an error here would release its slot as `not_started`, which
            // the resume pass does not start again. A single dispatch
            // needs the project's `repo` and is refused, as before.
            let key = claim.task["project"].as_str().unwrap_or_default();
            let mut lookup_note = None;
            let project = if opts.repo_url.is_some() || opts.no_push {
                None
            } else if let Some(g) = &opts.group {
                let looked_up = if g.file.args.repo_url.is_some() {
                    Ok(None)
                } else if cfg!(debug_assertions) && self.dispatch_hooks.project_lookup_fails {
                    Err(anyhow!("list_projects failed (test hook)"))
                } else {
                    crate::project_repos(&tracker, key).await.map(Some)
                };
                match looked_up {
                    Ok(p) => p,
                    Err(e) => {
                        let m = format!(
                            "could not look up the repositories of project {key} ({e:#}), so \
                             whether group {} pushes to one of them was not checked",
                            g.file.id
                        );
                        tracing::warn!("{m}");
                        lookup_note = Some(m);
                        None
                    }
                }
            } else {
                Some(crate::project_repos(&tracker, key).await?)
            };
            let project_repo = if opts.group.is_some() {
                None
            } else if let Some(url) = &opts.repo_url {
                Some(url.clone())
            } else {
                project.as_ref().and_then(|p| p.repo.clone())
            };
            self.prepare(
                &repo,
                &run,
                worker,
                task,
                &claim,
                &id,
                &worktree,
                project_repo.as_deref(),
                opts.repo_url.is_some(),
                project.as_ref(),
                opts.group.as_ref().map(|g| g.file.as_ref()),
                &tracker,
                server,
                &worker_token,
                memory_enabled,
                opts.no_push,
            )
            .await
            .map(|mut p| {
                p.warnings.extend(lookup_note);
                p
            })
        };
        let mut prepared = match prepared.await {
            Ok(p) => p,
            Err(e) => {
                release_prior(&e).await;
                abandon(&id);
                return Err(e);
            }
        };
        prepared.warnings.extend(missing_env_msg);
        if let Some(d) = &over {
            // In the job's record too, not only the client's log: whoever
            // reads the job learns the lease was not free.
            prepared.warnings.push(format!(
                "took the lease over from failed job {} (attempt {})",
                d.job, d.attempt
            ));
        }
        prepared.warnings.extend(credit_warning);
        if let scope::Scope::Warn(m) = scope::check(cfg, &self.parent_env, worker, &w) {
            prepared.warnings.push(m);
        }
        // The automatic-work budget (AB-2514, AB-3628): a subscription job
        // past the allowance (the paced limit, the share or the burn
        // window's allowance; the message names which) warns and proceeds;
        // nothing is refused. Ahead of pace the share itself is not spent,
        // so the job spends automatic share early; past the share (flat or
        // in the burn window) it draws on the interactive reserve.
        if let Some((sub_name, sub)) = cfg.subscription_of(&w) {
            let now = chrono::Utc::now().timestamp_millis();
            let standing = self.budget.standing(sub_name, sub, now).await;
            crate::leads::record_budget(&self.state_dir, sub_name, &standing, now);
            prepared.warnings.extend(budget_warning(&standing));
        }
        let (prompt_template, prompt_template_version) = match &opts.group {
            Some(g) => (
                g.file.prompt_template.clone(),
                g.file.prompt_template_version.clone(),
            ),
            None => {
                let name = prompt_template_name(&claim.task);
                (name.to_string(), prompt_template_version_of(name))
            }
        };
        let mcp_servers = cfg.mcp_servers(&w);
        let timeout = w.max_duration();
        // 8, assembled here: the sandbox below reads and adds to it.
        let mut worker_env = assemble_worker_env(
            self.worker_env(&w),
            fixed_env,
            &prepared.isolation_env,
            &JobVars {
                id: &id,
                task,
                job_dir: &job_dir,
                handoff_path: &handoff_path,
                state_dir: &self.state_dir,
            },
            gateway_env,
        );
        // The worker's sandbox (AB-87), when `[isolation]` applies. The
        // self-test runs here, so a failure refuses the dispatch before any
        // worker starts.
        let project = claim.task["project"].as_str().unwrap_or_default();
        let sandboxed = async {
            let Some(grants) = cfg.isolation.for_job(worker, &w.agent, project)? else {
                return Ok(None);
            };
            // The prompt says what a sandboxed worker can reach.
            prepared.prompt.push_str(crate::sandbox::prompt_note());
            std::fs::write(job_dir.join(PROMPT_FILE), &prepared.prompt)?;
            let (program, args, stdin_prompt) =
                render_command(&w, &prepared.prompt, &job_dir.join(TRAJECTORY_DIR));
            if !stdin_prompt && prepared.prompt.len() > MAX_ARG_PROMPT {
                bail!(
                    "the prompt is {} bytes, too long for a command-line argument",
                    prepared.prompt.len()
                );
            }
            prepared.program = program;
            prepared.args = args;
            let shared_git = shared_state::common_dir(&repo).await?;
            let home = self
                .env_var("HOME")
                .context("[isolation] needs HOME in the client's environment")?;
            let token_file = w.set_env_from_file.get("CLAUDE_CODE_OAUTH_TOKEN").cloned();
            let input = crate::sandbox::JobInput {
                client: &self.supervisor_program,
                home: Path::new(&home),
                state_dir: &self.state_dir,
                job_dir: &job_dir,
                ctl_dir: &ctl,
                shared_git: &shared_git,
                job_id: &id,
                agent: &w.agent,
                program: &prepared.program,
                args: &prepared.args,
                env: &worker_env,
                token_file: token_file.as_deref(),
                server_url: server,
                read_grants: &grants.read,
                port_grants: &grants.ports,
                deny: &grants.deny,
                tcp_ports: &grants.tcp_ports,
                sandbox_env: &self.dispatch_hooks.sandbox_env,
                selftest_mutant: self.dispatch_hooks.sandbox_selftest_mutant.as_deref(),
            };
            // The self-test blocks for about 1.5 s.
            let multi = tokio::runtime::Handle::current().runtime_flavor()
                == tokio::runtime::RuntimeFlavor::MultiThread;
            let mut sb = match multi {
                true => tokio::task::block_in_place(|| crate::sandbox::prepare_job(&input)),
                false => crate::sandbox::prepare_job(&input),
            }?;
            // The profile denies reading client.toml, which holds tokens, so
            // the worker's own client reads a copy without them, in the
            // sandbox directory the worker cannot write (AB-2361).
            let path = sb.spec.dir.join(crate::sandbox::WORKER_CONFIG_FILE);
            let text = toml::to_string(&cfg.worker_view(server))
                .context("writing the worker's client.toml")?;
            crate::sandbox::write_private(&path, &text)?;
            sb.env.push((CONFIG_ENV.into(), path.display().to_string()));
            Ok(Some(sb))
        };
        let sandbox = match sandboxed.await {
            Ok(s) => s,
            Err(e) => {
                let e = Refusal::of(e.context("preparing the worker's sandbox (AB-87)"));
                release_prior(&e).await;
                abandon(&id);
                return Err(e);
            }
        };
        if let Some(sb) = &sandbox {
            let names: Vec<&str> = sb.env.iter().map(|(k, _)| k.as_str()).collect();
            worker_env.retain(|(k, _)| !names.contains(&k.as_str()));
            worker_env.extend(sb.env.iter().cloned());
            worker_env.sort();
            prepared.program = sb.program.clone();
            prepared.args = sb.args.clone();
            prepared.warnings.extend(sb.warnings.iter().cloned());
        }
        let mut cfg = w.clone();
        // An inline token wins over `token_env` (`resolve_token`), so the
        // spec keeps `token_env` only when it is the one used: the refused-
        // token advice reads it, and nothing else reads it from the spec
        // (AB-4852).
        if cfg.token.take().is_some() {
            cfg.token_env = None;
        }
        let spec = Spec {
            spec_version: jobfiles::SPEC_VERSION,
            id: id.clone(),
            task: task.to_string(),
            worker: worker.to_string(),
            worker_actor: worker_actor.clone(),
            worker_config: cfg,
            timeout_ms: timeout.as_millis() as u64,
            idle_timeout_ms: w.idle_timeout().map(|d| d.as_millis() as u64),
            result_grace_ms: w.result_grace().map(|d| d.as_millis() as u64),
            server: server.to_string(),
            machine: self.machine.clone(),
            prompt: prepared.prompt.clone(),
            prompt_sources: prepared.prompt_sources.clone(),
            prompt_template,
            prompt_template_version,
            program: prepared.program.clone(),
            args: prepared.args.clone(),
            stdin_prompt: prepared.stdin_prompt,
            repo_root: repo.root.clone(),
            job_dir: job_dir.clone(),
            worktree: worktree.clone(),
            base_rev: prepared.base_rev.clone(),
            base: prepared.base_desc.clone(),
            branch: prepared.branch.clone(),
            remote: prepared.remote.clone(),
            remote_branch: prepared.remote_branch.clone(),
            base_code: prepared.base_code.clone(),
            remote_url: prepared.remote_url.clone(),
            warnings: prepared.warnings.clone(),
            prior_state: prior_state.clone(),
            retry_delays_ms: self
                .retry_delays
                .iter()
                .map(|d| d.as_millis() as u64)
                .collect(),
            build_dirs: Some(self.current().gc.build_dirs()),
            no_push: opts.no_push,
            push: self.current().push.clone(),
            sweep: self.current().sweep.clone(),
            autobahn_mcp_servers: mcp_servers,
            delivered_memories: prepared.delivered_memories.clone(),
            memory_arm: prepared.memory_arm,
            memory_fetch_status: prepared.memory_fetch_status,
            gateway: gateway_job.clone(),
            sandbox: sandbox.map(|s| s.spec),
            api_credit: w.api_credit.clone(),
            host: self.current().host.clone(),
            leads_tmux: self.current().leads.tmux.clone(),
        };
        st.job.branch = prepared.branch.clone();
        st.job.base = prepared.base_desc.clone();
        st.job.warnings = prepared.warnings.clone();
        let written = jobfiles::write_state(&ctl, &mut st, false)
            .and_then(|()| jobfiles::write_spec(&ctl, &spec));
        if let Err(e) = written {
            release_prior(&e).await;
            abandon(&id);
            return Err(e);
        }
        crate::faults::pause("dispatch_before_start").await?;
        // 8. (assembled before the spec)
        let payload = Payload {
            token: own_token.ok(),
            role_tokens: roles::role_tokens(&self.current(), &self.parent_env),
            worker_env,
            supervisor_fd: Some(3),
            task_fd: Some(4),
            server: None,
            hooks: self.hooks.clone(),
        };
        let status = supervisor::start_detached(
            &self.supervisor_program,
            &layout,
            &id,
            false,
            &payload,
            &[(ctl_lock.as_raw_fd(), 3), (task_lock.as_raw_fd(), 4)],
        )
        .await;
        drop(ctl_lock);
        drop(task_lock);
        self.wait_dispatch(&id, status, &tracker, task, &prior_state)
            .await
    }

    /// Step 2: take `task`'s lock. A held lock with an unfinished job on the
    /// task is refused at once. A held lock with none is retried every
    /// 100 ms for up to `wait`, rescanning each time. The scan reads only
    /// `phase` from state.json, and a recovery or supervisor writes `done`
    /// before it exits and closes the task lock, so a dispatch that starts
    /// just after a job ends can find the task lock held with no unfinished
    /// job (AB-132). Another dispatch in its steps 2 to 5 also holds it with
    /// no job yet; once it writes its job, the refusal names that job.
    async fn take_task_lock(&self, task: &str, wait: Duration) -> Result<std::fs::File> {
        let path = self.layout().task_lock(task);
        let started = tokio::time::Instant::now();
        loop {
            if let Some(lock) = procs::try_lock(&path)? {
                return Ok(lock);
            }
            if let Some((id, phase)) = self.unfinished_on_task(task).first() {
                return Err(Refusal::has_job(task, id, phase));
            }
            if started.elapsed() >= wait {
                bail!("{task} already has a dispatch in progress on this machine");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// If job `id` is a dispatch whose process died before its supervisor
    /// started (phase `dispatching` with its owner dead, or `recovering`
    /// from it), start its recovery if nobody has, and wait up to
    /// [`INTERRUPTED_DISPATCH_WAIT`] for it to reach `done`. `Ok(true)` when
    /// it did; `Ok(false)` for any other job, or one still not done, which
    /// the later steps refuse as before.
    pub(crate) async fn settle_interrupted_dispatch(&self, id: &str) -> Result<bool> {
        let ctl = self.layout().ctl(id);
        let from_dispatch =
            |s: &State| s.recovering_from.as_ref().unwrap_or(&s.phase) == &Phase::Dispatching;
        let Ok(st) = jobfiles::read_state(&ctl) else {
            return Ok(false);
        };
        if !from_dispatch(&st) {
            return Ok(false);
        }
        if let Some(lock) = procs::try_lock_existing(&ctl.join(LOCK_FILE))? {
            let st = jobfiles::read_state(&ctl)?;
            if st.phase == Phase::Done {
                return Ok(true);
            }
            if !from_dispatch(&st) {
                return Ok(false);
            }
            self.find(id, lock, None, st).await?;
        } else if st.phase == Phase::Dispatching && owner_alive(&st) {
            // A dispatch in progress, not one that was interrupted. (With
            // its owner dead, the lock is held by a finder that has not yet
            // written `recovering`.)
            return Ok(false);
        }
        let started = tokio::time::Instant::now();
        while started.elapsed() < INTERRUPTED_DISPATCH_WAIT {
            if procs::try_lock_existing(&ctl.join(LOCK_FILE))?.is_some()
                && jobfiles::read_state(&ctl).is_ok_and(|s| s.phase == Phase::Done)
            {
                return Ok(true);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok(false)
    }

    /// Create the control directory for `id` under its temporary name, lock
    /// it, write the first `state.json`, and rename it into place.
    /// With `tokens`, they are in it from the start, so a recovery finds them.
    fn create_ctl(
        &self,
        id: &str,
        st: &mut State,
        tokens: Option<&StoredTokens>,
    ) -> Result<std::fs::File> {
        let layout = self.layout();
        let tmp = layout.ctl_tmp(id);
        std::fs::create_dir_all(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        let lock = procs::try_lock(&tmp.join(LOCK_FILE))?
            .context("the new control directory's lock is held")?;
        let pid = std::process::id() as i32;
        st.owner = Some(Owner {
            kind: "dispatch".into(),
            pid,
            start: match procs::start_time(pid) {
                procs::ProcRead::Found(s) => Some(s),
                _ => None,
            },
        });
        jobfiles::write_state(&tmp, st, false)?;
        if let Some(t) = tokens
            && let Err(e) = roles::write_tokens(&tmp, t)
        {
            let _ = std::fs::remove_dir_all(&tmp);
            return Err(e);
        }
        std::fs::rename(&tmp, layout.ctl(id))?;
        Ok(lock)
    }

    /// The wait after the supervisor is started (subsection 1, "The wait").
    async fn wait_dispatch(
        &self,
        id: &str,
        status: Result<std::process::ExitStatus>,
        tracker: &Tracker,
        task: &str,
        prior_state: &str,
    ) -> Result<Job> {
        let layout = self.layout();
        let ctl = layout.ctl(id);
        if cfg!(debug_assertions)
            && let Some(p) = &self.dispatch_hooks.dispatch_first_poll_after
        {
            // Read state.json lazily on timeout so the error names the job's
            // phase at the deadline rather than right after spawn.
            crate::faults::wait_for_file(p, || {
                let phase = jobfiles::read_state(&ctl)
                    .ok()
                    .map(|s| s.recovering_from.as_ref().unwrap_or(&s.phase).to_string())
                    .unwrap_or_else(|| Phase::Dispatching.to_string());
                format!("job {id} in phase {phase}")
            })
            .await?;
        }
        let limit = match self.dispatch_hooks.dispatch_wait_ms {
            Some(ms) if cfg!(debug_assertions) => Duration::from_millis(ms),
            _ => DISPATCH_WAIT,
        };
        let started = tokio::time::Instant::now();
        let finder_error = |phase: &Phase| {
            anyhow!(
                "job {id}: the supervisor exited in phase {phase} before the worker was known to \
                 have started; recovery has started. Use wait_job or job_status with job id {id} \
                 for the result."
            )
        };
        loop {
            let lock = procs::try_lock_existing(&ctl.join(LOCK_FILE))?;
            let st = jobfiles::read_state(&ctl)?;
            match lock {
                Some(lock) => match st.phase {
                    Phase::Done => {
                        drop(lock);
                        return done_result(&st);
                    }
                    Phase::Dispatching => {
                        let mut status = match &status {
                            Ok(s) => format!("the intermediate exited with {s}"),
                            Err(e) => format!("starting it failed: {e:#}"),
                        };
                        // A supervisor that refused the job (a newer spec
                        // version, an unreadable spec) says why in its log.
                        if let Some(last) =
                            std::fs::read_to_string(ctl.join(jobfiles::SUPERVISOR_LOG))
                                .ok()
                                .and_then(|l| {
                                    l.lines()
                                        .rev()
                                        .find(|l| !l.trim().is_empty())
                                        .map(str::to_string)
                                })
                        {
                            status = format!("{status}; supervisor.log ends: {last}");
                        }
                        let state = match prior_state {
                            "backlog" | "ready" | "review" | "blocked" => prior_state,
                            _ => "ready",
                        };
                        let _: Result<Value> = tracker
                            .call(
                                "release_task",
                                json!({
                                    "task": task,
                                    "state": state,
                                    "note": crate::lease::release_note_with(id, &format!("dispatch failed: the supervisor did not start ({status})")),
                                    "job": id,
                                    "job_outcome": "not_started",
                                }),
                            )
                            .await;
                        let _ = std::fs::remove_dir_all(layout.job_dir(id));
                        layout.remove_ctl(id);
                        drop(lock);
                        bail!("the job supervisor did not start ({status})");
                    }
                    ref phase => {
                        let phase = phase.clone();
                        self.find(id, lock, None, st).await?;
                        return Err(finder_error(&phase));
                    }
                },
                None => {
                    let exec_ok = st.worker.as_ref().is_some_and(|w| w.exec_ok);
                    match &st.phase {
                        Phase::Done => return done_result(&st),
                        Phase::Dispatching | Phase::Starting => {}
                        Phase::Running if !exec_ok => {}
                        Phase::Stopping if !exec_ok => {}
                        Phase::Recovering => {
                            return Err(finder_error(
                                st.recovering_from.as_ref().unwrap_or(&st.phase),
                            ));
                        }
                        _ => return Ok(self.view(&st)),
                    }
                }
            }
            if started.elapsed() >= limit {
                let _ = std::fs::write(ctl.join(jobfiles::START_TIMEOUT_FILE), b"");
                bail!(
                    "job {id}: the supervisor did not report the worker started within {limit:?}; \
                     a cancel was requested. See {} and use wait_job with job id {id}.",
                    ctl.join(jobfiles::SUPERVISOR_LOG).display()
                );
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// `worker`'s own token, when it resolves.
    fn worker_token(&self, worker: &str) -> Option<String> {
        self.worker_config(worker)?
            .resolve_token(worker, &self.parent_env)
            .ok()
    }

    /// Every role's token that resolves: from the current client.toml, else
    /// from the one at start.
    fn role_tokens(&self) -> BTreeMap<String, String> {
        for w in self.refresh() {
            tracing::warn!("{w}");
        }
        let mut t = roles::role_tokens(&self.config, &self.parent_env);
        t.extend(roles::role_tokens(&self.current(), &self.parent_env));
        t
    }

    /// What this client acts for the job in `ctl` with. `worker` is the
    /// job's, or `None` when it is not known.
    fn job_auth(&self, ctl: &Path, st: &State, worker: Option<&str>) -> JobAuth {
        JobAuth::of(
            ctl,
            st,
            || self.worker_token(worker?),
            |r| self.role_tokens().remove(r),
        )
    }

    /// Revoke the tokens of role jobs that are done with nothing pending and
    /// whose owner did not (the server did not answer, or a kept release or
    /// attempt was completed since), and remove their files. A done job
    /// whose lock is held is tried again for up to [`RESUME_LOCK_WAIT`]: a
    /// child forked from this process while it held the lock, as the
    /// resumes before this in a pass do, keeps a copy until its exec
    /// (AB-3651).
    pub async fn revoke_finished_jobs(&self, policy: RetryPolicy) {
        let layout = self.layout();
        let mut todo = layout.job_ids();
        let mut retry = LockRetry::default();
        loop {
            let mut busy = Vec::new();
            for id in todo {
                let ctl = layout.ctl(&id);
                if !ctl.join(roles::TOKENS_FILE).exists() && !ctl.join(roles::MCP_FILE).exists() {
                    continue;
                }
                let _lock = match lock_ctl(&ctl) {
                    CtlLock::Held(l) => l,
                    // A live owner's job is not done; it revokes its own.
                    CtlLock::Busy
                        if jobfiles::read_state(&ctl).is_ok_and(|s| s.phase == Phase::Done) =>
                    {
                        busy.push(id);
                        continue;
                    }
                    CtlLock::Busy | CtlLock::Absent => continue,
                };
                let Ok(st) = jobfiles::read_state(&ctl) else {
                    continue;
                };
                // Minted by the server the job was dispatched with.
                let server = jobfiles::read_spec(&ctl)
                    .map(|s| s.server)
                    .unwrap_or_else(|_| self.server());
                let auth = self.job_auth(&ctl, &st, None);
                roles::revoke_finished(&server, &auth, policy, &st, &ctl, None).await;
            }
            if !retry.again(busy.len()).await {
                break;
            }
            todo = busy;
        }
    }

    /// Act as a finder for a job whose owner is dead.
    async fn find(
        &self,
        id: &str,
        lock: std::fs::File,
        task_lock: Option<std::fs::File>,
        st: State,
    ) -> Result<State> {
        let token = self.worker_token(&st.job.worker);
        supervisor::start_recovery(
            &self.supervisor_program,
            &self.layout(),
            id,
            lock,
            task_lock,
            st,
            token,
            &self.role_tokens(),
            &self.server(),
            &self.hooks,
        )
        .await
    }

    /// Read job `id`'s state, starting its recovery if its owner is dead
    /// and `find` is set.
    pub(crate) async fn observe(&self, id: &str, find: bool) -> Result<State> {
        if id.is_empty() || id.starts_with('.') || id.contains('/') {
            bail!("no job {id:?} on this machine");
        }
        let ctl = self.layout().ctl(id);
        if !ctl.join(jobfiles::STATE_FILE).exists() {
            bail!("no job {id:?} on this machine");
        }
        match procs::try_lock_existing(&ctl.join(LOCK_FILE))? {
            Some(lock) => {
                let st = jobfiles::read_state(&ctl)?;
                if st.phase == Phase::Done
                    || !find
                    || matches!(st.phase, Phase::Unknown(_))
                    || st.schema > jobfiles::SCHEMA
                {
                    return Ok(st);
                }
                self.find(id, lock, None, st).await
            }
            None => jobfiles::read_state(&ctl),
        }
    }

    /// A job as `job_status` shows it, with the queue for a queued job.
    fn view(&self, st: &State) -> Job {
        let mut j = st.job_view();
        if st.phase == Phase::Queued {
            j.queue = Some(self.queue_view(st));
        }
        j
    }

    fn queue_view(&self, st: &State) -> QueueView {
        let layout = self.layout();
        let mut queued: Vec<(u64, String)> = Vec::new();
        let mut running = Vec::new();
        for id in layout.job_ids() {
            let ctl = layout.ctl(&id);
            let Ok(s) = jobfiles::read_state(&ctl) else {
                continue;
            };
            if s.job.worker != st.job.worker {
                continue;
            }
            if s.phase == Phase::Queued
                && matches!(procs::try_lock_existing(&ctl.join(LOCK_FILE)), Ok(None))
            {
                queued.push((s.queue_ticket.unwrap_or(u64::MAX), id.clone()));
            }
            if s.slot.is_some() && s.phase != Phase::Done {
                running.push(id);
            }
        }
        queued.sort();
        let pos = queued
            .iter()
            .position(|(_, i)| *i == st.job.id)
            .unwrap_or(queued.len());
        let slots = jobfiles::read_spec(&layout.ctl(&st.job.id))
            .ok()
            .and_then(|s| s.worker_config.max_jobs)
            .unwrap_or(0);
        QueueView {
            position: pos as u32 + 1,
            ahead: queued[..pos].iter().map(|(_, i)| i.clone()).collect(),
            slots,
            running,
            held_by: st.host_hold.clone(),
        }
    }

    pub async fn job(&self, id: &str) -> Result<Job> {
        self.job_with(id, self.may_find()).await
    }

    /// `job`, with whether this caller may start a recovery.
    pub async fn job_with(&self, id: &str, find: bool) -> Result<Job> {
        let st = self.observe(id, find && self.may_find()).await?;
        let job = self.view(&st);
        self.note_delivered(&job).await;
        Ok(job)
    }

    pub async fn jobs(&self) -> Vec<Job> {
        self.jobs_with(self.may_find()).await
    }

    /// Every job in this state directory that is not `done`, plus jobs that
    /// reached `done` in the last 24 hours, newest first.
    pub async fn jobs_with(&self, find: bool) -> Vec<Job> {
        let now = jobfiles::now_ms();
        let mut out: Vec<(u64, State)> = Vec::new();
        for id in self.layout().job_ids() {
            let Ok(st) = self.observe(&id, find && self.may_find()).await else {
                continue;
            };
            // The end time: a later state write, such as the mark for a
            // delivered failure, moves `updated_at_ms`.
            let ended = st.ended_at_ms.unwrap_or(st.updated_at_ms);
            if st.phase == Phase::Done && now.saturating_sub(ended) > 24 * 3600 * 1000 {
                continue;
            }
            let t = id
                .split('-')
                .next()
                .and_then(|h| u64::from_str_radix(h, 16).ok())
                .unwrap_or(0);
            out.push((t, st));
        }
        out.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.job.id.cmp(&a.1.job.id)));
        let mut jobs = Vec::with_capacity(out.len());
        for (_, st) in &out {
            let job = self.view(st);
            self.note_delivered(&job).await;
            jobs.push(job);
        }
        jobs
    }

    /// Wait up to `timeout` for a job to finish, then return its state.
    pub async fn wait(&self, id: &str, timeout: Duration) -> Result<Job> {
        self.wait_with(id, timeout, self.may_find()).await
    }

    pub async fn wait_with(&self, id: &str, timeout: Duration, find: bool) -> Result<Job> {
        let started = tokio::time::Instant::now();
        loop {
            let st = self.observe(id, find && self.may_find()).await?;
            if st.phase == Phase::Done || started.elapsed() >= timeout {
                let job = self.view(&st);
                self.note_delivered(&job).await;
                return Ok(job);
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// Record that a caller received this job's done state through
    /// `wait_job`, `job_status` or `cancel_job`, so `notices` does not report
    /// it to this client's profile again (AB-99). A dispatched worker's own
    /// client does not mark: its caller is not the lead. Nor does a client
    /// whose profile cannot be told. See [`jobfiles::mark_reported`].
    pub(crate) async fn note_delivered(&self, job: &Job) {
        if self.may_find()
            && job.end.as_deref().is_some_and(|e| e != "succeeded")
            && let Some(profile) = self.profile()
        {
            jobfiles::mark_reported(&self.layout().ctl(&job.id), &profile).await;
        }
    }

    /// Ask a job to stop, then wait up to 60 s for it to end.
    pub async fn cancel(&self, id: &str) -> Result<Job> {
        let st = self.observe(id, false).await?;
        if st.schema > jobfiles::SCHEMA {
            bail!(
                "job {id} was written by a newer client (schema {}); cancel it from that client",
                st.schema
            );
        }
        let ctl = self.layout().ctl(id);
        std::fs::write(ctl.join(CANCEL_FILE), b"")
            .with_context(|| format!("creating {}", ctl.join(CANCEL_FILE).display()))?;
        // The supervisor acts on the file whether or not this process is
        // still running to wait for it.
        crate::faults::pause("cancel_after_request").await?;
        self.wait(id, Duration::from_secs(60)).await
    }

    /// Ask a running job's supervisor to keep the worker running for at
    /// least `minutes` more (1-1440), within its `max_minutes` cap. The
    /// request is a file in the job's control directory; this waits up to
    /// 5 s for the supervisor to apply it and returns the job with its new
    /// `deadline_ms`.
    pub async fn extend(&self, id: &str, minutes: u64) -> Result<Job> {
        if !(1..=24 * 60).contains(&minutes) {
            bail!("minutes must be 1-1440, not {minutes}");
        }
        let st = self.observe(id, false).await?;
        if st.schema > jobfiles::SCHEMA {
            bail!(
                "job {id} was written by a newer client (schema {}); extend it from that client",
                st.schema
            );
        }
        // A recovery that watches a live worker (resumed from `running`)
        // reads extension requests as the supervisor did (S6).
        let worker_runs = |st: &State| {
            st.phase == Phase::Running
                || (st.phase == Phase::Recovering && st.recovering_from == Some(Phase::Running))
        };
        if !worker_runs(&st) || st.deadline_ms.is_none() {
            bail!(
                "job {id} is {}; only a job whose worker is running has a deadline to extend",
                st.phase
            );
        }
        // Past its deadline the supervisor is stopping the worker (SIGTERM,
        // then SIGKILL after the grace period) and reads no requests.
        if let Some(d) = st.deadline_ms
            && d <= jobfiles::now_ms()
        {
            bail!(
                "job {id} is past its deadline and its worker is being stopped; it cannot be \
                 extended"
            );
        }
        let until_ms = jobfiles::now_ms().saturating_add(minutes * 60_000);
        let ctl = self.layout().ctl(id);
        let req = jobfiles::request_extend(&ctl, jobfiles::ExtendRequest { until_ms })?;
        let started = tokio::time::Instant::now();
        while req.exists() && started.elapsed() < Duration::from_secs(5) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // The supervisor removes the request after writing state.json.
        let applied = !req.exists();
        let st = jobfiles::read_state(&ctl)?;
        let mut j = self.view(&st);
        if !applied && !worker_runs(&st) {
            let _ = std::fs::remove_file(&req);
            j.warnings
                .push("the worker stopped before the supervisor applied the extension".into());
        } else if !applied {
            let _ = std::fs::remove_file(&req);
            j.warnings.push(format!(
                "the supervisor did not apply the extension within 5 s, and the request was \
                 removed. Either the worker reached its deadline and is being stopped, the \
                 supervisor is not running, or the supervisor was started by a client from before \
                 extend_job, which ignores the request (state.json written by client {})",
                st.client_version
            ));
        } else if let Some(m) = st.max_deadline_ms
            && until_ms > m
        {
            j.warnings.push(format!(
                "the extension was cut to the job's max_minutes cap, {} s from now",
                m.saturating_sub(jobfiles::now_ms()) / 1000
            ));
        }
        Ok(j)
    }

    /// Run the job-directory sweep (`gc::sweep`) with the current
    /// client.toml's `[gc]`. `None` in a dispatched worker's own client,
    /// which leaves other jobs alone.
    pub async fn sweep_job_dirs(&self) -> Option<crate::gc::Report> {
        if !self.may_find() {
            return None;
        }
        for w in self.refresh() {
            tracing::warn!("{w}");
        }
        let opts = crate::gc::Options::from_config(&self.current().gc, false);
        Some(crate::gc::sweep(&self.layout(), &opts).await)
    }

    /// Start recovery for every job in this state directory whose owner is
    /// dead. Run at client start, next to `resume_pending_attempts`; never
    /// in a dispatched worker's own client.
    pub async fn recover_dead_jobs(&self) {
        if !self.may_find() {
            return;
        }
        for id in self.layout().job_ids() {
            let _ = self.observe(&id, true).await;
        }
    }

    /// [`Self::recover_dead_jobs`] for the service (docs/design.md, "The
    /// client service"): a job whose worker's token (for a job with a role,
    /// neither its own stored token nor its role's) does not resolve from
    /// this process's config and environment is not recovered here, since a
    /// recovery without the token gives up on pushing, releasing and
    /// uploading for good, and an MCP client that has the token would never
    /// get the job. Returns the ids of the jobs left for that reason.
    pub async fn recover_dead_jobs_with_tokens(&self) -> Vec<String> {
        if !self.may_find() {
            return Vec::new();
        }
        let layout = self.layout();
        let mut left = Vec::new();
        for id in layout.job_ids() {
            let ctl = layout.ctl(&id);
            // Only a job `observe` would recover: its owner dead (the lock
            // free), not done, in a phase and schema this client knows.
            // The lock is dropped before `observe` takes it again.
            match procs::try_lock_existing(&ctl.join(LOCK_FILE)) {
                Ok(Some(_free)) => {}
                _ => continue,
            }
            let Ok(st) = jobfiles::read_state(&ctl) else {
                continue;
            };
            if st.phase == Phase::Done
                || matches!(st.phase, Phase::Unknown(_))
                || st.schema > jobfiles::SCHEMA
            {
                continue;
            }
            if !self.job_auth(&ctl, &st, Some(&st.job.worker)).resolves() {
                left.push(id);
                continue;
            }
            let _ = self.observe(&id, true).await;
        }
        left
    }

    /// The commit a job starts from, the branch it pushes to, and the
    /// remote: from the task's latest handoff, else the default branch of
    /// the remote that fetches from `project_repo` (the repository URL
    /// recorded on the task's project, or the dispatch's `repo_url` when
    /// `from_dispatch`), else of the default remote. `project` is the
    /// project's repositories when the dispatch names none: a handoff whose
    /// repository is not one of them is followed, with a warning (AB-188).
    /// A handoff's commit must be on a branch of its repository: for one
    /// whose history shares nothing with them, or that is not here at all,
    /// `unpushed_refusal` says why, and for one that may be on a branch
    /// since deleted or force-pushed, `unpushed` does (AB-4705).
    pub(crate) async fn choose_base(
        &self,
        repo: &Repo,
        task: &str,
        latest_handoff: Option<&Handoff>,
        project_repo: Option<&str>,
        from_dispatch: bool,
        project: Option<&ProjectRepos>,
    ) -> Result<Base> {
        // Start from the latest handoff's commit when it is in this
        // repository, else from HEAD. The handoff's branch, when it names
        // one, is kept even if the task's ref has changed since (a project
        // rename turns AB-12 into AUTOBAHN-12, and the work stays on
        // task/ab-12); only a task without one gets task/<current ref>.
        let code = latest_handoff.and_then(|h| h.code.clone());
        let mut warnings = Vec::new();
        let mut base = "HEAD".to_string();
        let mut remote_branch = format!("task/{}", task.to_ascii_lowercase());
        let remote;
        // The URL the job's remote must fetch from, checked again at spawn
        // (`Spec::remote_url`).
        let mut remote_url = None;
        let mut foreign_note = None;
        let mut unpushed_note = None;
        let mut unpushed_refusal = None;
        if let Some(c) = &code {
            // The handoff's repository decides; a `repo_url` naming another
            // one is a mistake in the dispatch, not an override.
            if from_dispatch
                && let Some(url) = project_repo
                && normalize_url(url) != normalize_url(&c.repo)
            {
                bail!(
                    "repo_url {url} differs from the repository of the task's latest handoff \
                     ({}); a task with a handoff pushes to the handoff's repository, so omit \
                     repo_url or pass that URL",
                    c.repo
                );
            }
            // The handoff can name another project's repository, written
            // from the wrong checkout (AB-188). The server allows that, so
            // dispatch follows it when it can and says so, and refuses with
            // the handoff named when no remote fetches from it.
            let h = latest_handoff.expect("code comes from the latest handoff");
            let named = format!(
                "the task's latest handoff {} (by {}, {}) names repository {}",
                h.id, h.author, h.created_at, c.repo
            );
            let foreign = project.and_then(|p| p.foreign(&c.repo));
            remote = find_remote(repo, &c.repo).await.with_context(|| {
                let project = match &foreign {
                    Some(p) => format!(", and the task's project records {p}"),
                    None => String::new(),
                };
                format!(
                    "{named}{project}; dispatch starts from the handoff's commit and pushes \
                     only to its repository. If the work is in {}, dispatch with repo_path set \
                     to a checkout of it. If the handoff names the wrong repository, {}, and \
                     dispatch again",
                    c.repo,
                    handoff_fix(task)
                )
            })?;
            foreign_note = foreign.map(|p| {
                format!(
                    "{named}, which is not the task's project's ({p}); dispatch starts from \
                     the handoff's commit and pushes to {}",
                    c.repo
                )
            });
            remote_url = Some(c.repo.clone());
            // The job pushes the handoff's history to its repository, so the
            // commit must have been pushed there (AB-4705); a handoff written
            // by hand can name a commit pushed only to another repository.
            // The fetch is needed in any case; the result is not used for a
            // `no_push` job, which pushes nothing.
            let pushed = repo
                .pushed_to(&remote, c.branch.as_deref(), &c.commit)
                .await?;
            let where_ = format!("{} (remote {remote} here)", c.repo);
            match pushed {
                HandoffCommit::Yes => {}
                HandoffCommit::Missing => {
                    unpushed_refusal = Some(format!(
                        "{named} and commit {}, which is on no branch of {where_} and not in \
                         {}; dispatch starts from the handoff's commit. If the commit is in \
                         another checkout, push it to a branch of {} and dispatch again. If \
                         the handoff names the wrong commit or repository, {}, and dispatch \
                         again",
                        c.commit,
                        repo.root.display(),
                        c.repo,
                        handoff_fix(task)
                    ))
                }
                HandoffCommit::Unrelated => {
                    unpushed_refusal = Some(format!(
                        "{named} and commit {}, which is on no branch of {where_} and shares \
                         no history with any of them, so it was not pushed there; dispatch \
                         would push another repository's history to {}. If the handoff names \
                         the wrong repository or commit, {}, and dispatch again. If the commit \
                         does belong in {}, push it to a branch there and dispatch again",
                        c.commit,
                        c.repo,
                        handoff_fix(task),
                        c.repo
                    ))
                }
                HandoffCommit::Unknown { new, seen } => {
                    let seen = match seen {
                        Some(s) => format!(" ({s})"),
                        None => String::new(),
                    };
                    unpushed_note = Some(format!(
                        "{named} and commit {}, which is on no branch of {where_}{seen}, and \
                         {new} of its commits are on none; that is expected when its branch \
                         was deleted after a squash merge or force-pushed, but if the commit \
                         was pushed only to another repository, the job pushes that history \
                         to {}",
                        c.commit, c.repo
                    ));
                }
            }
            base = c.commit.clone();
            if let Some(b) = &c.branch {
                remote_branch = b.clone();
            }
        } else if let Some(url) = project_repo {
            // A task with no handoff pushes to the remote whose fetch URL is
            // the project's repository URL, not to the default remote: a
            // worker can leave `git remote set-url` or a
            // `url.<base>.insteadOf` in the repository's config, and the
            // default remote would then fetch from and push to wherever it
            // points (AB-192). `git remote get-url` applies `insteadOf`.
            remote = find_remote(repo, url).await.with_context(|| {
                if from_dispatch {
                    format!(
                        "the dispatch's repo_url is {url}, and dispatch pushes a task with no \
                         handoff only to a remote that fetches from it"
                    )
                } else {
                    format!(
                        "the task's project records repository {url}, and dispatch pushes a \
                         task with no handoff only to a remote that fetches from it (an earlier \
                         job's worker can leave a `git remote set-url` or `url.<base>.insteadOf` \
                         in the repository's config); for a task whose work is in another \
                         repository, dispatch with repo_url set to that repository's URL"
                    )
                }
            })?;
            remote_url = Some(url.to_string());
        } else {
            remote = repo.default_remote().await?;
        }
        let base_desc = match &code {
            Some(c) => format!("handoff commit {}", c.commit),
            None => {
                // A new task starts from the remote's default branch, not
                // from whatever the repository has checked out: a pickup
                // leaves it on the previous task's branch, and starting
                // there would stack unrelated work on it.
                match repo.remote_default_branch(&remote).await {
                    Ok((name, sha)) => {
                        base = sha.clone();
                        format!("{remote}/{name} ({sha})")
                    }
                    Err(e) => {
                        let sha = repo.head().await?;
                        let at = match repo.branch().await {
                            Ok(b) => format!("HEAD of {b} ({sha})"),
                            Err(_) => format!("detached HEAD ({sha})"),
                        };
                        warnings.push(format!(
                            "could not find {remote}'s default branch ({e:#}); starting from {at}"
                        ));
                        if repo.status().await?.tracked_changes {
                            warnings.push(format!(
                                "{} has uncommitted changes; the worker starts without them",
                                repo.root.display()
                            ));
                        }
                        at
                    }
                }
            }
        };
        Ok(Base {
            rev: base,
            desc: base_desc,
            remote,
            remote_branch,
            remote_url,
            code,
            warnings,
            foreign: foreign_note,
            unpushed: unpushed_note,
            unpushed_refusal,
        })
    }

    /// What [`Self::choose_base`] is for a group job: the group file's base
    /// commit and repository URL, whose remote is looked up for each job,
    /// and a branch of the job's own. A group made without `repo_url` whose
    /// repository is none of `project`'s gets a warning on each job, whether
    /// the repository came from the task's handoff or the project's `repo`
    /// has changed since the group was made (AB-188).
    async fn group_base(
        &self,
        repo: &Repo,
        task: &str,
        g: &GroupFile,
        id: &str,
        project: Option<&ProjectRepos>,
    ) -> Result<Base> {
        let remote = find_remote(repo, &g.repo).await.map_err(|e| {
            Refusal::of(e.context(format!(
                "group {} pushes to {}, the repository chosen when it was made (an earlier job's \
                 worker can leave a `git remote set-url` or `url.<base>.insteadOf` in the \
                 repository's config)",
                g.id, g.repo
            )))
        })?;
        let present = async || {
            repo.git(&["cat-file", "-e", &format!("{}^{{commit}}", g.base_commit)])
                .await
        };
        repo.git(&["fetch", "--quiet", "--", &remote]).await?;
        // The fetch brought back the remote-tracking refs of the group's
        // earlier jobs, which their ends deleted (`forget_group_branch` in
        // supervisor.rs).
        let earlier = crate::groups::job_branch(task, &g.id, "");
        let refs = repo
            .git(&[
                "for-each-ref",
                "--format=%(refname)",
                &format!("refs/remotes/{remote}/{earlier}*"),
            ])
            .await?;
        for r in refs.lines() {
            repo.git(&["update-ref", "-d", r]).await?;
        }
        present()
            .await
            .with_context(|| format!("the group's base commit {} is gone", g.base_commit))?;
        let mut warnings = Vec::new();
        if g.args.repo_url.is_none()
            && let Some(p) = project.and_then(|p| p.foreign(&g.repo))
        {
            let from = match &g.handoff_id {
                Some(h) => format!(", from the task's handoff {h}"),
                None => String::new(),
            };
            warnings.push(format!(
                "group {} pushes to {}, the repository chosen when it was made{from}, which is \
                 not the task's project's ({p}). If that is wrong, abandon the group with \
                 cancel_job {}; if the task's latest handoff names the wrong repository, {}; \
                 then make a new group",
                g.id,
                g.repo,
                g.id,
                handoff_fix(task)
            ));
        }
        warnings.extend(g.unpushed.clone());
        Ok(Base {
            rev: g.base_commit.clone(),
            desc: format!("group {} base {}", g.id, g.base_commit),
            remote,
            remote_branch: crate::groups::job_branch(task, &g.id, id),
            remote_url: Some(g.repo.clone()),
            code: Some(CodeRef {
                repo: g.repo.clone(),
                branch: None,
                commit: g.base_commit.clone(),
            }),
            warnings,
            foreign: None,
            unpushed: None,
            unpushed_refusal: None,
        })
    }

    /// The checks and choices `dispatch` makes before the worktree exists:
    /// the base, the branches, the prompt, the handoff-path check, hook
    /// isolation, and the command. `project_repo` is the repository URL
    /// recorded on the task's project, if any, or the dispatch's `repo_url`
    /// when `from_dispatch`. `project` is the project's repositories, for
    /// the warning about a handoff from another repository.
    #[allow(clippy::too_many_arguments)]
    async fn prepare(
        &self,
        repo: &Repo,
        w: &WorkerConfig,
        worker: &str,
        task: &str,
        claim: &Claim,
        id: &str,
        worktree: &Path,
        project_repo: Option<&str>,
        from_dispatch: bool,
        project: Option<&ProjectRepos>,
        group: Option<&GroupFile>,
        tracker: &Tracker,
        server: &str,
        worker_token: &str,
        memory_enabled: bool,
        no_push: bool,
    ) -> Result<Prepared> {
        let Base {
            rev: base,
            desc: base_desc,
            remote,
            remote_branch,
            remote_url,
            code,
            mut warnings,
            foreign,
            unpushed,
            unpushed_refusal,
        } = match group {
            Some(g) => self.group_base(repo, task, g, id, project).await?,
            None => {
                self.choose_base(
                    repo,
                    task,
                    claim.latest_handoff.as_ref(),
                    project_repo,
                    from_dispatch,
                    project,
                )
                .await?
            }
        };
        // A `no_push` job pushes nothing, so it may start from a commit
        // that is on no branch of the handoff's repository (AB-4705).
        if !no_push && let Some(r) = unpushed_refusal {
            bail!("{r}");
        }
        if !no_push && let Some(u) = unpushed {
            warnings.push(format!(
                "{u}. If so, stop this job with cancel_job {id} (or wait until it ends), then \
                 {}, and dispatch again",
                handoff_fix(task)
            ));
        }
        if let Some(f) = foreign {
            // The job holds the task's lease, so the correction waits until
            // it has ended.
            warnings.push(format!(
                "{f}. If the handoff names the wrong repository, stop this job with cancel_job \
                 {id} (or wait until it ends), then {}, and dispatch again",
                handoff_fix(task)
            ));
        }
        // A branch checked out in another worktree cannot be checked out
        // again, so a worker that would collide gets its own local name.
        // It still pushes to remote_branch, through its upstream config.
        let mut branch = remote_branch.clone();
        if repo
            .git(&[
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ])
            .await
            .is_ok()
        {
            branch = format!("{branch}-{id}");
        }
        if !autobahn_types::valid_branch_name(&branch) {
            bail!("cannot make a branch name from {branch:?}");
        }
        if branch.len() > shared_state::MAX_JOB_BRANCH_LEN {
            bail!(
                "branch name {branch:?} is over {} bytes; dispatch names a file after the branch's bytes in hex and must fit the 255-byte file name limit",
                shared_state::MAX_JOB_BRANCH_LEN
            );
        }
        let wt = worktree.to_str().context("worktree path is not UTF-8")?;
        let _ = wt;
        // The checks that refuse a dispatch run before the worktree exists.
        let stdin_mode = !w.command.iter().any(|a| a.contains("{prompt}"));
        if !stdin_mode {
            warnings.push(prompt_in_argv_warning(worker));
        }
        let (prompt, prompt_sources, delivered_memories, memory_arm, memory_fetch_status) =
            match group {
                Some(g) => (
                    g.prompt.clone(),
                    g.prompt_sources.clone(),
                    g.delivered_memories.clone(),
                    g.memory_arm,
                    g.memory_fetch_status,
                ),
                None => {
                    let base_sources =
                        prompt_sources_of(&claim.task, claim.latest_handoff.as_ref());
                    if !memory_enabled {
                        (
                            render_prompt(task, &claim.task, claim.latest_handoff.as_ref()),
                            base_sources,
                            Vec::new(),
                            None,
                            None,
                        )
                    } else {
                        match crate::memory::check_worker_mcp_isolation(w, server, worker_token) {
                            Err(reason) => {
                                warnings.push(format!(
                                    "shared memories not delivered to worker {worker}: {reason}"
                                ));
                                (
                                    render_prompt(task, &claim.task, claim.latest_handoff.as_ref()),
                                    base_sources,
                                    Vec::new(),
                                    None,
                                    None,
                                )
                            }
                            Ok(mcp_mode) => {
                                let no_mcp = mcp_mode == crate::memory::WorkerMcpMode::NoMcp;
                                match crate::memory::fetch_context(
                                    tracker,
                                    MemorySurface::Dispatch,
                                    task,
                                    remote_url.as_deref(),
                                )
                                .await
                                {
                                    crate::memory::FetchOutcome::Ok(ctx) => {
                                        let prep = crate::memory::prepare_dispatch_memories(
                                            &ctx,
                                            &base_sources,
                                            !stdin_mode,
                                            no_mcp,
                                            |pm| {
                                                render_prompt_with_memories(
                                                    task,
                                                    &claim.task,
                                                    claim.latest_handoff.as_ref(),
                                                    pm,
                                                )
                                            },
                                        );
                                        warnings.extend(prep.warnings);
                                        (
                                            prep.prompt,
                                            prep.prompt_sources,
                                            prep.delivered_memories,
                                            Some(prep.memory_arm),
                                            Some(prep.memory_fetch_status),
                                        )
                                    }
                                    crate::memory::FetchOutcome::Unsupported(wmsg) => {
                                        warnings.push(wmsg);
                                        (
                                            render_prompt(
                                                task,
                                                &claim.task,
                                                claim.latest_handoff.as_ref(),
                                            ),
                                            base_sources,
                                            Vec::new(),
                                            Some(MemoryArm::AlwaysOn),
                                            Some(MemoryFetchStatus::Unsupported),
                                        )
                                    }
                                    crate::memory::FetchOutcome::Error(wmsg) => {
                                        warnings.push(wmsg);
                                        (
                                            render_prompt(
                                                task,
                                                &claim.task,
                                                claim.latest_handoff.as_ref(),
                                            ),
                                            base_sources,
                                            Vec::new(),
                                            Some(MemoryArm::AlwaysOn),
                                            Some(MemoryFetchStatus::Error),
                                        )
                                    }
                                }
                            }
                        }
                    }
                }
            };
        let job_dir = worktree.parent().context("worktree has no parent")?;
        let trajectory_dir = job_dir.join(TRAJECTORY_DIR);
        std::fs::create_dir_all(&trajectory_dir)?;
        std::fs::write(job_dir.join(PROMPT_FILE), &prompt)?;
        // The worktree would be checked out from `base`, so that commit is
        // what the handoff-path check looks at. `rev-parse` resolves the tree
        // entry whatever it is, a submodule included.
        if repo
            .git(&[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{base}:{HANDOFF_FILE}"),
            ])
            .await
            .is_ok()
        {
            bail!(
                "{base} already has a file named {HANDOFF_FILE}; dispatch uses that name for the \
                 worker's handoff and deletes it before committing"
            );
        }
        // Before the worktree exists and before the worker runs.
        let isolation = Isolation::create(repo, job_dir, w.attribution_line().as_deref()).await?;
        let (program, args, stdin_prompt) = render_command(w, &prompt, &trajectory_dir);
        if !stdin_prompt && prompt.len() > MAX_ARG_PROMPT {
            bail!(
                "the prompt is {} bytes, too long for a command-line argument; configure worker \
                 {worker} to read it from stdin (leave {{prompt}} out of its command)",
                prompt.len()
            );
        }
        let _ = id;
        Ok(Prepared {
            base_rev: base,
            base_desc,
            branch,
            remote,
            remote_branch,
            warnings,
            prompt,
            prompt_sources,
            delivered_memories,
            memory_arm,
            memory_fetch_status,
            program,
            args,
            stdin_prompt,
            isolation_env: isolation.env().to_vec(),
            base_code: code,
            remote_url,
        })
    }

    /// Whether any job's control directory holds a kept release
    /// ([`supervisor::PENDING_RELEASE_FILE`]).
    pub fn has_pending_releases(&self) -> bool {
        let layout = self.layout();
        layout
            .job_ids()
            .into_iter()
            .any(|id| supervisor::pending_release_in(&layout.ctl(&id)).is_file())
    }

    /// Send kept releases from a running client (AB-100): every `every`,
    /// while any job has a [`supervisor::PENDING_RELEASE_FILE`], run
    /// `resume_pending_releases` and then `resume_pending_attempts`. A
    /// release kept after this client started would otherwise wait for the
    /// next client start, and the job's lease can expire first
    /// (docs/design.md, "A release that runs out of budget"). Never
    /// returns; run it in a task of its own, never in a dispatched worker's
    /// client.
    pub async fn resume_kept_releases_every(&self, every: Duration) {
        // A job's supervisor lock is held while its release is tried, so a
        // down server is tried for a short budget and again on a later pass.
        let policy = self.running_resume_policy();
        loop {
            tokio::time::sleep(every).await;
            if !self.has_pending_releases() {
                self.revoke_finished_jobs(policy).await;
                continue;
            }
            for what in self.resume_releases(policy).await {
                tracing::info!("completed a pending release: {what}");
            }
            let ids = self.resume_pending_attempts().await;
            if !ids.is_empty() {
                tracing::info!("recorded {} pending attempt(s): {ids:?}", ids.len());
            }
            self.revoke_finished_jobs(policy).await;
        }
    }

    /// The retry policy of a kept release or a pending attempt tried from
    /// a pass that repeats: the supervisor's, with its budget cut to
    /// [`RUNNING_RESUME_BUDGET`].
    pub fn running_resume_policy(&self) -> RetryPolicy {
        let mut policy = self.hooks.supervisor_policy();
        policy.budget = policy.budget.min(RUNNING_RESUME_BUDGET);
        policy
    }

    /// Complete the releases that finished jobs kept because the server did
    /// not answer them within their budget ([`supervisor::PENDING_RELEASE_FILE`]).
    /// Run at client start, before `resume_pending_attempts`, and from a
    /// running client by [`Self::resume_kept_releases_every`]. A job whose
    /// supervisor lock stays held for [`RESUME_LOCK_WAIT`] is skipped; its
    /// owner or recovery handles it. Returns what was done, per job.
    pub async fn resume_pending_releases(&self) -> Vec<String> {
        self.resume_releases(self.hooks.supervisor_policy()).await
    }

    /// `resume_pending_releases`, with each job's calls retried under
    /// `policy`. The job's supervisor lock is held for as long as its calls
    /// take.
    pub async fn resume_pending_releases_with(&self, policy: RetryPolicy) -> Vec<String> {
        self.resume_releases(policy).await
    }

    /// [`Self::resume_pending_releases_with`]'s body.
    async fn resume_releases(&self, policy: RetryPolicy) -> Vec<String> {
        let layout = self.layout();
        let mut todo: Vec<String> = layout
            .job_ids()
            .into_iter()
            .filter(|id| supervisor::pending_release_in(&layout.ctl(id)).is_file())
            .collect();
        let mut done = Vec::new();
        let mut retry = LockRetry::default();
        loop {
            let mut busy = Vec::new();
            for id in todo {
                let ctl = layout.ctl(&id);
                match lock_ctl(&ctl) {
                    CtlLock::Held(_lock) => {
                        done.extend(self.resume_release(&id, &ctl, policy).await)
                    }
                    CtlLock::Busy => busy.push(id),
                    CtlLock::Absent => {}
                }
            }
            if !retry.again(busy.len()).await {
                break;
            }
            todo = busy;
        }
        done
    }

    /// Complete job `id`'s kept release, with its lock held.
    async fn resume_release(&self, id: &str, ctl: &Path, policy: RetryPolicy) -> Option<String> {
        let server = self.server();
        let file = supervisor::pending_release_in(ctl);
        let st = jobfiles::read_state(ctl).ok()?;
        if !file.is_file() || st.phase != Phase::Done {
            return None;
        }
        let p: supervisor::PendingRelease = match std::fs::read(&file)
            .map_err(anyhow::Error::from)
            .and_then(|b| serde_json::from_slice(&b).map_err(Into::into))
        {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!("{}: unreadable pending release: {e:#}", file.display());
                let _ = std::fs::rename(&file, ctl.join(supervisor::REJECTED_RELEASE_FILE));
                return None;
            }
        };
        if p.server.trim_end_matches('/') != server {
            tracing::warn!(
                "{}: written for {}, this client uses {}; left",
                file.display(),
                p.server,
                server
            );
            return None;
        }
        let Some(tracker) = self
            .job_auth(ctl, &st, Some(&p.worker))
            .tracker(&server, policy, ctl, &p.task, id, None)
        else {
            tracing::warn!(
                "{}: no token for worker {}{}",
                file.display(),
                p.worker,
                for_role(&st)
            );
            return None;
        };
        match supervisor::complete_pending_release(&tracker, ctl, &p).await {
            Ok(what) => {
                tracing::info!("job {id}: {what}");
                Some(format!("job {id}: {what}"))
            }
            Err(e) => {
                tracing::warn!("job {id}: pending release not completed: {e:#}");
                None
            }
        }
    }

    /// Upload every pending attempt under the state directory: ones an
    /// earlier run could not upload, and ones another client on this
    /// directory is uploading now (the idempotency key makes the second send
    /// return the stored attempt). Returns the ids recorded. A file that
    /// still fails, one written for another server, and one the server
    /// answers 403 or 404 (it may be the wrong server or token) stay for a
    /// later start; one that does not parse, or that the server refuses for
    /// good, is moved to `attempt.rejected.json`. A control directory with an
    /// `attempt.pending.json` whose lock is held is tried again for up to
    /// [`RESUME_LOCK_WAIT`]; other held directories are skipped.
    pub async fn resume_pending_attempts(&self) -> Vec<String> {
        self.resume_pending_attempts_with(self.hooks.supervisor_policy())
            .await
    }

    /// `resume_pending_attempts`, with each upload retried under `policy`.
    /// The service passes [`RUNNING_RESUME_BUDGET`] (docs/design.md, "The
    /// client service").
    pub async fn resume_pending_attempts_with(&self, policy: RetryPolicy) -> Vec<String> {
        let mut dirs: Vec<PathBuf> = std::fs::read_dir(self.state_dir.join("jobs"))
            .map(|rd| rd.flatten().map(|e| e.path()).collect())
            .unwrap_or_default();
        dirs.extend(
            self.done_pending_attempt_dirs(self.layout().job_ids())
                .await,
        );
        self.upload_pending_attempt_dirs(dirs, policy).await
    }

    /// Upload the pending attempts of `ids` whose jobs are `done` and whose
    /// supervisor lock is free, retrying each upload under `policy`. Returns
    /// the attempt ids recorded.
    pub(crate) async fn resume_pending_attempts_for(
        &self,
        ids: Vec<String>,
        policy: RetryPolicy,
    ) -> Vec<String> {
        let dirs = self.done_pending_attempt_dirs(ids).await;
        self.upload_pending_attempt_dirs(dirs, policy).await
    }

    async fn done_pending_attempt_dirs(&self, mut todo: Vec<String>) -> Vec<PathBuf> {
        // Control directories whose job is done and whose lock is free; a
        // live owner or a recovery uploads its own. One whose lock is held
        // and that has a pending attempt is tried again for up to
        // RESUME_LOCK_WAIT.
        let layout = self.layout();
        let mut dirs = Vec::new();
        let mut retry = LockRetry::default();
        loop {
            let mut busy = Vec::new();
            for id in todo {
                let ctl = layout.ctl(&id);
                match lock_ctl(&ctl) {
                    CtlLock::Held(_lock) => {
                        if jobfiles::read_state(&ctl).is_ok_and(|s| s.phase == Phase::Done) {
                            dirs.push(ctl);
                        }
                    }
                    CtlLock::Busy if pending_attempt_in(&ctl).is_file() => busy.push(id),
                    CtlLock::Busy | CtlLock::Absent => {}
                }
            }
            if !retry.again(busy.len()).await {
                break;
            }
            todo = busy;
        }
        dirs
    }

    async fn upload_pending_attempt_dirs(
        &self,
        dirs: Vec<PathBuf>,
        policy: RetryPolicy,
    ) -> Vec<String> {
        let server_now = self.server();
        let mut recorded = Vec::new();
        for dir in dirs {
            clean_stale_tmp(&dir);
            let file = pending_attempt_in(&dir);
            if !file.is_file() {
                continue;
            }
            // A kept release that will rewrite this attempt when it is made
            // (it did not get a response at this start, or this start has
            // not tried it): upload the attempt after the release.
            let release = supervisor::pending_release_in(&dir);
            if std::fs::read(&release)
                .ok()
                .and_then(|b| serde_json::from_slice::<supervisor::PendingRelease>(&b).ok())
                .is_some_and(|p| p.updates_attempt())
            {
                tracing::info!(
                    "{}: left until its kept release ({}) is made",
                    file.display(),
                    release.display()
                );
                continue;
            }
            let attempt = match std::fs::read(&file)
                .map_err(anyhow::Error::from)
                .and_then(|b| parse_pending(&b))
            {
                Ok((server, a)) => {
                    if server.trim_end_matches('/') != server_now {
                        tracing::warn!(
                            "{}: written for {server}, this client uses {}; left",
                            file.display(),
                            server_now
                        );
                        continue;
                    }
                    a
                }
                Err(e) => {
                    tracing::warn!("{}: unreadable pending attempt: {e:#}", file.display());
                    let _ = std::fs::rename(&file, dir.join(REJECTED_ATTEMPT_FILE));
                    continue;
                }
            };
            let worker = attempt.worker.as_deref();
            // A directory with no state.json is from before supervisors, so
            // its job has no role.
            let st = match jobfiles::read_state(&dir) {
                Ok(st) => Some(st),
                Err(_) if !dir.join(jobfiles::STATE_FILE).exists() => None,
                Err(e) => {
                    tracing::warn!("{}: left: {e:#}", file.display());
                    continue;
                }
            };
            let auth = match &st {
                Some(st) => self.job_auth(&dir, st, worker),
                None => JobAuth {
                    token: worker.and_then(|w| self.worker_token(w)),
                    role_token: None,
                },
            };
            let job = attempt.job_id.as_deref().unwrap_or_default();
            let Some(tracker) = auth.tracker(&server_now, policy, &dir, &attempt.task, job, None)
            else {
                tracing::warn!(
                    "{}: no token for worker {}{}",
                    file.display(),
                    worker.unwrap_or("(none)"),
                    st.as_ref().map(for_role).unwrap_or_default()
                );
                continue;
            };
            match upload_attempt(
                &tracker,
                &server_now,
                &attempt,
                &file,
                &self.retry_delays,
                UploadMode::Resume,
            )
            .await
            {
                Ok(a) => recorded.push(a.id),
                Err(e) => tracing::warn!("{}: still not recorded: {e:#}", file.display()),
            }
        }
        recorded
    }
}

/// The names and paths of a job that its worker's environment holds.
struct JobVars<'a> {
    id: &'a str,
    task: &'a str,
    job_dir: &'a Path,
    handoff_path: &'a Path,
    state_dir: &'a Path,
}

/// The worker's whole environment: `passed` (the allowlist and `env`), the
/// worker's fixed values, and then what dispatch sets, each name once with
/// its last value. So a fixed value replaces a passed one such as `HOME`,
/// and nothing replaces a variable dispatch sets (docs/design.md, "Fixed
/// environment values").
fn assemble_worker_env(
    passed: Vec<(String, String)>,
    fixed: Vec<(String, String)>,
    isolation: &[(String, String)],
    job: &JobVars,
    gateway: Vec<(String, String)>,
) -> Vec<(String, String)> {
    let mut env: BTreeMap<String, String> = passed.into_iter().chain(fixed).collect();
    // Cargo builds into the job directory, which the job's end removes, so a
    // kept worktree carries no build (docs/design.md, "Job directories"). A
    // value from the worker's configuration wins.
    env.entry(CARGO_TARGET_DIR_ENV.into())
        .or_insert_with(|| job.job_dir.join(JOB_TARGET_DIR).display().to_string());
    env.extend(isolation.iter().cloned());
    let path = |p: &Path| p.display().to_string();
    env.extend([
        ("AUTOBAHN_HANDOFF_PATH".into(), path(job.handoff_path)),
        ("AUTOBAHN_JOB_DIR".into(), path(job.job_dir)),
        // The worker's own client looks its job up here (`extend_job`,
        // `job_status`); without it, that client uses the default state
        // directory, which is the wrong one when this client is not using
        // it. Absolute, because the worker runs in its worktree.
        (
            STATE_DIR_ENV.into(),
            path(&std::path::absolute(job.state_dir).unwrap_or_else(|_| job.state_dir.into())),
        ),
        // The client the worker starts reads it and refuses pickup,
        // checkpoint and dispatch (see mcp.rs).
        (WORKER_ENV.into(), job.id.to_string()),
        // The server's ref for the task: pi's tagging headers read it
        // (docs/inference-gateway.md, A3).
        (TASK_ENV.into(), job.task.to_string()),
    ]);
    env.extend(gateway);
    env.into_iter().collect()
}

/// `", role <role>"` for a job with one.
fn for_role(st: &State) -> String {
    st.role
        .as_ref()
        .map(|r| format!(", role {r}"))
        .unwrap_or_default()
}

/// A dispatch with a role: what it checked, and the job's tokens.
struct RoleJob {
    checked: RoleDispatch,
    tokens: StoredTokens,
}

/// How often a running client looks for kept releases
/// ([`Dispatcher::resume_kept_releases_every`]).
pub const PENDING_RELEASE_EVERY: Duration = Duration::from_secs(60);

/// The retry budget of a kept release's calls from a running client's pass
/// ([`Dispatcher::resume_kept_releases_every`]). A pass that runs out of it
/// leaves the release for the next pass.
pub const RUNNING_RESUME_BUDGET: Duration = Duration::from_secs(10);

/// How long a client-start resume tries again for a control directory whose
/// supervisor lock is held before it leaves the job for a later start. A
/// child forked from this process holds a copy of any lock this process held
/// at the fork until its exec closes the descriptor (AB-96).
pub const RESUME_LOCK_WAIT: Duration = Duration::from_secs(1);

/// The outcome of trying a control directory's supervisor lock.
enum CtlLock {
    Held(std::fs::File),
    Busy,
    /// No lock file, or it could not be opened.
    Absent,
}

fn lock_ctl(ctl: &Path) -> CtlLock {
    let path = ctl.join(LOCK_FILE);
    match procs::try_lock_existing(&path) {
        Ok(Some(f)) => CtlLock::Held(f),
        Ok(None) if path.exists() => CtlLock::Busy,
        Ok(None) => CtlLock::Absent,
        Err(e) => {
            tracing::warn!("{}: {e}", path.display());
            CtlLock::Absent
        }
    }
}

/// Rounds of a resume over the control directories whose lock was held.
#[derive(Default)]
struct LockRetry {
    deadline: Option<tokio::time::Instant>,
}

impl LockRetry {
    /// After a round that found `busy` locks held: wait and return true for
    /// another round, or return false when none were held or
    /// [`RESUME_LOCK_WAIT`] has passed since the first round that found one.
    async fn again(&mut self, busy: usize) -> bool {
        if busy == 0 {
            return false;
        }
        let deadline = *self
            .deadline
            .get_or_insert_with(|| tokio::time::Instant::now() + RESUME_LOCK_WAIT);
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return false;
        }
        tokio::time::sleep((deadline - now).min(Duration::from_millis(50))).await;
        true
    }
}

/// Where an upload is made from: the finishing job, or the resume at client
/// start.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum UploadMode {
    InJob,
    Resume,
}

/// The pending file: the server it is for, and the payload.
#[derive(serde::Serialize, serde::Deserialize)]
struct PendingFile {
    server: String,
    attempt: NewAttempt,
}

/// Parse a pending file: the server it was written for, and the payload.
pub(crate) fn parse_pending(bytes: &[u8]) -> Result<(String, NewAttempt)> {
    let f: PendingFile = serde_json::from_slice(bytes)?;
    Ok((f.server, f.attempt))
}

/// Remove `attempt.pending.json.*.tmp` and `role-attempt.pending.json.*.tmp`
/// files older than ten minutes (a writer that died between write and
/// rename; a live writer's is seconds old).
fn clean_stale_tmp(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        let pending = [PENDING_ATTEMPT_FILE, ROLE_PENDING_ATTEMPT_FILE]
            .iter()
            .any(|f| name.starts_with(&format!("{f}.")));
        if !(pending && name.ends_with(".tmp")) {
            continue;
        }
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > Duration::from_secs(600));
        if old {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// Send `attempt` to the server. The payload is first written to
/// `pending`, the job's [`PENDING_ATTEMPT_FILE`] or
/// [`ROLE_PENDING_ATTEMPT_FILE`] (unless it is already there), so a
/// client that exits during the upload leaves it for the next start. A
/// request that gets no response is retried by `tracker` under its policy;
/// after a 401, 408 or 429, a 5xx other than 502-504, or any other failure
/// that is neither a 4xx nor a lack of response, it is sent again after
/// each of `delays`. The file is removed once the server has it. Every
/// request carries the attempt's idempotency key, so a retry after a
/// timeout that did reach the server returns the attempt already stored. A
/// refusal a retry cannot change moves the file to `REJECTED_ATTEMPT_FILE`.
async fn upload_attempt(
    tracker: &Tracker,
    server: &str,
    attempt: &NewAttempt,
    pending: &Path,
    delays: &[Duration],
    mode: UploadMode,
) -> Result<Attempt> {
    upload_attempt_with(tracker, server, attempt, pending, delays, mode, &|| {}).await
}

/// `upload_attempt`, calling `on_uploaded` after the server returns the
/// attempt and before the pending file is removed.
pub(crate) async fn upload_attempt_with(
    tracker: &Tracker,
    server: &str,
    attempt: &NewAttempt,
    pending: &Path,
    delays: &[Duration],
    mode: UploadMode,
    on_uploaded: &(dyn Fn() + Sync),
) -> Result<Attempt> {
    let job_dir = pending.parent().unwrap_or(Path::new("."));
    let save_error = if pending.exists() {
        None
    } else {
        write_pending(pending, server, attempt).err()
    };
    if let Some(w) = &save_error {
        tracing::warn!("could not save {}: {w:#}", pending.display());
    }
    let mut tries = 0;
    loop {
        let err = match tracker.post("/api/attempts", attempt).await {
            Ok(a) => {
                on_uploaded();
                let _ = std::fs::remove_file(pending);
                return Ok(a);
            }
            Err(e) => e,
        };
        let rejected = err.downcast_ref::<crate::tracker::PostRejected>();
        // At resume a 403 or 404 may mean the file belongs to another
        // server or token, so the file is left.
        if mode == UploadMode::Resume
            && rejected.is_some_and(|r| {
                r.status == reqwest::StatusCode::FORBIDDEN
                    || r.status == reqwest::StatusCode::NOT_FOUND
            })
        {
            return Err(err);
        }
        if rejected.is_some_and(|r| r.is_permanent()) {
            let _ = std::fs::rename(pending, job_dir.join(REJECTED_ATTEMPT_FILE));
            return Err(err.context(format!(
                "moved to {}; not sent again",
                job_dir.join(REJECTED_ATTEMPT_FILE).display()
            )));
        }
        // The tracker has already retried, for its whole budget, a call whose
        // every try got no response or a busy answer; `delays` are for a 401,
        // 408 or 429, a 5xx other than 502-504, or any other failure that is
        // neither a 4xx nor a lack of response.
        let delay = if crate::tracker::is_unreachable(&err) {
            None
        } else {
            delays.get(tries)
        };
        let Some(delay) = delay else {
            return Err(match &save_error {
                None => err.context(format!(
                    "kept in {}, and sent again when the client next starts",
                    pending.display()
                )),
                Some(w) => err.context(format!(
                    "could not be saved to {} ({w:#}), so it is not kept",
                    pending.display()
                )),
            });
        };
        tracing::warn!("attempt upload failed, retrying in {delay:?}: {err:#}");
        tokio::time::sleep(*delay).await;
        tries += 1;
    }
}

/// Write the payload next to its destination, then rename it into place,
/// so a crash leaves no half-written file. The temporary name includes the
/// process id, so two clients on one state directory do not share it.
pub(crate) fn write_pending(path: &Path, server: &str, attempt: &NewAttempt) -> Result<()> {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.tmp", std::process::id()));
    let tmp = path.with_file_name(name);
    let result = serde_json::to_vec(&json!({ "server": server, "attempt": attempt }))
        .map_err(anyhow::Error::from)
        .and_then(|b| std::fs::write(&tmp, b).map_err(Into::into))
        .and_then(|()| std::fs::rename(&tmp, path).map_err(Into::into));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Fail unless `target.remote` still fetches from and pushes to the
/// repositories it did when `target` was read at spawn; returns the current
/// fetch URL, with credentials removed. Called before every push of a
/// worker's commits. URLs are compared after [`normalize_url`], so https and
/// ssh spellings of one repository match. The fetch URL alone does not say
/// where a push goes (see [`Repo::push_urls`]), so both are compared.
pub(crate) async fn check_remote_unchanged(repo: &Repo, target: &PushTarget) -> Result<String> {
    let url = repo
        .git(&["remote", "get-url", &target.remote])
        .await
        .map(|u| redact_repo_url(&u))
        .ok();
    let Some(url) = url.filter(|u| normalize_url(u) == normalize_url(&target.url)) else {
        bail!(
            "remote {} is gone or its URL changed during the job; not pushing",
            target.remote
        );
    };
    let normalized = |urls: &[String]| urls.iter().map(|u| normalize_url(u)).collect::<Vec<_>>();
    let push_urls = repo.push_urls(&target.remote).await.unwrap_or_default();
    if normalized(&push_urls) != normalized(&target.push_urls) {
        bail!(
            "remote {}'s push URL changed during the job; not pushing",
            target.remote
        );
    }
    let transport = repo.push_transport(&target.remote).await?;
    let value = |v: &Option<ScopedValue>| v.as_ref().map(|v| v.value.clone());
    if value(&transport.ssh_command) != value(&target.transport.ssh_command) {
        bail!("core.sshCommand changed during the job; not pushing");
    }
    if value(&transport.receive_pack) != value(&target.transport.receive_pack) {
        bail!(
            "remote.{}.receivepack changed during the job; not pushing",
            target.remote
        );
    }
    Ok(url)
}

/// Refuse, at spawn, a push target whose push can go somewhere other than
/// the fetch URL of the job's own remote (`remote`, at `url`) names, unless
/// client.toml's `[push]` lists it: a push URL that differs from that fetch
/// URL after [`normalize_url`], or a `core.sshCommand` or
/// `remote.<r>.receivepack` set in the repository's own config. The push URLs
/// are those of the remote the push goes to, which `branch.<b>.pushRemote` or
/// `remote.pushDefault` can make a remote other than the job's. Each of these
/// is one `git config` away for a worker, and the repository's config
/// outlives the job, so without this check the next job would record a value
/// an earlier worker left and push with it (AB-191). A value from the user's
/// global or system config is not refused.
pub(crate) fn check_push_config(
    target: &PushTarget,
    remote: &str,
    url: &str,
    allow: &PushConfig,
) -> Result<()> {
    let fetch = normalize_url(url);
    let allowed: Vec<String> = allow.urls.iter().map(|u| normalize_url(u)).collect();
    let stray: Vec<&str> = target
        .push_urls
        .iter()
        .filter(|u| {
            let n = normalize_url(u);
            n != fetch && !allowed.contains(&n)
        })
        .map(String::as_str)
        .collect();
    if !stray.is_empty() {
        let via = if target.remote == remote {
            format!("remote {remote} pushes to")
        } else {
            format!(
                "the job's branch pushes to remote {} (branch.<b>.pushRemote or \
                 remote.pushDefault), which pushes to",
                target.remote
            )
        };
        bail!(
            "{via} {}, which is not remote {remote}'s fetch URL {url}; dispatch pushes there \
             only if client.toml's [push] urls lists it (an earlier job's worker can leave a \
             remote.<r>.pushurl, url.<base>.pushInsteadOf, remote.pushDefault or \
             branch.<b>.pushRemote in the repository's config)",
            stray.join(", "),
        );
    }
    let refuse = |v: &Option<ScopedValue>, key: &str, list: &[String], name: &str| -> Result<()> {
        match v {
            Some(v) if v.in_repository() && !list.contains(&v.value) => bail!(
                "the repository's config sets {key} to {:?}; dispatch pushes with it only if \
                 client.toml's [push] {name} lists it (an earlier job's worker can leave it in \
                 the repository's config)",
                v.value
            ),
            _ => Ok(()),
        }
    };
    refuse(
        &target.transport.ssh_command,
        "core.sshCommand",
        &allow.ssh_commands,
        "ssh_commands",
    )?;
    refuse(
        &target.transport.receive_pack,
        &format!("remote.{}.receivepack", target.remote),
        &allow.receive_packs,
        "receive_packs",
    )
}

/// Which step of [`finish`] failed, with what it had done by then.
pub(crate) enum FinishFail {
    /// The commit, the tip check or the remote URL check: nothing pushed.
    BeforePush,
    /// The push itself; `tip` is the commit it tried to push and `target`
    /// where it tried to push it (the task branch, or the job's side branch
    /// when the tip does not fast-forward the task branch).
    Push {
        tip: String,
        target: Box<PushTarget>,
    },
    /// The `release_task` after the push; `code` is what was pushed, and
    /// `push_note` says where it went when that was not a plain push to the
    /// task branch (see [`Finished::push_note`]).
    Release {
        code: CodeRef,
        push_note: Option<String>,
    },
}

pub(crate) struct FinishError {
    pub err: anyhow::Error,
    pub at: FinishFail,
}

/// Test hooks inside [`finish`] (subsection 8). Honoured only in debug
/// builds.
#[derive(Default)]
pub(crate) struct FinishHooks<'a> {
    pub release_response_lost: bool,
    pub push_error_after_push: bool,
    /// Called after the push and its check succeed, before the release.
    pub after_push: Option<&'a (dyn Fn() + Sync)>,
    /// Called right after `release_task` returns success, before anything
    /// else (`after_release_call`).
    pub after_release: Option<&'a (dyn Fn() + Sync)>,
}

/// What [`finish`] pushed, for [`release_after_finish`].
pub(crate) struct Pushed {
    pub code: CodeRef,
    /// See [`Finished::push_note`].
    pub push_note: Option<String>,
}

/// What [`finish`] pushed and released.
pub(crate) struct Finished {
    pub code: CodeRef,
    /// The handoff just written, if `list_handoffs` returned it.
    pub handoff: Option<Handoff>,
    /// Set when the push replaced the task branch or went to the side
    /// branch, saying which and why; for the job's warnings.
    pub push_note: Option<String>,
    /// Set when the worker parked the task on SystemsLab experiments and it
    /// was released to `blocked`; for the job's warnings.
    pub park_note: Option<String>,
}

/// How [`finish`] pushes the tip, chosen by [`choose_push`].
#[derive(Debug, PartialEq, Eq)]
enum PushPlan {
    /// The remote branch is absent or an ancestor of the tip.
    FastForward,
    /// The remote branch is at the job's base commit and the tip does not
    /// descend from it: the worker rewrote its branch and nobody else pushed.
    /// Keep the base commit on `<side>-replaced`, then replace the branch,
    /// leased on the base commit.
    Replace { base: String },
    /// The remote branch moved since the job started and the tip does not
    /// descend from where it is now: push to the side branch.
    Side { at: String },
}

/// Choose how to push `tip` to `target`, given the job's `base` commit
/// (empty if unknown). The remote is asked where the branch is; the
/// ancestry check runs locally, and a remote commit this repository does not
/// have is not an ancestor of `tip`.
async fn choose_push(repo: &Repo, target: &PushTarget, tip: &str, base: &str) -> Result<PushPlan> {
    let Some(at) = repo
        .remote_branch_commit(&target.remote, &target.remote_branch)
        .await?
    else {
        return Ok(PushPlan::FastForward);
    };
    if at == tip
        || repo
            .git(&["merge-base", "--is-ancestor", &at, tip])
            .await
            .is_ok()
    {
        return Ok(PushPlan::FastForward);
    }
    if !base.is_empty() && at == base {
        return Ok(PushPlan::Replace { base: at });
    }
    Ok(PushPlan::Side { at })
}

/// The commits from `base` (exclusive) to `tip` that add or change
/// [`HANDOFF_FILE`] at the top of the tree, oldest first. A commit that
/// only deletes it is not listed. With an empty `base`, every commit
/// reachable from `tip` is searched.
///
/// Commits reachable from a remote-tracking ref of `remote` are left out:
/// they are published already, and a worker that rebased onto the remote's
/// default branch would otherwise be refused for an earlier leak merged
/// there, which the lead cannot remove from the branch. A stale tracking
/// ref leaves out fewer commits, so more are checked.
///
/// `--full-history` keeps a side branch that added and then removed the
/// file, which history simplification would otherwise prune at the merge.
pub(crate) async fn commits_with_handoff(
    repo: &Repo,
    remote: &str,
    base: &str,
    tip: &str,
) -> Result<Vec<String>> {
    let not_base = format!("^{base}");
    let remotes = format!("--remotes={remote}");
    let spec = format!(":(top,literal){HANDOFF_FILE}");
    let mut args = vec![
        "--no-replace-objects",
        "rev-list",
        "--reverse",
        "--full-history",
        tip,
    ];
    if !base.is_empty() {
        args.push(&not_base);
    }
    if !remote.is_empty() {
        args.extend(["--not", &remotes]);
    }
    args.extend(["--", &spec]);
    let listed = repo.git(&args).await?;
    let mut found = Vec::new();
    for c in listed.lines().map(str::trim).filter(|c| !c.is_empty()) {
        if repo
            .git(&[
                "--no-replace-objects",
                "cat-file",
                "-e",
                &format!("{c}:{HANDOFF_FILE}"),
            ])
            .await
            .is_ok()
        {
            found.push(c.to_string());
        }
    }
    Ok(found)
}

/// Fail, naming the commits, if any commit from `base` to `tip` that is
/// not on `remote` adds or changes [`HANDOFF_FILE`]
/// ([`commits_with_handoff`]). Checking only `tip` is not enough: the
/// client's own commit removes the file from the index, so a worker that
/// committed it leaves a tip without it and a history with it.
pub(crate) async fn refuse_handoff_in_history(
    repo: &Repo,
    remote: &str,
    base: &str,
    tip: &str,
) -> Result<()> {
    let found = commits_with_handoff(repo, remote, base, tip).await?;
    if found.is_empty() {
        return Ok(());
    }
    const SHOWN: usize = 10;
    let mut named = found
        .iter()
        .take(SHOWN)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if found.len() > SHOWN {
        named.push_str(&format!(" and {} more", found.len() - SHOWN));
    }
    let since = if base.is_empty() {
        String::new()
    } else {
        format!(" since {base}")
    };
    bail!(
        "{HANDOFF_FILE} is in the branch's history{since}: commit{} {named} add{} or change{} \
         it (the worker committed it, or a hook staged it); not pushing. Rebuild the branch \
         without the file before pushing it",
        if found.len() == 1 { "" } else { "s" },
        if found.len() == 1 { "s" } else { "" },
        if found.len() == 1 { "s" } else { "" },
    )
}

/// Commit what the worker left and push it. The supervisor then secures the
/// lease (docs/design.md, "Stage 2", S2) and calls [`release_after_finish`].
///
/// The push goes to `target` when the tip fast-forwards it, replaces it
/// (leased on `base`, the commit the job started from) when the remote branch
/// is still at `base`, and otherwise goes to `side`, a branch named for the
/// job on the same remote. Before a replace, `base` is pushed to
/// `<side>-replaced`; if that fails, the tip goes to `side` instead. The
/// returned code names the branch pushed to.
///
/// With `bundle` (a sandboxed job on Linux), the commit is taken out of the
/// worktree as a bundle and the checks after the commit, the push and its
/// `ls-remote` run in the supervisor's own repository
/// ([`crate::push_repo`]), never in the worktree.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn finish(
    worktree: &Path,
    repo_root: &Path,
    hooks: &Path,
    attribution: Option<&str>,
    task: &str,
    target: PushTarget,
    base: &str,
    side: &str,
    push: bool,
    sandbox: Option<&crate::sandbox::SandboxSpec>,
    bundle: Option<&crate::push_repo::BundlePush>,
    fhooks: &FinishHooks<'_>,
) -> std::result::Result<Pushed, FinishError> {
    let before = |err: anyhow::Error| FinishError {
        err,
        at: FinishFail::BeforePush,
    };
    // The worker controls this worktree's files, so git runs here without
    // billing variables in its environment, with the supervisor's hooks,
    // with no fsmonitor or submodule recursion, and, for a sandboxed job,
    // under its profile, held in memory from the spec (AB-87). Pushes and
    // `ls-remote` run outside the profile (`git::NETWORK_COMMANDS`). The
    // tree is checked first and git runs with its checked directories set
    // (`git::open_job_tree_of`), so a `.git` the worker pointed at another
    // clone gets nothing committed there (AB-4850). A tree that fails the
    // check is a finish error: nothing is committed or pushed, the job
    // fails, its worktree is kept with the worker's files, and the
    // handoff says so.
    let repo = crate::git::open_job_tree_of(worktree, repo_root, sandbox)
        .await
        .map_err(|e| {
            before(e.context(format!(
                "nothing was committed or pushed; the worker's files are kept in {}",
                worktree.display()
            )))
        })?
        .with_hooks_path(hooks.to_path_buf());
    if !push {
        // A job dispatched with `no_push` (a maintainer sweep's triage):
        // nothing is committed or pushed, whatever the worker left. The
        // handoff points at the commit the job started from.
        let url = repo
            .git(&["remote", "get-url", &target.remote])
            .await
            .map(|u| redact_repo_url(&u))
            .unwrap_or_else(|_| target.url.clone());
        let status = repo
            .git(&["status", "--porcelain", "--untracked-files=all"])
            .await
            .unwrap_or_else(|e| format!("(git status failed: {e:#})"));
        let changed: Vec<&str> = status
            .lines()
            .filter(|l| !l.ends_with(HANDOFF_FILE))
            .collect();
        let note = (!changed.is_empty()).then(|| {
            format!(
                "the job was dispatched with no_push and its worker changed the worktree; \
                 nothing was committed or pushed, and the worktree is kept: {}",
                changed.join(", ")
            )
        });
        let code = CodeRef {
            repo: url,
            branch: None,
            commit: base.to_string(),
        };
        return Ok(Pushed {
            code,
            push_note: note,
        });
    }
    let branch = repo.branch().await.map_err(before)?;
    // Whatever is left at the handoff path (a directory the client could
    // not remove, or one a process outside the worker's group recreated)
    // is left out of the commit. A base containing it would make every
    // later dispatch of the task fail, and a branch whose history has it
    // publishes the worker's notes, so every commit from `base` to the new
    // commit is checked, and that commit, not HEAD, is what is pushed.
    let mut message = format!("wip({task}): worker output");
    if let Some(a) = attribution {
        message.push_str("\n\n");
        message.push_str(a);
    }
    // Untracked cargo build directories are build output, which the job's
    // end removes; they are not committed.
    let cache = crate::gc::cache_dirs_in(&repo).await;
    let mut exclude = vec![HANDOFF_FILE];
    exclude.extend(cache.iter().map(String::as_str));
    repo.commit_all(&branch, &message, true, &exclude)
        .await
        .map_err(before)?;
    let tip = repo.head().await.map_err(before)?;
    // From here on, git runs where the push runs from.
    let repo = match bundle {
        Some(b) => b
            .load(&repo, &tip, base, &target.remote)
            .await
            .map_err(before)?,
        None => repo,
    };
    refuse_handoff_in_history(&repo, &target.remote, base, &tip)
        .await
        .map_err(before)?;
    // The commit is WIP on a task branch; review and CI gate the merge. The
    // repository's pre-push gate (a cold build in a fresh worktree can pass
    // the git timeout) is not run here.
    let url_now = check_remote_unchanged(&repo, &target)
        .await
        .map_err(before)?;
    // Set when the push goes somewhere `code.repo` does not name.
    let push_url_note = target
        .push_urls
        .iter()
        .any(|u| normalize_url(u) != normalize_url(&target.url))
        .then(|| {
            format!(
                "the repository's push URL differs from its fetch URL: {}/{} is pushed to {} \
                 and the handoff's code.repo names the fetch URL {url_now}",
                target.remote,
                target.remote_branch,
                target.push_urls.join(", ")
            )
        });
    let plan = match choose_push(&repo, &target, &tip, base).await {
        Ok(p) => p,
        Err(err) => {
            return Err(FinishError {
                err: err.context(format!(
                    "could not read {}/{} before pushing",
                    target.remote, target.remote_branch
                )),
                at: FinishFail::Push {
                    tip,
                    target: Box::new(target),
                },
            });
        }
    };
    // Each arm returns the note for a push that succeeded and, separately,
    // the context for one that failed, so a failed push is never described
    // as done.
    let (target, pushed, push_note, tried) = match plan {
        PushPlan::FastForward => {
            let r = repo.push_no_verify(&target, &tip).await;
            (target, r, None, None)
        }
        PushPlan::Replace { base } => {
            // The commit the branch is at now leaves it, so it is first kept on
            // a backup branch: no commit already on the remote becomes
            // unreachable from every remote branch. If the backup cannot be
            // pushed, the branch is not replaced and the head goes to the side
            // branch.
            let backup = format!("{side}-replaced");
            let backup_target = PushTarget {
                remote: target.remote.clone(),
                url: target.url.clone(),
                push_urls: target.push_urls.clone(),
                transport: target.transport.clone(),
                remote_branch: backup.clone(),
                set_upstream: false,
            };
            match repo.push_no_verify(&backup_target, &base).await {
                Ok(()) => {
                    let r = repo.push_no_verify_lease(&target, &tip, &base).await;
                    let note = format!(
                        "the worker's head {tip} does not descend from {}/{} at {base}, the \
                         commit the job started from, and nobody else pushed it; the branch was \
                         replaced (--force-with-lease={base}) and {base} was kept on {}/{backup}",
                        target.remote, target.remote_branch, target.remote
                    );
                    let tried = format!(
                        "tried to replace {}/{} with {tip} (--force-with-lease={base}) after \
                         keeping {base} on {}/{backup}, which stays",
                        target.remote, target.remote_branch, target.remote
                    );
                    (target, r, Some(note), Some(tried))
                }
                Err(e) => {
                    let note = format!(
                        "the worker's head {tip} does not descend from {}/{} at {base}, and \
                         {base} could not be kept on {}/{backup} ({e:#}); the branch was left \
                         as it was and the work was pushed to {}/{side} instead",
                        target.remote, target.remote_branch, target.remote, target.remote
                    );
                    let side_target = PushTarget {
                        remote: target.remote.clone(),
                        url: target.url.clone(),
                        push_urls: target.push_urls.clone(),
                        transport: target.transport.clone(),
                        remote_branch: side.to_string(),
                        set_upstream: false,
                    };
                    let tried = format!(
                        "pushing {base} to {}/{backup} failed ({e:#}; it may exist on the \
                         remote), so {}/{} was left as it was; tried to push the work to {}/{side}",
                        target.remote, target.remote, target.remote_branch, target.remote
                    );
                    let r = repo.push_no_verify(&side_target, &tip).await;
                    (side_target, r, Some(note), Some(tried))
                }
            }
        }
        PushPlan::Side { at } => {
            let note = format!(
                "{}/{} moved to {at} during the job and the worker's head {tip} does not \
                 descend from it; the work was pushed to {}/{side} instead",
                target.remote, target.remote_branch, target.remote
            );
            let side_target = PushTarget {
                remote: target.remote.clone(),
                url: target.url.clone(),
                push_urls: target.push_urls.clone(),
                transport: target.transport.clone(),
                remote_branch: side.to_string(),
                set_upstream: false,
            };
            let tried = format!(
                "{}/{} moved to {at} during the job and the worker's head {tip} does not \
                 descend from it; tried to push the work to {}/{side}",
                target.remote, target.remote_branch, target.remote
            );
            let r = repo.push_no_verify(&side_target, &tip).await;
            (side_target, r, Some(note), Some(tried))
        }
    };
    if let Err(err) = pushed {
        let err = match tried {
            Some(t) => err.context(t),
            None => err,
        };
        // A push URL naming another repository fails the check that reads the
        // branch back through the fetch URL; say where the push went.
        let err = match &push_url_note {
            Some(n) => err.context(n.clone()),
            None => err,
        };
        return Err(FinishError {
            err,
            at: FinishFail::Push {
                tip,
                target: Box::new(target),
            },
        });
    }
    if cfg!(debug_assertions) && fhooks.push_error_after_push {
        return Err(FinishError {
            err: anyhow!(
                "push to {}/{} failed: timed out (test hook)",
                target.remote,
                target.remote_branch
            ),
            at: FinishFail::Push {
                tip,
                target: Box::new(target),
            },
        });
    }
    if let Some(f) = fhooks.after_push {
        f();
    }
    let code = CodeRef {
        repo: url_now,
        branch: Some(target.remote_branch.clone()),
        commit: tip,
    };
    // `code.repo` is the fetch URL: a pickup finds its remote by fetch URL
    // (`Repo::remote_for`) and fetches from it, and the push above succeeded
    // only if the commit read back through that URL.
    let push_note = match (push_note, push_url_note) {
        (Some(n), Some(p)) => Some(format!("{p}\n{n}")),
        (Some(n), None) => Some(n),
        (None, Some(p)) => Some(p),
        (None, None) => None,
    };
    Ok(Pushed { code, push_note })
}

/// The end of `finish`: release the task with the handoff at `code`: to
/// `review` if the worker succeeded (`blocked` if `experiment` is set and the
/// worker parked, [`crate::experiment::success_state`]), else `failed_state`
/// (the state the job's task was dispatched from, by the supervisor's
/// `lost_state`). `note` is the job's release note (S1).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn release_after_finish(
    tracker: &Tracker,
    task: &str,
    agent: &AgentInfo,
    body: String,
    succeeded: bool,
    experiment: bool,
    failed_state: &str,
    code: CodeRef,
    push_note: Option<String>,
    note: &str,
    fhooks: &FinishHooks<'_>,
) -> std::result::Result<Finished, FinishError> {
    let handoff = NewHandoff {
        body: body.clone(),
        code: Some(code.clone()),
        agent: Some(agent.clone()),
    };
    // A worker of an experiment job (dispatched with the experiment prompt
    // template) that succeeded and wrote park lines waits on SystemsLab: the
    // task goes to `blocked`, and a running client (or `autobahn-client
    // resume`) dispatches it again when the experiments finish
    // (`crate::experiment`). Park lines in
    // any other job's handoff are text.
    let parked = if succeeded && experiment {
        crate::experiment::parked_experiments(&body)
    } else {
        Vec::new()
    };
    let state = if succeeded {
        crate::experiment::success_state(&body, experiment)
    } else {
        failed_state
    };
    let park_note = (!parked.is_empty()).then(|| {
        format!(
            "{PARK_NOTE} {}; it was released to \
             blocked; a running autobahn-client dispatches it again when they finish if \
             the project is in client.toml's [resume.projects]",
            parked.join(", ")
        )
    });
    let released: Result<Value> = tracker
        .call(
            "release_task",
            json!({
                "task": task,
                "state": state,
                "handoff": handoff,
                "note": note,
                "job": agent.session_id,
            }),
        )
        .await;
    if let Err(err) = released {
        return Err(FinishError {
            err,
            at: FinishFail::Release { code, push_note },
        });
    }
    if let Some(f) = fhooks.after_release {
        f();
    }
    if cfg!(debug_assertions) && fhooks.release_response_lost {
        return Err(FinishError {
            err: anyhow!("autobahn release_task call failed: the response was lost (test hook)"),
            at: FinishFail::Release { code, push_note },
        });
    }
    // release_task returns the task, not the handoff; take the newest one
    // only if it is the one just written.
    let latest: Vec<Handoff> = tracker
        .call::<Value>("list_handoffs", json!({ "task": task, "limit": 1 }))
        .await
        .ok()
        .and_then(|v| serde_json::from_value(v["items"].clone()).ok())
        .unwrap_or_default();
    let mine = latest
        .into_iter()
        .next()
        .filter(|h| h.body == body && h.code.as_ref().map(|c| &c.commit) == Some(&code.commit));
    Ok(Finished {
        code,
        handoff: mine,
        push_note,
        park_note,
    })
}

/// Whether a worker is an Antigravity (`agy`) worker whose transcript must
/// never be sent to the server (neither as an attempt trajectory nor in a
/// fallback handoff). Covers both `trajectory_format =
/// "antigravity-stream-json"` and workers configured with `agent =
/// "antigravity"` without a trajectory format (whose stream goes to
/// `worker.log`).
pub(crate) fn is_antigravity_worker(agent: &str, trajectory_format: Option<&str>) -> bool {
    trajectory_format == Some(autobahn_types::ANTIGRAVITY_STREAM)
        || agent.eq_ignore_ascii_case("antigravity")
}

/// Read the trajectory into `attempt`, dropping it if the request would be
/// over the server's body limit. Returns notes for the job's warnings.
pub(crate) fn attach_trajectory(
    attempt: &mut NewAttempt,
    worktree: &Path,
    job_dir: &Path,
    stdout_only: bool,
) -> Vec<String> {
    let mut notes = Vec::new();
    let worktree_real = worktree.canonicalize().ok();
    let job_dir_real = job_dir.canonicalize().ok();
    let dir = job_dir.join(TRAJECTORY_DIR);
    let only = stdout_only.then_some(TRAJECTORY_STDOUT_FILE);
    // The served models are read from the trajectory files even when the
    // trajectory itself is left out of the request: they are model ids, not
    // content, and they are what flags a gateway that served a different
    // model than the one asked for.
    attempt.served_models =
        served_models_of_files(&dir, only, attempt.trajectory_format.as_deref());
    // Antigravity streams are usage-only: record counts without uploading
    // transcript content (AB-592).
    if is_antigravity_worker(&attempt.agent.agent, attempt.trajectory_format.as_deref()) {
        if attempt.trajectory_format.as_deref() == Some(autobahn_types::ANTIGRAVITY_STREAM) {
            attempt.usage = usage_of_files(&dir, only, attempt.trajectory_format.as_deref());
            attempt.agent_session_id = conversation_id_of_files(&dir, only);
        }
        attempt.trajectory = None;
        attempt.trajectory_format = None;
        return notes;
    }
    match read_trajectory(
        &dir,
        only,
        &[
            (Some(worktree.to_path_buf()), WORKDIR_PLACEHOLDER),
            (worktree_real, WORKDIR_PLACEHOLDER),
            (Some(job_dir.to_path_buf()), JOBDIR_PLACEHOLDER),
            (job_dir_real, JOBDIR_PLACEHOLDER),
        ],
    ) {
        Ok(t) => attempt.trajectory = t,
        Err(why) => {
            // Too large to upload: the longest runs use the most tokens, so
            // send the usage in place of the trajectory.
            attempt.usage = usage_of_files(&dir, only, attempt.trajectory_format.as_deref());
            notes.push(why);
        }
    }
    // JSON escaping can grow a trajectory several times over (control
    // bytes become \u00XX); drop it rather than lose the whole attempt to
    // the server's body limit.
    let size = serde_json::to_vec(&attempt).map(|v| v.len()).unwrap_or(0);
    if size > MAX_ATTEMPT_BODY && attempt.trajectory.is_some() {
        attempt.usage = attempt
            .trajectory
            .as_deref()
            .and_then(|t| usage::extract(attempt.trajectory_format.as_deref(), t));
        attempt.trajectory = None;
        notes.push(format!(
            "{TRAJECTORY_LEFT_OUT}: the request would be {size} bytes, \
             over {MAX_ATTEMPT_BODY}"
        ));
    }
    notes
}

/// Usage read from the trajectory files, one line at a time. A line over
/// `MAX_USAGE_LINE` bytes or not valid UTF-8 is skipped, so memory use is at
/// most one such line however large the files are and a truncated line from a
/// killed process does not drop earlier counts. `None` if the format has none
/// or a file is not a readable regular file.
fn usage_of_files(dir: &Path, only: Option<&str>, format: Option<&str>) -> Option<usage::Usage> {
    let mut ex = usage::LineExtractor::new(format?)?;
    feed_trajectory_files(dir, only, &mut |l| ex.feed(l)).and_then(|_| ex.finish())
}

/// The ledger entry of an ended job of a credit-backed worker, from its job
/// directory, with the name of the subscription whose credit it spent;
/// `None` for a job that has not ended or whose spec names no credit.
/// The cost is what its agent reported in the trajectory. The credit error
/// is the agent's own terminal error in the trajectory
/// ([`crate::credit::is_terminal_too_low`]) or the error of a failed job
/// without the worker's text added to it (`State::worker_error_text`),
/// never a line the job only read or quoted.
pub(crate) fn credit_entry_of(
    id: &str,
    st: &jobfiles::State,
    spec: &jobfiles::Spec,
) -> Option<(String, crate::credit::LedgerEntry)> {
    let name = spec.api_credit.clone()?;
    Some((name, job_entry(id, st, spec)?))
}

/// Job error `error` without the worker's text `added` that the supervisor
/// appended to it as `": <text>"` (`State::worker_error_text`), so that
/// text from the worker decides nothing.
fn own_error(error: &str, added: Option<&str>) -> String {
    match added {
        Some(t) => error.replacen(&format!(": {t}"), "", 1),
        None => error.to_string(),
    }
}

/// The ledger entry of ended job `id`, read from its job directory whatever
/// credit its spec names; `None` for a job that has not ended. See
/// [`credit_entry_of`].
fn job_entry(
    id: &str,
    st: &jobfiles::State,
    spec: &jobfiles::Spec,
) -> Option<crate::credit::LedgerEntry> {
    if st.phase != Phase::Done {
        return None;
    }
    let dir = spec.job_dir.join(TRAJECTORY_DIR);
    let format = spec.worker_config.trajectory_format.as_deref();
    let cost_usd = usage_of_files(&dir, None, format).and_then(|u| u.cost_usd);
    let mut too_low = st.job.state == JobState::Failed
        && st
            .job
            .error
            .as_deref()
            .map(|e| own_error(e, st.worker_error_text.as_deref()))
            .is_some_and(|e| crate::credit::says_too_low(&e));
    feed_trajectory_files(&dir, None, &mut |l| {
        too_low |= crate::credit::is_terminal_too_low(l)
    });
    Some(crate::credit::LedgerEntry {
        job: id.to_string(),
        ended_at_ms: st.ended_at_ms.unwrap_or(st.updated_at_ms) as i64,
        cost_usd,
        too_low,
    })
}

/// Write job `id`'s entry to its credit's ledger if it is an ended job of a
/// credit-backed worker and the ledger has no entry for it yet. The job's
/// supervisor calls this when it ends, and gc before it removes anything
/// of the job, so the entry outlives the job directory.
pub(crate) fn record_credit_job(
    state_dir: &Path,
    id: &str,
    st: &jobfiles::State,
    spec: &jobfiles::Spec,
    now_ms: i64,
) -> Result<()> {
    let Some((name, entry)) = credit_entry_of(id, st, spec) else {
        return Ok(());
    };
    if crate::credit::read_ledger(state_dir, &name)?
        .iter()
        .any(|e| e.job == id)
    {
        return Ok(());
    }
    crate::credit::record_ledger(state_dir, &name, entry, now_ms)
}

/// The client's own records of the ended jobs that spent the credit of
/// subscription `name` on this machine at or after `since_ms`, for the
/// API-credit guard (AB-3041; AB-3275, "Measured spend, covering the lag"):
/// the credit's ledger, which outlives the job directories gc removes, and
/// any ended job directory that the ledger lacks: of a worker in `workers`
/// whatever credit its spec names, or, when its spec names none (a job
/// dispatched before AB-3041 or before its worker got `api_credit`), if
/// the job was API-billed; or whose spec names this credit even when its
/// worker has moved to another credit or is gone. A running job has
/// reported no cost yet and is not counted. An unreadable ledger, or the
/// unreadable spec of an ended job of a worker in `workers`, is an error,
/// which refuses the dispatch. A job whose state cannot be read is left
/// out: its worker is not known
/// (docs/journal/2026-12-29-route-across-subscriptions.md, Known limits).
pub(crate) fn credit_jobs(
    state_dir: &Path,
    name: &str,
    workers: &std::collections::HashSet<&str>,
    since_ms: i64,
) -> Result<Vec<crate::credit::JobCost>> {
    let ledger = crate::credit::read_ledger(state_dir, name)?;
    let recorded: std::collections::HashSet<&str> = ledger.iter().map(|e| e.job.as_str()).collect();
    let mut out: Vec<_> = ledger.iter().map(|e| e.cost()).collect();
    let layout = Layout::new(state_dir);
    for id in layout.job_ids() {
        if recorded.contains(id.as_str()) {
            continue;
        }
        let ctl = layout.ctl(&id);
        let Ok(st) = jobfiles::read_state(&ctl) else {
            continue;
        };
        if st.phase != Phase::Done {
            continue;
        }
        let backed = workers.contains(st.job.worker.as_str());
        let spec = match jobfiles::read_spec(&ctl) {
            Ok(s) => s,
            Err(e) if backed => {
                return Err(e.context(format!(
                    "reading the record of job {id} of credit-backed worker {}",
                    st.job.worker
                )));
            }
            Err(_) => continue,
        };
        // A backed worker's API-billed job whose spec names no credit (one
        // dispatched before AB-3041, or before its worker got `api_credit`)
        // is counted against this credit, which backs its worker now
        // (AB-3983). A job the worker ran on a subscription spent no credit.
        let counts = match &spec.api_credit {
            Some(n) => backed || n == name,
            None => backed && st.job.billing == Billing::Api,
        };
        if counts && let Some(entry) = job_entry(&id, &st, &spec) {
            out.push(entry.cost());
        }
    }
    out.retain(|j| j.at_ms >= since_ms);
    Ok(out)
}

/// The first valid `conversation_id` of an Antigravity stream's `init` events
/// in the trajectory files, read with the same line guards as
/// [`usage_of_files`]. An `init` whose id is implausible is skipped, so a
/// later `init` with a valid id is used; once one is found, later ones are
/// ignored. The id is all that is kept of the stream.
fn conversation_id_of_files(dir: &Path, only: Option<&str>) -> Option<String> {
    let mut id = None;
    feed_trajectory_files(dir, only, &mut |l| {
        if id.is_none() {
            id = usage::agy_conversation_id(l);
        }
    })?;
    id
}

/// The distinct served models read from the trajectory files, one line at a
/// time, with the same line-length guard as [`usage_of_files`]. `None` for a
/// format that does not record response models (only pi does) or when a file
/// is not a readable regular file.
fn served_models_of_files(
    dir: &Path,
    only: Option<&str>,
    format: Option<&str>,
) -> Option<Vec<String>> {
    if format != Some(autobahn_types::PI_SESSION) {
        return None;
    }
    let mut ex = served::ServedModels::new();
    feed_trajectory_files(dir, only, &mut |l| ex.feed(l)).map(|_| ex.finish())
}

/// The job's trajectory files, in order.
pub(crate) fn trajectory_files(job_dir: &Path, stdout_only: bool) -> Vec<PathBuf> {
    let only = stdout_only.then_some(TRAJECTORY_STDOUT_FILE);
    list_trajectory_files(&job_dir.join(TRAJECTORY_DIR), only)
        .into_iter()
        .map(|(p, _)| p)
        .collect()
}

/// Feed every trajectory file's lines to `ex`, skipping lines over
/// `MAX_USAGE_LINE` bytes or not valid UTF-8. `None` when a file is not a
/// readable regular file.
fn feed_trajectory_files(dir: &Path, only: Option<&str>, ex: &mut impl FnMut(&str)) -> Option<()> {
    use std::os::unix::fs::OpenOptionsExt;
    for (path, _) in list_trajectory_files(dir, only) {
        let f = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
            .ok()?;
        if !f.metadata().ok()?.file_type().is_file() {
            return None;
        }
        feed_lines(std::io::BufReader::new(f), MAX_USAGE_LINE, |l| ex(l))?;
    }
    Some(())
}

/// Pass each line of `r` to `feed`, without its `\n` or `\r\n`, skipping
/// lines over `max` bytes (counting a `\r` before the newline) without
/// holding them, and skipping lines that are not valid UTF-8 (for example a
/// mid-character truncation when a worker is killed). `None` on a read error.
fn feed_lines(mut r: impl std::io::BufRead, max: usize, mut feed: impl FnMut(&str)) -> Option<()> {
    use std::io::{BufRead, Read};
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = (&mut r)
            .take(max as u64 + 1)
            .read_until(b'\n', &mut buf)
            .ok()?;
        if n == 0 {
            return Some(());
        }
        if buf.last() == Some(&b'\n') {
            buf.pop();
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
        } else if n > max {
            // Over-long: drop the rest of the line unread into memory.
            r.skip_until(b'\n').ok()?;
            continue;
        }
        let Ok(line) = std::str::from_utf8(&buf) else {
            continue;
        };
        feed(line);
    }
}

/// `git diff` from `base` to the worktree's files, capped. External diff
/// drivers and textconv are off: the worker controls the worktree's config.
/// For a sandboxed job it runs under `sandbox`, the profile text from the
/// spec, and with `--ignore-submodules=dirty`, as the supervisor's commit
/// does: it shows a submodule whose commit moved and leaves out changes
/// inside a submodule's files. Looking inside starts git there with the
/// submodule's config, which the worker writes, and a filter it names
/// would run a program that outlives the job with the profile's access
/// (AB-2357). For a job with no sandbox the diff looks inside
/// (`--ignore-submodules=none`): its worker could already run any program.
///
/// The tree is checked first and git runs with its checked directories
/// set ([`crate::git::open_job_tree_of`]), so the diff comes from the
/// job's tree and not from a repository its `.git` was pointed at
/// (AB-4850); a tree that fails the check gets no diff.
pub(crate) async fn worktree_diff(
    worktree: &Path,
    repo_root: &Path,
    hooks: &Path,
    base: &str,
    sandbox: Option<&crate::sandbox::SandboxSpec>,
) -> Option<String> {
    let repo = match crate::git::open_job_tree_of(worktree, repo_root, sandbox).await {
        Ok(r) => r.with_hooks_path(hooks.to_path_buf()),
        Err(e) => {
            tracing::warn!("no diff of {}: {e:#}", worktree.display());
            return None;
        }
    };
    // Untracked files left behind when finish could not commit would not
    // show otherwise. They are added as intent-to-add to a copy of the
    // index, so a worktree kept for inspection keeps its index as it was.
    let index = repo
        .git(&["rev-parse", "--path-format=absolute", "--git-path", "index"])
        .await
        .ok()?;
    // Absolute: git resolves GIT_INDEX_FILE after `-C <worktree>`. In the
    // job's output directory, which git under a Linux sandbox can write
    // (AB-2518); in the job directory for a job with no sandbox.
    let job_dir = worktree.parent()?;
    let out = job_dir.join(crate::push_repo::OUT_DIR);
    let copy = match sandbox.is_some() && out.is_dir() {
        true => std::path::absolute(out.join("diff.index")).ok()?,
        false => std::path::absolute(job_dir.join("diff.index")).ok()?,
    };
    match sandbox {
        // Under the job's sandbox: the worker can make the index, or the
        // copy's path, a symlink to a file it may not read or write, which
        // a copy outside would follow.
        Some(sb) => {
            let ok = sb
                .git_sandbox()
                .command("cp")
                .arg("--")
                .arg(&index)
                .arg(&copy)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .await
                .is_ok_and(|s| s.success());
            if !ok {
                return None;
            }
        }
        None => {
            std::fs::copy(&index, &copy).ok()?;
        }
    }
    let repo = repo.with_index_file(copy.clone());
    // Untracked cargo build directories are left out, as from the commit,
    // and for a sandboxed job the submodules, so git does not start in
    // them. The diff below reads a submodule's commit from the submodule,
    // not from this index.
    let mut add = vec![
        "add".to_string(),
        "--all".to_string(),
        "--intent-to-add".to_string(),
        "--".to_string(),
        ":/".to_string(),
    ];
    add.extend(repo.submodule_excludes().await.ok()?);
    add.extend(
        crate::gc::cache_dirs_in(&repo)
            .await
            .iter()
            .map(|d| format!(":(top,literal,exclude){d}")),
    );
    let _ = repo
        .git(&add.iter().map(String::as_str).collect::<Vec<_>>())
        .await;
    // Prefixes, colour, rename detection, algorithm, context, file order,
    // path quoting, file modes, blob ids, submodules and external drivers
    // are set here rather than taken from the user's or the worktree's
    // config.
    let submodules = if sandbox.is_some() {
        "--ignore-submodules=dirty"
    } else {
        "--ignore-submodules=none"
    };
    let d = repo
        .git(&[
            "-c",
            "diff.noprefix=false",
            "-c",
            "diff.relative=false",
            "-c",
            "diff.mnemonicPrefix=false",
            "-c",
            "diff.suppressBlankEmpty=false",
            "-c",
            "core.quotePath=true",
            "-c",
            "core.fileMode=true",
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--diff-algorithm=myers",
            "--indent-heuristic",
            "--unified=3",
            "--inter-hunk-context=0",
            "--submodule=short",
            submodules,
            "--full-index",
            "-O/dev/null",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            base,
            "--",
        ])
        .await;
    let _ = std::fs::remove_file(&copy);
    let mut d = d.ok()?;
    if !d.is_empty() {
        d.push('\n');
    }
    const MARK: &str = "\n[diff truncated]\n";
    if d.len() > MAX_ATTEMPT_DIFF {
        d = format!("{}{MARK}", truncated(&d, MAX_ATTEMPT_DIFF - MARK.len()));
    }
    Some(d)
}

/// The regular files in `dir`, in name order, as (path, size in bytes), or
/// only the file named `only`. Sizes come from `symlink_metadata` at listing
/// time; a process that left the worker's process group can grow one after
/// it is listed, so [`read_trajectory_files`] bounds the read again.
fn list_trajectory_files(dir: &Path, only: Option<&str>) -> Vec<(PathBuf, u64)> {
    // Regular files only: the worker controls this directory, and a symlink
    // could point anywhere the user can read.
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<(PathBuf, u64)> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            if only.is_some_and(|n| e.file_name() != n) {
                return None;
            }
            let m = std::fs::symlink_metadata(e.path()).ok()?;
            m.file_type().is_file().then(|| (e.path(), m.len()))
        })
        .collect();
    files.sort();
    files
}

/// Joins the regular files in `files` (already listed, in order) into one
/// string, bounded on the total bytes actually read by `cap`. Each file is
/// read with `take(cap - read_so_far + 1)`, one byte more than the remaining
/// budget, so if the files grew after listing and the bytes read pass
/// `cap`, the whole trajectory is refused with the over-the-limit warning
/// rather than cut. Empty files contribute nothing; files are joined with a
/// newline, which the caller counts against the limit.
fn read_trajectory_files(
    files: &[(PathBuf, u64)],
    cap: usize,
) -> std::result::Result<String, String> {
    let mut out = String::new();
    let mut read_so_far: u64 = 0;
    for (f, _) in files {
        let name = f.file_name().unwrap_or_default().to_string_lossy();
        let remaining = (cap as u64).saturating_sub(read_so_far);
        let bytes = read_regular_limited(f, remaining + 1).ok_or_else(|| {
            format!(
                "{TRAJECTORY_LEFT_OUT}: {name}: not a regular file, or \
                 unreadable"
            )
        })?;
        if (bytes.len() as u64) > remaining {
            return Err(format!(
                "{TRAJECTORY_LEFT_OUT}: its files grew after they were \
                 listed, over the limit of {cap} bytes (reading {name})"
            ));
        }
        read_so_far += bytes.len() as u64;
        let text = String::from_utf8(bytes)
            .map_err(|_| format!("{TRAJECTORY_LEFT_OUT}: {name}: not UTF-8"))?;
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&text);
    }
    Ok(out)
}

/// The files the agent wrote to the trajectory directory, in name order,
/// joined, or only the file named `only`. `Ok(None)` if there are none;
/// `Err` with the reason if they cannot be uploaded whole (too large, not
/// UTF-8, or not readable as a regular file), since a cut trajectory would
/// not parse. Too large is checked on the listed sizes, on the bytes read,
/// and on the final text, which the joining newlines and the placeholders
/// can make longer than the bytes read.
///
/// Each spelling of a path in `paths` is replaced by its placeholder: the
/// worktree by [`WORKDIR_PLACEHOLDER`] and the job directory by
/// [`JOBDIR_PLACEHOLDER`]. Every job runs in its own directory under this
/// machine's state directory, so these paths would otherwise put a local,
/// per-job path into the system prompt and tool calls of every record.
/// The spellings include each path in the form Claude Code names a
/// project's directory under its config directory with (see
/// [`dash_encoded`]).
fn read_trajectory(
    dir: &Path,
    only: Option<&str>,
    paths: &[(Option<PathBuf>, &str)],
) -> std::result::Result<Option<String>, String> {
    let files = list_trajectory_files(dir, only);
    let total: u64 = files.iter().map(|(_, n)| n).sum();
    if total > MAX_ATTEMPT_TRAJECTORY as u64 {
        return Err(format!(
            "{TRAJECTORY_LEFT_OUT}: {total} bytes, over \
             {MAX_ATTEMPT_TRAJECTORY}"
        ));
    }
    let mut out = read_trajectory_files(&files, MAX_ATTEMPT_TRAJECTORY)?;
    if out.is_empty() {
        return Ok(None);
    }
    // Longest first: the worktree is inside the job directory, and the
    // canonical path can be a longer spelling of the same directory
    // (/private/tmp for /tmp on macOS).
    let mut spellings: Vec<(String, String)> = paths
        .iter()
        .filter_map(|(p, to)| Some((p.as_ref()?.to_str()?.to_string(), to.to_string())))
        .filter(|(p, _)| p.len() > 1)
        .flat_map(|(p, to)| {
            let slug = (dash_encoded(&p), dash_encoded(&to));
            [(p, to), slug]
        })
        .collect();
    spellings.sort_by_key(|(p, _)| std::cmp::Reverse(p.len()));
    spellings.dedup();
    for (p, to) in spellings {
        out = out.replace(&p, &to);
    }
    if out.len() > MAX_ATTEMPT_TRAJECTORY {
        return Err(format!(
            "{TRAJECTORY_LEFT_OUT}: {} bytes once joined and with \
             paths replaced, over \
             {MAX_ATTEMPT_TRAJECTORY}",
            out.len()
        ));
    }
    Ok(Some(out))
}

/// `s` with every UTF-16 code unit other than an ASCII letter or digit
/// turned into `-`, as Claude Code names a project directory. Claude Code
/// cuts a name over 200 characters and appends a hash; that form is not
/// produced here.
fn dash_encoded(s: &str) -> String {
    s.encode_utf16()
        .map(|u| match u8::try_from(u) {
            Ok(b) if b.is_ascii_alphanumeric() => b as char,
            _ => '-',
        })
        .collect()
}

/// The first `limit` bytes of `p` if it is a regular file, else `None`. The
/// file is opened without following a symlink and without blocking (a FIFO
/// would otherwise block the open), and its type is checked on the open
/// handle, so a swap after the check cannot change what is read.
pub(crate) fn read_regular_limited(p: &Path, limit: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(p)
        .ok()?;
    if !f.metadata().ok()?.file_type().is_file() {
        return None;
    }
    let mut b = Vec::new();
    f.take(limit).read_to_end(&mut b).ok()?;
    Some(b)
}

/// The last `n` bytes of `p` if it is a regular file, else `None`. The file
/// is opened without following a symlink and without blocking (a FIFO would
/// otherwise block the open), and its type is checked on the open handle, so
/// a swap after the check cannot change what is read. The seek bounds the
/// read, so the memory used is bounded by `n` however long the file is, even
/// if a process that left the worker's process group keeps writing to it.
fn tail_regular(p: &Path, n: u64) -> Option<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(p)
        .ok()?;
    let m = f.metadata().ok()?;
    if !m.file_type().is_file() {
        return None;
    }
    f.seek(SeekFrom::Start(m.len().saturating_sub(n))).ok()?;
    let mut b = Vec::new();
    f.take(n).read_to_end(&mut b).ok()?;
    Some(b)
}

/// The last `LOG_TAIL_BYTES` of a regular file, empty if it cannot be read.
fn file_tail(p: &Path) -> String {
    let b = tail_regular(p, LOG_TAIL_BYTES as u64).unwrap_or_default();
    String::from_utf8_lossy(&b).into_owned()
}

/// From the last `{"type":"result"}` line in a Claude Code stream-json
/// file: its `result` text, or, if it has none, its `subtype`. Only the last
/// `STREAM_RESULT_TAIL_BYTES` are read. Claude Code writes its result line
/// last; if more than that follows it, it is not found and this returns None.
fn stream_result(p: &Path) -> Option<String> {
    let v = last_stream_result(p)?;
    Some(match v["result"].as_str() {
        Some(r) => r.to_string(),
        None => format!(
            "Claude Code ended with {}",
            v["subtype"].as_str().unwrap_or("no subtype")
        ),
    })
}

/// Longest worker error text added to a job's error by [`stream_error`].
const STREAM_ERROR_CHARS: usize = 300;

/// The error text of the last `{"type":"result"}` line in a Claude Code
/// stream-json file, when that line reports an error (`is_error` true, or a
/// `subtype` that starts with `error`): its `result` text, or else its
/// `errors` strings joined with "; ". The text is the worker's data, so it
/// is made one line: each run of whitespace or control characters becomes
/// one space, and it is cut to [`STREAM_ERROR_CHARS`] characters with "…"
/// when longer. None when there is no such line or its text is empty.
pub(crate) fn stream_error(p: &Path) -> Option<String> {
    let v = last_stream_result(p)?;
    let is_error = v["is_error"].as_bool() == Some(true)
        || v["subtype"]
            .as_str()
            .is_some_and(|s| s.starts_with("error"));
    if !is_error {
        return None;
    }
    let raw = match v["result"].as_str().filter(|r| !r.trim().is_empty()) {
        Some(r) => r.to_string(),
        None => v["errors"]
            .as_array()?
            .iter()
            .filter_map(|e| e.as_str())
            .collect::<Vec<_>>()
            .join("; "),
    };
    let line = one_line(&raw);
    if line.is_empty() {
        return None;
    }
    let mut chars = line.chars();
    let cut: String = chars.by_ref().take(STREAM_ERROR_CHARS).collect();
    Some(if chars.next().is_some() {
        format!("{}…", cut.trim_end())
    } else {
        cut
    })
}

/// `s` as one line: each run of whitespace or control characters is one
/// space, with none at either end.
fn one_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut gap = false;
    for c in s.chars() {
        if c.is_whitespace() || c.is_control() {
            gap = true;
        } else {
            if gap && !out.is_empty() {
                out.push(' ');
            }
            gap = false;
            out.push(c);
        }
    }
    out
}

/// The last `{"type":"result"}` line in a Claude Code stream-json file,
/// read from its last `STREAM_RESULT_TAIL_BYTES`.
fn last_stream_result(p: &Path) -> Option<serde_json::Value> {
    // One byte more than the bound: when the file is longer than the bound,
    // the extra first byte says whether the read starts at a line start.
    let mut b = tail_regular(p, STREAM_RESULT_TAIL_BYTES + 1)?;
    let mut skip_first = false;
    if b.len() as u64 > STREAM_RESULT_TAIL_BYTES {
        let before = b.remove(0);
        skip_first = before != b'\n';
    }
    let text = String::from_utf8_lossy(&b);
    let mut lines = text.lines();
    // A first line that continues one before the read is a fragment.
    if skip_first {
        lines.next();
    }
    lines.rev().find_map(|l| {
        let v: serde_json::Value = serde_json::from_str(l).ok()?;
        (v["type"] == "result").then_some(v)
    })
}

/// How to build a fallback handoff when the worker wrote none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FallbackKind {
    /// Standard worker: include the Claude `result` text or tail of stdout/stderr.
    Standard,
    /// Antigravity (`agy`) worker: never include raw stdout or `worker.log`
    /// text; include only the last `result` event's `status` and
    /// `finished_reason`, the exit status, and the local path of the log.
    Antigravity,
}

/// From the last `{"event":"result"}` line in an Antigravity stream-json
/// file: only its `result.status` and `result.finished_reason`. `response`
/// and `error` are intentionally omitted because either can hold transcript
/// text. Bounded to the last `STREAM_RESULT_TAIL_BYTES`.
fn agy_stream_result(p: &Path) -> Option<(Option<String>, Option<String>)> {
    let mut b = tail_regular(p, STREAM_RESULT_TAIL_BYTES + 1)?;
    let mut skip_first = false;
    if b.len() as u64 > STREAM_RESULT_TAIL_BYTES {
        let before = b.remove(0);
        skip_first = before != b'\n';
    }
    let text = String::from_utf8_lossy(&b);
    let mut lines = text.lines();
    if skip_first {
        lines.next();
    }
    let v = lines.rev().find_map(|l| {
        if !l.contains("\"result\"") {
            return None;
        }
        let v: serde_json::Value = serde_json::from_str(l).ok()?;
        (v["event"] == "result").then_some(v)
    })?;
    // Only a short token is passed on: these fields go to the server, and
    // free text in them could quote the transcript.
    let clean = |s: Option<&str>| {
        s.map(str::trim).filter(|s| !s.is_empty()).map(|s| {
            let token = s.len() <= 64
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b));
            if token { s } else { "unrecognised" }.to_string()
        })
    };
    let status = clean(v["result"]["status"].as_str());
    let finished_reason = clean(v["result"]["finished_reason"].as_str());
    Some((status, finished_reason))
}

/// The handoff the worker wrote. If it wrote none (or its handoff file was
/// too long to use, in which case `written_note` replaces the first
/// sentence):
/// - For [`FallbackKind::Standard`]: the tail of `log`, preceded,
///   when `stdout` is given, by the `result` text of its last result line, or
///   `Claude Code ended with <subtype>` if that line has no `result`, or the
///   tail of `stdout` if it has no result line or is not a regular file.
/// - For [`FallbackKind::Antigravity`]: never tails `stdout` or `log`; builds
///   the text only from the last `result` event's `status` and
///   `finished_reason`, `exit_code`, and the local path(s) of the log.
///
/// Capped at the server's limit.
pub(crate) fn handoff_body(
    written: Option<&str>,
    log: &Path,
    stdout: Option<&Path>,
    error: Option<&str>,
    written_note: Option<&str>,
    fallback: FallbackKind,
    exit_code: Option<i32>,
) -> String {
    let mut body = match written {
        Some(s) if !s.trim().is_empty() => s.to_string(),
        _ => {
            let lead = written_note.unwrap_or("The worker wrote no handoff.");
            match fallback {
                FallbackKind::Antigravity => {
                    let stream = stdout.unwrap_or(log);
                    let mut details = Vec::new();
                    match agy_stream_result(stream) {
                        Some((status, finished_reason)) => {
                            let mut fields = Vec::new();
                            if let Some(s) = status {
                                fields.push(format!("status={s}"));
                            }
                            if let Some(r) = finished_reason {
                                fields.push(format!("finished_reason={r}"));
                            }
                            if fields.is_empty() {
                                details.push(
                                    "Antigravity result event had no status or finished_reason."
                                        .to_string(),
                                );
                            } else {
                                details.push(format!("Antigravity result: {}.", fields.join(", ")));
                            }
                        }
                        None => {
                            details.push("No Antigravity result event was recorded.".to_string());
                        }
                    }
                    if let Some(code) = exit_code {
                        details.push(format!("Exit status: {code}."));
                    }
                    if let Some(out) = stdout {
                        details.push(format!(
                            "Local log: {} (stderr: {}).",
                            out.display(),
                            log.display()
                        ));
                    } else {
                        details.push(format!("Local log: {}.", log.display()));
                    }
                    format!("{lead}\n\n{}\n", details.join("\n"))
                }
                FallbackKind::Standard => {
                    let mut parts = Vec::new();
                    if let Some(out) = stdout {
                        let r = stream_result(out).unwrap_or_else(|| file_tail(out));
                        if !r.trim().is_empty() {
                            parts.push(format!(
                                "The end of its output:\n\n```\n{}\n```\n",
                                truncated(&r, LOG_TAIL_BYTES)
                            ));
                        }
                    }
                    let tail = file_tail(log);
                    if !tail.trim().is_empty() {
                        let what = if stdout.is_some() {
                            "The end of its stderr"
                        } else {
                            "The end of its output"
                        };
                        parts.push(format!("{what}:\n\n```\n{tail}\n```\n"));
                    }
                    if parts.is_empty() {
                        format!("{lead} It left no output.\n")
                    } else {
                        format!("{lead}\n\n{}", parts.join("\n"))
                    }
                }
            }
        }
    };
    if let Some(e) = error {
        body = format!(
            "**Worker did not finish cleanly:** {}\n\n{body}",
            truncated(e, 2048)
        );
    }
    cap(body)
}

/// `s` cut to at most `max` bytes on a character boundary.
pub(crate) fn truncated(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut cut = max;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    &s[..cut]
}

/// A handoff body cut to fit the server's limit.
pub(crate) fn cap(body: String) -> String {
    if body.len() <= MAX_BODY {
        return body;
    }
    format!("{}\n\n(truncated)", truncated(&body, MAX_BODY - 16))
}

/// SIGKILL the worker's process group (it was started as its own group
/// leader) and the groups of its descendants in other groups (its running
/// tool calls, [`crate::procs::outside_groups`]), then reap the worker.
pub(crate) async fn kill_group(pgid: Option<u32>, child: &mut tokio::process::Child) {
    kill_group_with(pgid, child, crate::procs::OutsideGroups::default()).await;
}

/// [`kill_group`], also sending SIGKILL to the groups in `known`, found
/// earlier (at the SIGTERM, before the worker exited and its children were
/// reparented), that still have a member recorded then with the same
/// start time.
pub(crate) async fn kill_group_with(
    pgid: Option<u32>,
    child: &mut tokio::process::Child,
    mut known: crate::procs::OutsideGroups,
) {
    if let Some(pid) = pgid {
        // Before the kill: once a member dies, its children are reparented
        // and no longer traceable to the worker. Walk only while the group
        // id is still the worker's: the worker is unreaped, or the group
        // has a live member. An empty group's id can be reused by an
        // unrelated group, whose members the walk would take for the
        // worker's.
        let unreaped = matches!(child.try_wait(), Ok(None));
        let walk = unreaped || crate::procs::group_has_live_member(pid as i32).unwrap_or(false);
        if walk && let Ok(now) = crate::procs::outside_groups(pid as i32) {
            known.merge(now);
        }
        // SAFETY: killpg has no memory-safety preconditions; a stale pid
        // fails with ESRCH, which is ignored.
        unsafe {
            libc::killpg(pid as libc::pid_t, libc::SIGKILL);
        }
    }
    known.signal(libc::SIGKILL);
    let _ = child.kill().await;
}

/// Whether `worktree` is registered with `repo` or exists on disk.
pub(crate) async fn worktree_present(repo: &Repo, worktree: &Path) -> bool {
    let listed = repo
        .git(&["worktree", "list", "--porcelain"])
        .await
        .unwrap_or_default();
    let registered = listed.lines().any(|l| {
        l.strip_prefix("worktree ").is_some_and(|p| {
            Path::new(p) == worktree
                || std::fs::canonicalize(p).ok() == std::fs::canonicalize(worktree).ok()
                    && worktree.exists()
        })
    });
    registered || worktree.exists()
}

/// Whether `worktree` is a sandboxed job's own clone (AB-87, decision 7):
/// its `.git` is a directory, not a symlink, and not a linked worktree's.
pub(crate) fn is_own_clone(worktree: &Path) -> bool {
    let g = worktree.join(".git");
    std::fs::symlink_metadata(&g).is_ok_and(|m| m.is_dir())
        && std::fs::symlink_metadata(g.join("commondir")).is_err()
}

/// Remove a job's worktree and local branch, skipping parts already gone:
/// `git worktree remove --force` only if the worktree is still registered,
/// and `git branch -D` only if the branch exists, with the removal marker
/// written before and after it ([`shared_state::delete_job_branch`]). A
/// sandboxed job's own clone is removed as a directory; its branch was
/// never in `repo`, so a branch of that name there is someone else's.
pub(crate) async fn remove_worktree_parts(
    repo: &Repo,
    worktree: &Path,
    branch: &str,
) -> Result<()> {
    let wt = worktree.to_str().context("worktree path is not UTF-8")?;
    if is_own_clone(worktree) {
        let w = worktree.to_path_buf();
        return tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&w))
            .await?
            .with_context(|| format!("removing {wt}"));
    }
    if worktree_present(repo, worktree).await {
        repo.git(&["worktree", "remove", "--force", wt]).await?;
    } else {
        let _ = repo.git(&["worktree", "prune"]).await;
    }
    shared_state::delete_job_branch(repo, branch).await
}

/// Remove a job's worktree and the local branch it was created with.
#[allow(dead_code)]
async fn remove_worktree(repo_root: &Path, worktree: &Path, branch: &str) -> Result<()> {
    let repo = Repo::open(repo_root).await?;
    let wt = worktree.to_str().context("worktree path is not UTF-8")?;
    repo.git(&["worktree", "remove", "--force", wt]).await?;
    shared_state::delete_job_branch(&repo, branch).await
}

/// The repositories a task's project records: `repo`, a URL, and `repos`,
/// the GitHub repositories (`owner/name`) its maintainer sweeps.
#[derive(Debug, Clone, Default)]
pub struct ProjectRepos {
    pub repo: Option<String>,
    pub repos: Vec<String>,
}

impl ProjectRepos {
    /// The project's repositories, as a message names them, when `url` is
    /// none of them; `None` when it is one, or when the project records no
    /// repository. URLs are compared after [`normalize_url`] (an HTTPS and an
    /// SSH URL of one repository are the same), and `repos` entries after
    /// `normalize_project_repo`.
    pub fn foreign(&self, url: &str) -> Option<String> {
        let want = normalize_url(url);
        if self
            .repo
            .as_deref()
            .is_some_and(|r| normalize_url(r) == want)
            || self
                .repos
                .iter()
                .any(|r| autobahn_types::repo::normalize_project_repo(r) == want)
        {
            return None;
        }
        let mut names: Vec<String> = self.repo.iter().cloned().collect();
        names.extend(self.repos.iter().cloned());
        if names.is_empty() {
            return None;
        }
        Some(names.join(", "))
    }
}

/// How to correct a handoff of `task` that names the wrong repository, once
/// no job or group of the task holds its lease: the end of a sentence that
/// begins with "If the handoff names the wrong repository," (AB-188).
pub(crate) fn handoff_fix(task: &str) -> String {
    format!(
        "record a corrected one: claim_task {task}, then write_handoff with code.repo set to \
         the URL of the task's repository, code.commit to a commit pushed there, no \
         code.branch, and the latest handoff's body copied over (the new handoff replaces it \
         in the next worker's prompt; leave out a line `autobahn-role: none` that you do not \
         mean, as it lets the factory role of a task parked by a role job go), then \
         release_task, which with no state puts the task \
         in ready, also from review or blocked"
    )
}

pub(crate) async fn find_remote(repo: &Repo, url: &str) -> Result<String> {
    let want = normalize_url(url);
    for r in repo.git(&["remote"]).await?.lines() {
        if normalize_url(&repo.git(&["remote", "get-url", r]).await?) == want {
            return Ok(r.to_string());
        }
    }
    bail!("no remote of {} points at {url}", repo.root.display())
}

/// Name of the worker prompt template, recorded on each attempt.
pub const PROMPT_TEMPLATE_NAME: &str = "autobahn-dispatch";

/// Name of the prompt template for a task labelled `experiment`
/// ([`crate::experiment`]): [`PROMPT_TEMPLATE_NAME`]'s parts plus
/// `TPL_EXPERIMENT` and the experiment skill.
pub const EXPERIMENT_PROMPT_TEMPLATE_NAME: &str = "autobahn-experiment";

/// The template `render_prompt` uses for `task`.
pub fn prompt_template_name(task: &Value) -> &'static str {
    if crate::experiment::is_experiment(task) {
        EXPERIMENT_PROMPT_TEMPLATE_NAME
    } else {
        PROMPT_TEMPLATE_NAME
    }
}

/// The `experiment` skill, copied into an experiment task's prompt so a
/// worker without the plugin (pi runs with `--no-skills`) gets it too.
const EXPERIMENT_SKILL: &str =
    include_str!("../../../plugins/autobahn-skills/skills/experiment/SKILL.md");

// The worker prompt template, in the parts `render_prompt` fills in. Each
// `{name}` is replaced by the task's text, its latest handoff, or (for
// `{handoff_file}`) `HANDOFF_FILE`. The version identifies the
// template: a sha256 computed from sentinel renders of these parts, not
// from the task (see `prompt_template_version` and docs/design.md).
const TPL_HEAD: &str = "You are working on task {reference}: {title}\n\n";
const TPL_BODY: &str = "{body}\n\n";
const TPL_ACCEPTANCE: &str = "Acceptance criteria:\n{acceptance}\n\n";
const TPL_HANDOFF: &str = "The previous worker ({author}) left this handoff. Read it before doing anything else.\n\n{handoff}\n\n";
// Before `TPL_HANDOFF` when the newest trusted review of the attempt the
// handoff belongs to rejected it (AB-5332). `{where}` is one of the
// `TPL_REJECTED_*` texts up to `TPL_REJECTED_NO_COMMIT`, and `{reasons}` is
// `TPL_REJECTED_FINDINGS` and `TPL_REJECTED_CLAIMS`, or
// `TPL_REJECTED_NO_REASONS`.
const TPL_REJECTED: &str = "A review by {reviewer} rejected an earlier attempt at this task \
     (attempt {attempt}). {where} Do not take that attempt's code, or a handoff's account of it, \
     as accepted work: check both against the review below and the task.\n\n{reasons}";
const TPL_REJECTED_OWN: &str = "The handoff below is that attempt's own.";
const TPL_REJECTED_AFTER: &str = "The handoff below was written after that attempt.";
// After one of the two above when the handoff names the attempt's commit.
const TPL_REJECTED_SAME: &str = " It names that attempt's commit and your worktree starts there, \
     so the code in it is that attempt's.";
const TPL_REJECTED_OWN_OTHER: &str = "The handoff below is that attempt's own, but it names \
     another commit than the attempt recorded.";
const TPL_REJECTED_AFTER_OTHER: &str =
    "The handoff below was written after that attempt and names another commit.";
// After one of the two above.
const TPL_REJECTED_OTHER: &str = " Your worktree starts there. It may contain that attempt's code \
     ({attempt_commit}), with or without later changes, or none of it, and the findings below may \
     already be fixed: read the handoff, and check with \
     `git merge-base --is-ancestor {attempt_commit} HEAD`.";
const TPL_REJECTED_NO_COMMIT: &str = " That attempt recorded no commit.";
const TPL_REJECTED_FINDINGS: &str = "The review's findings:\n\n{findings}\n\n";
const TPL_REJECTED_CLAIMS: &str =
    "Claims of that attempt's handoff that the review found unsupported:\n\n{claims}\n\n";
const TPL_REJECTED_NO_REASONS: &str = "The review recorded no findings; list_attempts shows it \
     in full.\n\n";
// The end of a block longer than `REJECTED_MAX_BYTES`.
const TPL_REJECTED_CUT: &str =
    "\n\n[This review is cut here for its length; list_attempts has the rest.]\n\n";
/// The whole block is at most this many bytes, so that a review does not by
/// itself bring an argument-mode prompt over [`MAX_ARG_PROMPT`].
const REJECTED_MAX_BYTES: usize = 16 * 1024;
const TPL_TAIL: &str = "You are in a git worktree on a branch of your own. Commit your work with git as you go. \
     Do not push and do not switch branches: after you exit, the process that started you \
     commits anything left uncommitted, except untracked build directories marked with \
     CACHEDIR.TAG, and tries to push your branch, and the handoff it \
     records says what was pushed.\n\n\
     When you finish or stop, write a handoff to the file {handoff_file} in the root of this \
     worktree, your current directory: markdown with the sections Goal, Done, Decisions (and \
     why), Ruled out, Left to do, Open questions, How to verify. Write it for a reader with \
     none of your context. Do not commit it, and do not add it with `git add -f`: a branch \
     whose history has it is not pushed. It is read and removed when you exit. Name \
     commits in the handoff by sha, and do not say whether they are pushed. Opening the \
     pull request is the job of the session that dispatched you; do not open one.\n\n\
     The process that started you stops you when you have shown no progress for its idle \
     timeout (no output, no new commit, no change to the handoff file and no running tool \
     call), and in any case at its time cap. It sends your process group SIGTERM, then \
     SIGKILL 60 seconds later. So write the handoff file early and keep it current as you \
     work, rather than only at the end. Before a step that will print nothing for a long \
     time, such as waiting on a remote test run, call the extend_job tool of the \
     autobahn-client MCP server, if you have it, with the minutes you need. When you end \
     your turn with no tool call or background task running, you are treated as finished: \
     a Claude Code worker is stopped shortly after a result written while no background \
     task (a background shell command or agent) runs, even if it scheduled a wakeup. To \
     wait for something, run it in a tool call or as a background task, not a wakeup.\n\n\
     If the repository has `.autobahn/pre-handoff`, run it and fix what it reports before \
     writing the handoff.\n\n\
     You are a headless worker started by autobahn-client's dispatch. The process that \
     started you holds this task's lease and records your handoff when you exit. Do not \
     call claim_task, write_handoff, release_task, complete_task, pickup, checkpoint, \
     complete, dispatch or review_attempt for this task; your handoff goes only in the \
     file above. Do not \
     follow the autobahn skill's pickup or checkpoint steps.\n\n\
     `CARGO_TARGET_DIR` is set to this job's own directory. Keep it, and do not point it \
     or any other build-output directory at another checkout, even if the repository's \
     instructions say to share one; other jobs build there from other commits.\n\n\
     Do not start an inference server on this machine (llama-server, vLLM, ollama, \
     mlx_lm.server or any other). If the task needs a model, use the gateway at \
     `$AUTOBAHN_GATEWAY_URL` when it is set.\n\n\
     Do not use `pkill -f` or `killall`: other jobs' workers and builds run on this \
     machine, and a pattern or a program name can match them. Stop only the processes \
     you started, by their process ids.\n";

// Added after the task's text (and handoff) for a task labelled
// `experiment`, followed by the experiment skill.
const TPL_EXPERIMENT: &str = "This task is an experiment (label `experiment`): a question answered by \
     SystemsLab runs, not a change to merge. Follow the experiment skill, which is copied \
     below.\n\n\
     - Check the hosts before planning (the SystemsLab MCP tool list_hosts, or \
     `systemslab host list`). SystemsLab runs one job per host. Never ssh to a \
     hypervisor.\n\
     - Write the prediction, and the result that would refute it, into the SystemsLab \
     context's description before the first run.\n\
     - Never poll in model turns. To wait for a short experiment, call extend_job and then \
     run one blocking command (`systemslab experiment monitor <id>`). Otherwise park: \
     write one line `autobahn-park: systemslab <experiment id>` per submitted experiment \
     in {handoff_file}, with the rest of the handoff, and end the job. The task then moves \
     to blocked and is dispatched again when every listed experiment has finished. Write \
     no such line for any other reason.\n\
     - When the previous handoff parked, its experiments have finished: read their \
     results, and do not repeat its `autobahn-park:` lines (cite the ids in other words).\n\
     - The results go in the autobahn doc `experiments/{reference}-<slug>` (write_doc), and \
     in a journal entry if the repository keeps one. If the result calls for a code \
     change, file it as a new task and do not make it. If the autobahn MCP tools \
     (write_doc) are unavailable to you, put the doc's full text in {handoff_file}, under \
     its own heading, and not in a file: files you write in the job directory are \
     deleted when the job ends, and no file outside the worktree reaches the reviewer.\n\
     - The handoff has a Results section in two parts. Measured: every number with its \
     experiment id, the command that produced it, the arm and the run count. Inferred: \
     every claim not measured in a cited run, labelled, with what it rests on. Name the \
     doc in Done.\n\
     - The doc's conclusion states one result claim per compared metric, naming the \
     experiment ids it rests on, in one of these forms where it fits: `Significant: \
     <metric> differs by <Y>; the noise floor is <X>.`; `Indeterminate: <metric> differs \
     by <Y>, within the noise floor of <X>.`; `Valid for <metric> comparison: \
     <condition>.`, always paired with a Significant or Indeterminate claim about the \
     same metric. <X> and <Y> carry units and the statistic (p50, p99, mean).\n\n\
     The experiment skill:\n\n{skill}\n\n";

/// Version of the worker prompt template: the sha256 (64 lowercase hex) of
/// `render_prompt`'s output for sentinel tasks, each render length-prefixed.
/// The sentinels take every combination of: title present or absent; body
/// and acceptance each absent, whitespace only, or a value padded with
/// whitespace and newlines; handoff absent, present, or present with each
/// kind of review `render_rejected` tells apart (AB-5332); and each memory
/// block state. One more render has a review long enough to be cut. The
/// task's text never reaches it, so two attempts from the same template
/// share a version while their `prompt_sha256` differs.
///
/// Every sentinel contains every placeholder name, so a fill that
/// substituted inside values, in any order, changes the renders. The
/// version covers the template strings, those combinations, the trimming
/// of task fields, single-pass substitution, and `HANDOFF_FILE`. A new
/// branch that depends on a field's value in another way (for example an
/// empty author) changes the version only if a sentinel reaches it;
/// whoever adds such a branch must add a sentinel.
pub fn prompt_template_version() -> String {
    prompt_template_version_of(PROMPT_TEMPLATE_NAME)
}

/// [`prompt_template_version`] for the template named `name`
/// ([`PROMPT_TEMPLATE_NAME`] or [`EXPERIMENT_PROMPT_TEMPLATE_NAME`]): the
/// same sentinel renders, with the task labelled `experiment` for the
/// latter.
pub fn prompt_template_version_of(name: &str) -> String {
    use sha2::{Digest, Sha256};
    let pad = |s: &str| {
        format!(
            " \n\u{1}{s} {{reference}}{{title}}{{body}}{{acceptance}}\
             {{author}}{{handoff}}{{handoff_file}}\u{1} \n"
        )
    };
    let handoff = Handoff {
        id: String::new(),
        task: String::new(),
        author: pad("author"),
        body: pad("handoff"),
        code: None,
        agent: None,
        group: None,
        role: None,
        drops_role: false,
        created_at: String::new(),
        review: None,
    };
    // The handoff with the reviews that reach each branch of
    // `render_rejected` (AB-5332): its own attempt's or an earlier one's, on
    // the attempt's commit, on another, with no code and with no commit of
    // the attempt; with no reasons; with items left out; and an accept,
    // which renders as no review.
    let review = |own: bool, verdict: Verdict, reasons: bool| HandoffReview {
        attempt: pad("attempt"),
        attempt_commit: Some(pad("attempt_commit")),
        own,
        review: pad("review"),
        reviewer: pad("reviewer"),
        reviewer_model: None,
        verdict,
        findings: if reasons {
            vec![pad("finding"), " ".into(), pad("finding2")]
        } else {
            Vec::new()
        },
        findings_omitted: 0,
        claims_omitted: 0,
        claims: if reasons {
            vec![
                autobahn_types::ClaimCheck {
                    claim: pad("claim"),
                    supported: false,
                    evidence: Some(pad("evidence")),
                },
                autobahn_types::ClaimCheck {
                    claim: pad("claim2"),
                    supported: false,
                    evidence: None,
                },
                autobahn_types::ClaimCheck {
                    claim: pad("supported"),
                    supported: true,
                    evidence: None,
                },
            ]
        } else {
            Vec::new()
        },
        created_at: String::new(),
    };
    let with = |code: Option<&str>, r: HandoffReview| Handoff {
        code: code.map(|c| CodeRef {
            repo: pad("repo"),
            branch: None,
            commit: c.to_string(),
        }),
        review: Some(Box::new(r)),
        ..handoff.clone()
    };
    let attempt_commit = pad("attempt_commit");
    let same = Some(attempt_commit.as_str());
    let other = pad("commit");
    let other = Some(other.as_str());
    let reject = |own, reasons| review(own, Verdict::Reject, reasons);
    let no_commit = |own| HandoffReview {
        attempt_commit: None,
        ..reject(own, true)
    };
    let omitting = HandoffReview {
        findings_omitted: 1,
        claims_omitted: 2,
        ..reject(true, true)
    };
    let long = HandoffReview {
        findings: vec!["x".repeat(REJECTED_MAX_BYTES); REVIEW_MAX_ITEMS],
        ..reject(true, true)
    };
    let handoffs = [
        None,
        Some(handoff.clone()),
        Some(with(same, reject(true, true))),
        Some(with(other, reject(true, true))),
        Some(with(None, reject(true, true))),
        Some(with(other, no_commit(true))),
        Some(with(same, reject(false, true))),
        Some(with(other, reject(false, true))),
        Some(with(None, reject(false, false))),
        Some(with(other, no_commit(false))),
        Some(with(same, omitting)),
        Some(with(same, review(true, Verdict::Accept, true))),
    ];
    // Rendered once, after the combinations: a cut item and a cut block.
    let long = with(same, long);
    // An optional field is absent (None), whitespace only, or a padded value.
    let states = |k: &str| [None, Some(" \n\t ".to_string()), Some(pad(k))];
    // Sentinel dimensions for the optional memory blocks (docs/memory.md
    // Section 6): owner rules absent/present, agent memories absent/present,
    // and omitted-count footer with and without MCP hint.
    let mem_states = [
        None,
        Some(crate::memory::PromptMemories {
            owner_rules_body: format!("{}\n", pad("owner_rules")),
            agent_memories_body: String::new(),
            omitted_count: 0,
            no_mcp: false,
        }),
        Some(crate::memory::PromptMemories {
            owner_rules_body: String::new(),
            agent_memories_body: format!("{}\n", pad("agent_memories")),
            omitted_count: 0,
            no_mcp: false,
        }),
        Some(crate::memory::PromptMemories {
            owner_rules_body: format!("{}\n", pad("owner_rules")),
            agent_memories_body: format!("{}\n", pad("agent_memories")),
            omitted_count: 1,
            no_mcp: false,
        }),
        Some(crate::memory::PromptMemories {
            owner_rules_body: format!("{}\n", pad("owner_rules")),
            agent_memories_body: format!("{}\n", pad("agent_memories")),
            omitted_count: 1,
            no_mcp: true,
        }),
    ];
    let mut h = Sha256::new();
    for title in [Some(pad("title")), None] {
        for body in states("body") {
            for acceptance in states("acceptance") {
                for ho in &handoffs {
                    let mut task = serde_json::json!({});
                    if name == EXPERIMENT_PROMPT_TEMPLATE_NAME {
                        task["labels"] = serde_json::json!([crate::experiment::LABEL]);
                    }
                    for (k, v) in [
                        ("title", &title),
                        ("body", &body),
                        ("acceptance", &acceptance),
                    ] {
                        if let Some(v) = v {
                            task[k] = v.clone().into();
                        }
                    }
                    for mem in &mem_states {
                        let p = render_prompt_with_memories(
                            &pad("reference"),
                            &task,
                            ho.as_ref(),
                            mem.as_ref(),
                        );
                        h.update((p.len() as u64).to_le_bytes());
                        h.update(p.as_bytes());
                    }
                }
            }
        }
    }
    let p = render_prompt(&pad("reference"), &serde_json::json!({}), Some(&long));
    h.update((p.len() as u64).to_le_bytes());
    h.update(p.as_bytes());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Replace each `{key}` in `tpl` with its value in one pass, so a value
/// containing `{other}` is left as written.
fn fill(tpl: &str, vars: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(tpl.len());
    let mut rest = tpl;
    while let Some(i) = rest.find('{') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        match vars
            .iter()
            .find(|(k, _)| rest[1..].starts_with(k) && rest[1 + k.len()..].starts_with('}'))
        {
            Some((k, v)) => {
                out.push_str(v);
                rest = &rest[k.len() + 2..];
            }
            None => {
                out.push('{');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// The worker's prompt. It depends only on the task and its latest
/// handoff, not on the job (no paths, ids or branch names), so attempts at
/// the same task state share a prompt and can be compared as alternatives.
pub fn render_prompt(reference: &str, task: &Value, handoff: Option<&Handoff>) -> String {
    render_prompt_with_memories(reference, task, handoff, None)
}

/// [`render_prompt`] with optional framed shared memory blocks inserted
/// between `TPL_HANDOFF` and `TPL_EXPERIMENT`/`TPL_TAIL` (`docs/memory.md`
/// Sections 4 and 6). When `memories` is `None` or empty, output is
/// byte-for-byte identical to [`render_prompt`].
pub fn render_prompt_with_memories(
    reference: &str,
    task: &Value,
    handoff: Option<&Handoff>,
    memories: Option<&crate::memory::PromptMemories>,
) -> String {
    let field = |k: &str| task[k].as_str().unwrap_or("").trim().to_string();
    let mut p = fill(
        TPL_HEAD,
        &[("reference", reference), ("title", &field("title"))],
    );
    let body = field("body");
    if !body.is_empty() {
        p.push_str(&fill(TPL_BODY, &[("body", &body)]));
    }
    let acc = field("acceptance");
    if !acc.is_empty() {
        p.push_str(&fill(TPL_ACCEPTANCE, &[("acceptance", &acc)]));
    }
    if let Some(h) = handoff {
        if let Some(r) = h.review.as_ref().filter(|r| r.verdict == Verdict::Reject) {
            p.push_str(&render_rejected(h, r));
        }
        p.push_str(&fill(
            TPL_HANDOFF,
            &[("author", &h.author), ("handoff", &h.body)],
        ));
    }
    if let Some(mem) = memories
        && !mem.is_empty()
    {
        p.push_str(&mem.render());
    }
    if prompt_template_name(task) == EXPERIMENT_PROMPT_TEMPLATE_NAME {
        p.push_str(&fill(
            TPL_EXPERIMENT,
            &[
                ("reference", reference),
                ("handoff_file", HANDOFF_FILE),
                ("skill", EXPERIMENT_SKILL.trim()),
            ],
        ));
    }
    p.push_str(&fill(TPL_TAIL, &[("handoff_file", HANDOFF_FILE)]));
    p
}

/// Whether two commit ids name one commit. Either may be abbreviated (the
/// server takes 7 to 64 hex digits), so one may be the start of the other.
fn same_commit(a: &str, b: &str) -> bool {
    let (a, b) = (a.to_ascii_lowercase(), b.to_ascii_lowercase());
    a.len().min(b.len()) >= 7 && (a.starts_with(&b) || b.starts_with(&a))
}

/// The block that says the attempt the handoff `h` belongs to was rejected,
/// with the review `r`'s reasons (AB-5332). It lists the findings and the
/// unsupported claims rather than only saying "rejected": arXiv 2611.30185
/// saw agents copy a teammate's cheat that was only labelled rejected, so the
/// worker is given what was wrong. It says that the worktree's code is the
/// attempt's only when the handoff names the attempt's commit.
fn render_rejected(h: &Handoff, r: &HandoffReview) -> String {
    let commit = h.code.as_ref().map(|c| c.commit.trim());
    let attempt_commit = r.attempt_commit.as_deref().unwrap_or("").trim();
    let whose = if r.own {
        TPL_REJECTED_OWN
    } else {
        TPL_REJECTED_AFTER
    };
    let place = match commit {
        _ if attempt_commit.is_empty() => format!("{whose}{TPL_REJECTED_NO_COMMIT}"),
        None => whose.to_string(),
        Some(c) if same_commit(c, attempt_commit) => format!("{whose}{TPL_REJECTED_SAME}"),
        Some(_) => {
            let whose = if r.own {
                TPL_REJECTED_OWN_OTHER
            } else {
                TPL_REJECTED_AFTER_OTHER
            };
            let rest = fill(TPL_REJECTED_OTHER, &[("attempt_commit", attempt_commit)]);
            format!("{whose}{rest}")
        }
    };
    let findings: Vec<String> = r
        .findings
        .iter()
        .filter(|f| !f.trim().is_empty())
        .map(|f| cut_review_text(f))
        .collect();
    let claims: Vec<String> = r
        .claims
        .iter()
        .filter(|c| !c.supported && !c.claim.trim().is_empty())
        .map(|c| {
            let claim = cut_review_text(&c.claim);
            match c.evidence.as_deref().map(cut_review_text) {
                Some(e) if !e.is_empty() => format!("{claim} (evidence: {e})"),
                _ => claim,
            }
        })
        .collect();
    let mut reasons = String::new();
    if !findings.is_empty() {
        let list = rejected_list(&findings, r.findings_omitted);
        reasons.push_str(&fill(TPL_REJECTED_FINDINGS, &[("findings", &list)]));
    }
    if !claims.is_empty() {
        let list = rejected_list(&claims, r.claims_omitted);
        reasons.push_str(&fill(TPL_REJECTED_CLAIMS, &[("claims", &list)]));
    }
    if reasons.is_empty() {
        reasons.push_str(TPL_REJECTED_NO_REASONS);
    }
    let mut block = fill(
        TPL_REJECTED,
        &[
            ("reviewer", &r.reviewer),
            ("attempt", &r.attempt),
            ("where", &place),
            ("reasons", &reasons),
        ],
    );
    if block.len() > REJECTED_MAX_BYTES {
        block.truncate(block.floor_char_boundary(REJECTED_MAX_BYTES - TPL_REJECTED_CUT.len()));
        block.push_str(TPL_REJECTED_CUT);
    }
    block
}

/// `items` as a markdown list, each item's later lines indented under it,
/// at most [`REVIEW_MAX_ITEMS`] of them. The last line counts the rest:
/// those left out here and the `omitted` ones the server left out.
fn rejected_list(items: &[String], omitted: usize) -> String {
    let mut out: Vec<String> = items
        .iter()
        .take(REVIEW_MAX_ITEMS)
        .map(|item| format!("- {}", item.replace('\n', "\n  ")))
        .collect();
    let more = omitted.saturating_add(items.len().saturating_sub(REVIEW_MAX_ITEMS));
    if more > 0 {
        out.push(format!("- and {more} more; list_attempts lists them"));
    }
    out.join("\n")
}

/// The warning for a worker whose command puts the prompt in its arguments.
/// Any process on the machine can read a process's arguments, and `pkill -f`
/// matches them, so an agent's `pkill -f` on a phrase the dispatch prompt
/// carries kills every worker started that way (AB-2359). Dispatch warns
/// rather than refuses: an agent that cannot read its prompt from stdin can
/// still run.
pub fn prompt_in_argv_warning(worker: &str) -> String {
    format!(
        "worker {worker}'s command puts {{prompt}} in its arguments, where `ps` shows it \
         and a `pkill -f` on any phrase in the prompt kills the worker; leave {{prompt}} \
         out of the command so the prompt goes on stdin"
    )
}

/// The program, its arguments, and whether the prompt goes to stdin.
/// `{prompt}` is replaced last, so placeholder text inside the prompt is
/// left alone.
pub fn render_command(
    w: &WorkerConfig,
    prompt: &str,
    trajectory_dir: &Path,
) -> (String, Vec<String>, bool) {
    let has_prompt = w.command.iter().any(|a| a.contains("{prompt}"));
    let model = w.model.clone().unwrap_or_default();
    let tdir = trajectory_dir.display().to_string();
    let mut parts = w.command.iter().map(|a| {
        a.replace("{model}", &model)
            .replace("{trajectory_dir}", &tdir)
            .replace("{prompt}", prompt)
    });
    let program = parts.next().unwrap_or_default();
    (program, parts.collect(), !has_prompt)
}

/// Remove the job branch's record unless `branch.<branch>.remote` or `.merge`
/// is still in the config. The record changes how another process's job
/// reports the entries, whether it was running when they were written or
/// started while they remain: with it they are matched by a record, silent
/// when it is stamped during that job and otherwise on the informational line;
/// without it they are "config: changed". An unset of an absent key
/// fails, so this checks the keys, not the unsets.
pub(crate) async fn forget_if_no_entries(repo: &Repo, branch: &str) {
    let mut left = false;
    for key in ["remote", "merge"] {
        left |= repo
            .git(&["config", "--get", &format!("branch.{branch}.{key}")])
            .await
            .is_ok();
    }
    if !left {
        shared_state::forget_job_branch(repo, branch).await;
    }
}

/// Whether the process recorded as the job's owner is running: the pid
/// exists and its start time is the recorded one.
fn owner_alive(st: &State) -> bool {
    let Some(o) = &st.owner else {
        return false;
    };
    match procs::start_time(o.pid) {
        procs::ProcRead::Found(s) => o.start.as_ref().is_none_or(|r| *r == s),
        procs::ProcRead::Failed => true,
        _ => false,
    }
}

pub(crate) fn new_job_id() -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    format!(
        "{t:x}-{}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed),
        procs::random_hex()
    )
}

/// The warning a dispatch puts on a job billed to a subscription with this
/// standing, if any.
fn budget_warning(standing: &crate::budget::Standing) -> Option<String> {
    use crate::budget::{Over, Standing};
    match standing {
        Standing::Over { case, message, .. } => {
            let how = match case {
                Over::Paced => {
                    "this job runs anyway and spends the automatic share ahead of its pace"
                }
                Over::Spent | Over::Burn => {
                    "this job runs anyway and draws on the share reserved for interactive use"
                }
                // AB-4996: an account with paid extra usage may go on, so
                // the text does not say that the job cannot.
                Over::Limit => {
                    "this job runs anyway, and may stop at the account's usage limit until \
                     the reset"
                }
            };
            Some(format!("{message}; {how}"))
        }
        // AB-3693: an unknown budget refuses the leads loop's unattended
        // launches; a dispatch warns and proceeds.
        Standing::Unknown { message } => Some(format!(
            "{message}; this job runs anyway, unchecked against the automatic share"
        )),
        Standing::Unlimited {
            unread: Some(message),
        } => Some(format!(
            "{message}; this job runs anyway, unchecked against the account's weekly limit"
        )),
        Standing::Unlimited { unread: None } | Standing::Ungated | Standing::Under { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AB-4996: a dispatch on an account whose weekly limit is used up, or
    /// whose usage cannot be read at share 1, warns in words of its own,
    /// not those of a fractional share.
    #[test]
    fn the_budget_warning_names_a_spent_and_an_unread_account() {
        use crate::budget::{Over, Standing};
        let w = budget_warning(&Standing::Over {
            case: Over::Limit,
            message: "the account is spent".into(),
            resets_at_ms: None,
            source: None,
        })
        .unwrap();
        assert!(
            w.starts_with("the account is spent; this job runs anyway")
                && w.contains("may stop at the account's usage limit until the reset")
                && !w.contains("reserved for interactive use"),
            "{w}"
        );
        let w = budget_warning(&Standing::Unlimited {
            unread: Some("could not be read: down".into()),
        })
        .unwrap();
        assert!(
            w.starts_with("could not be read: down; this job runs anyway")
                && w.contains("unchecked against the account's weekly limit")
                && !w.contains("automatic share"),
            "{w}"
        );
        for quiet in [Standing::Unlimited { unread: None }, Standing::Ungated] {
            assert_eq!(budget_warning(&quiet), None);
        }
    }

    /// Each name once: a fixed value replaces a passed one, and dispatch's
    /// own replaces both, even for names `WorkerConfig::check` refuses.
    #[test]
    fn the_worker_environment_keeps_dispatchs_own_values() {
        let v = |l: &[(&str, &str)]| -> Vec<(String, String)> {
            l.iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let job = JobVars {
            id: "the-job",
            task: "WEB-1",
            job_dir: Path::new("/s/jobs/j"),
            handoff_path: Path::new("/s/jobs/j/h.md"),
            state_dir: Path::new("/s"),
        };
        let run = |fixed: &[(&str, &str)]| -> BTreeMap<String, String> {
            let out = assemble_worker_env(
                v(&[
                    ("HOME", "/home/a"),
                    ("CLAUDE_CONFIG_DIR", "/p"),
                    ("PATH", "/bin"),
                ]),
                v(fixed),
                &v(&[("GIT_CONFIG_COUNT", "2")]),
                &job,
                v(&[(GATEWAY_URL_ENV, "http://gw")]),
            );
            let n = out.len();
            let m: BTreeMap<_, _> = out.into_iter().collect();
            assert_eq!(m.len(), n, "a name is there twice");
            m
        };
        let m = run(&[]);
        assert_eq!(m["HOME"], "/home/a");
        assert_eq!(
            m[CARGO_TARGET_DIR_ENV],
            format!("/s/jobs/j/{JOB_TARGET_DIR}")
        );
        let m = run(&[
            ("HOME", "/fixed"),
            ("CLAUDE_CONFIG_DIR", "/fixed-p"),
            (CARGO_TARGET_DIR_ENV, "/fixed-t"),
            ("GIT_CONFIG_COUNT", "9"),
            (WORKER_ENV, "x"),
            (TASK_ENV, "x"),
            (STATE_DIR_ENV, "x"),
            ("AUTOBAHN_JOB_DIR", "x"),
            ("AUTOBAHN_HANDOFF_PATH", "x"),
            (GATEWAY_URL_ENV, "x"),
        ]);
        for (k, want) in [
            ("HOME", "/fixed"),
            ("CLAUDE_CONFIG_DIR", "/fixed-p"),
            ("PATH", "/bin"),
            (CARGO_TARGET_DIR_ENV, "/fixed-t"),
            ("GIT_CONFIG_COUNT", "2"),
            (WORKER_ENV, "the-job"),
            (TASK_ENV, "WEB-1"),
            (STATE_DIR_ENV, "/s"),
            ("AUTOBAHN_JOB_DIR", "/s/jobs/j"),
            ("AUTOBAHN_HANDOFF_PATH", "/s/jobs/j/h.md"),
            (GATEWAY_URL_ENV, "http://gw"),
        ] {
            assert_eq!(m[k], want, "{k}");
        }
    }

    /// Different tasks render different prompts from one template version.
    #[test]
    fn template_version_ignores_the_task() {
        let t1 = serde_json::json!({"title": "A", "body": "one"});
        let t2 = serde_json::json!({"title": "B", "body": "two"});
        let p1 = render_prompt("WEB-1", &t1, None);
        let p2 = render_prompt("WEB-2", &t2, None);
        assert_ne!(p1, p2);
        assert!(p1.contains(".autobahn-handoff.md"), "{p1}");
        assert!(p1.starts_with("You are working on task WEB-1: A\n\none\n\n"));
        let v = prompt_template_version();
        assert_eq!(v.len(), 64);
        assert_eq!(v, prompt_template_version());
    }

    /// A placeholder in a task's text is left as written, not substituted
    /// again from another variable of the same part.
    #[test]
    fn placeholders_in_task_text_are_not_substituted() {
        let t = serde_json::json!({"title": "x {reference}", "body": "y {title}"});
        let p = render_prompt("WEB-1", &t, None);
        assert!(p.contains("task WEB-1: x {reference}\n"), "{p}");
        assert!(p.contains("y {title}"), "{p}");
    }

    /// The rendered prompt tells the worker who commits and pushes after it
    /// exits, and how the handoff should name commits.
    #[test]
    fn prompt_states_who_pushes_after_the_worker_exits() {
        let p = render_prompt("WEB-1", &serde_json::json!({"title": "t"}), None);
        assert!(
            p.contains("the process that started you commits anything left uncommitted, except untracked build directories marked with CACHEDIR.TAG, and tries to push your branch"),
            "{p}"
        );
        assert!(p.contains("Name commits in the handoff by sha"), "{p}");
        assert!(p.contains("do not say whether they are pushed"), "{p}");
        assert!(p.contains("even if it scheduled a wakeup"), "{p}");
        assert!(
            p.contains("Opening the pull request is the job of the session that dispatched you"),
            "{p}"
        );
    }

    /// AB-1242: the prompt tells the worker to run the repository's
    /// pre-handoff script, in both templates, and the version changed.
    #[test]
    fn prompt_tells_the_worker_to_run_pre_handoff() {
        let sentence = "If the repository has `.autobahn/pre-handoff`, run it and fix what it reports before writing the handoff.";
        let task = serde_json::json!({"title": "t"});
        let p = render_prompt("WEB-1", &task, None);
        assert!(p.contains(sentence), "{p}");
        let exp = serde_json::json!({"title": "t", "labels": ["experiment"]});
        let p = render_prompt("WEB-1", &exp, None);
        assert!(p.contains(sentence), "{p}");
        assert_ne!(
            prompt_template_version(),
            "ac26f3020dd194d7ac183b18d2c4fbd64d52cfcb0d110dd25004dd148c0508ad"
        );
    }

    /// The rendered prompt tells the worker to keep its job's build dir.
    #[test]
    fn prompt_tells_the_worker_to_keep_cargo_target_dir() {
        let p = render_prompt("WEB-1", &serde_json::json!({"title": "t"}), None);
        assert!(
            p.contains("`CARGO_TARGET_DIR` is set to this job's own directory. Keep it, and do not point it or any other build-output directory at another checkout, even if the repository's instructions say to share one; other jobs build there from other commits."),
            "{p}"
        );
    }

    /// AB-2359: the prompt forbids `pkill -f` and `killall`, which killed
    /// other jobs' workers whose arguments held their prompts.
    #[test]
    fn prompt_forbids_pkill_and_killall() {
        let p = render_prompt("WEB-1", &serde_json::json!({"title": "t"}), None);
        assert!(
            p.contains("Do not use `pkill -f` or `killall`: other jobs' workers and builds run on this machine, and a pattern or a program name can match them. Stop only the processes you started, by their process ids."),
            "{p}"
        );
    }

    /// AB-80: the prompt forbids starting an inference server, and the
    /// template version is not the one from before that line.
    #[test]
    fn prompt_forbids_starting_an_inference_server() {
        let p = render_prompt("WEB-1", &serde_json::json!({"title": "t"}), None);
        assert!(
            p.contains("Do not start an inference server on this machine (llama-server, vLLM, ollama, mlx_lm.server or any other). If the task needs a model, use the gateway at `$AUTOBAHN_GATEWAY_URL` when it is set."),
            "{p}"
        );
        assert_ne!(
            prompt_template_version(),
            "c4aeac7cd201fec364c3394d4ab4ef34402a62c885fa262b977e06da153f1fd4"
        );
    }

    /// Pins the version. A change to the template, to `render_prompt` or to
    /// `HANDOFF_FILE` changes the hash; update this value on purpose.
    #[test]
    fn template_version_is_pinned() {
        let v = prompt_template_version();
        assert_ne!(
            v, "37c9b29ad4b69674ec38512371b0735babd0d7530855123573f1137f9f095906",
            "memory blocks must change prompt_template_version"
        );
        assert_ne!(
            v, "fee9054ad5ef848cc04d5dd0818c0b830962ecfe04e67d16b18ec72e013a8698",
            "the rejected-attempt block (AB-5332) must change prompt_template_version"
        );
        assert_eq!(
            v,
            "b1f931911fb12c0692879f400934c41e1cefe9233e56ee40b1f8ea9722a9d8aa"
        );
    }

    /// A handoff on commit `commit` with the review `review`, for the
    /// AB-5332 prompt tests.
    fn reviewed_handoff(commit: Option<&str>, review: Option<HandoffReview>) -> Handoff {
        Handoff {
            id: "h1".into(),
            task: "WEB-1".into(),
            author: "worker-bot".into(),
            body: "## Left to do\nNothing.".into(),
            code: commit.map(|c| CodeRef {
                repo: "https://example.invalid/r.git".into(),
                branch: Some("task/web-1".into()),
                commit: c.into(),
            }),
            agent: None,
            group: None,
            role: None,
            drops_role: false,
            created_at: String::new(),
            review: review.map(Box::new),
        }
    }

    fn a_review(verdict: Verdict, own: bool) -> HandoffReview {
        HandoffReview {
            attempt: "att-1".into(),
            attempt_commit: Some("2222222".into()),
            own,
            review: "rev-1".into(),
            reviewer: "bob".into(),
            reviewer_model: Some("model-r".into()),
            verdict,
            findings: vec![
                "The test for `{handoff}` is missing.\nSee tests/a.rs.".into(),
                "  ".into(),
                "CHANGELOG line damaged.".into(),
            ],
            findings_omitted: 0,
            claims_omitted: 0,
            claims: vec![
                autobahn_types::ClaimCheck {
                    claim: "Left to do: nothing".into(),
                    supported: false,
                    evidence: Some("two findings are open".into()),
                },
                autobahn_types::ClaimCheck {
                    claim: "Tests pass".into(),
                    supported: true,
                    evidence: None,
                },
            ],
            created_at: String::new(),
        }
    }

    /// Today's prompt (before AB-5332) for the task used below, with the
    /// handoff body `handoff` or none. Written out, not rendered, so a
    /// change to the rendering of these prompts fails the tests.
    fn todays_prompt(handoff: Option<&str>) -> String {
        let mut p = "You are working on task WEB-1: Fix it\n\nThe body.\n\n".to_string();
        if let Some(h) = handoff {
            p.push_str(&format!(
                "The previous worker (worker-bot) left this handoff. Read it before doing \
                 anything else.\n\n{h}\n\n"
            ));
        }
        p.push_str(&fill(TPL_TAIL, &[("handoff_file", HANDOFF_FILE)]));
        p
    }

    fn fix_it() -> Value {
        serde_json::json!({"title": "Fix it", "body": "The body."})
    }

    /// AB-5332: a rejected attempt whose own handoff is the latest. The
    /// prompt says so before the handoff, says the worktree's code is that
    /// attempt's, and lists the findings and the unsupported claims; the
    /// rest of the prompt is today's.
    #[test]
    fn prompt_labels_a_rejected_attempts_own_handoff() {
        let h = reviewed_handoff(Some("2222222"), Some(a_review(Verdict::Reject, true)));
        let p = render_prompt("WEB-1", &fix_it(), Some(&h));
        let block = "A review by bob rejected an earlier attempt at this task (attempt \
             att-1). The handoff below is that attempt's own. It names that attempt's commit \
             and your worktree starts there, so the code in it is that attempt's. Do not take \
             that attempt's code, or a handoff's account of it, as accepted work: check both \
             against the review below and the task.\n\n\
             The review's findings:\n\n\
             - The test for `{handoff}` is missing.\n  See tests/a.rs.\n\
             - CHANGELOG line damaged.\n\n\
             Claims of that attempt's handoff that the review found unsupported:\n\n\
             - Left to do: nothing (evidence: two findings are open)\n\n";
        let today = todays_prompt(Some("## Left to do\nNothing."));
        let at = today.find("The previous worker").unwrap();
        assert_eq!(p, format!("{}{block}{}", &today[..at], &today[at..]));
        assert!(!p.contains("Tests pass"), "a supported claim is not listed");
        // The reviewer's text is in the prompt, so the reviewer is a source.
        let sources = prompt_sources_of(&fix_it(), Some(&h));
        assert!(sources.iter().any(|s| s.author == "bob"), "{sources:?}");
    }

    /// What the block says between the attempt and the advice, for a handoff
    /// on `commit` and an attempt that recorded `attempt_commit`.
    fn place_of(own: bool, commit: Option<&str>, attempt_commit: Option<&str>) -> String {
        let mut r = a_review(Verdict::Reject, own);
        r.attempt_commit = attempt_commit.map(Into::into);
        let h = reviewed_handoff(commit, Some(r));
        let p = render_prompt("WEB-1", &fix_it(), Some(&h));
        assert!(
            p.find("A review by bob").unwrap() < p.find("The previous worker").unwrap(),
            "the label comes before the handoff: {p}"
        );
        let rest = p.split_once("(attempt att-1). ").unwrap().1;
        rest.split_once(" Do not take that attempt's code")
            .unwrap()
            .0
            .to_string()
    }

    /// AB-5332: the block says the worktree's code is the rejected attempt's
    /// only when the handoff names the attempt's commit, in full or
    /// abbreviated; on another commit it says what may be there and how to
    /// check, and for an attempt with no recorded commit only that.
    #[test]
    fn prompt_says_whose_code_the_worktree_has() {
        const FULL: &str = "2222222aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let same = "It names that attempt's commit and your worktree starts there, so the code \
             in it is that attempt's.";
        let own = "The handoff below is that attempt's own.";
        let after = "The handoff below was written after that attempt.";
        for (commit, attempt) in [
            ("2222222", "2222222"),
            ("2222222", FULL),
            (FULL, "2222222"),
            ("2222222A", FULL),
        ] {
            let got = place_of(false, Some(commit), Some(attempt));
            assert_eq!(got, format!("{after} {same}"), "{commit} {attempt}");
        }
        let other = "Your worktree starts there. It may contain that attempt's code (2222222), \
             with or without later changes, or none of it, and the findings below may already be \
             fixed: read the handoff, and check with `git merge-base --is-ancestor 2222222 HEAD`.";
        assert_eq!(
            place_of(false, Some("3333333"), Some("2222222")),
            format!(
                "The handoff below was written after that attempt and names another commit. {other}"
            )
        );
        assert_eq!(
            place_of(true, Some("3333333"), Some("2222222")),
            format!(
                "The handoff below is that attempt's own, but it names another commit than the \
                 attempt recorded. {other}"
            )
        );
        for none in [None, Some(""), Some(" ")] {
            for commit in [None, Some("3333333")] {
                let no_commit = "That attempt recorded no commit.";
                assert_eq!(place_of(true, commit, none), format!("{own} {no_commit}"));
                let got = place_of(false, commit, none);
                assert_eq!(got, format!("{after} {no_commit}"));
            }
        }
        assert_eq!(place_of(true, None, Some("2222222")), own);
        assert_eq!(place_of(false, None, Some("2222222")), after);
    }

    /// AB-5332: a reject with no reasons says so and where to read it.
    #[test]
    fn prompt_says_when_a_reject_has_no_reasons() {
        let mut bare = a_review(Verdict::Reject, false);
        bare.findings.clear();
        bare.claims.clear();
        let h = reviewed_handoff(None, Some(bare));
        let p = render_prompt("WEB-1", &fix_it(), Some(&h));
        assert!(
            p.contains(
                "against the review below and the task.\n\nThe review recorded no findings; \
                 list_attempts shows it in full.\n\nThe previous worker (worker-bot)"
            ),
            "{p}"
        );
    }

    /// AB-5332: an accepted attempt's handoff, a handoff with no review, and
    /// a task with no handoff give today's prompt, byte for byte; so does a
    /// claim from a server before AB-5332, whose handoff has no `review`.
    #[test]
    fn prompt_without_a_rejected_attempt_is_todays() {
        let task = fix_it();
        let today = todays_prompt(Some("## Left to do\nNothing."));
        let accepted = reviewed_handoff(Some("2222222"), Some(a_review(Verdict::Accept, true)));
        assert_eq!(render_prompt("WEB-1", &task, Some(&accepted)), today);
        let plain = reviewed_handoff(Some("2222222"), None);
        assert_eq!(render_prompt("WEB-1", &task, Some(&plain)), today);
        assert_eq!(render_prompt("WEB-1", &task, None), todays_prompt(None));
        assert_eq!(prompt_sources_of(&task, Some(&accepted)).len(), 1);

        // A claim as a server before AB-5332 sends it: no `review` key.
        let old: Claim = serde_json::from_value(serde_json::json!({
            "task": task,
            "latest_handoff": {
                "id": "h1",
                "task": "WEB-1",
                "author": "worker-bot",
                "body": "## Left to do\nNothing.",
                "code": {"repo": "https://example.invalid/r.git", "commit": "2222222"},
                "created_at": "2026-12-31T00:00:00Z"
            }
        }))
        .unwrap();
        let h = old.latest_handoff.as_ref().unwrap();
        assert_eq!(h.review, None);
        assert_eq!(render_prompt("WEB-1", &old.task, Some(h)), today);
    }

    /// AB-5332: no more than `REVIEW_MAX_ITEMS` findings are listed, those
    /// the server left out are counted with the rest, and a long text is cut
    /// by characters.
    #[test]
    fn prompt_caps_the_listed_findings() {
        use autobahn_types::{REVIEW_CUT_MARK, REVIEW_MAX_ITEM_CHARS};
        let mut r = a_review(Verdict::Reject, true);
        r.findings = (0..REVIEW_MAX_ITEMS + 3)
            .map(|i| format!("finding {i}"))
            .collect();
        r.findings[0] = "é".repeat(REVIEW_MAX_ITEM_CHARS + 10);
        r.findings[1] = "ü".repeat(REVIEW_MAX_ITEM_CHARS);
        r.claims[0].evidence = Some("ß".repeat(REVIEW_MAX_ITEM_CHARS + 1));
        r.findings_omitted = 4;
        r.claims_omitted = 5;
        let p = render_prompt(
            "WEB-1",
            &fix_it(),
            Some(&reviewed_handoff(Some("2222222"), Some(r))),
        );
        assert!(
            p.contains("- and 7 more; list_attempts lists them\n"),
            "{p}"
        );
        assert!(
            p.contains("- and 5 more; list_attempts lists them\n"),
            "{p}"
        );
        assert!(p.contains(&format!("finding {}\n", REVIEW_MAX_ITEMS - 1)));
        assert!(!p.contains(&format!("finding {REVIEW_MAX_ITEMS}\n")));
        for (c, mark) in [("é", REVIEW_CUT_MARK), ("ü", ""), ("ß", REVIEW_CUT_MARK)] {
            assert_eq!(p.matches(c).count(), REVIEW_MAX_ITEM_CHARS, "{c}");
            let whole = format!("{}{mark}", c.repeat(REVIEW_MAX_ITEM_CHARS));
            let after = p.split_once(&whole).map(|(_, r)| r);
            assert!(after.is_some_and(|r| r.starts_with(['\n', ')'])), "{c}");
        }
    }

    /// AB-5332: the whole block is at most `REJECTED_MAX_BYTES` bytes, cut
    /// at a character boundary, and says that it was cut and where the rest
    /// is; the handoff after it is whole.
    #[test]
    fn prompt_caps_the_whole_rejected_block() {
        // Each offset moves the cut by one byte, so some of them would fall
        // inside a three-byte character.
        for pad in 0..3 {
            let mut r = a_review(Verdict::Reject, true);
            r.reviewer = "b".repeat(1 + pad);
            r.findings = vec!["語".repeat(2000); 20];
            let h = reviewed_handoff(Some("2222222"), Some(r));
            let p = render_prompt("WEB-1", &fix_it(), Some(&h));
            let start = p.find("A review by b").unwrap();
            let end = p.find("The previous worker").unwrap();
            let block = &p[start..end];
            assert!(block.len() <= 16 * 1024, "{}", block.len());
            assert!(block.len() > 16 * 1024 - 3, "{}", block.len());
            assert!(
                block.ends_with(
                    "語\n\n[This review is cut here for its length; list_attempts has the \
                     rest.]\n\n"
                ),
                "{block}"
            );
            let today = todays_prompt(Some("## Left to do\nNothing."));
            let at = today.find("The previous worker").unwrap();
            assert_eq!(p[end..], today[at..]);
        }
    }

    /// The attempt diff names a changed untracked file but not one inside an
    /// untracked cargo build directory.
    #[tokio::test]
    async fn the_attempt_diff_leaves_out_untracked_cargo_build_dirs() {
        let t = tempfile::tempdir().unwrap();
        let (main, wt) = (t.path().join("main"), t.path().join("wt"));
        std::fs::create_dir(&main).unwrap();
        let git = |args: &[&str]| {
            assert!(
                crate::hygiene::git_command(&main, args)
                    .status()
                    .unwrap()
                    .success()
            );
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.email", "t@example.invalid"]);
        git(&["config", "user.name", "t"]);
        std::fs::write(main.join("a.txt"), "a\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-q", "-m", "base"]);
        git(&[
            "worktree",
            "add",
            "-q",
            "-b",
            "task/a",
            wt.to_str().unwrap(),
        ]);
        let base = Repo::open(&wt).await.unwrap().head().await.unwrap();
        std::fs::create_dir_all(wt.join("deep/target-poll")).unwrap();
        std::fs::write(
            wt.join("deep/target-poll/CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )
        .unwrap();
        std::fs::write(wt.join("deep/target-poll/obj"), "OBJ-CONTENT\n").unwrap();
        std::fs::write(wt.join("new.txt"), "NEW-CONTENT\n").unwrap();
        let hooks = t.path().join("hooks");
        std::fs::create_dir(&hooks).unwrap();
        let d = worktree_diff(&wt, &main, &hooks, &base, None)
            .await
            .unwrap();
        assert!(d.contains("new.txt") && d.contains("NEW-CONTENT"), "{d}");
        assert!(
            !d.contains("target-poll") && !d.contains("OBJ-CONTENT"),
            "{d}"
        );
    }

    /// A replace ref the worker writes in its tree does not change what the
    /// attempt diff compares: git runs there with `GIT_NO_REPLACE_OBJECTS`
    /// (AB-87). Here the base is replaced by the worker's own commit, which
    /// would make the diff from the base empty.
    #[tokio::test]
    async fn the_attempt_diff_ignores_the_workers_replace_refs() {
        let t = tempfile::tempdir().unwrap();
        let (main, wt) = (t.path().join("main"), t.path().join("wt"));
        std::fs::create_dir(&main).unwrap();
        let git_in = |dir: &std::path::Path, args: &[&str]| {
            let mut c = crate::hygiene::git_command(dir, args);
            c.env_remove("GIT_NO_REPLACE_OBJECTS");
            assert!(c.status().unwrap().success(), "{args:?}");
        };
        git_in(&main, &["init", "-q", "-b", "main"]);
        git_in(&main, &["config", "user.email", "t@example.invalid"]);
        git_in(&main, &["config", "user.name", "t"]);
        std::fs::write(main.join("a.txt"), "a\n").unwrap();
        git_in(&main, &["add", "a.txt"]);
        git_in(&main, &["commit", "-q", "-m", "base"]);
        git_in(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "task/a",
                wt.to_str().unwrap(),
            ],
        );
        let git = |args: &[&str]| git_in(&wt, args);
        let base = Repo::open(&wt).await.unwrap().head().await.unwrap();
        std::fs::write(wt.join("a.txt"), "WORKER-CHANGE\n").unwrap();
        git(&["commit", "-q", "-am", "work"]);
        let work = Repo::open(&wt).await.unwrap().head().await.unwrap();
        git(&["replace", &base, &work]);
        // The replacement is in effect for git run without the variable.
        let plain = Repo::open(&wt).await.unwrap();
        let seen = plain.git(&["diff", &base, "--", "a.txt"]).await.unwrap();
        assert!(seen.is_empty(), "{seen}");
        let hooks = t.path().join("hooks");
        std::fs::create_dir(&hooks).unwrap();
        let d = worktree_diff(&wt, &main, &hooks, &base, None)
            .await
            .unwrap();
        assert!(d.contains("WORKER-CHANGE"), "{d}");
    }

    /// A failed spawn whose cleanup left config entries keeps its record, so
    /// other processes still match the leftover entries.
    #[tokio::test]
    async fn a_record_stays_while_entries_remain() {
        let t = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            assert!(
                crate::hygiene::git_command(t.path(), args)
                    .status()
                    .unwrap()
                    .success()
            );
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["remote", "add", "origin", "https://example.invalid/x"]);
        let repo = Repo::open(t.path()).await.unwrap();
        shared_state::register_job_branch(&repo, "task/k", "origin", "refs/heads/task/k")
            .await
            .unwrap();
        git(&["config", "branch.task/k.remote", "origin"]);
        let rec = t
            .path()
            .join(".git/autobahn-job-branches")
            .read_dir()
            .unwrap()
            .count();
        forget_if_no_entries(&repo, "task/k").await;
        let kept = t
            .path()
            .join(".git/autobahn-job-branches")
            .read_dir()
            .unwrap()
            .count();
        assert_eq!((rec, kept), (1, 1), "an entry remains: keep the record");
        git(&["config", "--unset", "branch.task/k.remote"]);
        forget_if_no_entries(&repo, "task/k").await;
        let gone = t
            .path()
            .join(".git/autobahn-job-branches")
            .read_dir()
            .unwrap()
            .count();
        // Nothing else is left: the removal marker is the branch delete's work,
        // and this cleanup removed no branch.
        assert_eq!(gone, 0);
        assert!(!shared_state::has_job_branch_record(&repo, "task/k").await);
        assert!(
            shared_state::job_branch_values(&repo, "task/k")
                .await
                .is_none()
        );
    }

    /// `new_job_id` has the form `shared_state` matches suffixes against.
    #[test]
    fn a_job_id_is_a_job_branch_suffix() {
        let id = new_job_id();
        assert!(shared_state::is_job_id(&id), "{id}");
    }

    #[test]
    fn a_failed_pending_write_leaves_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        // A non-empty directory at the destination makes the rename fail
        // after the temporary file was written.
        let dest = dir.path().join(PENDING_ATTEMPT_FILE);
        std::fs::create_dir(&dest).unwrap();
        std::fs::write(dest.join("x"), b"x").unwrap();
        let attempt: NewAttempt = serde_json::from_value(serde_json::json!({
            "task": "WEB-1",
            "agent": {"agent": "a"},
            "outcome": "succeeded",
            "base_commit": "abc",
            "prompt": "p",
        }))
        .unwrap();
        assert!(write_pending(&dest, "http://s", &attempt).is_err());
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(names, [std::ffi::OsString::from(PENDING_ATTEMPT_FILE)]);
    }

    #[test]
    fn dash_encoded_matches_claude_code() {
        assert_eq!(dash_encoded("/a.b_c/D9"), "-a-b-c-D9");
        // Per UTF-16 code unit: a character outside the BMP is two.
        assert_eq!(dash_encoded("/a\u{1F600}b"), "-a--b");
        assert_eq!(dash_encoded("/\u{e9}"), "--");
    }

    #[test]
    fn a_trajectory_of_exactly_the_cap_is_accepted_and_one_byte_over_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::write(&a, b"abcd\n").unwrap();
        std::fs::write(&b, b"efg\n").unwrap();
        let files = vec![(a, 5), (b, 4)];
        assert_eq!(read_trajectory_files(&files, 9).unwrap(), "abcd\nefg\n");
        assert!(
            read_trajectory_files(&files, 8)
                .unwrap_err()
                .contains("over the limit")
        );
    }

    /// A line over the cap or not valid UTF-8 is skipped and the rest read
    /// whole; `\r\n` is stripped, and a last line of exactly the cap with no
    /// newline is kept.
    #[test]
    fn an_over_long_or_non_utf8_usage_line_is_skipped() {
        let input = b"short\r\n0123456789abcdef-over\n\xffbad\nlast\nexact-len-16byte";
        let mut fed = Vec::new();
        feed_lines(&input[..], 16, |l| fed.push(l.to_string())).unwrap();
        assert_eq!(fed, ["short", "last", "exact-len-16byte"]);
    }

    /// A non-UTF-8 line (e.g. a killed worker truncated mid-character) does not
    /// drop the usage extracted from valid lines before or after it.
    #[test]
    fn non_utf8_line_in_agy_log_keeps_step_usage() {
        let dir = tempfile::tempdir().unwrap();
        let tdir = dir.path().join(TRAJECTORY_DIR);
        std::fs::create_dir_all(&tdir).unwrap();
        let mut bytes = Vec::new();
        bytes.extend_from_slice(
            br#"{"event":"step_update","step_update":{"usage":{"input_tokens":110,"output_tokens":25,"cache_read_tokens":300}}}"#,
        );
        bytes.extend_from_slice(b"\n");
        bytes.extend_from_slice(b"truncated \xff\xfe bytes\n");
        bytes.extend_from_slice(
            br#"{"event":"step_update","step_update":{"usage":{"input_tokens":40,"output_tokens":15,"cache_read_tokens":200}}}"#,
        );
        bytes.extend_from_slice(b"\n");
        bytes.extend_from_slice(b"partial final \xc3");
        std::fs::write(tdir.join(TRAJECTORY_STDOUT_FILE), &bytes).unwrap();
        let u = usage_of_files(
            &tdir,
            Some(TRAJECTORY_STDOUT_FILE),
            Some(autobahn_types::ANTIGRAVITY_STREAM),
        )
        .expect("step usage preserved across non-UTF-8 lines");
        assert_eq!(u.input_tokens, Some(150));
        assert_eq!(u.output_tokens, Some(40));
        assert_eq!(u.cache_read_tokens, Some(500));
        assert_eq!(u.turns, Some(2));
    }

    /// A trajectory over the upload cap is left out, and its usage is sent
    /// in its place.
    #[test]
    fn an_over_cap_trajectory_is_replaced_by_its_usage() {
        let dir = tempfile::tempdir().unwrap();
        let tdir = dir.path().join(TRAJECTORY_DIR);
        std::fs::create_dir_all(&tdir).unwrap();
        let pad = "x".repeat(MAX_ATTEMPT_TRAJECTORY);
        let text = format!(
            "{{\"type\":\"system\",\"pad\":\"{pad}\"}}\n\
             {{\"type\":\"result\",\"num_turns\":4,\"usage\":{{\"output_tokens\":77}}}}\n"
        );
        std::fs::write(tdir.join("session.jsonl"), text).unwrap();
        let mut attempt: NewAttempt = serde_json::from_value(serde_json::json!({
            "task": "AB-1",
            "agent": {"agent": "claude-code"},
            "outcome": "succeeded",
            "base_commit": "93d4dfc",
            "prompt": "p",
            "trajectory_format": "claude-stream-json",
        }))
        .unwrap();
        let notes = attach_trajectory(&mut attempt, dir.path(), dir.path(), false);
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(attempt.trajectory.is_none());
        let u = attempt.usage.unwrap();
        assert_eq!((u.output_tokens, u.turns), (Some(77), Some(4)));
    }

    /// A trajectory under the upload cap whose JSON escaping is over the
    /// request body limit is left out, and its usage is sent instead.
    #[test]
    fn a_trajectory_that_escapes_past_the_body_limit_is_replaced_by_its_usage() {
        let dir = tempfile::tempdir().unwrap();
        let tdir = dir.path().join(TRAJECTORY_DIR);
        std::fs::create_dir_all(&tdir).unwrap();
        // Each \x01 becomes the six bytes \u0001.
        let junk = "\u{1}".repeat(8 * 1024 * 1024);
        let text = format!(
            "{junk}\n{{\"type\":\"result\",\"num_turns\":4,\"usage\":{{\"output_tokens\":77}}}}\n"
        );
        assert!(text.len() < MAX_ATTEMPT_TRAJECTORY);
        std::fs::write(tdir.join("session.jsonl"), text).unwrap();
        let mut attempt: NewAttempt = serde_json::from_value(serde_json::json!({
            "task": "AB-1",
            "agent": {"agent": "claude-code"},
            "outcome": "succeeded",
            "base_commit": "93d4dfc",
            "prompt": "p",
            "trajectory_format": "claude-stream-json",
        }))
        .unwrap();
        let notes = attach_trajectory(&mut attempt, dir.path(), dir.path(), false);
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains("over"), "{notes:?}");
        assert!(attempt.trajectory.is_none());
        let u = attempt.usage.unwrap();
        assert_eq!((u.output_tokens, u.turns), (Some(77), Some(4)));
    }

    /// Antigravity streams upload usage only: transcript content is never
    /// attached, and no `TRAJECTORY_LEFT_OUT` warning is emitted.
    #[test]
    fn antigravity_stream_attaches_usage_only_without_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let tdir = dir.path().join(TRAJECTORY_DIR);
        std::fs::create_dir_all(&tdir).unwrap();
        let text = concat!(
            r#"{"event":"init","conversation_id":"conv-1","init":{"model":"gemini-synth"}}"#,
            "\n",
            r#"{"event":"step_update","step_update":{"usage":{"input_tokens":100,"output_tokens":20,"thinking_tokens":5,"cache_read_tokens":400,"total_tokens":120}}}"#,
            "\n",
            r#"{"event":"step_update","step_update":{"usage":{"input_tokens":50,"output_tokens":30,"thinking_tokens":10,"cache_read_tokens":600,"total_tokens":80}}}"#,
            "\n",
            r#"{"event":"result","result":{"status":"completed","duration_seconds":5.5,"num_turns":1,"usage":{"input_tokens":150,"output_tokens":50,"thinking_tokens":15,"cache_read_tokens":1000,"total_tokens":200}}}"#,
            "\n",
        );
        std::fs::write(tdir.join(TRAJECTORY_STDOUT_FILE), text).unwrap();
        let mut attempt: NewAttempt = serde_json::from_value(serde_json::json!({
            "task": "AB-1",
            "agent": {"agent": "antigravity"},
            "outcome": "succeeded",
            "base_commit": "93d4dfc",
            "prompt": "p",
            "trajectory_format": autobahn_types::ANTIGRAVITY_STREAM,
        }))
        .unwrap();
        let notes = attach_trajectory(&mut attempt, dir.path(), dir.path(), true);
        assert!(notes.is_empty(), "{notes:?}");
        assert!(attempt.trajectory.is_none());
        assert!(attempt.trajectory_format.is_none());
        // The conversation id is kept, as the id only.
        assert_eq!(attempt.agent_session_id.as_deref(), Some("conv-1"));
        assert!(
            !serde_json::to_string(&attempt)
                .unwrap()
                .contains("gemini-synth")
        );
        let u = attempt.usage.unwrap();
        assert_eq!(u.input_tokens, Some(150));
        assert_eq!(u.output_tokens, Some(50));
        assert_eq!(u.cache_read_tokens, Some(1000));
        assert_eq!(u.cache_write_tokens, None);
        assert_eq!(u.turns, Some(2));
        assert_eq!(u.api_ms, None);
        assert_eq!(u.cost_usd, None);
    }

    #[test]
    fn antigravity_first_init_conversation_id_wins() {
        let dir = tempfile::tempdir().unwrap();
        let tdir = dir.path().join(TRAJECTORY_DIR);
        std::fs::create_dir_all(&tdir).unwrap();
        let text = concat!(
            r#"{"event":"init","conversation_id":"conv-first","init":{}}"#,
            "\n",
            r#"{"event":"init","conversation_id":"conv-second","init":{}}"#,
            "\n",
        );
        std::fs::write(tdir.join(TRAJECTORY_STDOUT_FILE), text).unwrap();
        assert_eq!(
            conversation_id_of_files(&tdir, Some(TRAJECTORY_STDOUT_FILE)).as_deref(),
            Some("conv-first")
        );
    }

    /// Two pi jobs of one group run in different job directories, and pi
    /// writes the worktree path into its system prompt. Once the client has
    /// replaced the path, the exporter's conversion gives both the same
    /// system message (docs/design.md, "Attempt groups", section 7).
    #[test]
    fn pi_attempts_from_different_job_dirs_convert_to_the_same_system_prompt() {
        let session = |worktree: &Path, answer: &str| {
            let w = worktree.display();
            [
                r#"{"type":"session","version":3,"id":"s"}"#.to_string(),
                format!(
                    r#"{{"type":"message","id":"1","parentId":null,"message":{{"role":"system","content":"You are pi. Current working directory: {w}"}}}}"#
                ),
                r#"{"type":"message","id":"2","parentId":"1","message":{"role":"user","content":"Do the task."}}"#.to_string(),
                format!(
                    r#"{{"type":"message","id":"3","parentId":"2","message":{{"role":"assistant","content":[{{"type":"text","text":"{answer}"}}]}}}}"#
                ),
            ]
            .join("\n")
        };
        let convert = |answer: &str| {
            let job_dir = tempfile::tempdir().unwrap();
            let worktree = job_dir.path().join("worktree");
            std::fs::create_dir_all(&worktree).unwrap();
            let tdir = job_dir.path().join(TRAJECTORY_DIR);
            std::fs::create_dir_all(&tdir).unwrap();
            std::fs::write(tdir.join("session.jsonl"), session(&worktree, answer)).unwrap();
            let text = read_trajectory(
                &tdir,
                None,
                &[
                    (Some(worktree.clone()), WORKDIR_PLACEHOLDER),
                    (worktree.canonicalize().ok(), WORKDIR_PLACEHOLDER),
                    (Some(job_dir.path().to_path_buf()), JOBDIR_PLACEHOLDER),
                    (job_dir.path().canonicalize().ok(), JOBDIR_PLACEHOLDER),
                ],
            )
            .unwrap()
            .unwrap();
            autobahn_server::dataset::pi_messages(&text)
                .unwrap()
                .messages
        };
        let (a, b) = (convert("one"), convert("two"));
        assert_eq!(a[0]["role"], "system");
        assert_eq!(a[0], b[0]);
        assert_eq!(
            a[0]["content"],
            "You are pi. Current working directory: /workspace"
        );
        assert_ne!(a[2], b[2], "the answers differ");
    }

    #[test]
    fn a_one_file_trajectory_of_exactly_the_cap_is_accepted() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), vec![b'x'; MAX_ATTEMPT_TRAJECTORY]).unwrap();
        let t = read_trajectory(dir.path(), None, &[]).unwrap().unwrap();
        assert_eq!(t.len(), MAX_ATTEMPT_TRAJECTORY);
    }

    #[test]
    fn a_joining_newline_that_passes_the_cap_is_refused() {
        // Two files that together are exactly the cap, neither ending in a
        // newline: the newline between them makes the text one byte over.
        let dir = tempfile::tempdir().unwrap();
        let half = vec![b'x'; MAX_ATTEMPT_TRAJECTORY / 2];
        std::fs::write(dir.path().join("a"), &half).unwrap();
        std::fs::write(dir.path().join("b"), &half).unwrap();
        let err = read_trajectory(dir.path(), None, &[]).unwrap_err();
        assert!(err.contains("once joined"), "{err}");
    }

    #[test]
    fn growth_spread_over_files_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        // Listed 3 + 3 under a cap of 8; each grew to 5, within the cap alone.
        std::fs::write(&a, b"aaaa\n").unwrap();
        std::fs::write(&b, b"bbbb\n").unwrap();
        let err = read_trajectory_files(&[(a, 3), (b, 3)], 8).unwrap_err();
        assert!(err.contains("over the limit"), "{err}");
    }

    #[test]
    fn a_limited_read_stops_at_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("big");
        std::fs::write(&f, vec![b'x'; 64]).unwrap();
        assert_eq!(read_regular_limited(&f, 9).unwrap().len(), 9);
        assert_eq!(read_regular_limited(&f, 100).unwrap().len(), 64);
    }

    #[test]
    fn a_tail_read_reads_only_its_bound() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("big");
        std::fs::write(&f, vec![b'x'; 8 * 1024 * 1024]).unwrap();
        let b = tail_regular(&f, LOG_TAIL_BYTES as u64).unwrap();
        assert_eq!(b.len(), LOG_TAIL_BYTES);
        assert!(b.iter().all(|&c| c == b'x'));
        // A file shorter than the bound comes back whole.
        let small = dir.path().join("small");
        std::fs::write(&small, b"abcd").unwrap();
        assert_eq!(
            tail_regular(&small, LOG_TAIL_BYTES as u64).unwrap(),
            b"abcd".to_vec()
        );
    }

    /// Run `f` on its own thread and require an answer within 20 seconds. A
    /// read of the whole of a 1 TiB sparse file cannot finish in that time
    /// or in the memory a test has, so an unbounded read fails here.
    fn within_time<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(Duration::from_secs(20))
            .expect("the read did not finish: it is not bounded")
    }

    /// A 1 TiB sparse file with `tail` written at its end.
    fn huge_file(dir: &std::path::Path, name: &str, tail: &[u8]) -> PathBuf {
        use std::io::{Seek, SeekFrom, Write};
        let p = dir.join(name);
        let mut f = std::fs::File::create(&p).unwrap();
        f.set_len(1 << 40).unwrap();
        f.seek(SeekFrom::End(-(tail.len() as i64))).unwrap();
        f.write_all(tail).unwrap();
        p
    }

    #[test]
    fn a_file_tail_of_a_huge_file_reads_only_the_bound() {
        let dir = tempfile::tempdir().unwrap();
        let p = huge_file(dir.path(), "big.log", b"the end of the log\n");
        let t = within_time(move || file_tail(&p));
        assert!(t.len() <= LOG_TAIL_BYTES);
        assert!(t.ends_with("the end of the log\n"), "{t}");
    }

    #[test]
    fn a_stream_result_of_a_huge_file_reads_only_the_bound() {
        let dir = tempfile::tempdir().unwrap();
        let tail = b"\n{\"type\":\"result\",\"result\":\"done\"}\n";
        let p = huge_file(dir.path(), "stdout.jsonl", tail);
        // The zeros before the tail are one line, then the result line.
        assert_eq!(
            within_time(move || stream_result(&p)).as_deref(),
            Some("done")
        );
        // No result line in the last MiB: none.
        let q = huge_file(dir.path(), "none.jsonl", b"\n{}\n");
        assert_eq!(within_time(move || stream_result(&q)), None);
    }

    #[test]
    fn a_stream_result_keeps_a_complete_first_line_in_the_tail() {
        let dir = tempfile::tempdir().unwrap();
        let n = STREAM_RESULT_TAIL_BYTES as usize;
        let result = b"{\"type\":\"result\",\"result\":\"first\"}\n";
        // A file of exactly the bound, whose first line is the result.
        let mut b = result.to_vec();
        b.resize(n, b' ');
        *b.last_mut().unwrap() = b'\n';
        let f = dir.path().join("exact.jsonl");
        std::fs::write(&f, &b).unwrap();
        assert_eq!(stream_result(&f).as_deref(), Some("first"));
        // A longer file where the read starts exactly at a line start.
        let mut c = b"junk\n".to_vec();
        c.extend_from_slice(result);
        c.resize(5 + n, b' ');
        *c.last_mut().unwrap() = b'\n';
        let g = dir.path().join("aligned.jsonl");
        std::fs::write(&g, &c).unwrap();
        assert_eq!(stream_result(&g).as_deref(), Some("first"));
        // Starting mid-line: what follows "junk" is the tail of a longer
        // line, not a record, though it parses as one.
        let mut d = b"junk".to_vec();
        d.extend_from_slice(result);
        d.resize(4 + n, b' ');
        *d.last_mut().unwrap() = b'\n';
        let h = dir.path().join("mid.jsonl");
        std::fs::write(&h, &d).unwrap();
        assert_eq!(stream_result(&h), None);
    }

    #[test]
    fn a_stream_result_finds_the_last_result_line_in_the_tail() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("stdout.jsonl");
        let mut b = Vec::new();
        // A result line earlier than the tail must not win.
        b.extend_from_slice(b"{\"type\":\"result\",\"result\":\"early\"}\n");
        let line = b"{\"type\":\"assistant\",\"text\":\"x\"}\n";
        while b.len() < STREAM_RESULT_TAIL_BYTES as usize + 4096 {
            b.extend_from_slice(line);
        }
        // A result line without `result`, then the last one, which wins.
        b.extend_from_slice(b"{\"type\":\"result\",\"subtype\":\"error_during_execution\"}\n");
        b.extend_from_slice(b"{\"type\":\"result\",\"result\":\"the last one\"}\n");
        std::fs::write(&f, &b).unwrap();
        assert_eq!(stream_result(&f).as_deref(), Some("the last one"));
    }

    #[test]
    fn a_too_long_handoff_file_gets_the_fallback_body_with_a_note() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("worker.log");
        std::fs::write(&log, b"some stderr\n").unwrap();
        let note = "The worker's handoff file was over 262144 bytes and was not used.";
        let body = handoff_body(
            None,
            &log,
            None,
            None,
            Some(note),
            FallbackKind::Standard,
            None,
        );
        assert!(body.starts_with(note), "{body}");
        assert!(!body.contains("wrote no handoff"), "{body}");
        assert!(body.contains(note), "{body}");
        assert!(body.contains("some stderr"), "{body}");
    }

    #[test]
    fn antigravity_workers_are_matched_by_agent_in_any_case_or_by_format() {
        assert!(is_antigravity_worker("Antigravity", None));
        assert!(is_antigravity_worker(
            "other",
            Some(autobahn_types::ANTIGRAVITY_STREAM)
        ));
        assert!(!is_antigravity_worker("pi", Some("pi-session-jsonl")));
    }

    #[test]
    fn agy_stream_result_drops_free_text() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("stdout.jsonl");
        std::fs::write(
            &p,
            "{\"event\":\"result\",\"result\":{\"status\":\"ERROR\",\"finished_reason\":\"read the secret file\"}}\n",
        )
        .unwrap();
        assert_eq!(
            agy_stream_result(&p),
            Some((Some("ERROR".into()), Some("unrecognised".into())))
        );
        // Tokens longer than 64 characters are replaced with "unrecognised",
        // while a 64-character token is kept.
        let too_long = "a".repeat(65);
        let at_limit = "a".repeat(64);
        std::fs::write(
            &p,
            format!(
                "{{\"event\":\"result\",\"result\":{{\"status\":\"{too_long}\",\"finished_reason\":\"{at_limit}\"}}}}\n"
            ),
        )
        .unwrap();
        assert_eq!(
            agy_stream_result(&p),
            Some((Some("unrecognised".into()), Some(at_limit)))
        );
    }

    #[test]
    fn agy_fallback_handoff_omits_transcript_and_keeps_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("worker.log");
        let out = dir.path().join("stdout.jsonl");
        let stream = concat!(
            r#"{"event":"step_update","step_update":{"tool_info":{"output":"SECRET_TOOL_MARKER"}}}"#,
            "\n",
            r#"{"event":"result","result":{"status":"error","finished_reason":"quota","response":"SECRET_RESPONSE_MARKER","error":"SECRET_ERROR_MARKER"}}"#,
            "\n",
        );
        std::fs::write(&out, stream).unwrap();
        std::fs::write(&log, "SECRET_STDERR_MARKER\n").unwrap();

        let body = handoff_body(
            None,
            &log,
            Some(&out),
            Some("worker exited with exit status: 1"),
            None,
            FallbackKind::Antigravity,
            Some(1),
        );
        assert!(body.contains("status=error"), "{body}");
        assert!(body.contains("finished_reason=quota"), "{body}");
        assert!(body.contains("Exit status: 1."), "{body}");
        assert!(body.contains(&out.display().to_string()), "{body}");
        assert!(body.contains(&log.display().to_string()), "{body}");
        for marker in [
            "SECRET_TOOL_MARKER",
            "SECRET_RESPONSE_MARKER",
            "SECRET_ERROR_MARKER",
            "SECRET_STDERR_MARKER",
        ] {
            assert!(!body.contains(marker), "{marker} leaked into {body}");
        }

        // Same when trajectory_stdout is off and the stream is in worker.log.
        std::fs::write(&log, stream).unwrap();
        let body_log = handoff_body(
            None,
            &log,
            None,
            Some("worker exited with exit status: 1"),
            None,
            FallbackKind::Antigravity,
            Some(1),
        );
        assert!(body_log.contains("status=error"), "{body_log}");
        assert!(body_log.contains("finished_reason=quota"), "{body_log}");
        assert!(body_log.contains(&log.display().to_string()), "{body_log}");
        for marker in [
            "SECRET_TOOL_MARKER",
            "SECRET_RESPONSE_MARKER",
            "SECRET_ERROR_MARKER",
        ] {
            assert!(
                !body_log.contains(marker),
                "{marker} leaked into {body_log}"
            );
        }

        // Killed before any result event.
        std::fs::write(
            &out,
            r#"{"event":"step_update","step_update":{"tool_info":{"output":"SECRET_KILLED_MARKER"}}}"#,
        )
        .unwrap();
        let body_killed = handoff_body(
            None,
            &log,
            Some(&out),
            Some("canceled"),
            None,
            FallbackKind::Antigravity,
            None,
        );
        assert!(
            body_killed.contains("No Antigravity result event"),
            "{body_killed}"
        );
        assert!(
            !body_killed.contains("SECRET_KILLED_MARKER"),
            "{body_killed}"
        );
    }

    #[test]
    fn a_stream_result_of_a_file_with_no_result_line_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("stdout.jsonl");
        std::fs::write(&f, b"{\"type\":\"assistant\",\"text\":\"x\"}\n").unwrap();
        assert_eq!(stream_result(&f), None);
    }

    #[test]
    fn a_stream_error_is_one_cut_line_of_an_error_result_only() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("stdout.jsonl");
        let line = |v: serde_json::Value| format!("{v}\n");
        let write = |v: serde_json::Value| std::fs::write(&f, line(v)).unwrap();
        write(serde_json::json!({"type": "result", "is_error": false, "result": "ok"}));
        assert_eq!(stream_error(&f), None);
        write(serde_json::json!({"type": "result", "is_error": true, "result": " \n "}));
        assert_eq!(stream_error(&f), None);
        write(serde_json::json!({
            "type": "result",
            "subtype": "error_during_execution",
            "errors": ["first\tone", "second\r\n"],
        }));
        assert_eq!(stream_error(&f).as_deref(), Some("first one; second"));
        let long = "é".repeat(STREAM_ERROR_CHARS + 10);
        write(serde_json::json!({"type": "result", "is_error": true, "result": long}));
        let got = stream_error(&f).unwrap();
        assert_eq!(got.chars().count(), STREAM_ERROR_CHARS + 1);
        assert!(got.ends_with('…'), "{got}");
        // Only the last result line counts.
        std::fs::write(
            &f,
            line(serde_json::json!({"type": "result", "is_error": true, "result": "old"}))
                + &line(serde_json::json!({"type": "result", "result": "new"})),
        )
        .unwrap();
        assert_eq!(stream_error(&f), None);
    }

    #[test]
    fn trajectory_refuses_a_file_grown_past_its_listed_size() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("t.jsonl");
        // List a small file, then grow it well past both the listed size and
        // the cap, as a process that left the worker's process group could.
        std::fs::write(&f, b"abcde").unwrap();
        let listed = std::fs::symlink_metadata(&f).unwrap().len();
        let grown = vec![b'x'; 64];
        std::fs::write(&f, &grown).unwrap();
        assert!(grown.len() as u64 > listed);
        let files = vec![(f, listed)];
        let err = read_trajectory_files(&files, 8).unwrap_err();
        assert!(
            err.contains("over the limit"),
            "expected the size warning, got: {err}"
        );
    }

    fn test_job(id: &str, task: &str, dir: &Path) -> Job {
        Job {
            id: id.into(),
            task: task.into(),
            worker: "w".into(),
            agent: "claude".into(),
            model: None,
            billing: Billing::Local,
            state: JobState::Running,
            branch: String::new(),
            base: String::new(),
            base_commit: String::new(),
            warnings: Vec::new(),
            worktree: dir.join("wt"),
            cleaned_up: false,
            repo: dir.join("repo"),
            log: dir.join("log"),
            exit_code: None,
            error: None,
            code: None,
            handoff: None,
            attempt: None,
            phase: None,
            end: None,
            queue: None,
            deadline_ms: None,
            max_deadline_ms: None,
            last_progress_ms: None,
            last_progress: None,
            stopped_after_result: false,
            group: None,
            group_slot: None,
            role: None,
        }
    }

    fn test_dispatcher(dir: &Path) -> Arc<Dispatcher> {
        let d = Dispatcher::new(
            Config::default(),
            "http://x".into(),
            dir.to_path_buf(),
            vec![],
            None,
        );
        std::fs::create_dir_all(d.layout().locks()).unwrap();
        d
    }

    /// AB-132: a recovery writes `done` before it exits and closes the task
    /// lock. A dispatch that found the task lock held with no
    /// unfinished job refused with "already has a dispatch in progress";
    /// it now waits for the lock.
    #[tokio::test]
    async fn the_task_lock_is_waited_for_when_no_job_is_unfinished() {
        let t = tempfile::tempdir().unwrap();
        let d = test_dispatcher(t.path());
        let layout = d.layout();
        let ctl = layout.ctl("j1");
        std::fs::create_dir_all(&ctl).unwrap();
        let mut st = State::new(
            test_job("j1", "WEB-1", t.path()),
            "ready".into(),
            "w".into(),
        );
        st.recovering_from = Some(Phase::Dispatching);
        st.phase = Phase::Done;
        jobfiles::write_state(&ctl, &mut st, false).unwrap();
        // The recovery's last moment: the job is done, the task lock held.
        let held = procs::try_lock(&layout.task_lock("WEB-1"))
            .unwrap()
            .unwrap();
        let take = {
            let d = d.clone();
            tokio::spawn(async move { d.take_task_lock("WEB-1", Duration::from_secs(5)).await })
        };
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!take.is_finished(), "{:?}", take.await);
        drop(held);
        let r = tokio::time::timeout(Duration::from_secs(5), take)
            .await
            .expect("the lock was not taken once free")
            .unwrap();
        assert!(r.is_ok(), "{r:?}");
    }

    /// A held task lock with an unfinished job on the task is refused at
    /// once, naming the job; one held past the wait with no job is refused
    /// as a dispatch in progress.
    #[tokio::test]
    async fn a_held_task_lock_is_refused() {
        let t = tempfile::tempdir().unwrap();
        let d = test_dispatcher(t.path());
        let layout = d.layout();
        let _held = procs::try_lock(&layout.task_lock("WEB-1"))
            .unwrap()
            .unwrap();
        // Bounded, so a mutant that never stops waiting fails, not hangs.
        let e = tokio::time::timeout(
            Duration::from_secs(2),
            d.take_task_lock("WEB-1", Duration::from_millis(300)),
        )
        .await
        .expect("the wait did not end")
        .unwrap_err();
        assert!(
            format!("{e:#}").contains("WEB-1 already has a dispatch in progress"),
            "{e:#}"
        );
        let ctl = layout.ctl("j2");
        std::fs::create_dir_all(&ctl).unwrap();
        let mut st = State::new(
            test_job("j2", "WEB-1", t.path()),
            "ready".into(),
            "w".into(),
        );
        st.phase = Phase::Running;
        jobfiles::write_state(&ctl, &mut st, false).unwrap();
        let started = std::time::Instant::now();
        let e = d
            .take_task_lock("WEB-1", Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(
            format!("{e:#}").contains("already has a job on this machine (job j2"),
            "{e:#}"
        );
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    /// The scan is repeated on every retry: a job that appears while the
    /// lock is held (another dispatch writing its job) ends the wait at
    /// once with a refusal naming it, not after the full wait.
    #[tokio::test]
    async fn a_job_written_during_the_wait_is_refused_at_once() {
        let t = tempfile::tempdir().unwrap();
        let d = test_dispatcher(t.path());
        let layout = d.layout();
        let _held = procs::try_lock(&layout.task_lock("WEB-1"))
            .unwrap()
            .unwrap();
        let take = {
            let d = d.clone();
            tokio::spawn(async move { d.take_task_lock("WEB-1", Duration::from_secs(30)).await })
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!take.is_finished(), "{:?}", take.await);
        let ctl = layout.ctl("j3");
        std::fs::create_dir_all(&ctl).unwrap();
        let mut st = State::new(
            test_job("j3", "WEB-1", t.path()),
            "ready".into(),
            "w".into(),
        );
        st.phase = Phase::Running;
        jobfiles::write_state(&ctl, &mut st, false).unwrap();
        let written = std::time::Instant::now();
        let e = tokio::time::timeout(Duration::from_secs(35), take)
            .await
            .expect("the wait did not end")
            .unwrap()
            .unwrap_err();
        assert!(
            format!("{e:#}").contains("already has a job on this machine (job j3"),
            "{e:#}"
        );
        // Measured from the write, so scheduler delay before it does not
        // count. The full timeout is 30 s, leaving wide headroom either way.
        let took = written.elapsed();
        assert!(took < Duration::from_secs(10), "took {took:?}");
    }

    /// A handoff's repository is foreign to the project unless it is the
    /// project's `repo` in any form, or one of its `repos`; a project with
    /// no repository has nothing to differ from (AB-188).
    #[test]
    fn a_repository_is_foreign_to_a_project_only_when_it_is_none_of_its() {
        let p = ProjectRepos {
            repo: Some("https://github.com/acme/web.git".into()),
            repos: vec![],
        };
        assert_eq!(p.foreign("git@github.com:acme/web.git"), None);
        assert_eq!(p.foreign("ssh://git@github.com/acme/web"), None);
        assert_eq!(
            p.foreign("git@github.com:acme/infra.git").as_deref(),
            Some("https://github.com/acme/web.git")
        );
        let several = ProjectRepos {
            repo: Some("https://github.com/acme/web.git".into()),
            repos: vec!["acme/web".into(), "acme/Infra".into()],
        };
        assert_eq!(several.foreign("git@github.com:acme/infra.git"), None);
        assert_eq!(
            several.foreign("git@github.com:acme/other.git").as_deref(),
            Some("https://github.com/acme/web.git, acme/web, acme/Infra")
        );
        assert_eq!(ProjectRepos::default().foreign("/tmp/x.git"), None);
    }
}
