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
pub mod git;
pub mod jobfiles;
pub mod mcp;
pub mod notices;
pub mod procs;
pub mod shared_state;
pub mod supervisor;
pub mod tracker;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use autobahn_types::{AgentInfo, CodeRef, Handoff, NewHandoff, TaskState};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::git::{Repo, normalize_url};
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
    /// What was checked out locally, if anything.
    pub checked_out: Option<CodeRef>,
    /// Why nothing was checked out, when the handoff has code but it was
    /// not checked out (different repository, dirty tree, diverged branch).
    pub checkout_skipped: Option<String>,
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
        };
        let Some(code) = result.latest_handoff.as_ref().and_then(|h| h.code.clone()) else {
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
        // Find the local remote that points at the handoff's repository.
        let remotes = repo.git(&["remote"]).await?;
        let want = normalize_url(&code.repo);
        let mut found = None;
        for r in remotes.lines() {
            let url = repo.git(&["remote", "get-url", r]).await?;
            if normalize_url(&url) == want {
                found = Some(r.to_string());
                break;
            }
        }
        let remote = found.with_context(|| {
            format!(
                "no remote of {} points at {}; clone it and run pickup from there",
                repo.root.display(),
                code.repo
            )
        })?;
        repo.checkout_handoff(&remote, code.branch.as_deref(), &code.commit)
            .await
    }
}

#[cfg(test)]
#[path = "../../../test-support/hygiene.rs"]
mod hygiene;
