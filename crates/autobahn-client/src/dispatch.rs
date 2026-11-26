//! Headless workers. `dispatch` claims a task as the worker's actor, puts a
//! git worktree for it under the state directory, and starts the worker
//! there. It returns at once; a background task waits for the worker,
//! renews the lease while it runs, then commits and pushes what the worker
//! left and releases the task with the worker's handoff.
//!
//! Each worker runs in its own process group, and cancel, timeout and exit
//! all kill the whole group, so a wrapper script's children do not keep
//! running (and keep using the subscription) after the job ends.
//!
//! Jobs live in this process. If the client exits normally, running workers
//! are killed; if it is killed outright, they are orphaned. Either way the
//! lease expires and the task returns to ready; the worktree and log stay
//! on disk.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use autobahn_types::{AgentInfo, CodeRef, Handoff, NewHandoff};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::{Mutex, watch};

use crate::config::{Billing, Config, WorkerConfig};
use crate::git::{Repo, normalize_url};
use crate::tracker::Tracker;

/// Environment variables every worker gets, if set in the client process.
/// Everything else is dropped unless the worker config names it.
const BASE_ENV: &[&str] = &[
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

/// Lease taken for a worker; renewed while it runs.
const LEASE_MINUTES: i64 = 60;
const RENEW_EVERY: Duration = Duration::from_secs(10 * 60);
/// How much of the worker's log is used as the handoff when it wrote none.
const LOG_TAIL_BYTES: usize = 8 * 1024;
/// Handoff bodies are cut to this, under the server's 64 KiB limit.
const MAX_BODY: usize = 62 * 1024;
/// Largest prompt passed as a command-line argument. Linux limits a single
/// argument to 128 KiB; a longer prompt needs a stdin-mode command.
const MAX_ARG_PROMPT: usize = 96 * 1024;
/// Where the worker writes its handoff, relative to the worktree root. The
/// supervisor reads it and deletes it before committing, so it never lands
/// in the task's branch. A relative name, because a model given an absolute
/// path outside its working directory has written it as a relative one.
pub const HANDOFF_FILE: &str = ".autobahn-handoff.md";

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

struct Entry {
    job: Job,
    done: watch::Receiver<bool>,
    cancel: Option<tokio::sync::oneshot::Sender<()>>,
}

pub struct Dispatcher {
    config: Config,
    server: String,
    state_dir: PathBuf,
    /// The client process's environment, captured once. Workers get a
    /// filtered copy.
    parent_env: Vec<(String, String)>,
    machine: Option<String>,
    jobs: Mutex<BTreeMap<String, Entry>>,
}

#[derive(Deserialize)]
struct Claim {
    task: Value,
    latest_handoff: Option<Handoff>,
}

impl Dispatcher {
    pub fn new(
        config: Config,
        server: String,
        state_dir: PathBuf,
        parent_env: Vec<(String, String)>,
        machine: Option<String>,
    ) -> Arc<Self> {
        Arc::new(Self {
            config,
            server,
            state_dir,
            parent_env,
            machine,
            jobs: Mutex::new(BTreeMap::new()),
        })
    }

    pub fn workers(&self) -> Vec<WorkerInfo> {
        self.config
            .workers
            .iter()
            .map(|(name, w)| {
                let refused = w
                    .check(name, self.config.allow_api_billing)
                    .err()
                    .map(|e| e.to_string());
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

    /// Claim `task` as `worker` and start it in a new worktree of the
    /// repository at `repo_dir`. Returns the job as started.
    pub async fn dispatch(
        self: &Arc<Self>,
        task: &str,
        worker: &str,
        repo_dir: &Path,
    ) -> Result<Job> {
        let w = self.config.check_dispatch(worker)?.clone();
        let token = w.resolve_token(worker, &self.parent_env)?;
        let tracker = Arc::new(Tracker::new(&self.server, &token));
        let repo = Repo::open(repo_dir).await?;
        let agent = AgentInfo {
            agent: w.agent.clone(),
            model: w.model.clone(),
            session_id: None,
            machine: self.machine.clone(),
        };

        // One job per task. The server lets an actor renew its own lease,
        // so two dispatches of a task to workers sharing an actor would
        // both "claim" it; refuse here instead.
        if self
            .jobs
            .lock()
            .await
            .values()
            .any(|e| e.job.task.eq_ignore_ascii_case(task) && e.job.state == JobState::Running)
        {
            bail!("{task} already has a running job in this session");
        }
        let current: Value = tracker.call("get_task", json!({ "task": task })).await?;
        if let Some(holder) = current["task"]["lease_holder"].as_str() {
            bail!("{task} is leased by {holder}; it can be dispatched once released");
        }
        let prior_state = current["task"]["state"]
            .as_str()
            .unwrap_or("ready")
            .to_string();

        let id = new_job_id();
        let job_dir = self.state_dir.join("jobs").join(&id);
        std::fs::create_dir_all(&job_dir)
            .with_context(|| format!("creating {}", job_dir.display()))?;
        let claim: Claim = tracker
            .call(
                "claim_task",
                json!({ "task": task, "lease_minutes": LEASE_MINUTES, "agent": agent }),
            )
            .await?;
        let worktree = job_dir.join("worktree");
        let handoff_path = worktree.join(HANDOFF_FILE);
        let log = job_dir.join("worker.log");

        let started = self
            .prepare_and_spawn(
                &repo,
                &w,
                worker,
                task,
                &claim,
                &id,
                &worktree,
                &handoff_path,
                &log,
            )
            .await;
        let Spawned {
            child,
            branch,
            base,
            warnings,
        } = match started {
            Ok(x) => x,
            Err(e) => {
                // Give the task back, in the state it was in, so it does not
                // sit leased by a worker that never started.
                let state = match prior_state.as_str() {
                    "backlog" | "ready" | "review" | "blocked" => prior_state.as_str(),
                    _ => "ready",
                };
                let _: Result<Value> = tracker
                    .call(
                        "release_task",
                        json!({ "task": task, "state": state, "note": format!("dispatch failed: {e:#}") }),
                    )
                    .await;
                return Err(e);
            }
        };

        let job = Job {
            id: id.clone(),
            task: task.to_string(),
            worker: worker.to_string(),
            agent: w.agent.clone(),
            model: w.model.clone(),
            billing: w.billing,
            state: JobState::Running,
            branch,
            base,
            warnings,
            worktree: worktree.clone(),
            cleaned_up: false,
            repo: repo.root.clone(),
            log: log.clone(),
            exit_code: None,
            error: None,
            code: None,
            handoff: None,
        };
        let (done_tx, done_rx) = watch::channel(false);
        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
        self.jobs.lock().await.insert(
            id.clone(),
            Entry {
                job: job.clone(),
                done: done_rx,
                cancel: Some(cancel_tx),
            },
        );
        let timeout = Duration::from_secs(60 * w.timeout_minutes.unwrap_or(60).clamp(1, 24 * 60));
        let me = Arc::clone(self);
        tokio::spawn(async move {
            me.supervise(id, child, tracker, agent, timeout, cancel_rx, handoff_path)
                .await;
            let _ = done_tx.send(true);
        });
        Ok(job)
    }

    #[allow(clippy::too_many_arguments)]
    async fn prepare_and_spawn(
        &self,
        repo: &Repo,
        w: &WorkerConfig,
        worker: &str,
        task: &str,
        claim: &Claim,
        id: &str,
        worktree: &Path,
        handoff_path: &Path,
        log: &Path,
    ) -> Result<Spawned> {
        // Start from the latest handoff's commit when it is in this
        // repository, else from HEAD.
        let code = claim.latest_handoff.as_ref().and_then(|h| h.code.clone());
        let mut warnings = Vec::new();
        let mut base = "HEAD".to_string();
        let mut remote_branch = format!("task/{}", task.to_ascii_lowercase());
        let remote;
        if let Some(c) = &code {
            remote = find_remote(repo, &c.repo).await?;
            let refspec = c
                .branch
                .as_deref()
                .map(|b| format!("+refs/heads/{b}:refs/remotes/{remote}/{b}"));
            let mut args = vec!["fetch", "--quiet", "--", remote.as_str()];
            if let Some(r) = &refspec {
                args.push(r);
            }
            repo.git(&args).await?;
            base = c.commit.clone();
            if let Some(b) = &c.branch {
                remote_branch = b.clone();
            }
        } else {
            remote = default_remote(repo).await?;
        }
        let base_desc = match &code {
            Some(c) => format!("handoff commit {}", c.commit),
            None => {
                // A new task starts from the remote's default branch, not
                // from whatever the repository has checked out: a pickup
                // leaves it on the previous task's branch, and starting
                // there would stack unrelated work on it.
                match remote_default_branch(repo, &remote).await {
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
        let wt = worktree.to_str().context("worktree path is not UTF-8")?;
        repo.git(&["worktree", "add", "--quiet", "-b", &branch, wt, &base])
            .await?;
        if handoff_path.exists() {
            bail!(
                "{base} already has a file named {HANDOFF_FILE}; dispatch uses that name for the \
                 worker's handoff and deletes it before committing"
            );
        }
        repo.git(&["config", &format!("branch.{branch}.remote"), &remote])
            .await?;
        repo.git(&[
            "config",
            &format!("branch.{branch}.merge"),
            &format!("refs/heads/{remote_branch}"),
        ])
        .await?;

        let prompt = render_prompt(
            task,
            &claim.task,
            claim.latest_handoff.as_ref(),
            &branch,
            handoff_path,
        );
        let (program, args, stdin_prompt) = render_command(w, &prompt);
        if !stdin_prompt && prompt.len() > MAX_ARG_PROMPT {
            bail!(
                "the prompt is {} bytes, too long for a command-line argument; configure worker \
                 {worker} to read it from stdin (leave {{prompt}} out of its command)",
                prompt.len()
            );
        }
        let log_file = std::fs::File::create(log)?;
        let mut cmd = Command::new(&program);
        cmd.args(&args)
            .current_dir(worktree)
            .env_clear()
            .envs(self.worker_env(w))
            .env("AUTOBAHN_HANDOFF_PATH", handoff_path)
            .env(
                "AUTOBAHN_JOB_DIR",
                worktree.parent().context("worktree has no parent")?,
            )
            .stdout(Stdio::from(log_file.try_clone()?))
            .stderr(Stdio::from(log_file))
            .stdin(if stdin_prompt {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .process_group(0)
            .kill_on_drop(true);
        let mut child = cmd
            .spawn()
            .with_context(|| format!("starting worker {worker} ({program})"))?;
        // Written in the background: a worker that does not read stdin
        // would otherwise block dispatch once the pipe buffer fills.
        if stdin_prompt && let Some(mut si) = child.stdin.take() {
            tokio::spawn(async move {
                let _ = si.write_all(prompt.as_bytes()).await;
            });
        }
        Ok(Spawned {
            child,
            branch,
            base: base_desc,
            warnings,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn supervise(
        &self,
        id: String,
        mut child: tokio::process::Child,
        tracker: Arc<Tracker>,
        agent: AgentInfo,
        timeout: Duration,
        mut cancel: tokio::sync::oneshot::Receiver<()>,
        handoff_path: PathBuf,
    ) {
        let (task, worktree, log, repo_root, branch) = {
            let jobs = self.jobs.lock().await;
            let j = &jobs[&id].job;
            (
                j.task.clone(),
                j.worktree.clone(),
                j.log.clone(),
                j.repo.clone(),
                j.branch.clone(),
            )
        };
        let deadline = tokio::time::sleep(timeout);
        tokio::pin!(deadline);
        let mut renew = tokio::time::interval(RENEW_EVERY);
        renew.tick().await;
        let (exit_code, mut error) = loop {
            tokio::select! {
                status = child.wait() => {
                    // Anything the worker left running in its group goes too,
                    // before its files are committed.
                    kill_group(&mut child).await;
                    break match status {
                        Ok(s) if s.success() => (s.code(), None),
                        Ok(s) => (s.code(), Some(format!("worker exited with {s}"))),
                        Err(e) => (None, Some(format!("waiting for worker: {e}"))),
                    };
                }
                _ = &mut deadline => {
                    kill_group(&mut child).await;
                    break (None, Some(format!("worker timed out after {timeout:?}")));
                }
                _ = &mut cancel => {
                    kill_group(&mut child).await;
                    break (None, Some("canceled".to_string()));
                }
                _ = renew.tick() => {
                    let _: Result<Value> = tracker
                        .call("log_progress", json!({ "task": task, "note": "worker running" }))
                        .await;
                }
            }
        };

        // Take the handoff out of the worktree before anything is committed.
        let written = std::fs::read_to_string(&handoff_path).ok();
        let _ = std::fs::remove_file(&handoff_path);
        let body = handoff_body(written.as_deref(), &log, error.as_deref());
        let finished = finish(&worktree, &task, &tracker, &agent, body, error.is_none()).await;
        let mut cleaned_up = false;
        let (code, handoff) = match finished {
            Ok(x) => {
                // The work is pushed, so the worktree and the local branch
                // made for it are no longer needed. Leaving them would stop
                // anyone checking that branch out in the main repository.
                if error.is_none() {
                    cleaned_up = remove_worktree(&repo_root, &worktree, &branch)
                        .await
                        .is_ok();
                }
                (Some(x.0), x.1)
            }
            Err(e) => {
                let msg = match error {
                    Some(prev) => format!("{prev}; then {e:#}"),
                    None => format!("{e:#}"),
                };
                // The work could not be pushed. Still hand the task back,
                // without a commit, so it does not wait for the lease to
                // expire, and say where the work is.
                let fallback = NewHandoff {
                    body: cap(format!(
                        "**The worker's output could not be pushed:** {}\n\nIts worktree is {} \
                         on {}.\n\n{}",
                        truncated(&msg, 2048),
                        worktree.display(),
                        self.machine.as_deref().unwrap_or("this machine"),
                        handoff_body(written.as_deref(), &log, None)
                    )),
                    code: None,
                    agent: Some(agent.clone()),
                };
                let _: Result<Value> = tracker
                    .call(
                        "release_task",
                        json!({ "task": task, "state": "ready", "handoff": fallback }),
                    )
                    .await;
                error = Some(msg);
                (None, None)
            }
        };
        let mut jobs = self.jobs.lock().await;
        if let Some(entry) = jobs.get_mut(&id) {
            let j = &mut entry.job;
            j.exit_code = exit_code;
            j.state = if error.is_none() {
                JobState::Succeeded
            } else {
                JobState::Failed
            };
            j.error = error;
            j.cleaned_up = cleaned_up;
            j.code = code;
            j.handoff = handoff;
        }
    }

    pub async fn job(&self, id: &str) -> Result<Job> {
        let jobs = self.jobs.lock().await;
        Ok(jobs
            .get(id)
            .with_context(|| format!("no job {id:?} in this session"))?
            .job
            .clone())
    }

    pub async fn jobs(&self) -> Vec<Job> {
        self.jobs
            .lock()
            .await
            .values()
            .map(|e| e.job.clone())
            .collect()
    }

    /// Wait up to `timeout` for a job to finish, then return its state.
    pub async fn wait(&self, id: &str, timeout: Duration) -> Result<Job> {
        let mut done = {
            let jobs = self.jobs.lock().await;
            jobs.get(id)
                .with_context(|| format!("no job {id:?} in this session"))?
                .done
                .clone()
        };
        let _ = tokio::time::timeout(timeout, done.wait_for(|d| *d)).await;
        self.job(id).await
    }

    pub async fn cancel(&self, id: &str) -> Result<Job> {
        {
            let mut jobs = self.jobs.lock().await;
            let e = jobs
                .get_mut(id)
                .with_context(|| format!("no job {id:?} in this session"))?;
            if let Some(tx) = e.cancel.take() {
                let _ = tx.send(());
            }
        }
        self.wait(id, Duration::from_secs(60)).await
    }
}

/// Commit what the worker left, push it, and release the task with the
/// handoff: to `review` if the worker succeeded, else `ready`.
async fn finish(
    worktree: &Path,
    task: &str,
    tracker: &Tracker,
    agent: &AgentInfo,
    body: String,
    succeeded: bool,
) -> Result<(CodeRef, Option<Handoff>)> {
    // The worker controls this worktree's hooks, so git runs here without
    // billing variables in its environment.
    let repo = Repo::open(worktree).await?.without_billing_env();
    let branch = repo.branch().await?;
    let target = repo.push_target(&branch).await?;
    repo.commit_all(&branch, &format!("wip({task}): worker output"), true)
        .await?;
    repo.push(&target).await?;
    let code = CodeRef {
        repo: target.url.clone(),
        branch: Some(target.remote_branch.clone()),
        commit: repo.head().await?,
    };
    let handoff = NewHandoff {
        body,
        code: Some(code.clone()),
        agent: Some(agent.clone()),
    };
    let state = if succeeded { "review" } else { "ready" };
    let _: Value = tracker
        .call(
            "release_task",
            json!({ "task": task, "state": state, "handoff": handoff }),
        )
        .await?;
    let latest: Vec<Handoff> = tracker
        .call::<Value>("list_handoffs", json!({ "task": task, "limit": 1 }))
        .await
        .ok()
        .and_then(|v| serde_json::from_value(v["items"].clone()).ok())
        .unwrap_or_default();
    Ok((code, latest.into_iter().next()))
}

/// The handoff the worker wrote, or the tail of its log if it wrote none.
/// Capped at the server's limit.
fn handoff_body(written: Option<&str>, log: &Path, error: Option<&str>) -> String {
    let mut body = match written {
        Some(s) if !s.trim().is_empty() => s.to_string(),
        _ => {
            let log = std::fs::read(log).unwrap_or_default();
            let tail = &log[log.len().saturating_sub(LOG_TAIL_BYTES)..];
            format!(
                "The worker wrote no handoff. The end of its output:\n\n```\n{}\n```\n",
                String::from_utf8_lossy(tail)
            )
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
fn truncated(s: &str, max: usize) -> &str {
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
fn cap(body: String) -> String {
    if body.len() <= MAX_BODY {
        return body;
    }
    format!("{}\n\n(truncated)", truncated(&body, MAX_BODY - 16))
}

/// SIGKILL the worker's process group (it was started as its own group
/// leader), then reap the worker.
async fn kill_group(child: &mut tokio::process::Child) {
    if let Some(pid) = child.id() {
        // SAFETY: killpg has no memory-safety preconditions; a stale pid
        // fails with ESRCH, which is ignored.
        unsafe {
            libc::killpg(pid as libc::pid_t, libc::SIGKILL);
        }
    }
    let _ = child.kill().await;
}

struct Spawned {
    child: tokio::process::Child,
    branch: String,
    base: String,
    warnings: Vec<String>,
}

/// The default branch of `remote` and its commit, after fetching it. Uses
/// `refs/remotes/<remote>/HEAD` when the clone recorded it, else asks the
/// remote with `ls-remote --symref`.
async fn remote_default_branch(repo: &Repo, remote: &str) -> Result<(String, String)> {
    let name = match repo
        .git(&[
            "symbolic-ref",
            "--short",
            "-q",
            &format!("refs/remotes/{remote}/HEAD"),
        ])
        .await
    {
        Ok(r) if !r.is_empty() => r
            .strip_prefix(&format!("{remote}/"))
            .unwrap_or(&r)
            .to_string(),
        _ => {
            let out = repo
                .git(&["ls-remote", "--symref", "--", remote, "HEAD"])
                .await?;
            out.lines()
                .find_map(|l| l.strip_prefix("ref: refs/heads/"))
                .and_then(|l| l.split_whitespace().next())
                .map(String::from)
                .context("the remote reports no default branch")?
        }
    };
    if !autobahn_types::valid_branch_name(&name) {
        bail!("default branch name {name:?} is not usable");
    }
    let refspec = format!("+refs/heads/{name}:refs/remotes/{remote}/{name}");
    repo.git(&["fetch", "--quiet", "--", remote, &refspec])
        .await?;
    let sha = repo
        .git(&[
            "rev-parse",
            "--verify",
            &format!("refs/remotes/{remote}/{name}"),
        ])
        .await?;
    Ok((name, sha))
}

/// The remote a worker with no handoff pushes to: the upstream remote of
/// the repository's current branch, else its only remote, else `origin`.
async fn default_remote(repo: &Repo) -> Result<String> {
    if let Ok(b) = repo.branch().await
        && let Ok(r) = repo
            .git(&["config", "--get", &format!("branch.{b}.remote")])
            .await
        && !r.is_empty()
        && r != "."
    {
        return Ok(r);
    }
    let remotes: Vec<String> = repo
        .git(&["remote"])
        .await?
        .lines()
        .map(String::from)
        .collect();
    match remotes.as_slice() {
        [only] => Ok(only.clone()),
        _ if remotes.iter().any(|r| r == "origin") => Ok("origin".into()),
        [] => bail!(
            "{} has no remote to push worker output to",
            repo.root.display()
        ),
        _ => bail!(
            "{} has several remotes and none is origin or the current branch's upstream",
            repo.root.display()
        ),
    }
}

/// Remove a job's worktree and the local branch it was created with.
async fn remove_worktree(repo_root: &Path, worktree: &Path, branch: &str) -> Result<()> {
    let repo = Repo::open(repo_root).await?;
    let wt = worktree.to_str().context("worktree path is not UTF-8")?;
    repo.git(&["worktree", "remove", "--force", wt]).await?;
    repo.git(&["branch", "--quiet", "-D", branch]).await?;
    Ok(())
}

async fn find_remote(repo: &Repo, url: &str) -> Result<String> {
    let want = normalize_url(url);
    for r in repo.git(&["remote"]).await?.lines() {
        if normalize_url(&repo.git(&["remote", "get-url", r]).await?) == want {
            return Ok(r.to_string());
        }
    }
    bail!("no remote of {} points at {url}", repo.root.display())
}

pub fn render_prompt(
    reference: &str,
    task: &Value,
    handoff: Option<&Handoff>,
    branch: &str,
    handoff_path: &Path,
) -> String {
    let field = |k: &str| task[k].as_str().unwrap_or("").trim().to_string();
    let mut p = format!(
        "You are working on task {reference}: {}\n\n",
        field("title")
    );
    let body = field("body");
    if !body.is_empty() {
        p.push_str(&format!("{body}\n\n"));
    }
    let acc = field("acceptance");
    if !acc.is_empty() {
        p.push_str(&format!("Acceptance criteria:\n{acc}\n\n"));
    }
    if let Some(h) = handoff {
        p.push_str(&format!(
            "The previous worker ({}) left this handoff. Read it before doing anything else.\n\n{}\n\n",
            h.author, h.body
        ));
    }
    p.push_str(&format!(
        "You are in a git worktree on branch {branch}. Commit your work with git as you go; \
         anything left uncommitted when you exit is committed for you. Do not push and do not \
         switch branches.\n\n\
         When you finish or stop, write a handoff to the file {HANDOFF_FILE} in the root of this \
         worktree ({}): markdown with the sections Goal, Done, Decisions (and why), Ruled out, \
         Left to do, Open questions, How to verify. Write it for a reader with none of your \
         context. Do not commit it; it is read and removed when you exit.\n",
        handoff_path.display()
    ));
    p
}

/// The program, its arguments, and whether the prompt goes to stdin.
pub fn render_command(w: &WorkerConfig, prompt: &str) -> (String, Vec<String>, bool) {
    let has_prompt = w.command.iter().any(|a| a.contains("{prompt}"));
    let model = w.model.clone().unwrap_or_default();
    let mut parts = w
        .command
        .iter()
        .map(|a| a.replace("{model}", &model).replace("{prompt}", prompt));
    let program = parts.next().unwrap_or_default();
    (program, parts.collect(), !has_prompt)
}

fn new_job_id() -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    format!(
        "{t:x}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    )
}
