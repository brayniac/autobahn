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
use autobahn_types::{
    AgentInfo, Attempt, AttemptOutcome, CodeRef, Handoff, NewAttempt, NewHandoff, TextSource,
    redact_repo_url,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::{Mutex, watch};

use crate::config::{Billing, Config, WorkerConfig};
use crate::git::{PushTarget, Repo, normalize_url};
use crate::shared_state::{self, Isolation, Snapshot};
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

/// Where an attempt that could not be uploaded is kept, in its job directory.
pub const PENDING_ATTEMPT_FILE: &str = "attempt.pending.json";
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
const LEASE_MINUTES: i64 = 60;
const RENEW_EVERY: Duration = Duration::from_secs(10 * 60);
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
const HANDOFF_FILE_BYTES: u64 = 4 * MAX_HANDOFF_BODY as u64;
/// Largest prompt passed as a command-line argument. Linux limits a single
/// argument to 128 KiB; a longer prompt needs a stdin-mode command.
const MAX_ARG_PROMPT: usize = 96 * 1024;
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
/// The rendered prompt, in the job directory.
pub const PROMPT_FILE: &str = "prompt.txt";
/// Directory in the job directory for the agent's own session record; the
/// worker command gets it as `{trajectory_dir}`.
pub const TRAJECTORY_DIR: &str = "trajectory";
/// The file in [`TRAJECTORY_DIR`] that holds the worker's stdout when its
/// config sets `trajectory_stdout`.
pub const TRAJECTORY_STDOUT_FILE: &str = "stdout.jsonl";
/// Largest diff uploaded with an attempt.
const MAX_ATTEMPT_DIFF: usize = 2 * 1024 * 1024;
/// Largest trajectory uploaded with an attempt.
const MAX_ATTEMPT_TRAJECTORY: usize = 16 * 1024 * 1024;
/// Largest attempt request body, under the server's 48 MiB limit.
const MAX_ATTEMPT_BODY: usize = 44 * 1024 * 1024;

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
    /// stays running until the upload succeeds or its tries end (at most
    /// 42 s of waits plus four requests of up to 120 s each), so a job that
    /// is no longer running has its attempt id, or a warning saying why not.
    pub attempt: Option<String>,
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
    /// The prompt as sent, kept here rather than read back from the job
    /// directory, which the worker can write to.
    prompt: String,
    /// Who wrote the text in the prompt.
    prompt_sources: Vec<TextSource>,
}

/// Set in a dispatched worker's environment to the job id.
pub const WORKER_ENV: &str = "AUTOBAHN_WORKER";

pub struct Dispatcher {
    config: Config,
    server: String,
    state_dir: PathBuf,
    /// The client process's environment, captured once. Workers get a
    /// filtered copy.
    parent_env: Vec<(String, String)>,
    machine: Option<String>,
    /// Waits between retries of an attempt upload.
    retry_delays: Vec<Duration>,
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
        Self::with_retry_delays(
            config,
            server,
            state_dir,
            parent_env,
            machine,
            DEFAULT_UPLOAD_RETRY_DELAYS.to_vec(),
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
        Arc::new(Self {
            config,
            // Compared with the server a pending file names, so one spelling.
            server: server.trim_end_matches('/').to_string(),
            state_dir,
            parent_env,
            machine,
            retry_delays,
            jobs: Mutex::new(BTreeMap::new()),
        })
    }

    /// The user's free-text guidance on choosing a worker, if configured.
    pub fn dispatch_policy(&self) -> Option<&str> {
        self.config
            .dispatch_policy
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
    }

    pub fn workers(&self) -> Vec<WorkerInfo> {
        self.config
            .workers
            .iter()
            .map(|(name, w)| {
                let refused = w
                    .check(name, self.config.allow_api_billing)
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

        let current: Value = tracker.call("get_task", json!({ "task": task })).await?;
        // The server's ref for the task. It differs from `task` when `task`
        // uses a former project key (after `project-rename`) or other case;
        // the job, the prompt and a new branch's name use the current one.
        let typed = task;
        let task = current["task"]["ref"].as_str().unwrap_or(typed).to_string();
        let task = task.as_str();
        // One job per task. The server lets an actor renew its own lease,
        // so two dispatches of a task to workers sharing an actor would
        // both "claim" it; refuse here instead.
        if self.jobs.lock().await.values().any(|e| {
            e.job.state == JobState::Running
                && (e.job.task.eq_ignore_ascii_case(task) || e.job.task.eq_ignore_ascii_case(typed))
        }) {
            bail!("{task} already has a running job in this session");
        }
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
            base_commit,
            warnings,
            prompt,
            shared_before,
            push_target,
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
            base_commit,
            warnings,
            worktree: worktree.clone(),
            cleaned_up: false,
            repo: repo.root.clone(),
            log: log.clone(),
            exit_code: None,
            error: None,
            code: None,
            handoff: None,
            attempt: None,
        };
        // The prompt carries the task body and the latest handoff.
        let mut prompt_sources = Vec::new();
        if let Some(author) = claim.task["created_by"].as_str() {
            prompt_sources.push(TextSource {
                author: author.to_string(),
                model: None,
            });
        }
        if let Some(h) = &claim.latest_handoff {
            prompt_sources.push(TextSource {
                author: h.author.clone(),
                model: h.agent.as_ref().and_then(|a| a.model.clone()),
            });
        }
        let (done_tx, done_rx) = watch::channel(false);
        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
        self.jobs.lock().await.insert(
            id.clone(),
            Entry {
                job: job.clone(),
                done: done_rx,
                cancel: Some(cancel_tx),
                prompt,
                prompt_sources,
            },
        );
        let timeout = Duration::from_secs(60 * w.timeout_minutes.unwrap_or(60).clamp(1, 24 * 60));
        let me = Arc::clone(self);
        tokio::spawn(async move {
            me.supervise(
                id,
                child,
                tracker,
                agent,
                timeout,
                cancel_rx,
                handoff_path,
                shared_before,
                push_target,
            )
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
        // repository, else from HEAD. The handoff's branch, when it names
        // one, is kept even if the task's ref has changed since (a project
        // rename turns AB-12 into AUTOBAHN-12, and the work stays on
        // task/ab-12); only a task without one gets task/<current ref>.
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
        if branch.len() > shared_state::MAX_JOB_BRANCH_LEN {
            bail!(
                "branch name {branch:?} is over {} bytes; dispatch names a file after the branch's bytes in hex and must fit the 255-byte file name limit",
                shared_state::MAX_JOB_BRANCH_LEN
            );
        }
        let wt = worktree.to_str().context("worktree path is not UTF-8")?;
        // The checks that refuse a dispatch run before the worktree exists.
        // Later failures are cleaned up below.
        let prompt = render_prompt(task, &claim.task, claim.latest_handoff.as_ref());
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

        repo.git(&["worktree", "add", "--quiet", "-b", &branch, wt, &base])
            .await?;
        let spawned: Result<Spawned> = async {
            shared_state::register_job_branch(
                repo,
                &branch,
                &remote,
                &format!("refs/heads/{remote_branch}"),
            )
            .await?;
            repo.git(&["config", &format!("branch.{branch}.remote"), &remote])
                .await?;
            repo.git(&[
                "config",
                &format!("branch.{branch}.merge"),
                &format!("refs/heads/{remote_branch}"),
            ])
            .await?;

            // Fixed here, with git's normal precedence, before the worker can
            // change any config: finish pushes to this target.
            let push_target = repo.push_target(&branch).await?;
            let base_commit = Repo::open(worktree).await?.head().await?;
            let shared_before = Snapshot::take(repo).await?;
            let log_file = std::fs::File::create(log)?;
            let stdout = if w.trajectory_stdout {
                std::fs::File::create(trajectory_dir.join(TRAJECTORY_STDOUT_FILE))?
            } else {
                log_file.try_clone()?
            };
            let mut cmd = Command::new(&program);
            cmd.args(&args)
                .current_dir(worktree)
                .env_clear()
                .envs(self.worker_env(w))
                .envs(isolation.env())
                .env("AUTOBAHN_HANDOFF_PATH", handoff_path)
                .env("AUTOBAHN_JOB_DIR", job_dir)
                // Set after the allowlist so it cannot be dropped. The
                // client the worker starts reads it and refuses pickup,
                // checkpoint and dispatch (see mcp.rs).
                .env(WORKER_ENV, id)
                .stdout(Stdio::from(stdout))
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
                let p = prompt.clone();
                tokio::spawn(async move {
                    let _ = si.write_all(p.as_bytes()).await;
                });
            }
            Ok(Spawned {
                child,
                branch: branch.clone(),
                base: base_desc,
                base_commit,
                warnings,
                prompt,
                shared_before,
                push_target,
            })
        }
        .await;
        match spawned {
            Ok(spawned) => Ok(spawned),
            Err(e) => {
                // A failure after the worktree exists must not leave the
                // worktree, its branch or the branch config in the user's
                // repository.
                // Deleting the branch removes its config section; the unsets
                // cover a `remove_worktree` that failed before that.
                let cleanup = remove_worktree(&repo.root, worktree, &branch).await;
                for key in ["remote", "merge"] {
                    let _ = repo
                        .git(&["config", "--unset", &format!("branch.{branch}.{key}")])
                        .await;
                }
                forget_if_no_entries(repo, &branch).await;
                match cleanup {
                    Ok(()) => Err(e),
                    Err(c) => Err(e.context(format!(
                        "and removing the job's worktree and branch failed: {c:#}"
                    ))),
                }
            }
        }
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
        shared_before: Snapshot,
        push_target: PushTarget,
    ) {
        let (prompt, prompt_sources) = {
            let jobs = self.jobs.lock().await;
            (jobs[&id].prompt.clone(), jobs[&id].prompt_sources.clone())
        };
        let (task, worktree, log, repo_root, branch, base_commit, worker) = {
            let jobs = self.jobs.lock().await;
            let j = &jobs[&id].job;
            (
                j.task.clone(),
                j.worktree.clone(),
                j.log.clone(),
                j.repo.clone(),
                j.branch.clone(),
                j.base_commit.clone(),
                j.worker.clone(),
            )
        };
        // tokio's Child::id() is None once the child has been waited on, so
        // the group id is taken now, while it is still known.
        let pgid = child.id();
        let started = tokio::time::Instant::now();
        let deadline = tokio::time::sleep(timeout);
        tokio::pin!(deadline);
        let mut renew = tokio::time::interval(RENEW_EVERY);
        renew.tick().await;
        let (exit_code, mut error) = loop {
            tokio::select! {
                status = child.wait() => {
                    // Anything the worker left running in its group goes too,
                    // before its files are committed.
                    kill_group(pgid, &mut child).await;
                    break match status {
                        Ok(s) if s.success() => (s.code(), None),
                        Ok(s) => (s.code(), Some(format!("worker exited with {s}"))),
                        Err(e) => (None, Some(format!("waiting for worker: {e}"))),
                    };
                }
                _ = &mut deadline => {
                    kill_group(pgid, &mut child).await;
                    break (None, Some(format!("worker timed out after {timeout:?}")));
                }
                _ = &mut cancel => {
                    kill_group(pgid, &mut child).await;
                    break (None, Some("canceled".to_string()));
                }
                _ = renew.tick() => {
                    let _: Result<Value> = tracker
                        .call("log_progress", json!({ "task": task, "note": "worker running" }))
                        .await;
                }
            }
        };

        let duration = started.elapsed();
        // Take the handoff out of the worktree before anything is
        // committed. A directory there is removed with its contents;
        // remove_dir_all does not follow symlinks, at the top path or
        // inside the tree. If removal fails, the job fails. `finish` leaves
        // the path out of the commit either way and does not push a commit
        // that has it.
        let (written, written_note) = match read_regular_limited(
            &handoff_path,
            HANDOFF_FILE_BYTES + 1,
        ) {
            Some(b) if (b.len() as u64) > HANDOFF_FILE_BYTES => (
                None,
                Some(format!(
                    "The worker's handoff file was over {HANDOFF_FILE_BYTES} bytes and was not used."
                )),
            ),
            Some(b) => (String::from_utf8(b).ok(), None),
            None => (None, None),
        };
        match std::fs::symlink_metadata(&handoff_path) {
            Ok(m) if m.file_type().is_dir() => {
                if let Err(e) = std::fs::remove_dir_all(&handoff_path) {
                    error = Some(match error {
                        Some(prev) => format!(
                            "{prev}; then removing the handoff directory {}: {e}",
                            handoff_path.display()
                        ),
                        None => format!(
                            "removing the handoff directory {}: {e}",
                            handoff_path.display()
                        ),
                    });
                }
            }
            _ => {
                let _ = std::fs::remove_file(&handoff_path);
            }
        }
        // While the worktree still exists: it is removed below on success.
        let worktree_real = worktree.canonicalize().ok();
        let job_dir_real = worktree.parent().and_then(|p| p.canonicalize().ok());
        let job_dir = worktree.parent().map(Path::to_path_buf).unwrap_or_default();
        // The client's own git in the worktree uses the job's hooks, not
        // whatever the shared config names.
        let hooks = job_dir.join(shared_state::HOOKS_DIR);
        // Whether the recorded handoff is the worker's text alone. If the
        // worker wrote none, or the job failed, the body is (or starts with)
        // text this supervisor wrote, which must not be attributed to the
        // model in the attempt.
        let handoff_is_workers =
            error.is_none() && written.as_deref().is_some_and(|s| !s.trim().is_empty());
        let stdout_file = self
            .config
            .workers
            .get(&worker)
            .filter(|w| w.trajectory_stdout)
            .map(|_| job_dir.join(TRAJECTORY_DIR).join(TRAJECTORY_STDOUT_FILE));
        let body = handoff_body(
            written.as_deref(),
            &log,
            stdout_file.as_deref(),
            error.as_deref(),
            written_note.as_deref(),
        );
        // After the worker's group is gone. The note goes in the job's
        // warnings only: the body is recorded as the worker's handoff and
        // is already within the server's limit.
        let mut shared_notes = Vec::new();
        if let Ok(repo) = Repo::open(&repo_root).await
            && let Ok(after) = Snapshot::take(&repo).await
        {
            let changes = after.changes_since(&shared_before);
            if !changes.is_empty() {
                shared_notes.push(shared_state::report(&changes));
            }
            let recorded = after.record_only_since(&shared_before);
            if !recorded.is_empty() {
                shared_notes.push(shared_state::report_recorded(&recorded));
            }
            let removed = after.removed_since(&shared_before);
            if !removed.is_empty() {
                shared_notes.push(shared_state::report_removed(&removed));
            }
        }
        let attribution = self
            .config
            .workers
            .get(&worker)
            .and_then(|w| w.attribution_line());
        let finished = finish(
            &worktree,
            &hooks,
            attribution.as_deref(),
            &task,
            &tracker,
            &agent,
            body,
            error.is_none(),
            push_target,
        )
        .await;
        // Before the worktree is removed. Against the working tree, so work
        // that could not be committed is included.
        let diff = worktree_diff(&worktree, &hooks, &base_commit).await;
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
                    if cleaned_up && let Ok(repo) = Repo::open(&repo_root).await {
                        shared_state::forget_job_branch(&repo, &branch).await;
                    }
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
                        handoff_body(
                            written.as_deref(),
                            &log,
                            stdout_file.as_deref(),
                            None,
                            written_note.as_deref(),
                        )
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

        let mut attempt = NewAttempt {
            task: task.clone(),
            agent: agent.clone(),
            worker: Some(worker.clone()),
            outcome: if error.is_none() {
                AttemptOutcome::Succeeded
            } else {
                AttemptOutcome::Failed
            },
            error: error.as_deref().map(|e| truncated(e, 4000).to_string()),
            base_commit,
            code: code.clone(),
            handoff_id: handoff
                .as_ref()
                .filter(|_| handoff_is_workers)
                .map(|h| h.id.clone()),
            duration_ms: Some(duration.as_millis().min(u64::MAX as u128) as u64),
            prompt,
            prompt_sources,
            prompt_template: Some(PROMPT_TEMPLATE_NAME.to_string()),
            prompt_template_version: Some(prompt_template_version()),
            trajectory: None,
            trajectory_format: self
                .config
                .workers
                .get(&worker)
                .and_then(|w| w.trajectory_format.clone()),
            diff,
            idempotency_key: Some(format!(
                "{id}-{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            )),
        };
        let mut notes = Vec::new();
        match read_trajectory(
            &job_dir.join(TRAJECTORY_DIR),
            stdout_file.as_ref().map(|_| TRAJECTORY_STDOUT_FILE),
            &[
                (Some(worktree.clone()), WORKDIR_PLACEHOLDER),
                (worktree_real, WORKDIR_PLACEHOLDER),
                (Some(job_dir.clone()), JOBDIR_PLACEHOLDER),
                (job_dir_real, JOBDIR_PLACEHOLDER),
            ],
        ) {
            Ok(t) => attempt.trajectory = t,
            Err(why) => notes.push(why),
        }
        // JSON escaping can grow a trajectory several times over (control
        // bytes become \u00XX); drop it rather than lose the whole attempt
        // to the server's body limit.
        let size = serde_json::to_vec(&attempt).map(|v| v.len()).unwrap_or(0);
        if size > MAX_ATTEMPT_BODY && attempt.trajectory.is_some() {
            attempt.trajectory = None;
            notes.push(format!(
                "the trajectory was left out of the attempt: the request would be {size} bytes, \
                 over {MAX_ATTEMPT_BODY}"
            ));
        }
        // The job stays running until the upload succeeds or its tries end,
        // so "not running" means the attempt id is known.
        let recorded = upload_attempt(
            &tracker,
            &self.server,
            &attempt,
            &job_dir,
            &self.retry_delays,
            UploadMode::InJob,
        )
        .await;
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
            match recorded {
                Ok(a) => j.attempt = Some(a.id),
                Err(e) => j
                    .warnings
                    .push(format!("the attempt was not recorded on the server: {e:#}")),
            }
            j.warnings.extend(notes);
            j.warnings.extend(shared_notes);
        }
    }

    /// Upload every pending attempt under the state directory: ones an
    /// earlier run could not upload, and ones another client on this
    /// directory is uploading now (the idempotency key makes the second send
    /// return the stored attempt). Returns the ids recorded. A file that
    /// still fails, one written for another server, and one the server
    /// answers 403 or 404 (it may be the wrong server or token) stay for a
    /// later start; one that does not parse, or that the server refuses for
    /// good, is moved to `attempt.rejected.json`.
    pub async fn resume_pending_attempts(&self) -> Vec<String> {
        let mut recorded = Vec::new();
        let Ok(dirs) = std::fs::read_dir(self.state_dir.join("jobs")) else {
            return recorded;
        };
        for dir in dirs.flatten().map(|e| e.path()) {
            clean_stale_tmp(&dir);
            let file = dir.join(PENDING_ATTEMPT_FILE);
            if !file.is_file() {
                continue;
            }
            let attempt = match std::fs::read(&file)
                .map_err(anyhow::Error::from)
                .and_then(|b| parse_pending(&b))
            {
                Ok((server, a)) => {
                    if server.trim_end_matches('/') != self.server {
                        tracing::warn!(
                            "{}: written for {server}, this client uses {}; left",
                            file.display(),
                            self.server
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
            let token = attempt
                .worker
                .as_deref()
                .and_then(|w| self.config.workers.get(w).map(|cfg| (w, cfg)))
                .map(|(w, cfg)| cfg.resolve_token(w, &self.parent_env));
            let tracker = match token {
                Some(Ok(t)) => Tracker::new(&self.server, &t),
                Some(Err(e)) => {
                    tracing::warn!("{}: no token for the worker: {e:#}", file.display());
                    continue;
                }
                None => {
                    tracing::warn!("{}: its worker is not in the config", file.display());
                    continue;
                }
            };
            match upload_attempt(
                &tracker,
                &self.server,
                &attempt,
                &dir,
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

/// Where an upload is made from: the finishing job, or the resume at client
/// start.
#[derive(Clone, Copy, PartialEq, Eq)]
enum UploadMode {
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
fn parse_pending(bytes: &[u8]) -> Result<(String, NewAttempt)> {
    let f: PendingFile = serde_json::from_slice(bytes)?;
    Ok((f.server, f.attempt))
}

/// Remove `attempt.pending.json.*.tmp` files older than ten minutes (a
/// writer that died between write and rename; a live writer's is seconds
/// old).
fn clean_stale_tmp(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if !(name.starts_with("attempt.pending.json.") && name.ends_with(".tmp")) {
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
/// `PENDING_ATTEMPT_FILE` in `job_dir` (unless it is already there), so a
/// client that exits during the upload leaves it for the next start. After a
/// failure it is sent again after each of `delays`; the file is removed once
/// the server has it. Every request carries the attempt's idempotency key,
/// so a retry after a timeout that did reach the server returns the attempt
/// already stored. A refusal a retry cannot change moves the file to
/// `REJECTED_ATTEMPT_FILE`.
async fn upload_attempt(
    tracker: &Tracker,
    server: &str,
    attempt: &NewAttempt,
    job_dir: &Path,
    delays: &[Duration],
    mode: UploadMode,
) -> Result<Attempt> {
    let pending = job_dir.join(PENDING_ATTEMPT_FILE);
    let save_error = if pending.exists() {
        None
    } else {
        write_pending(&pending, server, attempt).err()
    };
    if let Some(w) = &save_error {
        tracing::warn!("could not save {}: {w:#}", pending.display());
    }
    let mut tries = 0;
    loop {
        let err = match tracker.post("/api/attempts", attempt).await {
            Ok(a) => {
                let _ = std::fs::remove_file(&pending);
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
            let _ = std::fs::rename(&pending, job_dir.join(REJECTED_ATTEMPT_FILE));
            return Err(err.context(format!(
                "moved to {}; not sent again",
                job_dir.join(REJECTED_ATTEMPT_FILE).display()
            )));
        }
        let Some(delay) = delays.get(tries) else {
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
fn write_pending(path: &Path, server: &str, attempt: &NewAttempt) -> Result<()> {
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

/// Commit what the worker left, push it, and release the task with the
/// handoff: to `review` if the worker succeeded, else `ready`.
#[allow(clippy::too_many_arguments)]
async fn finish(
    worktree: &Path,
    hooks: &Path,
    attribution: Option<&str>,
    task: &str,
    tracker: &Tracker,
    agent: &AgentInfo,
    body: String,
    succeeded: bool,
    target: PushTarget,
) -> Result<(CodeRef, Option<Handoff>)> {
    // The worker controls this worktree's hooks, so git runs here without
    // billing variables in its environment.
    let repo = Repo::open(worktree)
        .await?
        .without_billing_env()
        .with_hooks_path(hooks.to_path_buf());
    let branch = repo.branch().await?;
    // Whatever is left at the handoff path (a directory the client could
    // not remove, or one a process outside the worker's group recreated)
    // is left out of the commit. A base containing it would make every
    // later dispatch of the task fail, so the commit is checked, and that
    // commit, not HEAD, is what is pushed.
    let mut message = format!("wip({task}): worker output");
    if let Some(a) = attribution {
        message.push_str("\n\n");
        message.push_str(a);
    }
    repo.commit_all(&branch, &message, true, &[HANDOFF_FILE])
        .await?;
    let tip = repo.head().await?;
    if repo
        .git(&[
            "--no-replace-objects",
            "cat-file",
            "-e",
            &format!("{tip}:{HANDOFF_FILE}"),
        ])
        .await
        .is_ok()
    {
        bail!("commit {tip} has {HANDOFF_FILE} (a hook or another process added it); not pushing");
    }
    // The commit is WIP on a task branch; review and CI gate the merge. The
    // repository's pre-push gate (a cold build in a fresh worktree can pass
    // the git timeout) is not run here.
    // `target` (remote name and branch) was fixed at spawn; the remote's URL
    // is checked against the one read then before pushing.
    let url_now = repo
        .git(&["remote", "get-url", &target.remote])
        .await
        .map(|u| redact_repo_url(&u))
        .ok();
    if url_now.as_deref() != Some(target.url.as_str()) {
        bail!(
            "remote {} is gone or its URL changed during the job; not pushing",
            target.remote
        );
    }
    repo.push_no_verify(&target, &tip).await?;
    let code = CodeRef {
        repo: target.url.clone(),
        branch: Some(target.remote_branch.clone()),
        commit: tip,
    };
    let handoff = NewHandoff {
        body: body.clone(),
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
    Ok((code, mine))
}

/// `git diff` from `base` to the worktree's files, capped. External diff
/// drivers and textconv are off: the worker controls the worktree's config.
async fn worktree_diff(worktree: &Path, hooks: &Path, base: &str) -> Option<String> {
    let repo = Repo::open(worktree)
        .await
        .ok()?
        .without_billing_env()
        .with_hooks_path(hooks.to_path_buf());
    // Untracked files left behind when finish could not commit would not
    // show otherwise. They are added as intent-to-add to a copy of the
    // index, so a worktree kept for inspection keeps its index as it was.
    let index = repo
        .git(&["rev-parse", "--path-format=absolute", "--git-path", "index"])
        .await
        .ok()?;
    // Absolute: git resolves GIT_INDEX_FILE after `-C <worktree>`.
    let copy = std::path::absolute(worktree.parent()?.join("diff.index")).ok()?;
    std::fs::copy(&index, &copy).ok()?;
    let repo = repo.with_index_file(copy.clone());
    let _ = repo.git(&["add", "--all", "--intent-to-add"]).await;
    // Prefixes, colour, rename detection, algorithm, context, file order,
    // path quoting, file modes, blob ids, submodules and external drivers
    // are set here rather than taken from the user's or the worktree's
    // config.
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
            "--ignore-submodules=none",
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
                "the trajectory was left out of the attempt: {name}: not a regular file, or \
                 unreadable"
            )
        })?;
        if (bytes.len() as u64) > remaining {
            return Err(format!(
                "the trajectory was left out of the attempt: its files grew after they were \
                 listed, over the limit of {cap} bytes (reading {name})"
            ));
        }
        read_so_far += bytes.len() as u64;
        let text = String::from_utf8(bytes).map_err(|_| {
            format!("the trajectory was left out of the attempt: {name}: not UTF-8")
        })?;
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
            "the trajectory was left out of the attempt: {total} bytes, over \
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
            "the trajectory was left out of the attempt: {} bytes once joined and with \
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
fn read_regular_limited(p: &Path, limit: u64) -> Option<Vec<u8>> {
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
    let v = lines.rev().find_map(|l| {
        let v: serde_json::Value = serde_json::from_str(l).ok()?;
        (v["type"] == "result").then_some(v)
    })?;
    Some(match v["result"].as_str() {
        Some(r) => r.to_string(),
        None => format!(
            "Claude Code ended with {}",
            v["subtype"].as_str().unwrap_or("no subtype")
        ),
    })
}

/// The handoff the worker wrote. If it wrote none (or its handoff file was
/// too long to use, in which case `written_note` replaces the first
/// sentence): the tail of `log`, preceded,
/// when `stdout` is given, by the `result` text of its last result line, or
/// `Claude Code ended with <subtype>` if that line has no `result`, or the
/// tail of `stdout` if it has no result line or is not a regular file.
/// Capped at the server's limit.
fn handoff_body(
    written: Option<&str>,
    log: &Path,
    stdout: Option<&Path>,
    error: Option<&str>,
    written_note: Option<&str>,
) -> String {
    let mut body = match written {
        Some(s) if !s.trim().is_empty() => s.to_string(),
        _ => {
            let lead = written_note.unwrap_or("The worker wrote no handoff.");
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
async fn kill_group(pgid: Option<u32>, child: &mut tokio::process::Child) {
    if let Some(pid) = pgid {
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
    base_commit: String,
    warnings: Vec<String>,
    prompt: String,
    /// The repository's shared state before the worker started.
    shared_before: Snapshot,
    /// Where the job's work is pushed, computed when the job started.
    push_target: PushTarget,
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

/// Name of the worker prompt template, recorded on each attempt.
pub const PROMPT_TEMPLATE_NAME: &str = "autobahn-dispatch";

// The worker prompt template, in the parts `render_prompt` fills in. Each
// `{name}` is replaced by the task's text, its latest handoff, or (for
// `{handoff_file}`) `HANDOFF_FILE`. The version identifies the
// template: a sha256 computed from sentinel renders of these parts, not
// from the task (see `prompt_template_version` and docs/design.md).
const TPL_HEAD: &str = "You are working on task {reference}: {title}\n\n";
const TPL_BODY: &str = "{body}\n\n";
const TPL_ACCEPTANCE: &str = "Acceptance criteria:\n{acceptance}\n\n";
const TPL_HANDOFF: &str = "The previous worker ({author}) left this handoff. Read it before doing anything else.\n\n{handoff}\n\n";
const TPL_TAIL: &str = "You are in a git worktree on a branch of your own. Commit your work with git as you go; \
     anything left uncommitted when you exit is committed for you. Do not push and do not \
     switch branches.\n\n\
     When you finish or stop, write a handoff to the file {handoff_file} in the root of this \
     worktree, your current directory: markdown with the sections Goal, Done, Decisions (and \
     why), Ruled out, Left to do, Open questions, How to verify. Write it for a reader with \
     none of your context. Do not commit it; it is read and removed when you exit.\n\n\
     You are a headless worker started by autobahn-client's dispatch. The process that \
     started you holds this task's lease and records your handoff when you exit. Do not \
     call claim_task, write_handoff, release_task, complete_task, pickup, checkpoint or \
     dispatch for this task; your handoff goes only in the file above. Do not follow the \
     autobahn skill's pickup or checkpoint steps.\n";

/// Version of the worker prompt template: the sha256 (64 lowercase hex) of
/// `render_prompt`'s output for sentinel tasks, each render length-prefixed.
/// The sentinels take every combination of: title present or absent; body
/// and acceptance each absent, whitespace only, or a value padded with
/// whitespace and newlines; handoff present or absent (36 renders). The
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
        created_at: String::new(),
    };
    // An optional field is absent (None), whitespace only, or a padded value.
    let states = |k: &str| [None, Some(" \n\t ".to_string()), Some(pad(k))];
    let mut h = Sha256::new();
    for title in [Some(pad("title")), None] {
        for body in states("body") {
            for acceptance in states("acceptance") {
                for ho in [None, Some(&handoff)] {
                    let mut task = serde_json::json!({});
                    for (k, v) in [
                        ("title", &title),
                        ("body", &body),
                        ("acceptance", &acceptance),
                    ] {
                        if let Some(v) = v {
                            task[k] = v.clone().into();
                        }
                    }
                    let p = render_prompt(&pad("reference"), &task, ho);
                    h.update((p.len() as u64).to_le_bytes());
                    h.update(p.as_bytes());
                }
            }
        }
    }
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
        p.push_str(&fill(
            TPL_HANDOFF,
            &[("author", &h.author), ("handoff", &h.body)],
        ));
    }
    p.push_str(&fill(TPL_TAIL, &[("handoff_file", HANDOFF_FILE)]));
    p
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
/// started while they remain: with it they are on the informational line,
/// without it they are "config: changed". An unset of an absent key fails, so
/// this checks the keys, not the unsets.
async fn forget_if_no_entries(repo: &Repo, branch: &str) {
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

#[cfg(test)]
mod tests {
    use super::*;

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

    /// Pins the version. A change to the template, to `render_prompt` or to
    /// `HANDOFF_FILE` changes the hash; update this value on purpose.
    #[test]
    fn template_version_is_pinned() {
        assert_eq!(
            prompt_template_version(),
            "ac84ec060de4626eb88c17a7413946fe083ef4844e703d3d6e49b97b65e36a6d"
        );
    }

    /// A failed spawn whose cleanup left config entries keeps its record, so
    /// other processes still match the leftover entries.
    #[tokio::test]
    async fn a_record_stays_while_entries_remain() {
        let t = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            assert!(
                std::process::Command::new("git")
                    .arg("-C")
                    .arg(t.path())
                    .args(args)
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
        assert_eq!(gone, 0);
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
        let body = handoff_body(None, &log, None, None, Some(note));
        assert!(body.starts_with(note), "{body}");
        assert!(!body.contains("wrote no handoff"), "{body}");
        assert!(body.contains(note), "{body}");
        assert!(body.contains("some stderr"), "{body}");
    }

    #[test]
    fn a_stream_result_of_a_file_with_no_result_line_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("stdout.jsonl");
        std::fs::write(&f, b"{\"type\":\"assistant\",\"text\":\"x\"}\n").unwrap();
        assert_eq!(stream_result(&f), None);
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
}
