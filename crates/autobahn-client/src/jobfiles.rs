//! The files a job supervisor and its clients share (docs/design.md, "Job
//! supervisors", "Files" and subsection 1): the control directory
//! `<state_dir>/supervisors/<id>/` with `state.json`, `spec.json`, `cancel`
//! and the lock, and the per-state-directory locks in `<state_dir>/locks/`.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use autobahn_types::{CodeRef, TextSource};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::config::{PushConfig, SweepConfig, WorkerConfig};
use crate::dispatch::Job;
use crate::git::PushTarget;
use crate::procs::StartTime;

/// The newest `state.json` schema this client reads and writes.
///
/// Schema 2 (AB-52, docs/design.md "Stage 2", S11) adds the stage-2 fields
/// below. A schema-1 client refuses to recover, cancel or sweep a schema-2
/// job, so it cannot rewrite the file without them.
///
/// Schema 3 (AB-537, docs/design.md "Attempt groups", section 1) adds
/// `group` and `group_slot` and is written only for a job of an attempt
/// group: an older client then ignores group jobs, while single jobs keep
/// schema 2 ([`SINGLE_SCHEMA`]).
///
/// Schema 4 (AB-1284, docs/design.md "Tokens and authorization by role")
/// adds `role` and is written only for a job dispatched with a role: an
/// older client would act for the job with its worker's own token.
pub const SCHEMA: u32 = 4;
/// The schema of a job of an attempt group.
pub const GROUP_SCHEMA: u32 = 3;
/// The schema of a job outside an attempt group and with no role.
pub const SINGLE_SCHEMA: u32 = 2;
/// The newest `spec.json` version this client reads and writes.
pub const SPEC_VERSION: u32 = 1;

pub const STATE_FILE: &str = "state.json";
pub const SPEC_FILE: &str = "spec.json";
/// Written by `cancel_job`: the job's release says `canceled`.
pub const CANCEL_FILE: &str = "cancel";
/// Written by `dispatch` when the supervisor did not report a start in
/// time. The supervisor ends the job as for [`CANCEL_FILE`], but the
/// release says `not_started`, so a group's slot returns to `planned`.
pub const START_TIMEOUT_FILE: &str = "cancel.start-timeout";
pub const LOCK_FILE: &str = "supervisor.lock";
pub const SUPERVISOR_LOG: &str = "supervisor.log";
/// The prefix of an `extend_job` request file in [`EXTEND_DIR`].
pub const EXTEND_PREFIX: &str = "extend.";
/// The directory in the control directory that holds `extend_job` request
/// files (AB-2518). A sandboxed worker may write beneath it, which on Linux
/// cannot be granted for some names in the control directory alone.
pub const EXTEND_DIR: &str = "extend";

macro_rules! string_enum {
    ($(#[$m:meta])* $name:ident { $($var:ident => $s:literal),* $(,)? }) => {
        $(#[$m])*
        #[derive(Debug, Clone, PartialEq, Eq)]
        pub enum $name {
            $($var,)*
            /// A value written by a newer client.
            Unknown(String),
        }

        impl $name {
            pub fn as_str(&self) -> &str {
                match self {
                    $($name::$var => $s,)*
                    $name::Unknown(s) => s,
                }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
                s.serialize_str(self.as_str())
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
                let s = String::deserialize(d)?;
                Ok(match s.as_str() {
                    $($s => $name::$var,)*
                    _ => $name::Unknown(s),
                })
            }
        }
    };
}

string_enum!(
    /// Where a job is (subsection 1).
    Phase {
        Dispatching => "dispatching",
        Queued => "queued",
        Starting => "starting",
        Running => "running",
        Finishing => "finishing",
        Stopping => "stopping",
        Uploading => "uploading",
        Recovering => "recovering",
        Done => "done",
    }
);

string_enum!(
    /// Why a job ended. `unknown` is only a `finish_input.worker_end`:
    /// recovery did not see the worker's exit status (S7).
    End {
        Succeeded => "succeeded",
        Failed => "failed",
        TimedOut => "timed_out",
        Canceled => "canceled",
        StartFailed => "start_failed",
        Terminated => "terminated",
        SupervisorLost => "supervisor_lost",
        WorkerUnknown => "unknown",
    }
);

/// Who owns a job now.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Owner {
    /// `dispatch`, `supervisor` or `recovery`.
    pub kind: String,
    pub pid: i32,
    pub start: Option<StartTime>,
}

/// The process the supervisor spawned (the gate, then the worker).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerProc {
    pub pid: i32,
    pub start: StartTime,
    #[serde(default)]
    pub exec_ok: bool,
    /// When the gate was spawned, in ms of the monotonic clock
    /// ([`mono_ms`]); absent in a file written by a stage-1 supervisor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawned_mono_ms: Option<u64>,
}

/// What the attempt and `end` need beyond `spec.json` and `job`, recorded
/// from the `finishing` write on.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FinishInput {
    /// `succeeded`, `failed`, `timed_out` or `canceled`.
    pub worker_end: Option<End>,
    pub exit_code: Option<i32>,
    pub duration_ms: Option<u64>,
    pub error: Option<String>,
    pub body: Option<String>,
    #[serde(default)]
    pub handoff_is_workers: bool,
    /// Written by recovery, which did not see the worker's exit status
    /// (S7): the job's result stays `supervisor_lost`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub recovered: bool,
    /// Recovery's decision from the handoff file, when `recovered` is true:
    /// whether `finish` runs as for a worker that succeeded (S7, S9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub succeeded: Option<bool>,
}

/// Why a job lost its task's lease (S3): the first event after the job's
/// claim that is not allowed, or a reason.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseLost {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl LeaseLost {
    pub fn describe(&self) -> String {
        match (&self.event_id, &self.reason) {
            (Some(id), _) => format!(
                "event {id} ({} by {}) follows the job's claim",
                self.kind.as_deref().unwrap_or("?"),
                self.actor.as_deref().unwrap_or("the server")
            ),
            (None, Some(r)) => r.clone(),
            (None, None) => "the lease was lost".into(),
        }
    }
}

/// The stop path's push of the worker's output.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SideBranch {
    pub remote_branch: String,
    pub commit: Option<String>,
    pub pushed: bool,
}

/// `state.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct State {
    pub schema: u32,
    #[serde(default)]
    pub client_version: String,
    pub phase: Phase,
    #[serde(default)]
    pub end: Option<End>,
    #[serde(default)]
    pub prior_state: String,
    #[serde(default)]
    pub worker_actor: String,
    #[serde(default)]
    pub queue_ticket: Option<u64>,
    /// While queued: why the host gate (AB-4231) holds the job, naming the
    /// gate and the reading when the gate last changed. `None` when it does
    /// not hold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_hold: Option<String>,
    #[serde(default)]
    pub slot: Option<u32>,
    #[serde(default)]
    pub released: bool,
    #[serde(default)]
    pub finish_returned: bool,
    #[serde(default)]
    pub push_check: Option<String>,
    #[serde(default)]
    pub handoff_written: bool,
    #[serde(default)]
    pub recovering_from: Option<Phase>,
    #[serde(default)]
    pub stopped_by: Option<String>,
    /// Who sent the signal in `stopped_by` (`si_pid`, `si_uid`, command line).
    #[serde(default)]
    pub stopped_by_sender: Option<crate::procs::SignalSender>,
    #[serde(default)]
    pub kill_reason: Option<String>,
    /// The warning of an owner that stopped because the server refused its
    /// token (HTTP 401), without the error: which token was refused and
    /// where in client.toml it is corrected. Set by the last owner that
    /// stopped with the job left to the next recovery, and cleared when a
    /// recovery starts, so a recovery that dies or stops for another reason
    /// leaves none. The `supervisor_gone` notice adds it (AB-4042).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_refused: Option<String>,
    #[serde(default)]
    pub owner: Option<Owner>,
    #[serde(default)]
    pub worker: Option<WorkerProc>,
    #[serde(default)]
    pub push_target: Option<PushTarget>,
    #[serde(default)]
    pub finish_input: Option<FinishInput>,
    #[serde(default)]
    pub side_branch: Option<SideBranch>,
    #[serde(default)]
    pub updated_at_ms: u64,
    /// Whether the supervisor made its third `finishing` write, which adds
    /// the shared-repository-state notes to `job.warnings`. Recovery says
    /// that no comparison was made when it is false.
    #[serde(default)]
    pub shared_compared: bool,
    /// Whether the supervisor or a recovery has made the job-end call to the
    /// inference gateway (`crate::gateway`), whatever its answer, so a later
    /// recovery does not make it again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub gateway_ended: bool,
    /// When the supervisor stops the worker, in ms since the epoch: the
    /// last progress plus the idle timeout, or a later `extend_job`
    /// deadline, but no later than `max_deadline_ms` (docs/design.md,
    /// "Worker deadlines"). Written once the worker has started, and again
    /// whenever it moves by more than 5 s: on progress, on `extend_job`,
    /// and by time the machine spends suspended (the timer's clock stops
    /// then). `notices` reports a job still running well past it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_ms: Option<u64>,
    /// The hard cap: the worker's start plus `max_minutes`, in ms since
    /// the epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_deadline_ms: Option<u64>,
    /// When the supervisor last saw the worker make progress, in ms since
    /// the epoch, to within its check interval (10 s).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_progress_ms: Option<u64>,
    /// What that progress was: `started`, `output`, `commit`, `handoff` or
    /// `tool_call`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_progress: Option<String>,
    /// When the job reached `done`, in ms since the epoch. The retention
    /// rules in `gc` count from it; for a job without it (written by an
    /// older client) they count from `updated_at_ms`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at_ms: Option<u64>,
    /// The worker's own error text that the supervisor added to the end of
    /// `job.error` as `": <text>"` (AB-4295): the error text of a failed
    /// worker's last result event. It is data from the worker, so nothing
    /// decides on it; the credit guard reads `job.error` without it. Absent
    /// in records written before AB-4295, whose error has no such text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_error_text: Option<String>,
    /// Who dispatched the job. Written once by `dispatch` and never changed,
    /// so a recovery keeps it. Absent in records written before AB-123.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatcher: Option<DispatcherId>,
    /// The Claude Code profiles whose clients returned this job's done state
    /// to their callers through `wait_job`, `job_status` or `cancel_job` (AB-99), each as
    /// [`profile_dir`] names it. `notices` does not report the job's end to a
    /// profile listed here. Written by the reading client while it holds the
    /// job's `supervisor.lock`; a record from an older client has none and is
    /// reported to its dispatcher's profile.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub reported_profiles: BTreeSet<String>,
    /// A stage-1 supervisor owned the job at some point: written by the
    /// stage-2 finder or recovery that upgrades a schema-1 file (S11).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stage1_owned: bool,
    /// The phase the first dead owner left (S5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lost_phase: Option<Phase>,
    /// Set once the job's lease is lost (S3); never cleared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_lost: Option<LeaseLost>,
    /// `deadline_ms` in ms of the monotonic clock ([`mono_ms`]) (S6).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_mono_ms: Option<u64>,
    /// `max_deadline_ms` in ms of the monotonic clock (S6).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_deadline_mono_ms: Option<u64>,
    /// When the first recovery's watch of the worker began, in ms of the
    /// monotonic clock. A later recovery adds no idle period (S6).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch_started_mono_ms: Option<u64>,
    /// The attempt group the job belongs to, and the group slot it fills
    /// (docs/design.md, "Attempt groups"). `slot` above is the job's
    /// `max_jobs` slot. Both are written by `dispatch` before the claim and
    /// never changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_slot: Option<i64>,
    /// The head commit of the remote's default branch when a group job
    /// started. Absent outside a group, and when the remote did not answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_branch_commit: Option<String>,
    /// The factory role the job was dispatched with (schema 4). Whoever acts
    /// for the job then uses its own tokens ([`crate::roles::JobAuth`]),
    /// never the worker's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    pub job: Job,
}

/// The client that dispatched a job (AB-123). `notices` reports a job only
/// to a session of the same profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatcherId {
    /// The dispatching client's Claude Code profile: its `CLAUDE_CONFIG_DIR`
    /// canonicalised, or `~/.claude` when that is unset. See [`profile_dir`].
    pub profile: String,
    /// The client config file the dispatcher read, if it read one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_config: Option<PathBuf>,
    /// The dispatching Claude Code session (`CLAUDE_CODE_SESSION_ID` in the
    /// MCP server's environment; the same id a hook gets as `session_id`,
    /// tests/fixtures/claude-hook-env.txt). `notices` tells this session
    /// first and the rest of the profile after `notices::FALLBACK_DELAY`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// The dispatching Claude Code process's `CLAUDE_CODE_MESSAGING_SOCKET`.
    /// A hook and the MCP server of one Claude Code process have the same
    /// value, and it does not change on `/clear`, which changes the hook's
    /// `session_id` but not the MCP server's `CLAUDE_CODE_SESSION_ID`.
    /// `notices` counts a session with the same socket as the dispatcher.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket: Option<String>,
}

/// The profile directory for a `CLAUDE_CONFIG_DIR` value (`None` or empty:
/// unset) and `HOME`, as the string recorded in [`DispatcherId::profile`] and
/// compared by `notices`. Canonicalised when the directory exists, so a
/// symlink and its target are one profile; otherwise the path as given,
/// with a trailing `/` removed.
pub fn profile_dir(config_dir: Option<&str>, home: Option<&str>) -> Option<String> {
    let dir = match config_dir.filter(|d| !d.is_empty()) {
        Some(d) => PathBuf::from(d),
        None => PathBuf::from(home.filter(|h| !h.is_empty())?).join(".claude"),
    };
    let dir = strip_trailing_separators(dir);
    let dir = std::fs::canonicalize(&dir).unwrap_or(dir);
    Some(dir.display().to_string())
}

/// `p` without trailing `/`, so `/x/prof/` and `/x/prof` compare equal when
/// the directory does not exist. A path of only separators stays `/`.
fn strip_trailing_separators(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    let t = s.trim_end_matches(std::path::MAIN_SEPARATOR);
    if t.len() == s.len() {
        p
    } else if t.is_empty() {
        PathBuf::from(std::path::MAIN_SEPARATOR_STR)
    } else {
        PathBuf::from(t)
    }
}

impl State {
    pub fn new(job: Job, prior_state: String, worker_actor: String) -> Self {
        Self {
            schema: SINGLE_SCHEMA,
            client_version: env!("CARGO_PKG_VERSION").to_string(),
            phase: Phase::Dispatching,
            end: None,
            prior_state,
            worker_actor,
            queue_ticket: None,
            host_hold: None,
            slot: None,
            released: false,
            finish_returned: false,
            push_check: None,
            handoff_written: false,
            recovering_from: None,
            stopped_by: None,
            stopped_by_sender: None,
            kill_reason: None,
            token_refused: None,
            owner: None,
            worker: None,
            push_target: None,
            finish_input: None,
            side_branch: None,
            updated_at_ms: 0,
            shared_compared: false,
            gateway_ended: false,
            deadline_ms: None,
            max_deadline_ms: None,
            last_progress_ms: None,
            last_progress: None,
            ended_at_ms: None,
            worker_error_text: None,
            dispatcher: None,
            reported_profiles: BTreeSet::new(),
            stage1_owned: false,
            lost_phase: None,
            lease_lost: None,
            deadline_mono_ms: None,
            max_deadline_mono_ms: None,
            watch_started_mono_ms: None,
            group: None,
            group_slot: None,
            default_branch_commit: None,
            role: None,
            job,
        }
    }

    /// Mark the job as filling `slot` of `group`, which needs schema 3.
    pub fn set_group(&mut self, group: &str, slot: i64) {
        self.schema = GROUP_SCHEMA;
        self.group = Some(group.to_string());
        self.group_slot = Some(slot);
    }

    /// Mark the job as dispatched with `role`, which needs schema 4.
    pub fn set_role(&mut self, role: &str) {
        self.schema = SCHEMA;
        self.role = Some(role.to_string());
    }

    /// The group and slot the job fills.
    pub fn group_job(&self) -> Option<(String, i64)> {
        Some((self.group.clone()?, self.group_slot?))
    }

    /// Upgrade a schema-1 state to schema 2: a stage-1 owner had the job
    /// (S11). Later schemas are left alone. Returns whether it changed
    /// anything; the caller writes it.
    pub fn upgrade_schema(&mut self) -> bool {
        if self.schema >= SINGLE_SCHEMA {
            return false;
        }
        self.schema = SINGLE_SCHEMA;
        self.stage1_owned = true;
        true
    }

    /// The `Job` as `job_status` returns it, with the top-level fields it
    /// copies.
    pub fn job_view(&self) -> Job {
        let mut j = self.job.clone();
        j.phase = Some(self.phase.to_string());
        j.end = self.end.as_ref().map(|e| e.to_string());
        if self.phase == Phase::Running {
            j.deadline_ms = self.deadline_ms;
            j.max_deadline_ms = self.max_deadline_ms;
        }
        j.last_progress_ms = self.last_progress_ms;
        j.last_progress = self.last_progress.clone();
        j.group = self.group.clone();
        j.group_slot = self.group_slot;
        j.role = self.role.clone();
        if self.schema > SCHEMA {
            j.warnings.push(format!(
                "state.json has schema {}, newer than this client's {SCHEMA} (written by client \
                 {}); shown as read, not recovered or canceled by this client",
                self.schema, self.client_version
            ));
        }
        j
    }
}

/// The job spec without secrets (subsection 1, "The spec").
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Spec {
    pub spec_version: u32,
    pub id: String,
    pub task: String,
    pub worker: String,
    pub worker_actor: String,
    pub worker_config: WorkerConfig,
    /// The hard cap on the worker's run time (`max_minutes`), in ms.
    pub timeout_ms: u64,
    /// How long the worker may show no progress before it is stopped
    /// (`idle_timeout_minutes`), in ms. `None` turns the idle stop off; a
    /// spec written before AB-65 has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_timeout_ms: Option<u64>,
    /// How long a `claude-stream-json` worker may stay alive after its
    /// final `result` event (`result_grace_seconds`), in ms. `None` turns
    /// the rule off; a spec written before AB-110 has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_grace_ms: Option<u64>,
    pub server: String,
    pub machine: Option<String>,
    pub prompt: String,
    pub prompt_sources: Vec<TextSource>,
    pub prompt_template: String,
    pub prompt_template_version: String,
    pub program: String,
    pub args: Vec<String>,
    pub stdin_prompt: bool,
    pub repo_root: PathBuf,
    pub job_dir: PathBuf,
    pub worktree: PathBuf,
    /// What the worktree is checked out from (a commit, or `HEAD`).
    pub base_rev: String,
    /// The description `Job::base` carries.
    pub base: String,
    pub branch: String,
    pub remote: String,
    pub remote_branch: String,
    pub base_code: Option<CodeRef>,
    pub warnings: Vec<String>,
    pub prior_state: String,
    pub retry_delays_ms: Vec<u64>,
    /// `[gc] build_dirs` when the job was dispatched: removed from the
    /// worktree when the job ends, if git ignores them. `None` (a spec
    /// from before AB-120) uses the default list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_dirs: Option<Vec<String>>,
    /// Commit and push nothing the worker leaves, at its end or when it is
    /// stopped. Set by `maintain` for a sweep's triage job (AB-147); a
    /// spec without it pushes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_push: bool,
    /// client.toml's `[push]` when the job was dispatched: what the push
    /// target may have at spawn (`dispatch::check_push_config`). A spec from
    /// before AB-191 allows nothing.
    #[serde(default, skip_serializing_if = "is_default_push")]
    pub push: PushConfig,
    /// client.toml's `[sweep]` when the job was dispatched. A spec from
    /// before AB-80 gets the default.
    #[serde(default, skip_serializing_if = "is_default_sweep")]
    pub sweep: SweepConfig,
    /// The URL `remote` must fetch from when the job spawns: the handoff's
    /// `code.repo`, else the repository URL recorded on the task's project
    /// (AB-192). `None` (a task with neither, a `no_push` job, or a spec
    /// from before AB-192) is not checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_url: Option<String>,
    /// The MCP server names whose tool results the sibling search counts
    /// as `server` (client.toml's `autobahn_mcp_servers`, the worker's
    /// override first). A spec from before AB-537 gets the default.
    #[serde(default = "crate::config::default_mcp_servers")]
    pub autobahn_mcp_servers: Vec<String>,
    /// Shared memories selected for the prompt (`docs/memory.md` Section 6).
    /// Empty when `[memory] enabled = false`, when the worker did not pass
    /// the MCP check, or on a spec written before AB-1086.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delivered_memories: Vec<autobahn_types::memory::DeliveredMemory>,
    /// Stage 2 measurement arm (`always_on`, `treatment`, `control`), or
    /// `None` when memory delivery was off or the worker was ineligible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_arm: Option<autobahn_types::memory::MemoryArm>,
    /// Outcome of fetching `/api/memories/context` (`ok`, `trimmed`,
    /// `unsupported`, `error`), or `None` when no fetch was made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_fetch_status: Option<autobahn_types::memory::MemoryFetchStatus>,
    /// `[gateway]`'s url and token file, for a `gateway = true` worker: the
    /// job's end sends the gateway's job-end call (`crate::gateway`). `None`
    /// for any other worker and on a spec from before AB-2347, which sends
    /// nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway: Option<crate::gateway::GatewayJob>,
    /// The worker's sandbox (AB-87; docs/design.md, "Worker isolation"),
    /// when `[isolation]` applied to the job. `None` on a job without one
    /// and on a spec from before AB-87.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<crate::sandbox::SandboxSpec>,
    /// The subscription whose monthly API credit the worker's key spends
    /// (its `api_credit`, AB-3041), which the worker config in this spec
    /// never carries: the job's end writes its cost and credit error to
    /// that credit's ledger. `None` for any other worker and on a spec
    /// from before AB-3041.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_credit: Option<String>,
    /// The `[host]` table at dispatch (AB-4231): the admission gates the
    /// queue stage holds this job against, and the job scope's memory
    /// bounds. The default (nothing gated, no bounds) on a spec from
    /// before it, and left out of the file then, so a client from before
    /// this field can still read the spec.
    #[serde(default, skip_serializing_if = "is_default_host")]
    pub host: crate::config::HostConfig,
    /// `[leads] tmux` at dispatch: the tmux the host gate asks for the
    /// live lead sessions (AB-4231). `None`: `tmux` on `PATH`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leads_tmux: Option<PathBuf>,
}

impl Spec {
    /// The tmux binary the host gate counts lead sessions with.
    pub fn leads_tmux(&self) -> PathBuf {
        self.leads_tmux
            .clone()
            .unwrap_or_else(|| PathBuf::from("tmux"))
    }
}

fn is_default_push(p: &PushConfig) -> bool {
    *p == PushConfig::default()
}

fn is_default_host(h: &crate::config::HostConfig) -> bool {
    *h == crate::config::HostConfig::default()
}

fn is_default_sweep(s: &SweepConfig) -> bool {
    *s == SweepConfig::default()
}

impl Spec {
    /// The spec recovery works from when `dispatch` died in `dispatching`,
    /// before it wrote `spec.json`: what step 5 put in `state.json`, and the
    /// finder's server. Recovery from `dispatching` uses only the task, the
    /// worker's actor, `prior_state`, the server and the job directory.
    pub fn from_dispatching_state(st: &State, id: &str, server: &str, job_dir: PathBuf) -> Self {
        let j = &st.job;
        Spec {
            spec_version: SPEC_VERSION,
            id: id.to_string(),
            task: j.task.clone(),
            worker: j.worker.clone(),
            worker_actor: st.worker_actor.clone(),
            worker_config: WorkerConfig {
                agent: j.agent.clone(),
                model: j.model.clone(),
                billing: j.billing,
                subscription: None,
                api_credit: None,
                headless: true,
                command: Vec::new(),
                token: None,
                token_env: None,
                env: Vec::new(),
                set_env: Default::default(),
                set_env_from_file: Default::default(),
                max_minutes: None,
                idle_timeout_minutes: None,
                result_grace_seconds: None,
                max_jobs: None,
                gateway: false,
                needs_lease: false,
                notes: None,
                trajectory_format: None,
                trajectory_stdout: false,
                attribution: None,
                model_name: None,
                autobahn_mcp_servers: None,
            },
            timeout_ms: 0,
            idle_timeout_ms: None,
            result_grace_ms: None,
            server: server.to_string(),
            machine: None,
            prompt: String::new(),
            prompt_sources: Vec::new(),
            prompt_template: String::new(),
            prompt_template_version: String::new(),
            program: String::new(),
            args: Vec::new(),
            stdin_prompt: false,
            repo_root: j.repo.clone(),
            job_dir,
            worktree: j.worktree.clone(),
            base_rev: String::new(),
            base: String::new(),
            branch: String::new(),
            remote: String::new(),
            remote_branch: String::new(),
            base_code: None,
            warnings: Vec::new(),
            prior_state: st.prior_state.clone(),
            retry_delays_ms: Vec::new(),
            build_dirs: None,
            no_push: false,
            push: PushConfig::default(),
            sweep: SweepConfig::default(),
            remote_url: None,
            autobahn_mcp_servers: crate::config::default_mcp_servers(),
            delivered_memories: Vec::new(),
            memory_arm: None,
            memory_fetch_status: None,
            gateway: None,
            api_credit: None,
            sandbox: None,
            host: crate::config::HostConfig::default(),
            leads_tmux: None,
        }
    }

    pub fn retry_delays(&self) -> Vec<Duration> {
        self.retry_delays_ms
            .iter()
            .map(|ms| Duration::from_millis(*ms))
            .collect()
    }
}

/// The paths of one state directory.
#[derive(Debug, Clone)]
pub struct Layout {
    pub state_dir: PathBuf,
}

impl Layout {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            state_dir: state_dir.to_path_buf(),
        }
    }

    pub fn supervisors(&self) -> PathBuf {
        self.state_dir.join("supervisors")
    }

    pub fn ctl(&self, id: &str) -> PathBuf {
        self.supervisors().join(id)
    }

    pub fn ctl_tmp(&self, id: &str) -> PathBuf {
        self.supervisors().join(format!(".{id}.tmp"))
    }

    pub fn ctl_rm(&self, id: &str) -> PathBuf {
        self.supervisors().join(format!(".{id}.rm"))
    }

    pub fn job_dir(&self, id: &str) -> PathBuf {
        self.state_dir.join("jobs").join(id)
    }

    pub fn groups(&self) -> PathBuf {
        self.state_dir.join("groups")
    }

    /// The group file of an attempt group this state directory dispatches.
    pub fn group_file(&self, group: &str) -> PathBuf {
        self.groups().join(format!("{group}.json"))
    }

    /// Held for each update of the group file. Never held with the task
    /// lock or during a server call.
    pub fn group_lock(&self, group: &str) -> PathBuf {
        self.groups().join(format!("{group}.lock"))
    }

    pub fn locks(&self) -> PathBuf {
        self.state_dir.join("locks")
    }

    pub fn task_lock(&self, task: &str) -> PathBuf {
        self.locks()
            .join(format!("task-{}.lock", hex(&task.to_ascii_uppercase())))
    }

    pub fn slot_lock(&self, worker: &str, n: u32) -> PathBuf {
        self.locks()
            .join(format!("worker-{}-{n}.lock", hex(worker)))
    }

    pub fn queue_seq(&self, worker: &str) -> PathBuf {
        self.locks().join(format!("queue-{}.seq", hex(worker)))
    }

    /// Held by a queued job while it checks the host gate and leaves the
    /// queue (AB-4231), one per state directory across every worker, so two
    /// queued jobs cannot pass one free admission together.
    pub fn host_lock(&self) -> PathBuf {
        self.locks().join("host.lock")
    }

    /// The ids of every control directory, skipping names that start with a
    /// dot. Empty when `supervisors/` does not exist.
    pub fn job_ids(&self) -> Vec<String> {
        let Ok(rd) = std::fs::read_dir(self.supervisors()) else {
            return Vec::new();
        };
        let mut ids: Vec<String> = rd
            .flatten()
            .filter_map(|e| e.file_name().to_str().map(String::from))
            .filter(|n| !n.starts_with('.'))
            .collect();
        ids.sort();
        ids
    }

    /// Rename a control directory to its `.rm` name, then remove it.
    pub fn remove_ctl(&self, id: &str) {
        let rm = self.ctl_rm(id);
        if std::fs::rename(self.ctl(id), &rm).is_ok() {
            let _ = std::fs::remove_dir_all(&rm);
        }
    }
}

/// A name as lowercase hex of its bytes.
pub fn hex(s: &str) -> String {
    s.bytes().map(|b| format!("{b:02x}")).collect()
}

/// The system's monotonic clock in ms: `CLOCK_UPTIME_RAW` on macOS,
/// `CLOCK_MONOTONIC` on Linux. Neither advances while the machine is
/// suspended, and both count from boot, so two processes on one boot can
/// compare readings (S6). Tokio's `Instant` reads the same clock.
pub fn mono_ms() -> u64 {
    #[cfg(target_os = "macos")]
    let clock = libc::CLOCK_UPTIME_RAW;
    #[cfg(not(target_os = "macos"))]
    let clock = libc::CLOCK_MONOTONIC;
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes one timespec.
    unsafe {
        libc::clock_gettime(clock, &mut ts);
    }
    (ts.tv_sec as u64) * 1000 + (ts.tv_nsec as u64) / 1_000_000
}

/// Milliseconds since the epoch.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Write `state` to `state.json` in `ctl`: to a temporary file, `fsync`,
/// rename over the old one; with `sync_dir`, `fsync` the directory too.
pub fn write_state(ctl: &Path, state: &mut State, sync_dir: bool) -> Result<()> {
    state.updated_at_ms = now_ms();
    let bytes = serde_json::to_vec_pretty(state)?;
    let tmp = ctl.join(format!("{STATE_FILE}.{}.tmp", std::process::id()));
    let result = (|| -> Result<()> {
        let mut f = File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, ctl.join(STATE_FILE))?;
        if sync_dir {
            File::open(ctl)?.sync_all()?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Read `state.json` in `ctl`. A file that does not parse is an error
/// starting "state unreadable".
pub fn read_state(ctl: &Path) -> Result<State> {
    let p = ctl.join(STATE_FILE);
    let b = std::fs::read(&p).with_context(|| format!("reading {}", p.display()))?;
    serde_json::from_slice(&b)
        .map_err(|e| anyhow::anyhow!("state unreadable: {}: {e}", p.display()))
}

/// Record that a client of `profile` returned this job's done state to its
/// caller through `wait_job`, `job_status` or `cancel_job` (AB-99), so `notices` does not
/// report the failure to that profile again. Adds `profile` to
/// [`State::reported_profiles`] when the record is `done` with an end other
/// than `succeeded` and does not list it.
///
/// Only the holder of `supervisor.lock` writes `state.json`
/// (docs/design.md, "Job supervisors"); after `done` the lock is free, so
/// this takes it and writes while it holds it. It waits up to 5 s for the
/// lock (the supervisor may still hold it while it makes its last writes)
/// and gives up if the lock stays held: the job is then reported by
/// `notices`, as if it had not been read.
pub async fn mark_reported(ctl: &Path, profile: &str) {
    let unmarked = |st: &State| {
        st.phase == Phase::Done
            && st.end.as_ref().is_some_and(|e| *e != End::Succeeded)
            && !st.reported_profiles.contains(profile)
    };
    // Checked without the lock first, so reading a job that needs no mark
    // never waits.
    if !read_state(ctl).is_ok_and(|st| unmarked(&st)) {
        return;
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match crate::procs::try_lock(&ctl.join(LOCK_FILE)) {
            Ok(Some(_lock)) => {
                // Read again: another client may have written since.
                if let Ok(mut st) = read_state(ctl)
                    && unmarked(&st)
                {
                    st.reported_profiles.insert(profile.to_string());
                    // `write_state` moves `updated_at_ms`, which `notices`
                    // takes as the end time of a record without one.
                    if st.ended_at_ms.is_none() {
                        st.ended_at_ms = Some(st.updated_at_ms);
                    }
                    if let Err(e) = write_state(ctl, &mut st, false) {
                        tracing::debug!("marking {} reported: {e:#}", ctl.display());
                    }
                }
                return;
            }
            Ok(None) if std::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Ok(None) | Err(_) => return,
        }
    }
}

pub fn write_spec(ctl: &Path, spec: &Spec) -> Result<()> {
    let p = ctl.join(SPEC_FILE);
    let tmp = ctl.join(format!("{SPEC_FILE}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec_pretty(spec)?)?;
    std::fs::rename(&tmp, &p)?;
    Ok(())
}

pub fn read_spec(ctl: &Path) -> Result<Spec> {
    let p = ctl.join(SPEC_FILE);
    let b = std::fs::read(&p).with_context(|| format!("reading {}", p.display()))?;
    let v: serde_json::Value =
        serde_json::from_slice(&b).with_context(|| format!("{} does not parse", p.display()))?;
    let version = v["spec_version"].as_u64().unwrap_or(0) as u32;
    if version > SPEC_VERSION {
        anyhow::bail!(
            "restart the client: its spec version {version} is newer than this binary's \
             {SPEC_VERSION}"
        );
    }
    serde_json::from_value(v).with_context(|| format!("{} does not parse", p.display()))
}

/// An `extend_job` request: keep the worker running until at least
/// `until_ms` (ms since the epoch), within its `max_minutes` cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtendRequest {
    pub until_ms: u64,
}

/// Leave an `extend_job` request in `ctl` for the supervisor, which reads
/// it within a second, records the new deadline in `state.json`, then
/// removes it. Each request is a file of its own, so
/// two requests never overwrite each other. Returns its path.
pub fn request_extend(ctl: &Path, req: ExtendRequest) -> Result<PathBuf> {
    let name = format!(
        "{EXTEND_PREFIX}{}-{}-{}",
        now_ms(),
        std::process::id(),
        crate::procs::random_hex()
    );
    let dir = ctl.join(EXTEND_DIR);
    // Dispatch makes it for a sandboxed job, whose worker could not.
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let tmp = dir.join(format!(".{name}.tmp"));
    let p = dir.join(name);
    std::fs::write(&tmp, serde_json::to_vec(&req)?)
        .with_context(|| format!("creating {}", tmp.display()))?;
    if let Err(e) = std::fs::rename(&tmp, &p) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("creating {}", p.display()));
    }
    Ok(p)
}

/// The most an `extend_job` request file is read of. A request is a few
/// dozen bytes of JSON.
pub const MAX_EXTEND_BYTES: u64 = 64 * 1024;

/// Every `extend_job` request file in `ctl`'s [`EXTEND_DIR`], and in `ctl`
/// itself where a client from before AB-2518 wrote them, and what each
/// asks for; `None` for a file that does not parse, or is not a regular
/// file. A sandboxed worker may create these files (AB-87), so each is
/// opened without following a symlink or blocking on a FIFO, and read up
/// to [`MAX_EXTEND_BYTES`]. The caller removes each file once it has
/// recorded the result.
pub fn read_extend_requests(ctl: &Path) -> Vec<(PathBuf, Option<ExtendRequest>)> {
    let mut out = Vec::new();
    for dir in [ctl.join(EXTEND_DIR), ctl.to_path_buf()] {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        out.extend(
            entries
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with(EXTEND_PREFIX))
                .map(|e| {
                    let p = e.path();
                    let r = crate::dispatch::read_regular_limited(&p, MAX_EXTEND_BYTES + 1)
                        .filter(|b| b.len() as u64 <= MAX_EXTEND_BYTES)
                        .and_then(|b| serde_json::from_slice::<ExtendRequest>(&b).ok());
                    (p, r)
                }),
        );
    }
    out
}

/// Remove `state.json.*.tmp` files in `ctl` older than ten minutes.
pub fn clean_stale_state_tmp(ctl: &Path) {
    let Ok(entries) = std::fs::read_dir(ctl) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if !(name.starts_with("state.json.") && name.ends_with(".tmp")) {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A FIFO, a symlink or an oversized file at an `extend.*` name does
    /// not block or get followed; each reads as `None` (AB-87, a sandboxed
    /// worker can create these names).
    #[test]
    fn extend_requests_skip_fifos_symlinks_and_large_files() {
        let d = tmpdir();
        let ok = request_extend(&d, ExtendRequest { until_ms: 7 }).unwrap();
        // AB-2518: requests go in `extend/`; the names below are where an
        // older client wrote them, which is still read.
        assert_eq!(ok.parent(), Some(d.join(EXTEND_DIR).as_path()));
        let fifo = d.join("extend.fifo");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: a valid C string.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let target = d.join("target.json");
        std::fs::write(&target, "{\"until_ms\":9}").unwrap();
        std::os::unix::fs::symlink(&target, d.join("extend.link")).unwrap();
        let big = format!(
            "{{\"until_ms\":1{}}}",
            " ".repeat(MAX_EXTEND_BYTES as usize)
        );
        std::fs::write(d.join("extend.big"), big).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let dd = d.clone();
        std::thread::spawn(move || tx.send(read_extend_requests(&dd)).unwrap());
        let got = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("reading the requests blocked");
        assert_eq!(got.len(), 4, "{got:?}");
        for (p, r) in got {
            match p == ok {
                true => assert_eq!(r, Some(ExtendRequest { until_ms: 7 })),
                false => assert_eq!(r, None, "{}", p.display()),
            }
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    const V1_EXTRA: &str = include_str!("../tests/fixtures/state-v1-extra.json");
    const V5: &str = include_str!("../tests/fixtures/state-v5.json");

    fn tmpdir() -> PathBuf {
        // A per-process counter makes the name unique among this process's
        // tests. A timestamp did not: SystemTime on macOS has microsecond
        // resolution, so two tests that started together got the same name.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!("ab-profile-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::canonicalize(&d).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn profile_dir_resolves_a_symlink_to_its_target() {
        let t = tmpdir();
        let real = t.join("real");
        std::fs::create_dir(&real).unwrap();
        let link = t.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let got = profile_dir(Some(link.to_str().unwrap()), Some("/h")).unwrap();
        assert_eq!(got, real.display().to_string());
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn profile_dir_unset_equals_home_dot_claude() {
        let t = tmpdir();
        std::fs::create_dir(t.join(".claude")).unwrap();
        let home = t.to_str().unwrap();
        let unset = profile_dir(None, Some(home)).unwrap();
        let explicit = profile_dir(Some(t.join(".claude").to_str().unwrap()), None).unwrap();
        assert_eq!(unset, explicit);
        assert_eq!(unset, t.join(".claude").display().to_string());
        // The fallback also applies when the directory does not exist.
        assert_eq!(
            profile_dir(None, Some("/no/such/home")).unwrap(),
            "/no/such/home/.claude"
        );
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn profile_dir_empty_config_dir_is_unset() {
        assert_eq!(
            profile_dir(Some(""), Some("/no/such/home")),
            profile_dir(None, Some("/no/such/home"))
        );
        assert_eq!(profile_dir(Some(""), None), None);
        assert_eq!(profile_dir(None, None), None);
    }

    #[test]
    fn profile_dir_ignores_a_trailing_slash() {
        assert_eq!(
            profile_dir(Some("/no/such/prof/"), None),
            profile_dir(Some("/no/such/prof"), None)
        );
        assert_eq!(
            profile_dir(Some("/no/such/prof//"), None).unwrap(),
            "/no/such/prof"
        );
        let t = tmpdir();
        let with = format!("{}/", t.display());
        assert_eq!(
            profile_dir(Some(&with), None),
            profile_dir(Some(t.to_str().unwrap()), None)
        );
        std::fs::remove_dir_all(&t).unwrap();
    }

    /// Row 35: a schema-1 file with an extra field and an unknown phase
    /// parses; a schema-5 file parses and is shown with a warning.
    #[test]
    fn state_files_from_other_versions_parse() {
        let s: State = serde_json::from_str(V1_EXTRA).unwrap();
        assert_eq!(s.phase, Phase::Unknown("hibernating".into()));
        assert_eq!(s.phase.as_str(), "hibernating");
        let s: State = serde_json::from_str(V5).unwrap();
        assert_eq!(s.schema, 5);
        let j = s.job_view();
        assert!(
            j.warnings.iter().any(|w| w.contains("schema 5")),
            "{:?}",
            j.warnings
        );
    }

    /// `upgrade_schema` marks only a schema-1 job as once owned by a
    /// stage-1 supervisor, which changes how its lease is classified.
    #[test]
    fn upgrade_schema_changes_only_schema_1() {
        let mut s: State = serde_json::from_str(V1_EXTRA).unwrap();
        assert_eq!(s.schema, 1);
        assert!(s.upgrade_schema());
        assert_eq!((s.schema, s.stage1_owned), (2, true));
        for schema in [2, 3, 4] {
            s.schema = schema;
            s.stage1_owned = false;
            assert!(!s.upgrade_schema());
            assert_eq!((s.schema, s.stage1_owned), (schema, false));
        }
    }
}
