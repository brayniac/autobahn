//! Local MCP server for one person's agent sessions. It runs on their
//! machine, next to their git checkouts, and couples git operations with
//! calls to `autobahn-server`:
//!
//! - `checkpoint` commits and pushes the working tree, then records a
//!   handoff that points at the pushed commit, optionally releasing the task.
//! - `pickup` claims a task, then fetches and checks out the commit its
//!   latest handoff points at.
//!
//! - `dispatch` starts a configured headless worker on a task in its own
//!   worktree, subject to the billing policy in [`config`]; see [`dispatch`].
//!
//! Doing both halves in one call means a handoff is never recorded for a
//! commit that was not pushed.

pub mod config;
pub mod dispatch;
pub mod gc;
pub mod git;
pub mod jobfiles;
pub mod mcp;
pub mod notices;
pub mod procs;
pub mod progress;
pub mod shared_state;
pub mod supervisor;
pub mod tracker;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use autobahn_types::{AgentInfo, CodeRef, Handoff, NewHandoff, TaskState};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::git::Repo;
use crate::tracker::Tracker;

/// Everything the client needs to act for one agent actor.
pub struct Client {
    pub tracker: Tracker,
    /// Agent program name, e.g. "claude-code". The token belongs to this
    /// agent's actor on the server.
    pub agent: String,
    /// Directory used when a call gives no `repo_path`.
    pub default_dir: PathBuf,
    /// Machine label recorded in handoffs.
    pub machine: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct CheckpointArgs {
    pub task: String,
    pub body: String,
    pub model: Option<String>,
    pub session_id: Option<String>,
    pub commit_message: Option<String>,
    pub include_untracked: bool,
    pub release: bool,
    pub release_state: Option<TaskState>,
    pub note: Option<String>,
    pub repo_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CheckpointResult {
    /// The commit made for this checkpoint, or null if the tree was clean.
    pub committed: Option<String>,
    pub code: CodeRef,
    /// The stored handoff (when not releasing).
    pub handoff: Option<Handoff>,
    /// The task after release (when releasing).
    pub task: Option<Value>,
}

#[derive(Debug, Clone, Default)]
pub struct PickupArgs {
    pub task: String,
    pub model: Option<String>,
    pub session_id: Option<String>,
    pub lease_minutes: Option<i64>,
    pub repo_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PickupResult {
    pub task: Value,
    pub latest_handoff: Option<Handoff>,
    /// What was checked out locally, if anything: the handoff's commit, or,
    /// for a task whose latest handoff has no commit, the task branch.
    pub checked_out: Option<CodeRef>,
    /// Why nothing was checked out (different repository, dirty tree,
    /// diverged branch, no remote).
    pub checkout_skipped: Option<String>,
    /// For a task whose latest handoff has no commit, what pickup did to put
    /// the tree on the task branch `task/<ref, lowercase>`.
    pub task_branch: Option<String>,
}

#[derive(Deserialize)]
struct Claim {
    task: Value,
    latest_handoff: Option<Handoff>,
}

impl Client {
    fn agent_info(&self, model: Option<String>, session_id: Option<String>) -> AgentInfo {
        AgentInfo {
            agent: self.agent.clone(),
            model,
            session_id,
            machine: self.machine.clone(),
        }
    }

    fn dir<'a>(&'a self, p: &'a Option<PathBuf>) -> &'a Path {
        p.as_deref().unwrap_or(&self.default_dir)
    }

    /// Commit and push the working tree, then record a handoff for the
    /// pushed commit. If the push succeeds and the server call fails, the
    /// error says so; calling again is safe (a clean tree makes no commit).
    pub async fn checkpoint(&self, a: CheckpointArgs) -> Result<CheckpointResult> {
        self.check_can_hand_off(&a.task, a.release).await?;
        let repo = Repo::open(self.dir(&a.repo_path)).await?;
        let branch = repo.branch().await?;
        let target = repo.push_target(&branch).await?;
        let message = a
            .commit_message
            .clone()
            .unwrap_or_else(|| format!("wip({}): checkpoint", a.task));
        let committed = repo
            .commit_all(&branch, &message, a.include_untracked, &[])
            .await?;
        repo.push(&target, "HEAD").await?;
        let code = CodeRef {
            repo: target.url.clone(),
            branch: Some(target.remote_branch.clone()),
            commit: repo.head().await?,
        };
        let handoff = NewHandoff {
            body: a.body.clone(),
            code: Some(code.clone()),
            agent: Some(self.agent_info(a.model.clone(), a.session_id.clone())),
        };
        // The response may be lost after the server applied the call, so
        // the handoff may or may not be recorded.
        let recorded = |e: anyhow::Error| {
            e.context(format!(
                "commit {} is pushed to {}, but the server call failed, so the handoff may not be \
                 recorded. Check list_handoffs on the server before calling checkpoint again",
                code.commit,
                code.branch.as_deref().unwrap_or("?")
            ))
        };
        if a.release {
            let task: Value = self
                .tracker
                .call(
                    "release_task",
                    json!({
                        "task": a.task,
                        "state": a.release_state,
                        "note": a.note,
                        "handoff": handoff,
                    }),
                )
                .await
                .map_err(recorded)?;
            // release_task returns the task, not the handoff it recorded.
            // Fetch the newest one, and return it only if it is this one.
            let handoff = self
                .tracker
                .call::<Value>("list_handoffs", json!({ "task": a.task, "limit": 1 }))
                .await
                .ok()
                .and_then(|v| serde_json::from_value::<Vec<Handoff>>(v["items"].clone()).ok())
                .and_then(|v| v.into_iter().next())
                .filter(|h| {
                    h.code.as_ref().map(|c| &c.commit) == Some(&code.commit)
                        && h.body == handoff.body
                });
            Ok(CheckpointResult {
                committed,
                code,
                handoff,
                task: Some(task),
            })
        } else {
            let mut args = serde_json::to_value(&handoff)?;
            args["task"] = json!(a.task);
            let h: Handoff = self
                .tracker
                .call("write_handoff", args)
                .await
                .map_err(recorded)?;
            Ok(CheckpointResult {
                committed,
                code,
                handoff: Some(h),
                task: None,
            })
        }
    }

    /// Refuse a checkpoint the server would refuse, before anything is
    /// committed or pushed: a task that does not exist or is closed, one
    /// leased to another actor, one with no lease that the caller was not
    /// the last to claim, and, with `release`, one with no lease.
    /// The server checks again when the handoff is recorded; this only
    /// keeps a mistyped reference or a lost lease from producing a push.
    async fn check_can_hand_off(&self, task: &str, release: bool) -> Result<()> {
        let refused = |msg: String| anyhow::anyhow!("checkpoint refused, nothing committed: {msg}");
        let detail: Value = self
            .tracker
            .call("get_task", json!({ "task": task }))
            .await
            .map_err(|e| refused(format!("{e:#}")))?;
        let t = &detail["task"];
        let reference = t["ref"].as_str().unwrap_or(task);
        if let Some(state @ ("done" | "canceled")) = t["state"].as_str() {
            return Err(refused(format!(
                "{reference} is {state}; a closed task takes no handoff"
            )));
        }
        let me: Value = self
            .tracker
            .call("whoami", json!({}))
            .await
            .map_err(|e| refused(format!("{e:#}")))?;
        let me = me["actor"]["display"].as_str().unwrap_or_default();
        // The server's rules: release_task needs the caller's lease;
        // write_handoff takes the caller's live lease, or no live lease and
        // the caller as the task's last claimant.
        let last_claimant = detail["history"]
            .as_array()
            .and_then(|h| h.iter().rev().find(|e| e["kind"] == "task_claimed"))
            .and_then(|e| e["actor"].as_str());
        match t["lease_holder"].as_str() {
            Some(h) if h == me => Ok(()),
            Some(h) => Err(refused(format!(
                "{reference} is leased by {h}, not you ({me}); pickup first"
            ))),
            None if release => Err(refused(format!(
                "{reference} has no lease to release; pickup first"
            ))),
            None if last_claimant == Some(me) => Ok(()),
            None => Err(refused(format!(
                "you do not hold the lease on {reference} and were not its last holder; \
                 pickup first"
            ))),
        }
    }

    /// Claim a task and check out the commit its latest handoff points at.
    /// The claim stands even if the checkout is skipped; the result says why.
    pub async fn pickup(&self, a: PickupArgs) -> Result<PickupResult> {
        let claim: Claim = self
            .tracker
            .call(
                "claim_task",
                json!({
                    "task": a.task,
                    "lease_minutes": a.lease_minutes,
                    "agent": self.agent_info(a.model.clone(), a.session_id.clone()),
                }),
            )
            .await?;
        let mut result = PickupResult {
            task: claim.task,
            latest_handoff: claim.latest_handoff,
            checked_out: None,
            checkout_skipped: None,
            task_branch: None,
        };
        let Some(code) = result.latest_handoff.as_ref().and_then(|h| h.code.clone()) else {
            // No commit to continue from: start the task's own branch, so
            // the agent never has to write to .git itself (a sandboxed
            // agent may not be able to).
            let reference = result.task["ref"].as_str().unwrap_or(&a.task);
            let branch = format!("task/{}", reference.to_ascii_lowercase());
            let project = result.task["project"].as_str().unwrap_or_default();
            let started = async {
                let repo = Repo::open(self.dir(&a.repo_path)).await?;
                // A project with a repository URL: only a clone of it is
                // moved, and the branch is based on that remote.
                let remote = match self.project_repo(project).await? {
                    Some(url) => Some(repo.remote_for(&url).await?),
                    None => None,
                };
                repo.start_task_branch(&branch, remote.as_deref()).await
            };
            match started.await {
                Ok(b) => {
                    result.checked_out = Some(CodeRef {
                        repo: b.url,
                        branch: Some(b.branch),
                        commit: b.commit,
                    });
                    result.task_branch = Some(b.how);
                }
                Err(e) => result.checkout_skipped = Some(format!("{e:#}")),
            }
            return Ok(result);
        };
        match self.checkout(&a.repo_path, &code).await {
            Ok(()) => result.checked_out = Some(code),
            Err(e) => result.checkout_skipped = Some(format!("{e:#}")),
        }
        Ok(result)
    }

    async fn checkout(&self, repo_path: &Option<PathBuf>, code: &CodeRef) -> Result<()> {
        let repo = Repo::open(self.dir(repo_path)).await?;
        let remote = repo.remote_for(&code.repo).await?;
        repo.checkout_handoff(&remote, code.branch.as_deref(), &code.commit)
            .await
    }

    /// The repository URL recorded on project `key`, if it has one.
    async fn project_repo(&self, key: &str) -> Result<Option<String>> {
        let list: Value = self
            .tracker
            .call("list_projects", json!({ "include_inactive": true }))
            .await
            .context("looking up the project's repository")?;
        Ok(list["items"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|p| p["key"].as_str() == Some(key))
            .and_then(|p| p["repo"].as_str())
            .filter(|r| !r.is_empty())
            .map(String::from))
    }
}

#[cfg(test)]
#[path = "../../../test-support/hygiene.rs"]
mod hygiene;
