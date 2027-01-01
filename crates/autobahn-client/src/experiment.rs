//! Experiment tasks: tasks labelled `experiment`, answered by SystemsLab
//! runs (docs/design.md, "Experiments").
//!
//! - [`is_experiment`] picks the dispatch prompt (`autobahn-experiment`).
//! - A worker parks its task by writing `autobahn-park: systemslab <id>`
//!   lines in its handoff ([`parked_experiments`]). `dispatch::finish`
//!   releases a parked task to `blocked` instead of `review`.
//! - [`resume`] dispatches a parked task again once every experiment its
//!   latest handoff names is in a terminal state. A running MCP client runs
//!   it for each project in client.toml's `[resume.projects]`
//!   ([`resume_configured_every`]); `autobahn-client resume <PROJECT>` runs
//!   one pass by hand or from a timer. Either takes the worker from
//!   `[resume.projects.<PROJECT>]`.
//!
//! One run of [`resume`]:
//!
//! 1. Takes `<state_dir>/experiments/<PROJECT>/lock`; another run on the
//!    same project exits.
//! 2. Lists the project's `blocked` tasks labelled `experiment` with no
//!    lease whose latest handoff has park lines ([`Backend::parked`]). A
//!    task whose handoffs cannot be listed is reported as an error and the
//!    pass goes on to the next.
//! 3. For each, asks SystemsLab for every experiment's state. Any whose
//!    state cannot be read (no `SYSTEMSLAB_URL`, an unknown id): the task is
//!    [`Outcome::Unreadable`], and after [`UNREADABLE_NOTE_AFTER`]
//!    consecutive such passes on one parked handoff it gets one progress
//!    note. Otherwise, any that is not terminal: the task waits.
//! 4. A task whose experiments were all resumed on before (a worker re-parked
//!    on finished experiments) is not dispatched: it gets one progress note
//!    for the lead.
//! 5. Otherwise it is dispatched, at most [`MAX_TRIES`] times per parked
//!    handoff; after that it gets one progress note and is left blocked. A
//!    task parked by a job with a factory role (the handoff's `role`) is
//!    dispatched with that role, never without it. If this client cannot
//!    dispatch the role ([`Backend::role_refusal`]), the task is
//!    [`Outcome::RoleRefused`]: no try is counted, nothing is claimed or
//!    started, and it gets one progress note per parked handoff
//!    (docs/design.md, "Resuming a parked role job"). A latest handoff with
//!    no role does not end a role: when an earlier one was parked by a role
//!    job, with no handoff that drops the role on purpose since
//!    ([`parked_role`]), the task is [`Outcome::RoleMissing`], refused the
//!    same way.
//!
//! A note is recorded as sent only after `log_progress` succeeds, so a
//! failed note is sent again on the next pass. A failure on one task
//! ([`Outcome::Error`]) does not stop the pass.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::dispatch::Dispatcher;
use crate::tracker::Tracker;

/// The label of an experiment task.
pub const LABEL: &str = "experiment";

// The park-line format is shared with the server, whose `lead_demand`
// reads parked handoffs too.
use autobahn_types::Handoff;
pub use autobahn_types::experiment::{
    DROP_ROLE_LINE, PARK_PREFIX, has_drop_role_line, is_experiment_id, parked_experiments,
};

/// Dispatches per parked handoff before [`resume`] leaves the task to the
/// lead.
pub const MAX_TRIES: u32 = 3;

/// Consecutive passes on which a parked handoff's experiment states could
/// not be read before [`resume`] adds a progress note for the lead.
pub const UNREADABLE_NOTE_AFTER: u32 = 3;

/// Whether a task (as `get_task` or `claim_task` returns it) has the
/// `experiment` label.
pub fn is_experiment(task: &Value) -> bool {
    task["labels"]
        .as_array()
        .is_some_and(|l| l.iter().any(|v| v.as_str() == Some(LABEL)))
}

/// The state a job that succeeded releases its task to: `blocked` when the
/// job is an experiment job (dispatched with the experiment prompt template)
/// and its handoff parks on experiments, else `review`. Park lines in any
/// other job's handoff do not park: nothing would resume the task.
pub fn success_state(body: &str, experiment: bool) -> &'static str {
    if experiment && !parked_experiments(body).is_empty() {
        "blocked"
    } else {
        "review"
    }
}

/// Whether a SystemsLab experiment state is terminal.
pub fn is_terminal(state: &str) -> bool {
    matches!(
        state,
        "success" | "failure" | "error" | "cancelled" | "timeout"
    )
}

/// Where [`resume`] reads experiment states.
/// `Sync`, so a pass can run in a spawned task.
pub trait Lab: Sync {
    /// The experiment's state (`pending`, `success`, ...).
    fn state(&self, id: &str) -> Result<String>;
}

/// How long [`SystemslabCli`] waits for one `systemslab api` call before it
/// kills the CLI's process group and reports the state unreadable. [`resume`]
/// holds the project's lock across the call, so a hung CLI without this
/// would stop every resumer on the state directory from passing over the
/// project.
pub const LAB_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// [`Lab`] through the `systemslab` CLI:
/// `systemslab api api/v1/experiment/<id>`, which prints the experiment as
/// JSON with a `state` field.
pub struct SystemslabCli {
    /// The `systemslab` binary. Default: `systemslab` on PATH.
    pub program: PathBuf,
    /// `--systemslab-url`; unset: the CLI's own default (`SYSTEMSLAB_URL`).
    pub url: Option<String>,
    /// How long one call may take, output included. Default [`LAB_TIMEOUT`].
    pub timeout: std::time::Duration,
}

impl Default for SystemslabCli {
    fn default() -> Self {
        SystemslabCli {
            program: PathBuf::from("systemslab"),
            url: None,
            timeout: LAB_TIMEOUT,
        }
    }
}

impl Lab for SystemslabCli {
    fn state(&self, id: &str) -> Result<String> {
        if !is_experiment_id(id) {
            bail!("{id:?} is not an experiment id");
        }
        let mut cmd = std::process::Command::new(&self.program);
        if let Some(u) = &self.url {
            cmd.args(["--systemslab-url", u]);
        }
        cmd.args(["api", &format!("api/v1/experiment/{id}")]);
        let out = run_with_timeout(cmd, self.timeout)
            .with_context(|| format!("running {}", self.program.display()))?;
        if !out.status.success() {
            bail!(
                "systemslab api api/v1/experiment/{id}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let v: Value = serde_json::from_slice(&out.stdout)
            .with_context(|| format!("systemslab api api/v1/experiment/{id}: not JSON"))?;
        v["state"]
            .as_str()
            .map(String::from)
            .ok_or_else(|| anyhow!("systemslab api api/v1/experiment/{id}: no state"))
    }
}

/// Run `cmd` in a process group of its own with stdin closed, and collect
/// its output. If it has not exited and closed its output within `timeout`,
/// SIGKILL the group (the command and any children it left in the group),
/// reap it, and fail.
pub(crate) fn run_with_timeout(
    mut cmd: std::process::Command,
    timeout: std::time::Duration,
) -> Result<std::process::Output> {
    use std::io::Read;
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    let deadline = std::time::Instant::now() + timeout;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()?;
    let pid = child.id();
    // Readers on threads of their own, so a full pipe cannot stall the
    // child and a held-open pipe cannot stall this call past the deadline.
    let (tx, rx) = std::sync::mpsc::channel::<(bool, Vec<u8>)>();
    for (is_out, mut r) in [
        (
            true,
            Box::new(child.stdout.take().expect("piped")) as Box<dyn Read + Send>,
        ),
        (false, Box::new(child.stderr.take().expect("piped"))),
    ] {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = r.read_to_end(&mut buf);
            let _ = tx.send((is_out, buf));
        });
    }
    drop(tx);
    let mut stdout = None;
    let mut stderr = None;
    while stdout.is_none() || stderr.is_none() {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        match rx.recv_timeout(left) {
            Ok((true, b)) => stdout = Some(b),
            Ok((false, b)) => stderr = Some(b),
            Err(_) => break,
        }
    }
    let status = loop {
        if stdout.is_none() || stderr.is_none() {
            break None;
        }
        match child.try_wait()? {
            Some(s) => break Some(s),
            None if std::time::Instant::now() >= deadline => break None,
            None => std::thread::sleep(std::time::Duration::from_millis(20)),
        }
    };
    match status {
        Some(status) => Ok(std::process::Output {
            status,
            stdout: stdout.unwrap_or_default(),
            stderr: stderr.unwrap_or_default(),
        }),
        None => {
            // SAFETY: killpg has no memory-safety preconditions. The group
            // id is the child's pid, which is not reused while the child is
            // unreaped, so the signal cannot reach an unrelated group.
            unsafe {
                libc::killpg(pid as libc::pid_t, libc::SIGKILL);
            }
            let _ = child.wait();
            bail!("timed out after {}s; killed", timeout.as_secs_f64())
        }
    }
}

/// How many of a task's handoffs [`parked_role`] reads: the most
/// `list_handoffs` returns in one call.
pub const ROLE_LOOKBACK: usize = 100;

/// The factory role a task's handoffs say a dispatch of it needs
/// ([`parked_role`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParkedRole {
    /// No role job parked the task since the last handoff that drops the
    /// role, if any.
    None,
    /// `handoff`, written by a job with `role`, parks the task, and no later
    /// handoff drops the role.
    Role { role: String, handoff: String },
    /// [`ROLE_LOOKBACK`] handoffs, the most one call returns, were read and
    /// none either parks from a role job or drops the role, so an older one
    /// might.
    Unknown { read: usize },
}

/// The role a task's handoffs (newest first, as `list_handoffs` returns
/// them) say its next dispatch needs (docs/design.md, "Resuming a parked
/// role job"). The newest handoff that parks (has park lines, any ids) and
/// was written by a job with a role names it, unless a handoff as new or
/// newer drops the role (`drops_role`, which the server sets only for a
/// trusted actor that may accept tasks, writing with no job token). The ids
/// do not matter: a later handoff that parks on other ids, or that parks on
/// none, does not end the role. A full window with neither is
/// [`ParkedRole::Unknown`].
pub fn parked_role(handoffs: &[Handoff]) -> ParkedRole {
    for h in handoffs {
        if h.drops_role {
            return ParkedRole::None;
        }
        if let Some(role) = &h.role
            && !parked_experiments(&h.body).is_empty()
        {
            return ParkedRole::Role {
                role: role.clone(),
                handoff: h.id.clone(),
            };
        }
    }
    if handoffs.len() >= ROLE_LOOKBACK {
        ParkedRole::Unknown {
            read: handoffs.len(),
        }
    } else {
        ParkedRole::None
    }
}

/// Why a parked task whose latest handoff has no role still needs one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MissingRole {
    /// An earlier handoff, `handoff`, was parked by a job with `role`.
    Earlier { role: String, handoff: String },
    /// [`ParkedRole::Unknown`].
    Unknown { read: usize },
}

/// A parked task as [`resume`] needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parked {
    pub task: String,
    /// The parked handoff's id.
    pub handoff: String,
    pub experiments: Vec<String>,
    /// The factory role of the job that wrote the parked handoff; the task
    /// is dispatched again with it. None: a job with no role.
    pub role: Option<String>,
    /// Set when `role` is None but an earlier handoff says the task needs a
    /// role ([`parked_role`]); the task is then not dispatched.
    pub missing_role: Option<MissingRole>,
}

/// [`resume`]'s calls to the server and the dispatcher. A trait so its
/// decisions are tested without either.
#[allow(async_fn_in_trait)]
pub trait Backend {
    /// The project's `blocked` experiment tasks with no lease whose latest
    /// handoff has park lines, and `(task, error)` for each such candidate
    /// whose handoffs could not be read. An error for the whole listing is
    /// the `Err`.
    async fn parked(&self, project: &str) -> Result<(Vec<Parked>, Vec<(String, String)>)>;
    /// Dispatch the task, with `role` when it has one; returns the job id.
    async fn dispatch(&self, task: &str, role: Option<&str>) -> Result<String>;
    /// Add a progress note to the task.
    async fn note(&self, task: &str, note: &str) -> Result<()>;
    /// Why this caller may not dispatch the pass's worker, if it may not:
    /// an unattended lead's client and a worker off its subscription
    /// (AB-3126).
    fn out_of_scope(&self) -> Option<String> {
        None
    }
    /// Why this caller cannot dispatch the pass's worker with `role`, if it
    /// cannot: the role's token is not set here, or the worker does not meet
    /// the role's requirements.
    fn role_refusal(&self, _role: &str) -> Option<String> {
        None
    }
}

/// What [`resume`] did with one parked task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Some experiment is not finished: `(id, state)` for each such
    /// experiment.
    Waiting {
        task: String,
        pending: Vec<(String, String)>,
    },
    /// Some experiment's state could not be read: `(id, error)` for each.
    /// The task waits; `resume` exits 1.
    Unreadable {
        task: String,
        errors: Vec<(String, String)>,
    },
    /// Listing the task's handoffs or adding its note failed; the pass went
    /// on to the next task, and `resume` exits 1.
    Error {
        task: String,
        error: String,
    },
    Dispatched {
        task: String,
        job: String,
    },
    NotDispatched {
        task: String,
        error: String,
    },
    /// Every experiment was resumed on before; left for the lead.
    Stale {
        task: String,
    },
    /// Dispatched [`MAX_TRIES`] times for this handoff; left for the lead.
    GaveUp {
        task: String,
    },
    /// This caller may not dispatch the worker (AB-3126); not dispatched,
    /// no try counted, so a caller that may (the service, an attended
    /// client) dispatches it.
    OutOfScope {
        task: String,
        why: String,
    },
    /// The task was parked by a job with `role`, and this caller cannot
    /// dispatch the worker with it ([`Backend::role_refusal`]). Not
    /// dispatched, with no role or any other; no try counted; one note per
    /// parked handoff; `resume` exits 1.
    RoleRefused {
        task: String,
        role: String,
        why: String,
    },
    /// The latest handoff, `handoff`, parks the task with no role, but an
    /// earlier one says it needs one ([`Parked::missing_role`]). Not
    /// dispatched; no try counted; one note per parked handoff naming both
    /// handoffs; `resume` exits 1.
    RoleMissing {
        task: String,
        handoff: String,
        missing: MissingRole,
    },
}

/// The refusal [`resume`] gives a parked task for its role, if any: an
/// earlier role the latest handoff lacks ([`Outcome::RoleMissing`]), else a
/// role this caller cannot dispatch ([`Outcome::RoleRefused`]). Also what
/// [`dry_run`] reports.
fn role_outcome<B: Backend>(backend: &B, p: &Parked) -> Option<Outcome> {
    if let Some(m) = &p.missing_role {
        return Some(Outcome::RoleMissing {
            task: p.task.clone(),
            handoff: p.handoff.clone(),
            missing: m.clone(),
        });
    }
    let role = p.role.as_ref()?;
    let why = backend.role_refusal(role)?;
    Some(Outcome::RoleRefused {
        task: p.task.clone(),
        role: role.clone(),
        why,
    })
}

/// The progress note for a role refusal of [`role_outcome`] on the parked
/// handoff `handoff`, and the key [`TaskRecord::noted`] keeps for it.
fn role_note(o: &Outcome, handoff: &str) -> (String, String) {
    let note = match o {
        Outcome::RoleRefused { role, why, .. } => format!(
            "resume: every parked experiment finished, but the job that parked the task had role \
             {role}, and this client cannot dispatch it with that role: {why}. Not dispatched; a \
             parked role job is never resumed without its role. Set the role's token where the \
             resume pass runs, or dispatch the task with role {role} yourself."
        ),
        Outcome::RoleMissing {
            handoff,
            missing: MissingRole::Earlier { role, handoff: by },
            ..
        } => format!(
            "resume: every parked experiment finished, but the latest handoff {handoff} parks the \
             task with no role, and the earlier handoff {by} parked it from a job with role \
             {role}. Not dispatched; a later handoff does not end a parked job's role. Dispatch \
             the task with role {role}, or, to let the role go on purpose, have a trusted actor \
             that is not a worker write a handoff with the line `{DROP_ROLE_LINE}` without a \
             job token. Keep the `autobahn-park:` lines in that handoff if this pass is to \
             dispatch the task; without them it is not resumed."
        ),
        Outcome::RoleMissing {
            handoff,
            missing: MissingRole::Unknown { read },
            ..
        } => format!(
            "resume: every parked experiment finished, but the latest handoff {handoff} parks the \
             task with no role, and none of its latest {read} handoffs either parks from a role \
             job or drops the role, so an older one may have had a role. Not dispatched. \
             Dispatch the task with its role, or have a trusted actor that is not a worker \
             write a handoff with the line `{DROP_ROLE_LINE}` without a job token; keep the \
             `autobahn-park:` lines in it if this pass is to dispatch the task."
        ),
        _ => unreachable!("not a role outcome: {o:?}"),
    };
    let key = match o {
        Outcome::RoleMissing { .. } => format!("role-missing:{handoff}"),
        _ => format!("role:{handoff}"),
    };
    (note, key)
}

/// What [`resume`] keeps between runs, per task, in
/// `<state_dir>/experiments/<PROJECT>/resumed.json`.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Record {
    #[serde(default)]
    pub tasks: BTreeMap<String, TaskRecord>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct TaskRecord {
    /// Experiment ids a dispatch of this task has been started on.
    #[serde(default)]
    pub resumed: BTreeSet<String>,
    /// Dispatches tried, per parked handoff id.
    #[serde(default)]
    pub tries: BTreeMap<String, u32>,
    /// Notes the lead has been sent: a parked handoff id (stale or given
    /// up), `unreadable:<handoff id>`, `role:<handoff id>`, or
    /// `role-missing:<handoff id>`.
    #[serde(default)]
    pub noted: BTreeSet<String>,
    /// Consecutive passes whose experiment states could not be read, per
    /// parked handoff id. Removed when a pass reads every state.
    #[serde(default)]
    pub unreadable: BTreeMap<String, u32>,
}

/// `<state_dir>/experiments/<PROJECT>`.
pub fn project_dir(state_dir: &Path, project: &str) -> PathBuf {
    state_dir
        .join("experiments")
        .join(project.to_ascii_uppercase())
}

fn read_record(dir: &Path) -> Result<Record> {
    let p = dir.join("resumed.json");
    match std::fs::read(&p) {
        Ok(b) => serde_json::from_slice(&b).with_context(|| format!("parsing {}", p.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Record::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", p.display())),
    }
}

fn write_record(dir: &Path, r: &Record) -> Result<()> {
    crate::maintain::write_atomic(
        &dir.join("resumed.json"),
        &serde_json::to_vec_pretty(r).expect("a record serializes"),
    )
}

/// The parked experiments' states, as [`check`] reads them.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Check {
    /// `(id, state)` for each experiment not in a terminal state.
    pub pending: Vec<(String, String)>,
    /// `(id, error)` for each experiment whose state could not be read.
    pub unreadable: Vec<(String, String)>,
}

/// Read every parked experiment's state. Both lists empty means every one
/// is terminal.
pub fn check(lab: &dyn Lab, experiments: &[String]) -> Check {
    let mut out = Check::default();
    for id in experiments {
        match lab.state(id) {
            Ok(s) if is_terminal(&s) => {}
            Ok(s) => out.pending.push((id.clone(), s)),
            Err(e) => out.unreadable.push((id.clone(), format!("{e:#}"))),
        }
    }
    out
}

/// One pass over `project`'s parked tasks. See the module docs. `None`:
/// another run holds the project's lock.
pub async fn resume<B: Backend>(
    lab: &dyn Lab,
    backend: &B,
    state_dir: &Path,
    project: &str,
) -> Result<Option<Vec<Outcome>>> {
    let dir = project_dir(state_dir, project);
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let Some(_lock) = crate::maintain::take_lock(&dir.join("lock")).await? else {
        return Ok(None);
    };
    let mut record = read_record(&dir)?;
    let mut out = Vec::new();
    let (parked, errors) = backend.parked(project).await?;
    for (task, error) in errors {
        out.push(Outcome::Error { task, error });
    }
    for p in parked {
        let c = check(lab, &p.experiments);
        if !c.unreadable.is_empty() {
            let tr = record.tasks.entry(p.task.clone()).or_default();
            let n = tr.unreadable.entry(p.handoff.clone()).or_insert(0);
            *n += 1;
            let n = *n;
            let key = format!("unreadable:{}", p.handoff);
            let due = n >= UNREADABLE_NOTE_AFTER && !tr.noted.contains(&key);
            write_record(&dir, &record)?;
            if due {
                let w: Vec<String> = c
                    .unreadable
                    .iter()
                    .map(|(i, e)| format!("{i} ({e})"))
                    .collect();
                let note = format!(
                    "resume: the state of parked experiment(s) could not be read on {n} \
                     consecutive passes: {}. The task stays blocked until it can be read; \
                     check the id and the timer's SystemsLab URL, or remove the \
                     `experiment` label to stop resuming it.",
                    w.join("; ")
                );
                if let Err(e) = backend.note(&p.task, &note).await {
                    out.push(Outcome::Error {
                        task: p.task,
                        error: format!("adding a note: {e:#}"),
                    });
                    continue;
                }
                record
                    .tasks
                    .entry(p.task.clone())
                    .or_default()
                    .noted
                    .insert(key);
                write_record(&dir, &record)?;
            }
            out.push(Outcome::Unreadable {
                task: p.task,
                errors: c.unreadable,
            });
            continue;
        }
        let tr = record.tasks.entry(p.task.clone()).or_default();
        if tr.unreadable.remove(&p.handoff).is_some() {
            write_record(&dir, &record)?;
        }
        if !c.pending.is_empty() {
            out.push(Outcome::Waiting {
                task: p.task,
                pending: c.pending,
            });
            continue;
        }
        let tr = record.tasks.entry(p.task.clone()).or_default();
        let stale = p.experiments.iter().all(|e| tr.resumed.contains(e));
        let tries = tr.tries.get(&p.handoff).copied().unwrap_or(0);
        if stale || tries >= MAX_TRIES {
            if !tr.noted.contains(&p.handoff) {
                let note = if stale {
                    format!(
                        "resume: the latest handoff parks on {} again, and the task was already \
                         dispatched after they finished; not dispatched. A parked handoff must \
                         name an experiment that has not been resumed on.",
                        p.experiments.join(", ")
                    )
                } else {
                    format!(
                        "resume: every parked experiment finished, but dispatching the task \
                         failed {tries} times; left blocked for the lead."
                    )
                };
                if let Err(e) = backend.note(&p.task, &note).await {
                    out.push(Outcome::Error {
                        task: p.task,
                        error: format!("adding a note: {e:#}"),
                    });
                    continue;
                }
                record
                    .tasks
                    .entry(p.task.clone())
                    .or_default()
                    .noted
                    .insert(p.handoff.clone());
                write_record(&dir, &record)?;
            }
            out.push(if stale {
                Outcome::Stale { task: p.task }
            } else {
                Outcome::GaveUp { task: p.task }
            });
            continue;
        }
        // Asked before a try is counted: a refusal about this caller must
        // not use up the tries of the callers that may dispatch it.
        if let Some(why) = backend.out_of_scope() {
            out.push(Outcome::OutOfScope { task: p.task, why });
            continue;
        }
        // Also before a try is counted: another client, or this one once
        // its environment has the role's token, may dispatch it; or the lead
        // dispatches it with its role.
        if let Some(o) = role_outcome(backend, &p) {
            let (note, key) = role_note(&o, &p.handoff);
            if !tr.noted.contains(&key) {
                if let Err(e) = backend.note(&p.task, &note).await {
                    out.push(Outcome::Error {
                        task: p.task,
                        error: format!("adding a note: {e:#}"),
                    });
                    continue;
                }
                record
                    .tasks
                    .entry(p.task.clone())
                    .or_default()
                    .noted
                    .insert(key);
                write_record(&dir, &record)?;
            }
            out.push(o);
            continue;
        }
        // Counted before dispatching, so a run that stops here still counts.
        tr.tries.insert(p.handoff.clone(), tries + 1);
        write_record(&dir, &record)?;
        match backend.dispatch(&p.task, p.role.as_deref()).await {
            Ok(job) => {
                let tr = record.tasks.entry(p.task.clone()).or_default();
                tr.resumed.extend(p.experiments.iter().cloned());
                write_record(&dir, &record)?;
                out.push(Outcome::Dispatched { task: p.task, job });
            }
            Err(e) => out.push(Outcome::NotDispatched {
                task: p.task,
                error: format!("{e:#}"),
            }),
        }
    }
    Ok(Some(out))
}

/// `autobahn-client resume --dry-run`: each parked task's experiment states
/// ([`Outcome::Waiting`] or [`Outcome::Unreadable`]) and, after it, the role
/// refusal a pass would give it once they finish ([`Outcome::RoleMissing`]
/// or [`Outcome::RoleRefused`]), whatever their states. Dispatches nothing,
/// adds no note and keeps no record.
pub async fn dry_run<B: Backend>(
    lab: &dyn Lab,
    backend: &B,
    project: &str,
) -> Result<Vec<Outcome>> {
    let (parked, errors) = backend.parked(project).await?;
    let mut out: Vec<Outcome> = errors
        .into_iter()
        .map(|(task, error)| Outcome::Error { task, error })
        .collect();
    for t in parked {
        let c = check(lab, &t.experiments);
        out.push(if c.unreadable.is_empty() {
            Outcome::Waiting {
                task: t.task.clone(),
                pending: c.pending,
            }
        } else {
            Outcome::Unreadable {
                task: t.task.clone(),
                errors: c.unreadable,
            }
        });
        out.extend(role_outcome(backend, &t));
    }
    Ok(out)
}

/// [`Backend`] on the autobahn server and this machine's dispatcher.
pub struct Live {
    pub tracker: Tracker,
    pub dispatcher: Arc<Dispatcher>,
    pub worker: String,
    pub repo_dir: PathBuf,
}

impl Backend for Live {
    async fn parked(&self, project: &str) -> Result<(Vec<Parked>, Vec<(String, String)>)> {
        let r: Value = self
            .tracker
            .call(
                "search_tasks",
                json!({
                    "project": project,
                    "label": LABEL,
                    "states": ["blocked"],
                    "limit": 200,
                    "detail": "full",
                }),
            )
            .await?;
        let mut out = Vec::new();
        let mut errors = Vec::new();
        for t in r["items"].as_array().into_iter().flatten() {
            let Some(task) = t["ref"].as_str() else {
                continue;
            };
            if !t["lease_holder"].is_null() {
                continue;
            }
            let h: Value = match self
                .tracker
                .call(
                    "list_handoffs",
                    json!({ "task": task, "limit": ROLE_LOOKBACK }),
                )
                .await
            {
                Ok(h) => h,
                Err(e) => {
                    errors.push((task.to_string(), format!("listing handoffs: {e:#}")));
                    continue;
                }
            };
            let items: Vec<Handoff> = match serde_json::from_value(h["items"].clone()) {
                Ok(i) => i,
                Err(e) => {
                    errors.push((task.to_string(), format!("reading handoffs: {e:#}")));
                    continue;
                }
            };
            let Some(latest) = items.first() else {
                continue;
            };
            let experiments = parked_experiments(&latest.body);
            if experiments.is_empty() {
                continue;
            }
            let missing_role = match (&latest.role, parked_role(&items)) {
                (Some(_), _) | (None, ParkedRole::None) => None,
                (None, ParkedRole::Role { role, handoff }) => {
                    Some(MissingRole::Earlier { role, handoff })
                }
                (None, ParkedRole::Unknown { read }) => Some(MissingRole::Unknown { read }),
            };
            out.push(Parked {
                task: task.to_string(),
                handoff: latest.id.clone(),
                experiments,
                role: latest.role.clone(),
                missing_role,
            });
        }
        Ok((out, errors))
    }

    async fn dispatch(&self, task: &str, role: Option<&str>) -> Result<String> {
        let job = self
            .dispatcher
            .dispatch_opts(
                task,
                &self.worker,
                &self.repo_dir,
                crate::dispatch::JobOptions {
                    require_env: true,
                    no_session: true,
                    role: role.map(str::to_string),
                    ..Default::default()
                },
            )
            .await?;
        for w in &job.warnings {
            eprintln!("resume: dispatch warning: {w}");
        }
        Ok(job.id)
    }

    async fn note(&self, task: &str, note: &str) -> Result<()> {
        let _: Value = self
            .tracker
            .call("log_progress", json!({ "task": task, "note": note }))
            .await?;
        Ok(())
    }

    fn out_of_scope(&self) -> Option<String> {
        self.dispatcher.scope_refusal(&self.worker)
    }

    fn role_refusal(&self, role: &str) -> Option<String> {
        self.dispatcher.role_refusal(&self.worker, role)
    }
}

/// [`Lab`] whose calls, on a multi-thread runtime, tell the runtime the
/// thread blocks, so a slow `systemslab` CLI does not hold up other tasks
/// of a running MCP client.
struct Blocking<'a>(&'a dyn Lab);

impl Lab for Blocking<'_> {
    fn state(&self, id: &str) -> Result<String> {
        use tokio::runtime::{Handle, RuntimeFlavor};
        match Handle::try_current().map(|h| h.runtime_flavor()) {
            Ok(RuntimeFlavor::MultiThread) => tokio::task::block_in_place(|| self.0.state(id)),
            _ => self.0.state(id),
        }
    }
}

/// One pass of [`resume`] for each project in the current client.toml's
/// `[resume.projects]`, as the running MCP client makes it: the project's
/// worker and repository from its table, the server and the dispatcher of
/// the client, and `token`, the client's own (the one its `dispatch` tool
/// acts with). A project whose worker cannot be dispatched (unknown, not
/// headless, or missing an environment variable it needs) is an `Err` and
/// counts no try. Returns `(project, result)` per project, in key order.
pub async fn resume_configured(
    dispatcher: &Arc<Dispatcher>,
    token: &str,
    state_dir: &Path,
) -> Vec<(String, Result<Option<Vec<Outcome>>>)> {
    let cfg = dispatcher.current_config();
    let mut out = Vec::new();
    for (key, p) in &cfg.resume.projects {
        let project = key.to_ascii_uppercase();
        let r = async {
            cfg.check_dispatch(&p.worker)
                .with_context(|| format!("[resume.projects.{key}] worker"))?;
            dispatcher.require_env(&p.worker)?;
            let lab = SystemslabCli {
                program: p.systemslab.clone().unwrap_or_else(|| "systemslab".into()),
                url: p.systemslab_url.clone(),
                ..Default::default()
            };
            let live = Live {
                tracker: Tracker::new(&dispatcher.server(), token),
                dispatcher: dispatcher.clone(),
                worker: p.worker.clone(),
                repo_dir: p.repo.clone(),
            };
            resume(&Blocking(&lab), &live, state_dir, &project).await
        }
        .await;
        out.push((project, r));
    }
    out
}

/// The running MCP client's loop (docs/design.md, "Experiments"): a
/// [`resume_configured`] pass now, then one every `[resume]
/// interval_minutes` of the current client.toml (`every` overrides it, for
/// tests). With the interval 0 no pass runs, and the config is read again
/// after [`crate::config::DEFAULT_RESUME_INTERVAL_MINUTES`]. Each outcome
/// is logged. A pass also dispatches the next slot of each attempt group
/// ([`crate::groups::resume_groups`]). Never returns; run it in a task of its own, never in a
/// dispatched worker's client.
pub async fn resume_configured_every(
    dispatcher: Arc<Dispatcher>,
    token: String,
    state_dir: PathBuf,
    every: Option<std::time::Duration>,
) {
    let off = std::time::Duration::from_secs(crate::config::DEFAULT_RESUME_INTERVAL_MINUTES * 60);
    loop {
        let interval = every.or_else(|| dispatcher.current_config().resume.interval());
        if interval.is_some() {
            for (project, r) in resume_configured(&dispatcher, &token, &state_dir).await {
                match r {
                    // The client's default filter is `warn`: a skip, a
                    // dispatch and every failure show at that level; only
                    // `Waiting` lines need `RUST_LOG=info`.
                    Ok(None) => {
                        tracing::warn!("resume {project}: another run holds its lock; skipped")
                    }
                    Ok(Some(outcomes)) => {
                        for o in &outcomes {
                            let line = describe(&project, o);
                            if matches!(o, Outcome::Waiting { .. }) {
                                tracing::info!("{line}");
                            } else {
                                tracing::warn!("{line}");
                            }
                        }
                    }
                    Err(e) => tracing::warn!("resume {project}: {e:#}"),
                }
            }
            // The next slot of each attempt group, for every project.
            crate::groups::resume_and_log(&dispatcher, &token).await;
        }
        tokio::time::sleep(interval.unwrap_or(off)).await;
    }
}

/// One line for an outcome of a pass over `project`.
pub fn describe(project: &str, o: &Outcome) -> String {
    let p = project;
    match o {
        Outcome::Waiting { task, pending } if pending.is_empty() => {
            format!("resume {p}: {task}: every experiment finished")
        }
        Outcome::Waiting { task, pending } => {
            let w: Vec<String> = pending.iter().map(|(i, s)| format!("{i} ({s})")).collect();
            format!("resume {p}: {task}: waiting on {}", w.join(", "))
        }
        Outcome::Unreadable { task, errors } => {
            let w: Vec<String> = errors.iter().map(|(i, e)| format!("{i} ({e})")).collect();
            format!(
                "resume {p}: {task}: could not read the state of {}",
                w.join(", ")
            )
        }
        Outcome::Error { task, error } => format!("resume {p}: {task}: {error}"),
        Outcome::Dispatched { task, job } => {
            format!("resume {p}: {task}: dispatched as job {job}")
        }
        Outcome::NotDispatched { task, error } => {
            format!("resume {p}: {task}: dispatch failed: {error}")
        }
        Outcome::Stale { task } => {
            format!("resume {p}: {task}: parked on finished experiments again; left for the lead")
        }
        Outcome::GaveUp { task } => {
            format!("resume {p}: {task}: dispatch failed {MAX_TRIES} times; left for the lead")
        }
        Outcome::OutOfScope { task, why } => {
            format!("resume {p}: {task}: left for another client: {why}")
        }
        Outcome::RoleRefused { task, role, why } => {
            format!("resume {p}: {task}: not dispatched with role {role}: {why}")
        }
        Outcome::RoleMissing {
            task,
            handoff,
            missing: MissingRole::Earlier { role, handoff: by },
        } => format!(
            "resume {p}: {task}: not dispatched: the latest handoff {handoff} has no role, but \
             {by} was parked by a job with role {role}"
        ),
        Outcome::RoleMissing {
            task,
            handoff,
            missing: MissingRole::Unknown { read },
        } => format!(
            "resume {p}: {task}: not dispatched: the latest handoff {handoff} has no role, and \
             none of the latest {read} handoffs says whether a role job parked the task"
        ),
    }
}

/// `resume`'s exit status for a pass's outcomes: 1 when any task could not
/// be dispatched (also with its role), had an unreadable experiment state,
/// or failed, else 0.
pub fn exit_status(outcomes: &[Outcome]) -> i32 {
    let bad = outcomes.iter().any(|o| {
        matches!(
            o,
            Outcome::NotDispatched { .. }
                | Outcome::RoleRefused { .. }
                | Outcome::RoleMissing { .. }
                | Outcome::Unreadable { .. }
                | Outcome::Error { .. }
        )
    });
    i32::from(bad)
}

/// `autobahn-client resume`. Exit status 0 when the pass ran or was
/// skipped; 1 when it failed, a dispatch failed, the role of a parked job
/// cannot be used here, an experiment's state could not be read, or a task's
/// handoffs or note failed.
pub fn main(args: &[String]) -> i32 {
    use clap::Parser;
    /// Dispatch a project's parked experiment tasks again once SystemsLab
    /// reports every experiment they wait on as finished. A parked task is
    /// `blocked`, labelled `experiment`, unleased, and its latest handoff has
    /// `autobahn-park: systemslab <id>` lines. A running MCP client already
    /// does this for the projects in client.toml's `[resume.projects]`; this
    /// command runs one pass by hand, or from a timer for a machine with no
    /// client running (docs/design.md, "Experiments").
    #[derive(Parser)]
    #[command(name = "autobahn-client resume")]
    struct Args {
        /// Project key, e.g. AB.
        project: String,
        /// Worker to dispatch a finished task to. Default: the project's
        /// `[resume.projects.<PROJECT>] worker` in client.toml.
        #[arg(long)]
        worker: Option<String>,
        /// Repository checkout the job's worktree is made from. Default: the
        /// project's `[resume.projects.<PROJECT>] repo`, else the current
        /// directory.
        #[arg(long)]
        repo: Option<PathBuf>,
        /// Print the parked tasks, their experiments' states, and the role
        /// refusal a pass would give a task once they finish; dispatch
        /// nothing and keep no record.
        #[arg(long)]
        dry_run: bool,
        /// The `systemslab` binary. Default: the project's
        /// `[resume.projects.<PROJECT>] systemslab`, else `systemslab` on
        /// PATH.
        #[arg(long)]
        systemslab: Option<PathBuf>,
        /// SystemsLab instance. Default: the project's
        /// `[resume.projects.<PROJECT>] systemslab_url`, else the CLI's own
        /// (SYSTEMSLAB_URL). A timer's environment does not carry a shell's
        /// SYSTEMSLAB_URL.
        #[arg(long)]
        systemslab_url: Option<String>,
        /// autobahn-server base URL. Default: the config file's `server`,
        /// else http://127.0.0.1:7400.
        #[arg(long, env = "AUTOBAHN_URL")]
        server: Option<String>,
        /// Bearer token for the actor that dispatches.
        #[arg(long, env = "AUTOBAHN_TOKEN", hide_env_values = true)]
        token: Option<String>,
        /// Client config. Default: $AUTOBAHN_CONFIG, else
        /// ~/.config/autobahn/client.toml.
        #[arg(long)]
        config: Option<PathBuf>,
        /// The state directory. Default: $AUTOBAHN_STATE_DIR, else
        /// ~/.local/state/autobahn.
        #[arg(long, env = "AUTOBAHN_STATE_DIR")]
        state_dir: Option<PathBuf>,
    }
    let argv = std::iter::once("resume".to_string()).chain(args.iter().cloned());
    let a = match Args::try_parse_from(argv) {
        Ok(a) => a,
        Err(e) => {
            let _ = e.print();
            return if e.use_stderr() { 2 } else { 0 };
        }
    };
    let Some(token) = a.token.clone() else {
        eprintln!("resume: --token or AUTOBAHN_TOKEN is required");
        return 2;
    };
    let p = a.project.to_ascii_uppercase();
    let run = async move {
        let config_path = a.config.or_else(crate::config::Config::default_path);
        let config = match &config_path {
            Some(p) => crate::config::Config::load(p)?,
            None => crate::config::Config::default(),
        };
        let table = config.resume.project(&a.project).cloned();
        let worker = match (a.worker, &table) {
            (Some(w), _) => w,
            (None, Some(t)) => t.worker.clone(),
            (None, None) => bail!(
                "no --worker, and client.toml has no [resume.projects.{}] worker",
                a.project.to_ascii_uppercase()
            ),
        };
        let lab = SystemslabCli {
            program: a
                .systemslab
                .or_else(|| table.as_ref().and_then(|t| t.systemslab.clone()))
                .unwrap_or_else(|| "systemslab".into()),
            url: a
                .systemslab_url
                .or_else(|| table.as_ref().and_then(|t| t.systemslab_url.clone())),
            ..Default::default()
        };
        let server_pinned = a.server.is_some();
        let server = a
            .server
            .or_else(|| config.server.clone())
            .unwrap_or_else(|| "http://127.0.0.1:7400".to_string());
        let state_dir = match a.state_dir {
            Some(d) => d,
            None => PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?)
                .join(".local/state/autobahn"),
        };
        let repo_dir = match a.repo.or_else(|| table.as_ref().map(|t| t.repo.clone())) {
            Some(d) => d,
            None => std::env::current_dir().context("no current directory")?,
        };
        config.check_dispatch(&worker)?;
        let dispatcher = Dispatcher::with_options(
            config,
            server.clone(),
            state_dir.clone(),
            std::env::vars().collect(),
            None,
            crate::dispatch::Options {
                config_path,
                server_pinned,
                own_token: Some(token.clone()),
                ..Default::default()
            },
        );
        // A refusal here, before the lock, touches no task and counts no
        // try; dispatch's own check refuses each task (AB-154).
        if !a.dry_run {
            dispatcher.require_env(&worker)?;
        }
        let live = Live {
            tracker: Tracker::new(&server, &token),
            dispatcher,
            worker,
            repo_dir,
        };
        if a.dry_run {
            return dry_run(&lab, &live, &a.project).await.map(Some);
        }
        resume(&lab, &live, &state_dir, &a.project).await
    };
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("resume: building the runtime: {e}");
            return 1;
        }
    };
    match rt.block_on(run) {
        Ok(None) => {
            eprintln!("resume {p}: another run on this project holds its lock; skipped");
            0
        }
        Ok(Some(outcomes)) => {
            let status = exit_status(&outcomes);
            if outcomes.is_empty() {
                eprintln!("resume {p}: no parked experiment tasks");
            }
            for o in &outcomes {
                eprintln!("{}", describe(&p, o));
            }
            status
        }
        Err(e) => {
            eprintln!("resume {p}: {e:#}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "01a251ef-0000-7000-8000-000000000001";
    const B: &str = "01a251f1-0000-7000-8000-000000000002";

    #[test]
    fn park_lines_are_parsed_strictly() {
        let body = format!(
            "## Done\nsubmitted\n\n{PARK_PREFIX}{A}\n  {PARK_PREFIX}{}  \n{PARK_PREFIX}{A}\n\
             {PARK_PREFIX}not-an-id\nsee {PARK_PREFIX}{B} inline\n",
            B.to_ascii_uppercase()
        );
        assert_eq!(
            parked_experiments(&body),
            vec![A.to_string(), B.to_string()]
        );
        assert!(parked_experiments("no park lines").is_empty());
        assert!(parked_experiments(&format!("{PARK_PREFIX}{A} extra")).is_empty());
    }

    #[test]
    fn park_lines_in_a_fence_are_text() {
        let body = format!(
            "```\n{PARK_PREFIX}{A}\n```\n~~~~ text\n{PARK_PREFIX}{A}\n~~~\n\
             {PARK_PREFIX}{A}\n~~~~\n{PARK_PREFIX}{B}\n"
        );
        // The `~~~` line does not close a `~~~~` fence; `~~~~` does.
        assert_eq!(parked_experiments(&body), vec![B.to_string()]);
        let unclosed = format!("```rust\n{PARK_PREFIX}{A}\n");
        assert!(parked_experiments(&unclosed).is_empty());
    }

    #[test]
    fn the_drop_role_line_is_a_line_of_its_own_outside_a_fence() {
        assert!(has_drop_role_line(&format!(
            "## Done\n  {DROP_ROLE_LINE}  \n"
        )));
        for body in [
            format!("```\n{DROP_ROLE_LINE}\n```\n"),
            format!("say `{DROP_ROLE_LINE}`\n"),
            format!("{DROP_ROLE_LINE}, please\n"),
            "autobahn-role: integrator\n".to_string(),
        ] {
            assert!(!has_drop_role_line(&body), "{body}");
        }
    }

    /// A handoff with `id`, `body`, `role` and `drops_role`.
    fn handoff(id: &str, body: &str, role: Option<&str>, drops_role: bool) -> Handoff {
        Handoff {
            id: id.into(),
            task: "AB-1".into(),
            author: "alice".into(),
            body: body.into(),
            code: None,
            agent: None,
            group: None,
            role: role.map(str::to_string),
            drops_role,
            created_at: String::new(),
            review: None,
        }
    }

    /// AB-4670: the newest role job's parked handoff names the role, past
    /// later handoffs with no role, whatever ids they park on or none; a
    /// handoff that drops the role ends the look; a full window with neither
    /// is unknown.
    #[test]
    fn parked_role_looks_past_later_handoffs_to_a_drop() {
        let park = |ids: &[&str]| -> String {
            ids.iter().map(|i| format!("{PARK_PREFIX}{i}\n")).collect()
        };
        let role = |h: &str| ParkedRole::Role {
            role: "experimenter".into(),
            handoff: h.into(),
        };
        let by_job = handoff("h1", &park(&[A]), Some("experimenter"), false);
        assert_eq!(parked_role(std::slice::from_ref(&by_job)), role("h1"));
        for later in [park(&[A]), park(&[B]), park(&[A, B]), "## Done\n".into()] {
            let hs = [handoff("h2", &later, None, false), by_job.clone()];
            assert_eq!(parked_role(&hs), role("h1"), "{later}");
        }
        // A role job's handoff that does not park names no role.
        let hs = [handoff("h2", "## Done\n", Some("integrator"), false)];
        assert_eq!(parked_role(&hs), ParkedRole::None);
        // A drop ends the look, also on the latest handoff itself.
        for at in [0, 1] {
            let mut hs = vec![handoff("h3", &park(&[A]), None, false)];
            hs.insert(at, handoff("h2", &park(&[A]), None, true));
            hs.push(by_job.clone());
            assert_eq!(parked_role(&hs), ParkedRole::None, "{at}");
        }
        // A role job parking after the drop names its role again.
        let hs = [
            handoff("h3", &park(&[B]), Some("experimenter"), false),
            handoff("h2", &park(&[A]), None, true),
            by_job.clone(),
        ];
        assert_eq!(parked_role(&hs), role("h3"));
        let full: Vec<Handoff> = (0..ROLE_LOOKBACK)
            .map(|i| handoff(&format!("h{i}"), &park(&[A]), None, false))
            .collect();
        assert_eq!(
            parked_role(&full),
            ParkedRole::Unknown {
                read: ROLE_LOOKBACK
            }
        );
        assert_eq!(parked_role(&full[1..]), ParkedRole::None);
    }

    #[test]
    fn only_an_experiment_job_parks() {
        let body = format!("{PARK_PREFIX}{A}\n");
        assert_eq!(success_state(&body, true), "blocked");
        assert_eq!(success_state(&body, false), "review");
        assert_eq!(success_state("no park lines", true), "review");
    }

    #[test]
    fn labels_pick_experiment_tasks() {
        assert!(is_experiment(&json!({"labels": ["x", "experiment"]})));
        assert!(!is_experiment(&json!({"labels": ["experiments"]})));
        assert!(!is_experiment(&json!({})));
    }

    struct FakeLab(BTreeMap<String, String>);
    impl Lab for FakeLab {
        fn state(&self, id: &str) -> Result<String> {
            self.0.get(id).cloned().ok_or_else(|| anyhow!("not found"))
        }
    }

    #[derive(Default)]
    struct FakeBackend {
        parked: Vec<Parked>,
        list_errors: Vec<(String, String)>,
        fail: bool,
        fail_notes: std::sync::atomic::AtomicBool,
        dispatched: std::sync::Mutex<Vec<String>>,
        /// The role of each dispatch, in order.
        roles: std::sync::Mutex<Vec<Option<String>>>,
        notes: std::sync::Mutex<Vec<String>>,
        note_texts: std::sync::Mutex<Vec<String>>,
        out_of_scope: std::sync::Mutex<Option<String>>,
        role_refusal: std::sync::Mutex<Option<String>>,
    }
    impl Backend for FakeBackend {
        async fn parked(&self, _: &str) -> Result<(Vec<Parked>, Vec<(String, String)>)> {
            Ok((self.parked.clone(), self.list_errors.clone()))
        }
        async fn dispatch(&self, task: &str, role: Option<&str>) -> Result<String> {
            self.dispatched.lock().unwrap().push(task.into());
            self.roles.lock().unwrap().push(role.map(str::to_string));
            if self.fail {
                bail!("no slot");
            }
            Ok(format!("job-{task}"))
        }
        async fn note(&self, task: &str, note: &str) -> Result<()> {
            if self.fail_notes.load(std::sync::atomic::Ordering::SeqCst) {
                bail!("server down");
            }
            self.notes.lock().unwrap().push(task.into());
            self.note_texts.lock().unwrap().push(note.into());
            Ok(())
        }
        fn out_of_scope(&self) -> Option<String> {
            self.out_of_scope.lock().unwrap().clone()
        }
        fn role_refusal(&self, _: &str) -> Option<String> {
            self.role_refusal.lock().unwrap().clone()
        }
    }

    fn parked(handoff: &str, ids: &[&str]) -> Parked {
        Parked {
            task: "AB-1".into(),
            handoff: handoff.into(),
            experiments: ids.iter().map(|s| s.to_string()).collect(),
            role: None,
            missing_role: None,
        }
    }

    fn lab(states: &[(&str, &str)]) -> FakeLab {
        FakeLab(
            states
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect(),
        )
    }

    /// A `systemslab` that never answers: the pass returns once
    /// [`SystemslabCli::timeout`] passes, with the experiment unreadable, the
    /// project's lock is free again, and the CLI's child is killed with it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_hung_systemslab_times_out_and_frees_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("child.pid");
        let stub = dir.path().join("systemslab");
        crate::write_exe::write_exe(
            &stub,
            &format!(
                "#!/bin/sh\nsleep 300 &\necho $! > {}\nwait\n",
                pidfile.display()
            ),
        );
        let lab = SystemslabCli {
            program: stub,
            url: None,
            timeout: std::time::Duration::from_secs(1),
        };
        let b = FakeBackend {
            parked: vec![parked("h1", &[A])],
            ..Default::default()
        };
        let start = std::time::Instant::now();
        let out = resume(&Blocking(&lab), &b, dir.path(), "AB")
            .await
            .unwrap()
            .unwrap();
        assert!(
            start.elapsed() < std::time::Duration::from_secs(20),
            "{:?}",
            start.elapsed()
        );
        match &out[..] {
            [Outcome::Unreadable { errors, .. }] => {
                assert!(errors[0].1.contains("timed out"), "{errors:?}")
            }
            o => panic!("{o:?}"),
        }
        assert!(b.dispatched.lock().unwrap().is_empty());
        // The lock is free. Not at once: in this test process another
        // test's spawn can inherit the lock's descriptor between its fork and
        // its exec, for under a second when the suite runs in parallel. A
        // hung CLI without the timeout would hold it for 300 s.
        let lock = project_dir(dir.path(), "AB").join("lock");
        let t = std::time::Instant::now();
        while crate::procs::try_lock(&lock).unwrap().is_none() {
            assert!(
                t.elapsed() < std::time::Duration::from_secs(5),
                "the project lock is still held"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        // The stub's `sleep` child was in the killed group.
        let pid: i32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let gone = (0..100).any(|_| {
            // SAFETY: kill with signal 0 only checks the pid.
            let exists = unsafe { libc::kill(pid, 0) } == 0;
            // A killed `sleep` can stay a zombie for a while (seen once on
            // rack-ci's Linux VM; which process left it unreaped is not
            // known), and kill(pid, 0) still finds a zombie. A zombie has
            // stopped running. A `sleep` the kill missed is in state S.
            let zombie = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|s| {
                    s.rsplit_once(')')
                        .and_then(|(_, rest)| rest.split_whitespace().next().map(|st| st == "Z"))
                })
                .unwrap_or(false);
            let alive = exists && !zombie;
            if alive {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            !alive
        });
        assert!(gone, "sleep {pid} outlived the timeout");
    }

    #[tokio::test]
    async fn waits_until_every_experiment_is_terminal() {
        let dir = tempfile::tempdir().unwrap();
        let b = FakeBackend {
            parked: vec![parked("h1", &[A, B])],
            ..Default::default()
        };
        let out = resume(
            &lab(&[(A, "success"), (B, "pending")]),
            &b,
            dir.path(),
            "AB",
        )
        .await
        .unwrap()
        .unwrap();
        assert!(matches!(&out[0], Outcome::Waiting { .. }));
        assert!(b.dispatched.lock().unwrap().is_empty());
        let out = resume(
            &lab(&[(A, "success"), (B, "failure")]),
            &b,
            dir.path(),
            "AB",
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            out,
            vec![Outcome::Dispatched {
                task: "AB-1".into(),
                job: "job-AB-1".into()
            }]
        );
        // The same parked handoff, seen again (the job has not claimed the
        // task yet, or the worker re-parked on the same ids): not dispatched
        // twice, and the lead hears once.
        let all = lab(&[(A, "success"), (B, "failure")]);
        for _ in 0..2 {
            let out = resume(&all, &b, dir.path(), "AB").await.unwrap().unwrap();
            assert!(matches!(&out[0], Outcome::Stale { .. }), "{out:?}");
        }
        assert_eq!(b.dispatched.lock().unwrap().len(), 1);
        assert_eq!(b.notes.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_failing_dispatch_is_tried_max_tries_times() {
        let dir = tempfile::tempdir().unwrap();
        let b = FakeBackend {
            parked: vec![parked("h1", &[A])],
            fail: true,
            ..Default::default()
        };
        let l = lab(&[(A, "cancelled")]);
        for _ in 0..MAX_TRIES {
            let out = resume(&l, &b, dir.path(), "AB").await.unwrap().unwrap();
            assert!(matches!(&out[0], Outcome::NotDispatched { .. }));
        }
        for _ in 0..2 {
            let out = resume(&l, &b, dir.path(), "AB").await.unwrap().unwrap();
            assert!(matches!(&out[0], Outcome::GaveUp { .. }));
        }
        assert_eq!(b.dispatched.lock().unwrap().len(), MAX_TRIES as usize);
        assert_eq!(b.notes.lock().unwrap().len(), 1);
    }

    /// A pass whose caller may not dispatch the worker (an unattended
    /// lead's client, AB-3126) neither dispatches nor counts a try, so it
    /// cannot use up [`MAX_TRIES`] for the caller that may: after more
    /// refused passes than that, the next caller still dispatches.
    #[tokio::test]
    async fn a_pass_out_of_scope_counts_no_try() {
        let dir = tempfile::tempdir().unwrap();
        let b = FakeBackend {
            parked: vec![parked("h1", &[A])],
            out_of_scope: Some("refused: off the lead's subscription".to_string()).into(),
            ..Default::default()
        };
        let l = lab(&[(A, "success")]);
        for _ in 0..MAX_TRIES + 1 {
            let out = resume(&l, &b, dir.path(), "AB").await.unwrap().unwrap();
            assert!(
                matches!(&out[..], [Outcome::OutOfScope { why, .. }] if why.contains("refused")),
                "{out:?}"
            );
        }
        assert!(b.dispatched.lock().unwrap().is_empty());
        assert!(b.notes.lock().unwrap().is_empty());
        assert_eq!(
            exit_status(&[Outcome::OutOfScope {
                task: "AB-1".into(),
                why: "x".into()
            }]),
            0
        );
        *b.out_of_scope.lock().unwrap() = None;
        let out = resume(&l, &b, dir.path(), "AB").await.unwrap().unwrap();
        assert!(matches!(&out[..], [Outcome::Dispatched { .. }]), "{out:?}");
    }

    /// A task parked by a role job is dispatched with its role. While the
    /// role cannot be dispatched here, the task is refused with no dispatch
    /// and no try counted, and gets one note per parked handoff; once it can
    /// be, it is dispatched with the role.
    #[tokio::test]
    async fn a_parked_role_job_is_resumed_with_its_role_or_refused() {
        let dir = tempfile::tempdir().unwrap();
        let b = FakeBackend {
            parked: vec![Parked {
                role: Some("experimenter".into()),
                ..parked("h1", &[A])
            }],
            role_refusal: Some("EXPERIMENTER_TOKEN is not set".to_string()).into(),
            ..Default::default()
        };
        let l = lab(&[(A, "success")]);
        for _ in 0..MAX_TRIES + 1 {
            let out = resume(&l, &b, dir.path(), "AB").await.unwrap().unwrap();
            assert!(
                matches!(&out[..], [Outcome::RoleRefused { role, why, .. }]
                    if role == "experimenter" && why.contains("EXPERIMENTER_TOKEN")),
                "{out:?}"
            );
            assert_eq!(exit_status(&out), 1);
        }
        assert!(b.dispatched.lock().unwrap().is_empty());
        assert_eq!(b.notes.lock().unwrap().len(), 1);
        *b.role_refusal.lock().unwrap() = None;
        let out = resume(&l, &b, dir.path(), "AB").await.unwrap().unwrap();
        assert!(matches!(&out[..], [Outcome::Dispatched { .. }]), "{out:?}");
        assert_eq!(
            *b.roles.lock().unwrap(),
            vec![Some("experimenter".to_string())]
        );
    }

    /// AB-4670: a task whose latest parked handoff has no role, but an
    /// earlier one was parked by a role job, is refused: no dispatch, no try
    /// counted, one note per latest handoff naming both handoffs.
    #[tokio::test]
    async fn a_role_an_earlier_handoff_had_is_not_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let missing = MissingRole::Earlier {
            role: "experimenter".into(),
            handoff: "h1".into(),
        };
        let b = FakeBackend {
            parked: vec![Parked {
                missing_role: Some(missing.clone()),
                ..parked("h2", &[A])
            }],
            ..Default::default()
        };
        let l = lab(&[(A, "success")]);
        for _ in 0..MAX_TRIES + 1 {
            let out = resume(&l, &b, dir.path(), "AB").await.unwrap().unwrap();
            assert_eq!(
                out,
                vec![Outcome::RoleMissing {
                    task: "AB-1".into(),
                    handoff: "h2".into(),
                    missing: missing.clone(),
                }]
            );
            assert_eq!(exit_status(&out), 1);
            assert!(describe("AB", &out[0]).contains("h1"), "{out:?}");
        }
        assert!(b.dispatched.lock().unwrap().is_empty());
        assert_eq!(*b.notes.lock().unwrap(), vec!["AB-1".to_string()]);
        let notes = b.note_texts.lock().unwrap().clone();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(
            notes[0].contains("h1") && notes[0].contains("h2"),
            "{notes:?}"
        );
        assert!(notes[0].contains(DROP_ROLE_LINE), "{notes:?}");
        // No try was counted: once the role is no longer missing, the task
        // is dispatched.
        let b = FakeBackend {
            parked: vec![parked("h2", &[A])],
            ..Default::default()
        };
        let out = resume(&l, &b, dir.path(), "AB").await.unwrap().unwrap();
        assert!(matches!(&out[..], [Outcome::Dispatched { .. }]), "{out:?}");
    }

    /// AB-4670: `--dry-run` says which role refusal a pass would give, with
    /// the experiment states, also while one is pending, and dispatches and
    /// notes nothing.
    #[tokio::test]
    async fn a_dry_run_says_a_role_would_be_refused() {
        let missing = MissingRole::Earlier {
            role: "experimenter".into(),
            handoff: "h1".into(),
        };
        let b = FakeBackend {
            parked: vec![
                Parked {
                    missing_role: Some(missing.clone()),
                    ..parked("h2", &[A])
                },
                Parked {
                    task: "AB-2".into(),
                    role: Some("experimenter".into()),
                    ..parked("h3", &[B])
                },
                Parked {
                    task: "AB-3".into(),
                    ..parked("h4", &[A])
                },
            ],
            role_refusal: Some("EXPERIMENTER_TOKEN is not set".to_string()).into(),
            ..Default::default()
        };
        let l = lab(&[(A, "success"), (B, "running")]);
        let out = dry_run(&l, &b, "AB").await.unwrap();
        assert_eq!(
            out,
            vec![
                Outcome::Waiting {
                    task: "AB-1".into(),
                    pending: vec![],
                },
                Outcome::RoleMissing {
                    task: "AB-1".into(),
                    handoff: "h2".into(),
                    missing,
                },
                Outcome::Waiting {
                    task: "AB-2".into(),
                    pending: vec![(B.into(), "running".into())],
                },
                Outcome::RoleRefused {
                    task: "AB-2".into(),
                    role: "experimenter".into(),
                    why: "EXPERIMENTER_TOKEN is not set".into(),
                },
                Outcome::Waiting {
                    task: "AB-3".into(),
                    pending: vec![],
                },
            ]
        );
        assert_eq!(exit_status(&out), 1);
        assert!(b.dispatched.lock().unwrap().is_empty());
        assert!(b.notes.lock().unwrap().is_empty());
    }

    /// A task parked by a job with no role is dispatched with none, and the
    /// role check is not asked.
    #[tokio::test]
    async fn a_parked_job_with_no_role_is_resumed_with_none() {
        let dir = tempfile::tempdir().unwrap();
        let b = FakeBackend {
            parked: vec![parked("h1", &[A])],
            role_refusal: Some("not asked".to_string()).into(),
            ..Default::default()
        };
        let out = resume(&lab(&[(A, "success")]), &b, dir.path(), "AB")
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(&out[..], [Outcome::Dispatched { .. }]), "{out:?}");
        assert_eq!(*b.roles.lock().unwrap(), vec![None]);
    }

    /// A state that cannot be read (SystemsLab unreachable, an unknown or
    /// malformed id) is `Unreadable`, not `Waiting`, and is never
    /// dispatched. After UNREADABLE_NOTE_AFTER consecutive passes the lead
    /// gets one note; a failed note is sent again on the next pass. A pass
    /// that reads every state resets the count.
    #[test]
    fn unreadable_and_failed_tasks_exit_1() {
        let t = || "AB-1".to_string();
        let e = || vec![(A.to_string(), "not found".to_string())];
        assert_eq!(exit_status(&[]), 0);
        assert_eq!(
            exit_status(&[
                Outcome::Waiting {
                    task: t(),
                    pending: e()
                },
                Outcome::Stale { task: t() },
                Outcome::GaveUp { task: t() },
                Outcome::Dispatched {
                    task: t(),
                    job: "j".into()
                },
            ]),
            0
        );
        for o in [
            Outcome::Unreadable {
                task: t(),
                errors: e(),
            },
            Outcome::Error {
                task: t(),
                error: "x".into(),
            },
            Outcome::NotDispatched {
                task: t(),
                error: "x".into(),
            },
        ] {
            assert_eq!(exit_status(std::slice::from_ref(&o)), 1, "{o:?}");
        }
    }

    #[tokio::test]
    async fn unreadable_states_are_reported_and_noted_once() {
        use std::sync::atomic::Ordering::SeqCst;
        let dir = tempfile::tempdir().unwrap();
        let b = FakeBackend {
            parked: vec![parked("h1", &[A, B])],
            ..Default::default()
        };
        let one = lab(&[(A, "success")]);
        for _ in 0..UNREADABLE_NOTE_AFTER - 1 {
            let out = resume(&one, &b, dir.path(), "AB").await.unwrap().unwrap();
            assert!(
                matches!(&out[0], Outcome::Unreadable { errors, .. } if errors.len() == 1 && errors[0].0 == B),
                "{out:?}"
            );
        }
        assert!(b.notes.lock().unwrap().is_empty());
        // The note is due, and fails: an error for the task, sent again next
        // pass.
        b.fail_notes.store(true, SeqCst);
        let out = resume(&one, &b, dir.path(), "AB").await.unwrap().unwrap();
        assert!(matches!(&out[0], Outcome::Error { .. }), "{out:?}");
        b.fail_notes.store(false, SeqCst);
        for _ in 0..2 {
            let out = resume(&one, &b, dir.path(), "AB").await.unwrap().unwrap();
            assert!(matches!(&out[0], Outcome::Unreadable { .. }), "{out:?}");
        }
        assert_eq!(b.notes.lock().unwrap().len(), 1);
        assert!(b.dispatched.lock().unwrap().is_empty());
        // Readable again: the count is reset.
        let pending = lab(&[(A, "success"), (B, "running")]);
        let out = resume(&pending, &b, dir.path(), "AB")
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(&out[0], Outcome::Waiting { .. }), "{out:?}");
        let r = read_record(&project_dir(dir.path(), "AB")).unwrap();
        assert!(r.tasks["AB-1"].unreadable.is_empty());
    }

    /// A task whose handoffs cannot be listed, or whose note fails, is an
    /// error for that task; the pass goes on to the others.
    #[tokio::test]
    async fn one_task_failing_does_not_stop_the_pass() {
        let dir = tempfile::tempdir().unwrap();
        let mut stale = parked("h1", &[A]);
        stale.task = "AB-2".into();
        let b = FakeBackend {
            parked: vec![stale.clone(), parked("h2", &[B])],
            list_errors: vec![("AB-3".into(), "listing handoffs: 500".into())],
            ..Default::default()
        };
        {
            // AB-2 was already resumed on A: its note is due.
            let mut r = Record::default();
            r.tasks
                .entry("AB-2".into())
                .or_default()
                .resumed
                .insert(A.into());
            let d = project_dir(dir.path(), "AB");
            std::fs::create_dir_all(&d).unwrap();
            write_record(&d, &r).unwrap();
        }
        b.fail_notes
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let l = lab(&[(A, "success"), (B, "success")]);
        let out = resume(&l, &b, dir.path(), "AB").await.unwrap().unwrap();
        assert!(
            matches!(&out[0], Outcome::Error { task, .. } if task == "AB-3"),
            "{out:?}"
        );
        assert!(
            matches!(&out[1], Outcome::Error { task, .. } if task == "AB-2"),
            "{out:?}"
        );
        assert!(
            matches!(&out[2], Outcome::Dispatched { task, .. } if task == "AB-1"),
            "{out:?}"
        );
        let r = read_record(&project_dir(dir.path(), "AB")).unwrap();
        assert!(r.tasks["AB-2"].noted.is_empty());
    }
}
