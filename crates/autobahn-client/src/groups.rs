//! Attempt groups on the client (docs/design.md, "Attempt groups"): the
//! group file, the dispatch of a group's slots, the resume pass that starts
//! the next one, and waiting for, showing and canceling a group.
//!
//! A group runs one job at a time, each under the task's ordinary lease.
//! What its jobs share (the base commit, the repository URL, the rendered
//! prompt) is in `<state_dir>/groups/<id>.json`, so any client of the state
//! directory can dispatch the next slot. Each update of that file is made
//! under `<state_dir>/groups/<id>.lock`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use autobahn_types::memory::{DeliveredMemory, MemoryArm, MemoryFetchStatus, MemorySurface};
use autobahn_types::{Handoff, TextSource};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::dispatch::{
    Dispatcher, GroupJob, Job, JobOptions, MAX_ARG_PROMPT, PENDING_ATTEMPT_FILE,
    REJECTED_ATTEMPT_FILE, Refusal, prompt_sources_of, prompt_template_name,
    prompt_template_version_of, render_command, render_prompt, render_prompt_with_memories,
};
use crate::git::Repo;
use crate::jobfiles::{self, DispatcherId, Layout, Phase, State};
use crate::procs;
use crate::supervisor::PENDING_RELEASE_FILE;
use crate::tracker::{Tracker, is_answered, is_not_found};

/// The server's limit on a group's slots (`MAX_GROUP_SLOTS`).
pub const MAX_SLOTS: usize = 32;
/// Errors kept in a group file, newest last.
const MAX_ERRORS: usize = 20;
/// How long an update waits for the group lock. A holder only reads and
/// writes the group file.
const LOCK_WAIT: Duration = Duration::from_secs(10);
/// How often `wait` asks the server for the group while it polls the local
/// jobs.
const WAIT_SERVER_EVERY: Duration = Duration::from_secs(5);

/// What a group's prompt carries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum HandoffChoice {
    /// The task's latest handoff.
    #[default]
    Latest,
    /// No handoff.
    None,
}

/// The arguments of the `dispatch` that made a group. A repeat with equal
/// ones goes on with the same group.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupArgs {
    pub workers: Vec<String>,
    #[serde(default)]
    pub samples: Option<u32>,
    #[serde(default)]
    pub base: Option<String>,
    #[serde(default)]
    pub handoff: HandoffChoice,
    #[serde(default)]
    pub repo_url: Option<String>,
}

impl GroupArgs {
    /// One worker per slot: each listed worker `samples` times.
    fn slots(&self) -> Result<Vec<String>> {
        if self.workers.iter().any(|w| w.trim().is_empty()) {
            bail!("workers has an empty name");
        }
        let n = match self.samples {
            Some(0) => bail!("samples must be at least 1"),
            Some(n) => n as usize,
            None => 1,
        };
        if self.workers.is_empty() {
            bail!("workers is empty; name at least two, or one with samples");
        }
        if self.workers.len() == 1 && n == 1 {
            bail!(
                "workers with one entry needs samples of 2 or more; for one job, use worker: {:?}",
                self.workers[0]
            );
        }
        let total = self.workers.len().saturating_mul(n);
        if total > MAX_SLOTS {
            bail!("{total} jobs is over the limit of {MAX_SLOTS} per group");
        }
        Ok(self
            .workers
            .iter()
            .flat_map(|w| std::iter::repeat_n(w.clone(), n))
            .collect())
    }
}

/// An `add_group_jobs` call that may have reached the server, kept in the
/// group file so that a repeat sends the same `request` and adds no slot
/// twice. Cleared on a refusal, and once the next slot's dispatch has an
/// outcome (AB-4059).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingAdd {
    pub request: String,
    pub workers: Vec<String>,
    #[serde(default)]
    pub replaces: Option<String>,
}

/// An error a dispatch of one of the group's slots returned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GroupError {
    /// When, in ms since the epoch.
    pub at_ms: u64,
    pub slot: Option<i64>,
    /// The job, when the dispatch had made one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<String>,
    pub error: String,
}

/// `<state_dir>/groups/<id>.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroupFile {
    pub id: String,
    /// The server URL the group was made on. A client configured for another
    /// server skips or refuses it.
    #[serde(default)]
    pub server: String,
    /// The task's reference when the group was made.
    pub task: String,
    /// The local repository the jobs' worktrees are made from.
    pub repo_path: PathBuf,
    /// The URL every job's remote must fetch from. The remote's name is not
    /// stored: an earlier job's worker can point it elsewhere.
    pub repo: String,
    pub base_commit: String,
    /// The handoff the prompt carries.
    #[serde(default)]
    pub handoff_id: Option<String>,
    pub prompt_sha256: String,
    pub task_text_sha256: String,
    pub args: GroupArgs,
    /// One worker per slot, as sent to `create_group`.
    pub workers: Vec<String>,
    pub prompt: String,
    pub prompt_template: String,
    pub prompt_template_version: String,
    pub prompt_sources: Vec<TextSource>,
    /// Shared memories snapshotted when the group was made, reused by every
    /// slot so all slots share `prompt_sha256` and attempt metadata.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delivered_memories: Vec<DeliveredMemory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_arm: Option<MemoryArm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_fetch_status: Option<MemoryFetchStatus>,
    /// The client that made the group. The resume pass of any client with
    /// the same profile and config file dispatches its next slots.
    #[serde(default)]
    pub dispatcher: Option<DispatcherId>,
    #[serde(default)]
    pub created_at_ms: u64,
    /// Why the resume pass no longer dispatches this group; cleared by the
    /// lead's next dispatch of the group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped: Option<GroupError>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<GroupError>,
    /// An `add_group_jobs` call whose slots may have been added, and for
    /// which this client has recorded no outcome of the next slot's
    /// dispatch. A `dispatch(task, group)` or the resume pass may have run
    /// that slot since: they do not clear it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_add: Option<PendingAdd>,
    /// The warning that the handoff's commit, the group's base, is on no
    /// branch of its repository (AB-4705), shown by `group_view` and on
    /// each of its jobs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unpushed: Option<String>,
    /// Fields a newer client wrote, kept across an update by this one.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl GroupFile {
    fn push_error(&mut self, e: GroupError) {
        self.errors.push(e);
        let over = self.errors.len().saturating_sub(MAX_ERRORS);
        self.errors.drain(..over);
    }
}

fn hex_sha256(b: impl AsRef<[u8]>) -> String {
    Sha256::digest(b)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The sha256 of a task's title, body and acceptance criteria, each
/// preceded by its length.
pub fn task_text_sha256(task: &Value) -> String {
    let mut h = Sha256::new();
    for k in ["title", "body", "acceptance"] {
        let v = task[k].as_str().unwrap_or_default();
        h.update((v.len() as u64).to_le_bytes());
        h.update(v.as_bytes());
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// The local and remote branch of a group job.
pub fn job_branch(task: &str, group: &str, job: &str) -> String {
    format!("task/{}-{group}-{job}", task.to_ascii_lowercase())
}

// ---------------------------------------------------------------------------
// The group file.

/// Take the group's lock, waiting up to [`LOCK_WAIT`].
async fn lock(layout: &Layout, id: &str) -> Result<std::fs::File> {
    let path = layout.group_lock(id);
    let started = std::time::Instant::now();
    loop {
        if let Some(f) =
            procs::try_lock(&path).with_context(|| format!("locking {}", path.display()))?
        {
            return Ok(f);
        }
        if started.elapsed() >= LOCK_WAIT {
            bail!("{} is held by another client", path.display());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

pub fn read(layout: &Layout, id: &str) -> Result<Option<GroupFile>> {
    let p = layout.group_file(id);
    let b = match std::fs::read(&p) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", p.display())),
    };
    serde_json::from_slice(&b)
        .map(Some)
        .with_context(|| format!("{} does not parse", p.display()))
}

fn write(layout: &Layout, g: &GroupFile) -> Result<()> {
    let p = layout.group_file(&g.id);
    let tmp = layout
        .groups()
        .join(format!(".{}.{}.tmp", g.id, std::process::id()));
    let r = (|| -> Result<()> {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&serde_json::to_vec_pretty(g)?)?;
        f.sync_all()?;
        std::fs::rename(&tmp, &p)?;
        Ok(())
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r.with_context(|| format!("writing {}", p.display()))
}

/// Contents of `<state_dir>/groups/<id>.lock`, so [`sweep`] can tell
/// which task and server the lock belongs to once the group file is gone.
#[derive(Debug, Serialize, Deserialize)]
struct LockInfo {
    task: String,
    server: String,
}

fn same_server(recorded: &str, current: &str) -> bool {
    let recorded = recorded.trim();
    !recorded.is_empty() && recorded.trim_end_matches('/') == current.trim_end_matches('/')
}

fn wrong_server_error(group: &str, recorded: &str, current: &str) -> String {
    let recorded = recorded.trim();
    if recorded.is_empty() {
        format!("group {group}'s file records no server, but this client uses {current}")
    } else {
        format!("group {group} was created for server {recorded}, but this client uses {current}")
    }
}

/// Write a new group's file. Its lock file names the task and server, so
/// [`sweep`] can tell whose it is once the group file is gone.
async fn create(layout: &Layout, g: &GroupFile) -> Result<()> {
    std::fs::create_dir_all(layout.groups())
        .with_context(|| format!("creating {}", layout.groups().display()))?;
    let held = lock(layout, &g.id).await?;
    {
        use std::io::Write;
        let info = LockInfo {
            task: g.task.clone(),
            server: g.server.clone(),
        };
        (&held).write_all(&serde_json::to_vec(&info)?)?;
        held.sync_all()?;
    }
    write(layout, g)
}

/// Read the group file, change it and write it, under the group's lock.
/// `None`, with nothing written, when the file is gone: a removed group
/// file is never made again.
pub async fn update(
    layout: &Layout,
    id: &str,
    f: impl FnOnce(&mut GroupFile),
) -> Result<Option<GroupFile>> {
    if !layout.group_file(id).exists() {
        return Ok(None);
    }
    let _held = lock(layout, id).await?;
    let Some(mut g) = read(layout, id)? else {
        return Ok(None);
    };
    f(&mut g);
    write(layout, &g)?;
    Ok(Some(g))
}

/// Remove the group file, under the group's lock. The lock file stays, so
/// every client locks the same file, until [`sweep`] finds the task closed.
pub async fn remove(layout: &Layout, id: &str) -> Result<()> {
    let p = layout.group_file(id);
    if !p.exists() {
        return Ok(());
    }
    let _held = lock(layout, id).await?;
    match std::fs::remove_file(&p) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("removing {}", p.display()))
        }
        _ => Ok(()),
    }
}

/// The ids of the files in `groups/` that end in `ext`.
fn ids_with(layout: &Layout, ext: &str) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(layout.groups()) else {
        return Vec::new();
    };
    let mut ids: Vec<String> = rd
        .flatten()
        .filter_map(|e| e.file_name().to_str().map(String::from))
        .filter_map(|n| n.strip_suffix(ext).map(String::from))
        .filter(|id| autobahn_types::is_group_id(id))
        .collect();
    ids.sort();
    ids
}

/// Every group file that parses; one that does not is logged.
pub fn files(layout: &Layout) -> Vec<GroupFile> {
    ids_with(layout, ".json")
        .iter()
        .filter_map(|id| match read(layout, id) {
            Ok(g) => g,
            Err(e) => {
                tracing::warn!("{e:#}");
                None
            }
        })
        .collect()
}

/// The ids and states of this state directory's jobs in `group`, oldest
/// slot first.
pub fn local_jobs(layout: &Layout, group: &str) -> Vec<(String, State)> {
    let mut out: Vec<(String, State)> = layout
        .job_ids()
        .into_iter()
        .filter_map(|id| {
            let st = jobfiles::read_state(&layout.ctl(&id)).ok()?;
            (st.group.as_deref() == Some(group)).then_some((id, st))
        })
        .collect();
    out.sort_by_key(|(id, st)| (st.group_slot, job_time(id)));
    out
}

/// The time in a job id.
fn job_time(id: &str) -> u64 {
    id.split('-')
        .next()
        .and_then(|h| u64::from_str_radix(h, 16).ok())
        .unwrap_or(0)
}

/// Whether the job is over: `done`, and no release or attempt kept for a
/// later try.
fn job_settled(layout: &Layout, id: &str, st: &State) -> bool {
    let ctl = layout.ctl(id);
    st.phase == Phase::Done
        && !ctl.join(PENDING_RELEASE_FILE).exists()
        && !ctl.join(PENDING_ATTEMPT_FILE).exists()
}

/// Why a `done` job is not yet settled: a kept release, a pending attempt
/// upload, or both. `None` when the job is not `done` or is settled.
fn unsettled_reason(layout: &Layout, id: &str, st: &State) -> Option<String> {
    if st.phase != Phase::Done {
        return None;
    }
    let ctl = layout.ctl(id);
    let release = ctl.join(PENDING_RELEASE_FILE).exists();
    let attempt = ctl.join(PENDING_ATTEMPT_FILE).exists();
    match (release, attempt) {
        (true, true) => Some(format!(
            "job {id} is done, but its release ({PENDING_RELEASE_FILE}) and attempt upload \
             ({PENDING_ATTEMPT_FILE}) are still pending"
        )),
        (true, false) => Some(format!(
            "job {id} is done, but its release ({PENDING_RELEASE_FILE}) is still pending"
        )),
        (false, true) => Some(format!(
            "job {id} is done, but its attempt upload ({PENDING_ATTEMPT_FILE}) is still pending"
        )),
        (false, false) => None,
    }
}

// ---------------------------------------------------------------------------
// The server's view.

#[derive(Debug, Clone, Deserialize)]
struct Slot {
    slot: i64,
    worker: String,
    state: String,
    job_id: Option<String>,
    #[serde(default)]
    start_failures: i64,
}

#[derive(Debug, Clone, Deserialize)]
struct ServerGroup {
    id: String,
    task: String,
    state: String,
    repo: String,
    base_commit: String,
    #[serde(default)]
    selected: bool,
    slots: Vec<Slot>,
}

impl ServerGroup {
    fn planned(&self) -> impl Iterator<Item = &Slot> {
        self.slots.iter().filter(|s| s.state == "planned")
    }

    /// The lowest planned slot.
    fn next(&self) -> Option<&Slot> {
        self.planned().min_by_key(|s| s.slot)
    }

    /// Nothing of the group is left for a client to dispatch, now or after
    /// `add_group_jobs`.
    fn over(&self) -> bool {
        self.state == "abandoned" || self.selected
    }
}

/// The group on the server; `None` when the server does not know it.
async fn fetch(tracker: &Tracker, id: &str) -> Result<Option<ServerGroup>> {
    match tracker
        .call::<Value>("get_group", json!({ "group": id }))
        .await
    {
        Ok(v) => Ok(Some(
            serde_json::from_value(v["group"].clone()).context("unexpected get_group result")?,
        )),
        Err(e) if is_not_found(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The task's state and whether it has a lease.
async fn task_now(tracker: &Tracker, task: &str) -> Result<Value> {
    let v: Value = tracker
        .call("get_task", json!({ "task": task, "detail": "full" }))
        .await?;
    Ok(v["task"].clone())
}

fn closed(task: &Value) -> bool {
    task["state"]
        .as_str()
        .is_some_and(autobahn_types::task_state_closed)
}

// ---------------------------------------------------------------------------
// What the tools return.

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct GroupBase {
    pub repo: String,
    pub commit: String,
}

/// One job of a group.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct GroupJobView {
    pub id: String,
    pub slot: i64,
    pub worker: String,
    pub branch: String,
    /// As in `job_status`; `absent` when this state directory has no such
    /// job.
    pub phase: String,
    /// The slot's state on the server: `claimed`, `ended`, `canceled` or
    /// `replaced`.
    pub slot_state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end: Option<String>,
    /// The attempt id, for `review_attempt`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// A slot no job has filled.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct PlannedSlot {
    pub slot: i64,
    pub worker: String,
    /// How many dispatches of the slot ended before their worker ran. The
    /// resume pass leaves a slot with any to the lead.
    pub start_failures: i64,
}

/// An attempt group: what `dispatch` with `workers` or `group` returns, and
/// `wait_job`, `job_status` and `cancel_job` for a group id.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct GroupView {
    pub group: String,
    pub task: String,
    /// `open`, `finished`, `abandoning` or `abandoned`; `unknown` when the
    /// server does not know the group or did not answer.
    pub state: String,
    pub base: GroupBase,
    pub jobs: Vec<GroupJobView>,
    pub planned: Vec<PlannedSlot>,
    /// Why no client dispatches the next slot until the lead acts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub needs_lead: Option<String>,
    /// The newest error a dispatch of one of its slots returned.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<GroupError>,
    /// From `wait_job`: why it returned.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub returned: Option<String>,
    pub warnings: Vec<String>,
}

/// What the tools that take a job id or a group id return.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum JobOrGroup {
    Job(Box<Job>),
    Group(Box<GroupView>),
}

impl JsonSchema for JobOrGroup {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "JobOrGroup".into()
    }

    // MCP wants an object as a tool's output schema, so the root says so
    // beside the two alternatives.
    fn json_schema(g: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let (job, group) = (g.subschema_for::<Job>(), g.subschema_for::<GroupView>());
        schemars::json_schema!({ "type": "object", "anyOf": [job, group] })
    }
}

/// The claimed slots that no client will move: the task has no lease, and
/// the slot's job is over or has no control directory here. `settled` are
/// the jobs that were over before the server was read, so a job that ends
/// between the two reads is not taken for one.
fn stalled<'a>(
    layout: &Layout,
    g: &'a ServerGroup,
    task: &Value,
    settled: &[String],
) -> Option<&'a Slot> {
    if !task["lease_holder"].is_null() {
        return None;
    }
    g.slots.iter().find(|s| {
        s.state == "claimed"
            && s.job_id
                .as_ref()
                .is_some_and(|j| settled.contains(j) || !layout.ctl(j).exists())
    })
}

fn stall_text(s: &Slot) -> String {
    format!(
        "slot {} ({}) is claimed by job {}, which is over or has no record in this state \
         directory, and the task has no lease ({} start failures); no client will move it. \
         Replace the job or abandon the group with cancel_job",
        s.slot,
        s.worker,
        s.job_id.as_deref().unwrap_or("?"),
        s.start_failures,
    )
}

// ---------------------------------------------------------------------------
// Dispatch, wait, show, cancel.

impl Dispatcher {
    /// `dispatch(task, workers, ...)`: make a group and dispatch its first
    /// slot, or go on with the group an interrupted call with the same
    /// arguments made. `lead` is a tracker with the client's own token,
    /// which the group calls are made with.
    pub async fn dispatch_group(
        self: &Arc<Self>,
        lead: &Tracker,
        task: &str,
        repo_dir: &Path,
        args: GroupArgs,
    ) -> Result<GroupView> {
        let slots = args.slots()?;
        let mut warnings = self.refresh();
        let layout = self.layout();
        let latest: Value = lead
            .call("get_task", json!({ "task": task, "detail": "full" }))
            .await?;
        let task_json = latest["task"].clone();
        let task = task_json["ref"].as_str().unwrap_or(task).to_string();
        let handoff: Option<Handoff> =
            serde_json::from_value(latest["latest_handoff"].clone()).unwrap_or_default();
        let cfg = self.current();
        let server = self.server_of(&cfg);
        // An interrupted call's group.
        for f in files(&layout) {
            if !same_server(&f.server, &server) || !f.task.eq_ignore_ascii_case(&task) {
                continue;
            }
            let state = match fetch(lead, &f.id).await? {
                Some(g) if g.over() => {
                    remove(&layout, &f.id).await?;
                    continue;
                }
                Some(g) if g.state == "open" => "open",
                Some(_) => continue,
                None => "not known to the server",
            };
            if f.args != args {
                bail!(
                    "{task} has attempt group {} ({state}), made by a dispatch with other \
                     arguments: {}. Repeat the dispatch with those, or abandon the group with \
                     cancel_job {} (its file is {})",
                    f.id,
                    serde_json::to_string(&f.args)?,
                    f.id,
                    layout.group_file(&f.id).display(),
                );
            }
            // The stored hashes, so that a task edited since does not make
            // the repeat differ. The file is kept whatever the answer: the
            // server may hold the group, and the file has the only copy of
            // its prompt.
            self.create_on_server(lead, &f).await.with_context(|| {
                format!("repeating create_group for {} (its file is kept)", f.id)
            })?;
            // The repeat clears the resume pass's stop in `start_slot`,
            // after its scope check and not here (AB-3772, the shape of
            // AB-3659): a scope-refused repeat leaves a genuine stop
            // marker in place.
            return self.dispatch_next(lead, &f.id, warnings, true, None).await;
        }
        // 1. What refuses a single dispatch, for every worker, before
        // anything is written.
        for w in unique(&slots) {
            self.check_group_worker(&cfg, &server, &w).await?;
        }
        if !lead.has_tool("create_group").await? {
            bail!(
                "the autobahn server at {server} has no create_group; upgrade it before \
                 dispatching attempt groups"
            );
        }
        for (id, _) in self.unfinished_on_task(&task) {
            self.settle_interrupted_dispatch(&id).await?;
        }
        if let Some((id, phase)) = self.unfinished_on_resolved_task(&task, lead).await.first() {
            bail!("{task} already has a job on this machine (job {id}, phase {phase})");
        }
        // A group runs with no role, so a task a role job parked is refused
        // here, before the group is made, as its slots would be (AB-4670).
        crate::dispatch::refuse_without_parked_role(lead, &task, &task_json).await?;
        // 2. The repository, the base, the handoff and the prompt.
        let repo = Repo::open(repo_dir).await?;
        let project = match &args.repo_url {
            Some(_) => None,
            None => {
                let key = task_json["project"].as_str().unwrap_or_default();
                Some(crate::project_repos(lead, key).await?)
            }
        };
        let project_repo = match &args.repo_url {
            Some(u) => Some(u.clone()),
            None => project.as_ref().and_then(|p| p.repo.clone()),
        };
        let chosen = self
            .choose_base(
                &repo,
                &task,
                handoff.as_ref(),
                project_repo.as_deref(),
                args.repo_url.is_some(),
                project.as_ref(),
            )
            .await?;
        let Some(url) = chosen.remote_url.clone() else {
            bail!(
                "{task} has no handoff and its project records no repository, and a group needs \
                 a repository URL: set the project's repository or pass repo_url"
            );
        };
        warnings.extend(chosen.warnings.iter().cloned());
        let full = async |rev: &str| -> Result<String> {
            repo.git(&[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{rev}^{{commit}}"),
            ])
            .await
        };
        // A handoff commit that is not in the checkout does not resolve. A
        // group that would start from it is refused first, with the reason;
        // one with its own `base` does not need it, so it is just not that
        // base (AB-4705).
        if args.base.is_none()
            && let Some(r) = &chosen.unpushed_refusal
        {
            bail!("{r}");
        }
        let default_base = match full(&chosen.rev).await {
            Ok(c) => c,
            Err(_) if args.base.is_some() && chosen.unpushed_refusal.is_some() => {
                chosen.rev.clone()
            }
            Err(e) => return Err(e),
        };
        let base = match &args.base {
            None => default_base.clone(),
            Some(b) => {
                if !autobahn_types::valid_commit_sha(b) {
                    bail!("base {b:?} is not a commit id");
                }
                repo.fetch_containing(&chosen.remote, None, b).await?;
                full(b).await?
            }
        };
        if args.handoff == HandoffChoice::Latest && chosen.code.is_some() && base != default_base {
            bail!(
                "base {base} differs from the commit of {task}'s latest handoff ({default_base}), \
                 and the prompt would carry that handoff; pass handoff: \"none\""
            );
        }
        // Only a group that starts from the handoff's commit pushes its
        // history; one whose `base` is another commit does not (AB-4705).
        let from_handoff = base == default_base;
        if from_handoff && let Some(r) = &chosen.unpushed_refusal {
            bail!("{r}");
        }
        let carried = match args.handoff {
            HandoffChoice::Latest => handoff.as_ref(),
            HandoffChoice::None => None,
        };
        let base_sources = prompt_sources_of(&task_json, carried);
        let unique_workers = unique(&slots);
        let any_argv = unique_workers.iter().any(|w| {
            cfg.check_dispatch(w)
                .is_ok_and(|wc| wc.command.iter().any(|a| a.contains("{prompt}")))
        });
        let (prompt, prompt_sources, delivered_memories, memory_arm, memory_fetch_status) =
            if !cfg.memory.enabled {
                (
                    render_prompt(&task, &task_json, carried),
                    base_sources,
                    Vec::new(),
                    None,
                    None,
                )
            } else {
                // Every slot of a group shares one prompt_sha256; deliver
                // memories only when every worker in the group passes
                // Section 4's MCP configuration check.
                let mut ineligible = Vec::new();
                let mut any_no_mcp = false;
                let mut first_token = None;
                for w in &unique_workers {
                    let wc = cfg.check_dispatch(w)?;
                    let tok = wc.resolve_token(w, &self.parent_env)?;
                    if first_token.is_none() {
                        first_token = Some(tok.clone());
                    }
                    match crate::memory::check_worker_mcp_isolation(wc, &server, &tok) {
                        Ok(mode) => {
                            if mode == crate::memory::WorkerMcpMode::NoMcp {
                                any_no_mcp = true;
                            }
                        }
                        Err(reason) => ineligible.push(format!("{w}: {reason}")),
                    }
                }
                if !ineligible.is_empty() {
                    warnings.push(format!(
                        "shared memories not delivered to group (every slot shares one prompt): {}",
                        ineligible.join("; ")
                    ));
                    (
                        render_prompt(&task, &task_json, carried),
                        base_sources,
                        Vec::new(),
                        None,
                        None,
                    )
                } else {
                    let worker_tracker =
                        Tracker::new(&server, first_token.as_deref().unwrap_or_default());
                    match crate::memory::fetch_context(
                        &worker_tracker,
                        MemorySurface::Dispatch,
                        &task,
                        Some(&url),
                    )
                    .await
                    {
                        crate::memory::FetchOutcome::Ok(ctx) => {
                            let prep = crate::memory::prepare_dispatch_memories(
                                &ctx,
                                &base_sources,
                                any_argv,
                                any_no_mcp,
                                |pm| render_prompt_with_memories(&task, &task_json, carried, pm),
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
                                render_prompt(&task, &task_json, carried),
                                base_sources,
                                Vec::new(),
                                Some(MemoryArm::AlwaysOn),
                                Some(MemoryFetchStatus::Unsupported),
                            )
                        }
                        crate::memory::FetchOutcome::Error(wmsg) => {
                            warnings.push(wmsg);
                            (
                                render_prompt(&task, &task_json, carried),
                                base_sources,
                                Vec::new(),
                                Some(MemoryArm::AlwaysOn),
                                Some(MemoryFetchStatus::Error),
                            )
                        }
                    }
                }
            };
        for w in &unique_workers {
            let wc = cfg.check_dispatch(w)?;
            let (_, _, stdin) = render_command(wc, &prompt, Path::new(""));
            if !stdin && prompt.len() > MAX_ARG_PROMPT {
                bail!(
                    "the prompt is {} bytes, too long for a command-line argument; configure \
                     worker {w} to read it from stdin (leave {{prompt}} out of its command)",
                    prompt.len()
                );
            }
        }
        let template = prompt_template_name(&task_json);
        // 3.
        let id = format!("g{}", crate::dispatch::new_job_id());
        let longest = job_branch(&task, &id, &crate::dispatch::new_job_id());
        if longest.len() > crate::shared_state::MAX_JOB_BRANCH_LEN {
            bail!(
                "a job's branch name would be {} bytes ({longest}), over the limit of {}",
                longest.len(),
                crate::shared_state::MAX_JOB_BRANCH_LEN
            );
        }
        // Kept in the group file, so that `group_view` (and so this result)
        // and each of its jobs show it.
        let unpushed = chosen.unpushed.as_ref().filter(|_| from_handoff).map(|u| {
            format!(
                "{u}. If so, abandon the group with cancel_job {id}, then {}, and make a new \
                 group",
                crate::dispatch::handoff_fix(&task)
            )
        });
        if let Some(f) = &chosen.foreign {
            // The server refuses the claim while the group is open, so the
            // correction comes after it is abandoned (AB-188).
            warnings.push(format!(
                "{f}. If the handoff names the wrong repository, abandon the group with \
                 cancel_job {id}, then {}, and make a new group",
                crate::dispatch::handoff_fix(&task)
            ));
        }
        let file = GroupFile {
            id: id.clone(),
            server: server.clone(),
            task: task.clone(),
            repo_path: repo.root.clone(),
            repo: url,
            base_commit: base,
            handoff_id: carried.map(|h| h.id.clone()),
            prompt_sha256: hex_sha256(&prompt),
            task_text_sha256: task_text_sha256(&task_json),
            args,
            workers: slots,
            prompt_template: template.to_string(),
            prompt_template_version: prompt_template_version_of(template),
            prompt_sources,
            delivered_memories,
            memory_arm,
            memory_fetch_status,
            prompt,
            dispatcher: self.dispatcher_id(),
            created_at_ms: jobfiles::now_ms(),
            stopped: None,
            errors: Vec::new(),
            pending_add: None,
            unpushed,
            extra: Map::new(),
        };
        create(&layout, &file).await?;
        crate::faults::pause("group_after_file").await?;
        // 4.
        if let Err(e) = self.create_on_server(lead, &file).await {
            if is_answered(&e) {
                // Refused: nothing else was written.
                remove(&layout, &id).await?;
                let _ = std::fs::remove_file(layout.group_lock(&id));
                return Err(e);
            }
            return Err(e.context(format!(
                "create_group for {id} got no response, so the server may have the group; \
                 repeat the dispatch with the same arguments (its file is {})",
                layout.group_file(&id).display()
            )));
        }
        crate::faults::pause("group_after_create").await?;
        // 5.
        self.dispatch_next(lead, &id, warnings, false, None).await
    }

    async fn create_on_server(&self, lead: &Tracker, f: &GroupFile) -> Result<()> {
        let _: Value = lead
            .call(
                "create_group",
                json!({
                    "task": f.task,
                    "group": f.id,
                    "repo": f.repo,
                    "base_commit": f.base_commit,
                    "handoff_id": f.handoff_id,
                    "prompt_sha256": f.prompt_sha256,
                    "task_text_sha256": f.task_text_sha256,
                    "workers": f.workers,
                }),
            )
            .await?;
        Ok(())
    }

    /// The checks of a single dispatch that need no task: the config's
    /// policy, the environment, the token, the gateway and `whoami`.
    async fn check_group_worker(
        &self,
        cfg: &crate::config::Config,
        server: &str,
        worker: &str,
    ) -> Result<()> {
        let w = cfg.check_dispatch(worker)?;
        // AB-3126: a group an unattended lead could not run every slot of
        // is refused whole, before it is made.
        if let crate::dispatch::scope::Scope::Refuse(m) =
            crate::dispatch::scope::check(cfg, &self.parent_env, worker, w)
        {
            bail!(m);
        }
        self.require_env(worker)?;
        let token = w.resolve_token(worker, &self.parent_env)?;
        if w.gateway {
            cfg.gateway.resolve(worker)?;
        }
        let who: Value = Tracker::new(server, &token)
            .call("whoami", json!({}))
            .await
            .with_context(|| format!("worker {worker}"))?;
        crate::memory::check_worker_can_accept(worker, &who)?;
        Ok(())
    }

    /// `dispatch(task, group)`: clear the resume pass's stop and dispatch
    /// the group's lowest planned slot.
    pub async fn dispatch_slot(
        self: &Arc<Self>,
        lead: &Tracker,
        task: &str,
        group: &str,
    ) -> Result<GroupView> {
        let warnings = self.refresh();
        let layout = self.layout();
        let Some(f) = read(&layout, group)? else {
            bail!(
                "no group {group} in this state directory ({}); a group's jobs are dispatched \
                 by the clients of the state directory it was made in",
                layout.groups().display()
            );
        };
        let server = self.server();
        if !same_server(&f.server, &server) {
            bail!("{}", wrong_server_error(group, &f.server, &server));
        }
        if !f.task.eq_ignore_ascii_case(task) {
            let now = task_now(lead, task).await?;
            let of = task_now(lead, &f.task).await?;
            if now["ref"] != of["ref"] {
                bail!("group {group} is on {}, not {task}", f.task);
            }
        }
        if fetch(lead, group).await?.is_none() {
            // `create_group` never reached the server.
            self.create_on_server(lead, &f).await.with_context(|| {
                format!("repeating create_group for {group} (its file is kept)")
            })?;
        }
        // The stop is cleared by `start_slot`, once the slot's scope check
        // passes (AB-3659): a refused dispatch leaves it in place.
        self.dispatch_next(lead, group, warnings, true, None).await
    }

    /// `dispatch(task, group, workers, replaces?)`: add one planned slot
    /// per worker to the group, or re-run the job `replaces` as a new slot
    /// that replaces it, then dispatch the group's lowest planned slot. The
    /// server refuses it while the task has a lease, once the group has a
    /// selection, and for a replaced job that is still running.
    ///
    /// The call's `request` id is written to the group file first and kept
    /// until the next slot's dispatch has an outcome, so a repeat after an
    /// interruption sends the same id and adds no slot twice. A call with
    /// other arguments is refused until the pending one is repeated. A call
    /// that reuses a pending id says so in its warnings, as the client
    /// cannot tell a repeat from a deliberate identical add.
    pub async fn add_slots(
        self: &Arc<Self>,
        lead: &Tracker,
        task: &str,
        group: &str,
        workers: Vec<String>,
        replaces: Option<String>,
    ) -> Result<GroupView> {
        let replaces = replaces
            .map(|r| r.trim().to_string())
            .filter(|r| !r.is_empty());
        if workers.is_empty() || workers.iter().any(|w| w.trim().is_empty()) {
            bail!("workers must name at least one worker, none of them empty");
        }
        if replaces.is_some() && workers.len() != 1 {
            bail!("replaces re-runs one job: pass exactly one worker");
        }
        if let Some(r) = &replaces
            && !autobahn_types::is_job_id(r)
        {
            bail!("replaces {r:?} is not a job id");
        }
        let mut warnings = self.refresh();
        let layout = self.layout();
        let Some(f) = read(&layout, group)? else {
            bail!(
                "no group {group} in this state directory ({}); a group's slots are added by \
                 the clients of the state directory it was made in",
                layout.groups().display()
            );
        };
        let server = self.server();
        if !same_server(&f.server, &server) {
            bail!("{}", wrong_server_error(group, &f.server, &server));
        }
        if !f.task.eq_ignore_ascii_case(task) {
            let now = task_now(lead, task).await?;
            let of = task_now(lead, &f.task).await?;
            if now["ref"] != of["ref"] {
                bail!("group {group} is on {}, not {task}", f.task);
            }
        }
        let cfg = self.current();
        let mut unique_workers = unique(&workers);
        unique_workers.sort();
        for w in &unique_workers {
            self.check_group_worker(&cfg, &server, w).await?;
            let wc = cfg.check_dispatch(w)?;
            if !f.delivered_memories.is_empty() {
                let tok = wc.resolve_token(w, &self.parent_env)?;
                if let Err(reason) = crate::memory::check_worker_mcp_isolation(wc, &server, &tok) {
                    bail!(
                        "cannot add worker {w} to group {group}: the group's prompt carries \
                         shared memories, and {reason}"
                    );
                }
            }
            let (_, _, stdin) = render_command(wc, &f.prompt, Path::new(""));
            if !stdin && f.prompt.len() > MAX_ARG_PROMPT {
                bail!(
                    "the group's prompt is {} bytes, too long for a command-line argument; \
                     configure worker {w} to read it from stdin (leave {{prompt}} out of its \
                     command)",
                    f.prompt.len()
                );
            }
        }
        if !lead.has_tool("add_group_jobs").await? {
            bail!(
                "the autobahn server at {server} has no add_group_jobs; upgrade it before \
                 adding slots to an attempt group"
            );
        }
        // The slots before the add: a repeated request whose slots are all
        // among them had added them before this call (AB-4397).
        let before: Option<Vec<i64>> = match fetch(lead, group).await? {
            Some(g) => Some(g.slots.iter().map(|s| s.slot).collect()),
            None => {
                // `create_group` never reached the server.
                self.create_on_server(lead, &f).await.with_context(|| {
                    format!("repeating create_group for {group} (its file is kept)")
                })?;
                None
            }
        };
        let want = (workers.clone(), replaces.clone());
        let request = format!("r{}", crate::dispatch::new_job_id());
        let mut clash: Option<PendingAdd> = None;
        let mut reused = false;
        let held = update(&layout, group, |g| match &g.pending_add {
            Some(p) if (p.workers.clone(), p.replaces.clone()) != want => clash = Some(p.clone()),
            Some(_) => reused = true,
            None => {
                g.pending_add = Some(PendingAdd {
                    request: request.clone(),
                    workers: want.0.clone(),
                    replaces: want.1.clone(),
                })
            }
        })
        .await?
        .with_context(|| format!("the group file of {group} is gone"))?;
        if let Some(p) = clash {
            bail!(
                "an earlier add_group_jobs of group {group} is pending (workers {:?}, \
                 replaces {:?}, request {}): it may have added its slots, and this client \
                 recorded no outcome of its next slot's dispatch (a dispatch of the group or \
                 the resume pass may have run that slot since); repeat it with those \
                 arguments first, which adds no slot twice",
                p.workers,
                p.replaces,
                p.request
            );
        }
        let pending = held
            .pending_add
            .context("pending add_group_jobs not recorded")?;
        crate::faults::pause("group_before_add_slots").await?;
        let r: Result<Value> = lead
            .call(
                "add_group_jobs",
                json!({
                    "group": group,
                    "request": pending.request,
                    "workers": pending.workers,
                    "replaces": pending.replaces,
                }),
            )
            .await;
        match r {
            Ok(v) => {
                if reused {
                    warnings.push(reuse_warning(
                        group,
                        &pending.request,
                        &v,
                        before.as_deref(),
                    ));
                }
            }
            Err(e) if is_answered(&e) => {
                update(&layout, group, |g| clear_pending(g, &pending.request)).await?;
                return Err(e);
            }
            Err(e) => {
                return Err(e.context(format!(
                    "add_group_jobs for group {group} got no response, so the server may have \
                     added the slots; repeat the dispatch with the same arguments (request {})",
                    pending.request
                )));
            }
        }
        // `pending_add` is kept until `dispatch_next` has a definite
        // outcome (AB-4059): a call interrupted or failed before then is
        // repeated with the same request, which the server answers with the
        // slots it already added, so no slot is added twice.
        crate::faults::pause("group_after_add_slots").await?;
        self.dispatch_next(lead, group, warnings, true, Some(&pending.request))
            .await
    }

    /// Drop `pending_add` of `group` when it is `request`; a failure is only
    /// logged, as the slots are added and a repeat adds none.
    async fn clear_pending_add(&self, group: &str, request: Option<&str>) {
        let Some(request) = request else {
            return;
        };
        if let Err(e) = update(&self.layout(), group, |g| clear_pending(g, request)).await {
            tracing::warn!("group {group}: clearing pending_add {request}: {e:#}");
        }
    }

    /// Dispatch the lowest planned slot of `group` and return its view. An
    /// error of the job's dispatch is recorded in the group file. When a slot
    /// is already claimed and running here — from a retried `dispatch`, or
    /// because a resume pass started it first — returns the group view
    /// without dispatching.
    ///
    /// `pending` is the request of the `add_slots` call that added slots
    /// just before. It is cleared from the group file once the slot's
    /// dispatch has an outcome, and kept on an error before that, which
    /// then says to repeat the call with the same arguments.
    async fn dispatch_next(
        self: &Arc<Self>,
        lead: &Tracker,
        group: &str,
        warnings: Vec<String>,
        clear_stop: bool,
        pending: Option<&str>,
    ) -> Result<GroupView> {
        let before = |e: anyhow::Error| match pending {
            Some(request) => e.context(format!(
                "the slots of request {request} were added to group {group}, but its next \
                 slot was not dispatched; repeat the dispatch with the same arguments, which \
                 adds no slot twice"
            )),
            None => e,
        };
        // A dispatch of a slot that was interrupted: its recovery returns
        // the slot to `planned`.
        for (id, st) in local_jobs(&self.layout(), group) {
            if st.phase != Phase::Done {
                self.settle_interrupted_dispatch(&id)
                    .await
                    .map_err(before)?;
            }
        }
        let Some(g) = fetch(lead, group).await.map_err(before)? else {
            return Err(before(anyhow!("the server does not know group {group}")));
        };
        // An error for a group with no slot to dispatch: with `pending`, the
        // request's slots were added and it is cleared, which the lead needs
        // to know before repeating the call. An abandoning or abandoned
        // group, or one with a selection, takes no more slots; for another
        // group the next call is a new add, which `add_group_jobs` may
        // still refuse for reasons this client does not check (AB-4397).
        let takes_more = !g.selected && matches!(g.state.as_str(), "open" | "finished");
        let added = |m: String| match pending {
            Some(request) if takes_more => anyhow!(
                "{m}; the slots of request {request} were already added, and the request is \
                 cleared, so another dispatch with the same arguments is a new add, which \
                 the server may refuse (for example while the task has a lease)"
            ),
            Some(request) => anyhow!(
                "{m}; the slots of request {request} were already added, and the request is \
                 cleared; the group takes no more slots"
            ),
            None => anyhow!("{m}"),
        };
        if g.state != "open" {
            self.clear_pending_add(group, pending).await;
            return Err(added(format!("group {group} is {}", g.state)));
        }
        let has_claimed = g.slots.iter().any(|s| s.state == "claimed");
        let running_here = local_jobs(&self.layout(), group)
            .iter()
            .any(|(_, st)| st.phase != Phase::Done);
        if has_claimed && running_here {
            self.clear_pending_add(group, pending).await;
            if clear_stop {
                update(&self.layout(), group, |g| g.stopped = None).await?;
            }
            return self.group_view(lead, group, warnings).await;
        }
        let Some(next) = g.next() else {
            self.clear_pending_add(group, pending).await;
            return Err(added(format!("group {group} has no planned slot")));
        };
        crate::faults::pause("group_before_start_slot").await?;
        let started = self
            .start_slot(group, next.slot, &next.worker, false, clear_stop)
            .await;
        // The slot's dispatch has an outcome: a job, or an error that names
        // `dispatch(task, group)`. A kill before this line leaves
        // `pending_add`, so a repeat of the call adds no slot.
        self.clear_pending_add(group, pending).await;
        if let Err(e) = started {
            if let Some(j) = e.downcast_ref::<Refusal>().and_then(|r| r.job.as_ref())
                && jobfiles::read_state(&self.layout().ctl(j))
                    .ok()
                    .and_then(|s| s.group_job())
                    == Some((group.to_string(), next.slot))
            {
                return self.group_view(lead, group, warnings).await;
            }
            return Err(e.context(format!(
                "group {group} is open, but the job of its slot {} ({}) did not start; once \
                 the cause is fixed, dispatch it with group: {group:?}",
                next.slot, next.worker
            )));
        }
        self.group_view(lead, group, warnings).await
    }

    /// Dispatch one slot as a job. An error is recorded in the group file,
    /// with the job's id when the dispatch had made one; a [`Refusal`] also
    /// stops the resume pass, unless it names a job of the same group,
    /// which another client dispatched first. A slot this caller's scope
    /// refuses (AB-3126) is refused with nothing recorded.
    async fn start_slot(
        self: &Arc<Self>,
        group: &str,
        slot: i64,
        worker: &str,
        from_pass: bool,
        clear_stop: bool,
    ) -> Result<Job> {
        let layout = self.layout();
        let file = read(&layout, group)?.with_context(|| format!("no group file for {group}"))?;
        let server = self.server();
        if !same_server(&file.server, &server) {
            bail!("{}", wrong_server_error(group, &file.server, &server));
        }
        // AB-3126: a slot this process's scope refuses is refused here, with
        // nothing recorded in the group file: the refusal is about the
        // caller, not the group, so it must not stop the group for the
        // clients that may run the slot.
        if let Some(why) = self.scope_refusal(worker) {
            bail!("slot {slot} ({worker}): {why}");
        }
        // The lead's `dispatch(task, group)`, a repeated
        // `dispatch(task, workers, ...)`, or a dispatch that adds slots
        // (`add_slots`) clears the resume pass's stop here, after the
        // scope check and not before it (AB-3659, AB-3772, AB-3982): a
        // refused slot dispatch leaves a genuine stop marker in place.
        if clear_stop {
            update(&layout, group, |g| g.stopped = None).await?;
        }
        let before: Vec<String> = local_jobs(&layout, group)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        let opts = JobOptions {
            require_env: true,
            no_session: from_pass,
            group: Some(GroupJob {
                file: Arc::new(file.clone()),
                slot,
            }),
            ..Default::default()
        };
        let r = self
            .dispatch_opts(&file.task, worker, &file.repo_path, opts)
            .await;
        let Err(e) = &r else {
            return r;
        };
        let refusal = e.downcast_ref::<Refusal>();
        if let Some(j) = refusal.and_then(|r| r.job.as_ref())
            && self.group_of(j).as_deref() == Some(group)
        {
            return r;
        }
        let job = local_jobs(&layout, group)
            .into_iter()
            .map(|(id, _)| id)
            .find(|id| !before.contains(id));
        let rec = GroupError {
            at_ms: jobfiles::now_ms(),
            slot: Some(slot),
            job,
            error: format!("{e:#}"),
        };
        let stop = refusal.is_some();
        if let Err(w) = update(&layout, group, |g| {
            g.push_error(rec.clone());
            if stop {
                g.stopped = Some(rec);
            }
        })
        .await
        {
            tracing::warn!("group {group}: recording an error: {w:#}");
        }
        r
    }

    fn group_of(&self, job: &str) -> Option<String> {
        jobfiles::read_state(&self.layout().ctl(job)).ok()?.group
    }

    /// The group as `job_status` shows it.
    pub async fn group_view(
        &self,
        lead: &Tracker,
        group: &str,
        mut warnings: Vec<String>,
    ) -> Result<GroupView> {
        let layout = self.layout();
        let server_now = self.server();
        let file = match read(&layout, group)? {
            Some(f) if !same_server(&f.server, &server_now) => {
                let recorded = f.server.trim();
                if recorded.is_empty() {
                    warnings.push(format!(
                        "local group file for {group} records no server (this client uses \
                         {server_now}); ignored"
                    ));
                } else {
                    warnings.push(format!(
                        "local group file for {group} belongs to server {recorded}, not \
                         {server_now}; ignored"
                    ));
                }
                None
            }
            other => other,
        };
        warnings.extend(file.as_ref().and_then(|f| f.unpushed.clone()));
        // Before the server is read; see `stalled`.
        let settled: Vec<String> = local_jobs(&layout, group)
            .into_iter()
            .filter(|(id, st)| job_settled(&layout, id, st))
            .map(|(id, _)| id)
            .collect();
        let server = match fetch(lead, group).await {
            Ok(Some(g)) => Some(g),
            Ok(None) => {
                if file.is_none() {
                    bail!("no group {group} on the server or in this state directory");
                }
                warnings.push(format!(
                    "the server does not know group {group}: its create_group got no response \
                     or was never sent. Repeat the dispatch, or cancel_job {group} to drop it"
                ));
                None
            }
            Err(e) if file.is_some() => {
                warnings.push(format!("the server did not return the group: {e:#}"));
                None
            }
            Err(e) => return Err(e),
        };
        let local = local_jobs(&layout, group);
        let mut jobs: Vec<GroupJobView> = Vec::new();
        let mut planned = Vec::new();
        let mut view_of = |id: &str, slot: i64, worker: &str, slot_state: &str| {
            let st = local.iter().find(|(j, _)| j == id).map(|(_, s)| s);
            let j = st.map(State::job_view);
            let task = file
                .as_ref()
                .map(|f| f.task.clone())
                .or_else(|| server.as_ref().map(|g| g.task.clone()))
                .unwrap_or_default();
            jobs.push(GroupJobView {
                id: id.to_string(),
                slot,
                worker: worker.to_string(),
                branch: j
                    .as_ref()
                    .map(|j| j.branch.clone())
                    .filter(|b| !b.is_empty())
                    .unwrap_or_else(|| job_branch(&task, group, id)),
                phase: j
                    .as_ref()
                    .and_then(|j| j.phase.clone())
                    .unwrap_or_else(|| "absent".into()),
                slot_state: slot_state.to_string(),
                end: j.as_ref().and_then(|j| j.end.clone()),
                attempt: j.as_ref().and_then(|j| j.attempt.clone()),
                error: j.as_ref().and_then(|j| j.error.clone()),
            });
        };
        match &server {
            Some(g) => {
                for s in &g.slots {
                    match (&s.job_id, s.state.as_str()) {
                        (_, "planned") => planned.push(PlannedSlot {
                            slot: s.slot,
                            worker: s.worker.clone(),
                            start_failures: s.start_failures,
                        }),
                        (Some(j), state) => view_of(j, s.slot, &s.worker, state),
                        (None, _) => {}
                    }
                }
            }
            None => {
                for (id, st) in &local {
                    view_of(
                        id,
                        st.group_slot.unwrap_or_default(),
                        &st.job.worker,
                        "unknown",
                    );
                }
            }
        }
        for (id, st) in &local {
            if let Some(why) = unsettled_reason(&layout, id, st) {
                warnings.push(why);
            }
            if layout.ctl(id).join(REJECTED_ATTEMPT_FILE).exists() {
                warnings.push(format!(
                    "job {id}: the server refused its attempt upload (moved to \
                     {REJECTED_ATTEMPT_FILE}); it will not be retried"
                ));
            }
            self.note_delivered(&st.job_view()).await;
        }
        let needs_lead = match &server {
            Some(g) if g.state == "open" => {
                self.needs_lead(lead, g, file.as_ref(), &settled, &mut warnings)
                    .await
            }
            _ => None,
        };
        let base = match (&server, &file) {
            (Some(g), _) => GroupBase {
                repo: g.repo.clone(),
                commit: g.base_commit.clone(),
            },
            (None, Some(f)) => GroupBase {
                repo: f.repo.clone(),
                commit: f.base_commit.clone(),
            },
            (None, None) => bail!("no group {group}"),
        };
        Ok(GroupView {
            group: group.to_string(),
            task: server
                .as_ref()
                .map(|g| g.task.clone())
                .or_else(|| file.as_ref().map(|f| f.task.clone()))
                .unwrap_or_default(),
            state: server
                .as_ref()
                .map_or("unknown".to_string(), |g| g.state.clone()),
            base,
            jobs,
            planned,
            needs_lead,
            last_error: file.and_then(|f| f.errors.last().cloned()),
            returned: None,
            warnings,
        })
    }

    /// Why an open group's next slot waits for the lead, if it does.
    async fn needs_lead(
        &self,
        lead: &Tracker,
        g: &ServerGroup,
        file: Option<&GroupFile>,
        settled: &[String],
        warnings: &mut Vec<String>,
    ) -> Option<String> {
        if let Some(s) = file.and_then(|f| f.stopped.as_ref()) {
            return Some(format!(
                "the resume pass stopped for this group: {}. Once fixed, dispatch with group: {:?}",
                s.error, g.id
            ));
        }
        let layout = self.layout();
        if g.slots.iter().any(|s| s.state == "claimed") {
            match task_now(lead, &g.task).await {
                Ok(t) => {
                    if let Some(s) = stalled(&layout, g, &t, settled) {
                        return Some(stall_text(s));
                    }
                }
                Err(e) => warnings.push(format!("the server did not return the task: {e:#}")),
            }
            return None;
        }
        let next = g.next()?;
        if next.start_failures > 0 {
            return Some(format!(
                "slot {} ({}) failed to start {} time(s); once the cause is fixed, dispatch it \
                 with group: {:?}",
                next.slot, next.worker, next.start_failures, g.id
            ));
        }
        let running = local_jobs(&layout, &g.id)
            .iter()
            .any(|(_, st)| st.phase != Phase::Done);
        if !running && self.current_config().resume.interval().is_none() {
            return Some(format!(
                "[resume] interval_minutes is 0, so no client starts slot {}; dispatch it with \
                 group: {:?}",
                next.slot, g.id
            ));
        }
        None
    }

    /// Wait for a group: until it is not open, needs the lead, or one of
    /// its jobs ends, or for `timeout`. The view says which.
    pub async fn wait_group(
        &self,
        lead: &Tracker,
        group: &str,
        timeout: Duration,
        find: bool,
    ) -> Result<GroupView> {
        let layout = self.layout();
        let ended = || -> Vec<String> {
            local_jobs(&layout, group)
                .into_iter()
                .filter(|(_, st)| st.phase == Phase::Done)
                .map(|(id, _)| id)
                .collect()
        };
        let before = ended();
        let started = tokio::time::Instant::now();
        let mut asked: Option<tokio::time::Instant> = None;
        loop {
            // As `wait_job` does: a job whose supervisor died is recovered.
            for (id, st) in local_jobs(&layout, group) {
                if st.phase != Phase::Done {
                    let _ = self.observe(&id, find && self.may_find()).await;
                }
            }
            let new: Vec<String> = ended()
                .into_iter()
                .filter(|j| !before.contains(j))
                .collect();
            let timed_out = started.elapsed() >= timeout;
            if new.is_empty()
                && !timed_out
                && asked.is_some_and(|t| t.elapsed() < WAIT_SERVER_EVERY)
            {
                tokio::time::sleep(Duration::from_millis(250)).await;
                continue;
            }
            let mut v = self.group_view(lead, group, Vec::new()).await?;
            asked = Some(tokio::time::Instant::now());
            v.returned = if !new.is_empty() {
                Some(format!("job {} ended", new.join(", ")))
            } else if v.state != "open" && v.state != "unknown" {
                Some(format!("the group is {}", v.state))
            } else if v.needs_lead.is_some() {
                Some("the group needs the lead (needs_lead)".into())
            } else if timed_out {
                Some("timeout".into())
            } else {
                None
            };
            if v.returned.is_some() {
                return Ok(v);
            }
        }
    }

    /// `cancel_job` on a group id: abandon the group on the server first,
    /// so that nothing dispatches its next slot once the running job has
    /// released, then cancel that job.
    pub async fn cancel_group(&self, lead: &Tracker, group: &str) -> Result<GroupView> {
        let layout = self.layout();
        let server = self.server();
        if let Some(f) = read(&layout, group)?
            && !same_server(&f.server, &server)
        {
            bail!("{}", wrong_server_error(group, &f.server, &server));
        }
        let who: Result<Value> = lead.call("whoami", json!({})).await;
        let by = who
            .ok()
            .and_then(|v| v["actor"]["display"].as_str().map(String::from))
            .unwrap_or_else(|| "cancel_job".into());
        let r: Result<Value> = lead
            .call(
                "abandon_group",
                json!({ "group": group, "reason": format!("canceled by {by}") }),
            )
            .await;
        if let Err(e) = r {
            if !is_not_found(&e) {
                return Err(e);
            }
            let Some(f) = read(&layout, group)? else {
                bail!("no group {group} on the server or in this state directory");
            };
            remove(&layout, group).await?;
            return Ok(GroupView {
                group: group.to_string(),
                task: f.task,
                state: "unknown".into(),
                base: GroupBase {
                    repo: f.repo,
                    commit: f.base_commit,
                },
                jobs: Vec::new(),
                planned: Vec::new(),
                needs_lead: None,
                last_error: None,
                returned: None,
                warnings: vec![format!(
                    "the server does not know group {group}; its file was deleted"
                )],
            });
        }
        crate::faults::pause("group_after_abandon").await?;
        let mut warnings = Vec::new();
        for (id, st) in local_jobs(&layout, group) {
            if st.phase != Phase::Done
                && let Err(e) = self.cancel(&id).await
            {
                warnings.push(format!("canceling job {id}: {e:#}"));
            }
        }
        let v = self.group_view(lead, group, warnings).await?;
        if v.state == "abandoned" {
            remove(&layout, group).await?;
        }
        Ok(v)
    }
}

fn unique(v: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for w in v {
        if !out.contains(w) {
            out.push(w.clone());
        }
    }
    out
}

// ---------------------------------------------------------------------------
// The resume pass.

/// What a pass did with one group file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The next slot's job was dispatched.
    Dispatched {
        slot: i64,
        job: String,
    },
    /// Nothing to do yet, or nothing left to do.
    Waiting(String),
    /// The lead has to act.
    NeedsLead(String),
    /// The file was removed.
    Removed(String),
    Error(String),
}

/// One pass over the group files this client dispatches for: those made by
/// a client of the same profile and config file. Dispatches the lowest
/// planned slot of each open group whose earlier jobs are over. Returns
/// `(group, outcome)` per file.
pub async fn resume_groups(dispatcher: &Arc<Dispatcher>, token: &str) -> Vec<(String, Outcome)> {
    if !dispatcher.may_find() {
        return Vec::new();
    }
    let layout = dispatcher.layout();
    let mine = dispatcher.dispatcher_id();
    let server = dispatcher.server();
    let tracker = Tracker::new(&server, token);
    let mut out = Vec::new();
    for f in files(&layout) {
        if !same_server(&f.server, &server) {
            if dispatcher.note_skipped_server_group(&f.id, &server) {
                let recorded = f.server.trim();
                if recorded.is_empty() {
                    tracing::warn!(
                        "group {}: skipped because its file records no server (this client uses \
                         {server})",
                        f.id
                    );
                } else {
                    tracing::warn!(
                        "group {}: skipped because it was created for server {recorded}, not \
                         {server}",
                        f.id
                    );
                }
            }
            continue;
        }
        let same = match (&mine, &f.dispatcher) {
            (Some(a), Some(b)) => a.profile == b.profile && a.client_config == b.client_config,
            _ => false,
        };
        if !same {
            continue;
        }
        let o = resume_group(dispatcher, &tracker, &layout, &f)
            .await
            .unwrap_or_else(|e| Outcome::Error(format!("{e:#}")));
        out.push((f.id.clone(), o));
    }
    out
}

async fn resume_group(
    d: &Arc<Dispatcher>,
    tracker: &Tracker,
    layout: &Layout,
    f: &GroupFile,
) -> Result<Outcome> {
    let waiting = |s: &str| Ok(Outcome::Waiting(s.to_string()));
    let local = local_jobs(layout, &f.id);
    let settled: Vec<String> = local
        .iter()
        .filter(|(id, st)| job_settled(layout, id, st))
        .map(|(id, _)| id.clone())
        .collect();
    let Some(mut g) = fetch(tracker, &f.id).await? else {
        return waiting("the server does not know it; repeat its dispatch or cancel it");
    };
    let pending: Vec<String> = local
        .iter()
        .filter(|(id, st)| {
            st.phase == Phase::Done && layout.ctl(id).join(PENDING_ATTEMPT_FILE).is_file()
        })
        .map(|(id, _)| id.clone())
        .collect();
    if !pending.is_empty() {
        let recorded = d
            .resume_pending_attempts_for(pending, d.running_resume_policy())
            .await;
        if !recorded.is_empty() {
            tracing::info!(
                "group {}: recorded {} pending attempt(s): {recorded:?}",
                f.id,
                recorded.len()
            );
            if let Some(fresh) = fetch(tracker, &f.id).await? {
                g = fresh;
            }
        }
    }
    let task = task_now(tracker, &g.task).await?;
    if g.over() || closed(&task) {
        remove(layout, &f.id).await?;
        return Ok(Outcome::Removed(if g.state == "abandoned" {
            "the group is abandoned".into()
        } else if g.selected {
            "the group has a selection".into()
        } else {
            format!("the task is {}", task["state"].as_str().unwrap_or("closed"))
        }));
    }
    if g.state != "open" {
        return Ok(Outcome::Waiting(format!("the group is {}", g.state)));
    }
    if let Some(s) = &f.stopped {
        return Ok(Outcome::NeedsLead(format!("stopped: {}", s.error)));
    }
    if let Some(s) = stalled(layout, &g, &task, &settled) {
        return Ok(Outcome::NeedsLead(stall_text(s)));
    }
    // A lease whose job recorded a failed attempt is no reason to wait: the
    // slot's dispatch breaks it (AB-3995).
    if !task["lease_holder"].is_null()
        && crate::dispatch::dead_lease(tracker, &g.task, &task)
            .await?
            .is_none()
    {
        return waiting("the task has a lease");
    }
    if g.slots.iter().any(|s| s.state == "claimed") {
        return waiting("a slot is claimed");
    }
    let unsettled: Vec<String> = local
        .iter()
        .filter_map(|(id, st)| unsettled_reason(layout, id, st))
        .collect();
    if !unsettled.is_empty() {
        return Ok(Outcome::Waiting(unsettled.join("; ")));
    }
    if local.iter().any(|(_, st)| st.phase != Phase::Done) {
        return waiting("a job of the group is not over");
    }
    let Some(next) = g.next() else {
        return waiting("no slot is planned");
    };
    if next.start_failures > 0 {
        return Ok(Outcome::NeedsLead(format!(
            "slot {} ({}) failed to start {} time(s)",
            next.slot, next.worker, next.start_failures
        )));
    }
    // AB-3126: an unattended lead's client does not run a slot its scope
    // refuses. Asked before the dispatch, so the refusal writes no
    // `stopped` into the shared group file and the slot stays planned for
    // the service or an attended client.
    if let Some(why) = d.scope_refusal(&next.worker) {
        return Ok(Outcome::Waiting(format!(
            "slot {} ({}) is left for another client: {why}",
            next.slot, next.worker
        )));
    }
    crate::faults::pause("group_pass_before_dispatch").await?;
    match d
        .start_slot(&f.id, next.slot, &next.worker, true, false)
        .await
    {
        Ok(job) => Ok(Outcome::Dispatched {
            slot: next.slot,
            job: job.id,
        }),
        Err(e) => {
            if let Some(j) = e.downcast_ref::<Refusal>().and_then(|r| r.job.as_ref())
                && d.group_of(j).as_deref() == Some(f.id.as_str())
            {
                return Ok(Outcome::Waiting(format!(
                    "another client dispatched job {j}"
                )));
            }
            Err(anyhow!("dispatching slot {}: {e:#}", next.slot))
        }
    }
}

/// Run [`resume_groups`] and log what it did: a wait at `info`, the rest at
/// `warn`, which the client's default filter shows.
pub async fn resume_and_log(dispatcher: &Arc<Dispatcher>, token: &str) {
    for (id, o) in resume_groups(dispatcher, token).await {
        match o {
            Outcome::Waiting(w) => tracing::info!("group {id}: {w}"),
            Outcome::Dispatched { slot, job } => {
                tracing::warn!("group {id}: dispatched slot {slot} as job {job}")
            }
            Outcome::NeedsLead(w) => tracing::warn!("group {id}: waits for the lead: {w}"),
            Outcome::Removed(w) => tracing::warn!("group {id}: removed its file: {w}"),
            Outcome::Error(e) => tracing::warn!("group {id}: {e}"),
        }
    }
}

/// Remove the group files and lock files of groups whose task is done or
/// canceled. A lock file outlives its group file until then, so that every
/// client locks the same one. Returns the ids removed. Run with the job
/// directories' sweep.
pub async fn sweep(dispatcher: &Dispatcher, token: &str) -> Vec<String> {
    if !dispatcher.may_find() {
        return Vec::new();
    }
    let layout = dispatcher.layout();
    let server = dispatcher.server();
    let tracker = Tracker::new(&server, token);
    let mut out = Vec::new();
    for id in ids_with(&layout, ".lock") {
        let path = layout.group_lock(&id);
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(info) = serde_json::from_slice::<LockInfo>(&bytes) else {
            continue;
        };
        if info.task.trim().is_empty() || !same_server(&info.server, &server) {
            continue;
        }
        match task_now(&tracker, info.task.trim()).await {
            Ok(t) if closed(&t) => {}
            _ => continue,
        }
        let Ok(_held) = lock(&layout, &id).await else {
            continue;
        };
        let _ = std::fs::remove_file(layout.group_file(&id));
        if std::fs::remove_file(&path).is_ok() {
            out.push(id);
        }
    }
    out
}

/// The warning of an `add_slots` call that sent the pending request
/// `request` again. `answer` is the server's `add_group_jobs` answer, whose
/// `slots` are the slots the request added; `before` is the group's slots
/// fetched before the call. Slots among `before` were added before this call
/// began; others were added after, by this call or by a concurrent one that
/// sent the same request, which the client cannot tell apart.
fn reuse_warning(group: &str, request: &str, answer: &Value, before: Option<&[i64]>) -> String {
    let added: Option<Vec<i64>> = answer["slots"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_i64).collect());
    let head = format!(
        "this call repeated the pending add_group_jobs request {request} of group {group}, \
         left by an earlier call with these arguments"
    );
    let next = "another call with the same arguments is a new add, which the server may refuse";
    match (added, before) {
        (Some(added), Some(before)) if !added.is_empty() => {
            if added.iter().all(|s| before.contains(s)) {
                format!(
                    "{head}; an earlier call had added its slots {added:?}, so no new slots \
                     were added; {next}"
                )
            } else {
                format!("{head}; its slots {added:?} were added after this call began; {next}")
            }
        }
        _ => format!(
            "{head}; if an earlier call had already added its slots, this call added no new \
             slots; {next}"
        ),
    }
}

/// Drop `g.pending_add` when it is the request `request`, so a newer
/// pending add made by another client of the state directory is kept.
fn clear_pending(g: &mut GroupFile, request: &str) {
    if g.pending_add.as_ref().is_some_and(|p| p.request == request) {
        g.pending_add = None;
    }
}
