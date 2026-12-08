//! Experiment tasks: tasks labelled `experiment`, answered by SystemsLab
//! runs (docs/design.md, "Experiments").
//!
//! - [`is_experiment`] picks the dispatch prompt (`autobahn-experiment`).
//! - A worker parks its task by writing `autobahn-park: systemslab <id>`
//!   lines in its handoff ([`parked_experiments`]). `dispatch::finish`
//!   releases a parked task to `blocked` instead of `review`.
//! - `autobahn-client resume <PROJECT>` ([`resume`], run from a timer)
//!   dispatches a parked task again once every experiment its latest
//!   handoff names is in a terminal state.
//!
//! One run of [`resume`]:
//!
//! 1. Takes `<state_dir>/experiments/<PROJECT>/lock`; another run on the
//!    same project exits.
//! 2. Lists the project's `blocked` tasks labelled `experiment` with no
//!    lease whose latest handoff has park lines ([`Backend::parked`]).
//! 3. For each, asks SystemsLab for every experiment's state. Any that is
//!    not terminal, or whose state cannot be read: the task waits.
//! 4. A task whose experiments were all resumed on before (a worker re-parked
//!    on finished experiments) is not dispatched: it gets one progress note
//!    for the lead.
//! 5. Otherwise it is dispatched, at most [`MAX_TRIES`] times per parked
//!    handoff; after that it gets one progress note and is left blocked.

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

/// A park line in a handoff: this prefix, then one experiment id.
pub const PARK_PREFIX: &str = "autobahn-park: systemslab ";

/// Dispatches per parked handoff before [`resume`] leaves the task to the
/// lead.
pub const MAX_TRIES: u32 = 3;

/// Whether a task (as `get_task` or `claim_task` returns it) has the
/// `experiment` label.
pub fn is_experiment(task: &Value) -> bool {
    task["labels"]
        .as_array()
        .is_some_and(|l| l.iter().any(|v| v.as_str() == Some(LABEL)))
}

/// A SystemsLab experiment id: a UUID, 8-4-4-4-12 hex digits.
pub fn is_experiment_id(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    parts.len() == 5
        && parts
            .iter()
            .zip([8, 4, 4, 4, 12])
            .all(|(p, n)| p.len() == n && p.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// The experiment ids in a handoff's park lines, in order, without
/// duplicates. A park line is a line that, trimmed, starts with
/// [`PARK_PREFIX`] and is followed by one experiment id; any other line is
/// ignored, so a malformed id does not park the task. Lines inside a fenced
/// code block (opened by a line starting with ```` ``` ```` or `~~~`) are
/// not park lines, so a handoff that quotes one does not park.
pub fn parked_experiments(body: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    // The open fence's character and length; it closes on a line of at
    // least as many of the same character (CommonMark).
    let mut fence: Option<(u8, usize)> = None;
    for l in body.lines() {
        let t = l.trim();
        let run = |c: u8| t.bytes().take_while(|&b| b == c).count();
        match fence {
            Some((c, n)) => {
                if run(c) >= n && t.bytes().all(|b| b == c) {
                    fence = None;
                }
                continue;
            }
            None => {
                let (bt, tl) = (run(b'`'), run(b'~'));
                if bt >= 3 {
                    fence = Some((b'`', bt));
                    continue;
                }
                if tl >= 3 {
                    fence = Some((b'~', tl));
                    continue;
                }
            }
        }
        if let Some(id) = t.strip_prefix(PARK_PREFIX) {
            let id = id.trim().to_ascii_lowercase();
            if is_experiment_id(&id) && !out.contains(&id) {
                out.push(id);
            }
        }
    }
    out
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
pub trait Lab {
    /// The experiment's state (`pending`, `success`, ...).
    fn state(&self, id: &str) -> Result<String>;
}

/// [`Lab`] through the `systemslab` CLI:
/// `systemslab api api/v1/experiment/<id>`, which prints the experiment as
/// JSON with a `state` field.
pub struct SystemslabCli {
    /// The `systemslab` binary. Default: `systemslab` on PATH.
    pub program: PathBuf,
    /// `--systemslab-url`; unset: the CLI's own default (`SYSTEMSLAB_URL`).
    pub url: Option<String>,
}

impl Default for SystemslabCli {
    fn default() -> Self {
        SystemslabCli {
            program: PathBuf::from("systemslab"),
            url: None,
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
        let out = cmd
            .args(["api", &format!("api/v1/experiment/{id}")])
            .stdin(std::process::Stdio::null())
            .output()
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

/// A parked task as [`resume`] needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parked {
    pub task: String,
    /// The parked handoff's id.
    pub handoff: String,
    pub experiments: Vec<String>,
}

/// [`resume`]'s calls to the server and the dispatcher. A trait so its
/// decisions are tested without either.
#[allow(async_fn_in_trait)]
pub trait Backend {
    /// The project's `blocked` experiment tasks with no lease whose latest
    /// handoff has park lines.
    async fn parked(&self, project: &str) -> Result<Vec<Parked>>;
    /// Dispatch the task; returns the job id.
    async fn dispatch(&self, task: &str) -> Result<String>;
    /// Add a progress note to the task.
    async fn note(&self, task: &str, note: &str) -> Result<()>;
}

/// What [`resume`] did with one parked task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Some experiment is not finished, or its state could not be read:
    /// `(id, state or error)` for each such experiment.
    Waiting {
        task: String,
        pending: Vec<(String, String)>,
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
    /// Parked handoffs the lead has been told about (stale or given up).
    #[serde(default)]
    pub noted: BTreeSet<String>,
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

/// Which parked experiments are not finished: `(id, state or error)`. Empty
/// means every one is terminal.
pub fn unfinished(lab: &dyn Lab, experiments: &[String]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for id in experiments {
        match lab.state(id) {
            Ok(s) if is_terminal(&s) => {}
            Ok(s) => out.push((id.clone(), s)),
            Err(e) => out.push((id.clone(), format!("{e:#}"))),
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
    for p in backend.parked(project).await? {
        let pending = unfinished(lab, &p.experiments);
        if !pending.is_empty() {
            out.push(Outcome::Waiting {
                task: p.task,
                pending,
            });
            continue;
        }
        let tr = record.tasks.entry(p.task.clone()).or_default();
        if p.experiments.iter().all(|e| tr.resumed.contains(e)) {
            if tr.noted.insert(p.handoff.clone()) {
                write_record(&dir, &record)?;
                let note = format!(
                    "resume: the latest handoff parks on {} again, and the task was already \
                     dispatched after they finished; not dispatched. A parked handoff must \
                     name an experiment that has not been resumed on.",
                    p.experiments.join(", ")
                );
                backend.note(&p.task, &note).await?;
            }
            out.push(Outcome::Stale { task: p.task });
            continue;
        }
        let tries = tr.tries.get(&p.handoff).copied().unwrap_or(0);
        if tries >= MAX_TRIES {
            if tr.noted.insert(p.handoff.clone()) {
                write_record(&dir, &record)?;
                let note = format!(
                    "resume: every parked experiment finished, but dispatching the task \
                     failed {tries} times; left blocked for the lead."
                );
                backend.note(&p.task, &note).await?;
            }
            out.push(Outcome::GaveUp { task: p.task });
            continue;
        }
        // Counted before dispatching, so a run that stops here still counts.
        tr.tries.insert(p.handoff.clone(), tries + 1);
        write_record(&dir, &record)?;
        match backend.dispatch(&p.task).await {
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

/// [`Backend`] on the autobahn server and this machine's dispatcher.
pub struct Live {
    pub tracker: Tracker,
    pub dispatcher: Arc<Dispatcher>,
    pub worker: String,
    pub repo_dir: PathBuf,
}

impl Backend for Live {
    async fn parked(&self, project: &str) -> Result<Vec<Parked>> {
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
        for t in r["items"].as_array().into_iter().flatten() {
            let Some(task) = t["ref"].as_str() else {
                continue;
            };
            if !t["lease_holder"].is_null() {
                continue;
            }
            let h: Value = self
                .tracker
                .call("list_handoffs", json!({ "task": task, "limit": 1 }))
                .await?;
            let Some(latest) = h["items"].as_array().and_then(|i| i.first()) else {
                continue;
            };
            let experiments = parked_experiments(latest["body"].as_str().unwrap_or(""));
            if experiments.is_empty() {
                continue;
            }
            out.push(Parked {
                task: task.to_string(),
                handoff: latest["id"].as_str().unwrap_or("").to_string(),
                experiments,
            });
        }
        Ok(out)
    }

    async fn dispatch(&self, task: &str) -> Result<String> {
        let job = self
            .dispatcher
            .dispatch(task, &self.worker, &self.repo_dir)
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
}

/// `autobahn-client resume`. Exit status 0 when the pass ran or was
/// skipped; 1 when it failed or a dispatch failed.
pub fn main(args: &[String]) -> i32 {
    use clap::Parser;
    /// Dispatch a project's parked experiment tasks again once SystemsLab
    /// reports every experiment they wait on as finished. A parked task is
    /// `blocked`, labelled `experiment`, unleased, and its latest handoff has
    /// `autobahn-park: systemslab <id>` lines. Meant to run from a timer
    /// (docs/design.md, "Experiments").
    #[derive(Parser)]
    #[command(name = "autobahn-client resume")]
    struct Args {
        /// Project key, e.g. AB.
        project: String,
        /// Worker to dispatch a finished task to.
        #[arg(long)]
        worker: String,
        /// Repository checkout the job's worktree is made from. Default: the
        /// current directory.
        #[arg(long)]
        repo: Option<PathBuf>,
        /// Print the parked tasks and their experiments' states; dispatch
        /// nothing and keep no record.
        #[arg(long)]
        dry_run: bool,
        /// The `systemslab` binary. Default: `systemslab` on PATH.
        #[arg(long)]
        systemslab: Option<PathBuf>,
        /// SystemsLab instance. Default: the CLI's own (SYSTEMSLAB_URL).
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
    let lab = SystemslabCli {
        program: a.systemslab.clone().unwrap_or_else(|| "systemslab".into()),
        url: a.systemslab_url.clone(),
    };
    let run = async move {
        let config_path = a.config.or_else(crate::config::Config::default_path);
        let config = match &config_path {
            Some(p) => crate::config::Config::load(p)?,
            None => crate::config::Config::default(),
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
        let repo_dir = match a.repo {
            Some(d) => d,
            None => std::env::current_dir().context("no current directory")?,
        };
        config.check_dispatch(&a.worker)?;
        let dispatcher = Dispatcher::with_options(
            config,
            server.clone(),
            state_dir.clone(),
            std::env::vars().collect(),
            None,
            crate::dispatch::Options {
                config_path,
                server_pinned,
                ..Default::default()
            },
        );
        let live = Live {
            tracker: Tracker::new(&server, &token),
            dispatcher,
            worker: a.worker,
            repo_dir,
        };
        if a.dry_run {
            let mut out = Vec::new();
            for t in live.parked(&a.project).await? {
                let pending = unfinished(&lab, &t.experiments);
                out.push(Outcome::Waiting {
                    task: t.task,
                    pending,
                });
            }
            return Ok(Some(out));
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
            let mut status = 0;
            if outcomes.is_empty() {
                eprintln!("resume {p}: no parked experiment tasks");
            }
            for o in outcomes {
                match o {
                    Outcome::Waiting { task, pending } if pending.is_empty() => {
                        eprintln!("resume {p}: {task}: every experiment finished")
                    }
                    Outcome::Waiting { task, pending } => {
                        let w: Vec<String> =
                            pending.iter().map(|(i, s)| format!("{i} ({s})")).collect();
                        eprintln!("resume {p}: {task}: waiting on {}", w.join(", "))
                    }
                    Outcome::Dispatched { task, job } => {
                        eprintln!("resume {p}: {task}: dispatched as job {job}")
                    }
                    Outcome::NotDispatched { task, error } => {
                        status = 1;
                        eprintln!("resume {p}: {task}: dispatch failed: {error}")
                    }
                    Outcome::Stale { task } => {
                        eprintln!(
                            "resume {p}: {task}: parked on finished experiments again; left for the lead"
                        )
                    }
                    Outcome::GaveUp { task } => {
                        eprintln!(
                            "resume {p}: {task}: dispatch failed {MAX_TRIES} times; left for the lead"
                        )
                    }
                }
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
        fail: bool,
        dispatched: std::sync::Mutex<Vec<String>>,
        notes: std::sync::Mutex<Vec<String>>,
    }
    impl Backend for FakeBackend {
        async fn parked(&self, _: &str) -> Result<Vec<Parked>> {
            Ok(self.parked.clone())
        }
        async fn dispatch(&self, task: &str) -> Result<String> {
            self.dispatched.lock().unwrap().push(task.into());
            if self.fail {
                bail!("no slot");
            }
            Ok(format!("job-{task}"))
        }
        async fn note(&self, task: &str, _: &str) -> Result<()> {
            self.notes.lock().unwrap().push(task.into());
            Ok(())
        }
    }

    fn parked(handoff: &str, ids: &[&str]) -> Parked {
        Parked {
            task: "AB-1".into(),
            handoff: handoff.into(),
            experiments: ids.iter().map(|s| s.to_string()).collect(),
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

    #[tokio::test]
    async fn waits_until_every_experiment_is_terminal() {
        let dir = tempfile::tempdir().unwrap();
        let b = FakeBackend {
            parked: vec![parked("h1", &[A, B])],
            ..Default::default()
        };
        let out = resume(&lab(&[(A, "success")]), &b, dir.path(), "AB")
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(&out[0], Outcome::Waiting { pending, .. } if pending.len() == 1 && pending[0].0 == B)
        );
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
}
