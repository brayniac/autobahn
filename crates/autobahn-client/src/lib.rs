//! Local MCP server for one person's agent sessions. It runs on their
//! machine, next to their git checkouts, and couples git operations with
//! calls to `autobahn-server`:
//!
//! - `checkpoint` commits and pushes the working tree, then records a
//!   handoff that points at the pushed commit, optionally releasing the task.
//! - `pickup` claims a task, then fetches and checks out the commit its
//!   latest handoff points at.
//!
//! - `complete` completes the task on the server, then deletes the task's
//!   merged branches and its idle job worktrees ([`complete`]).
//!
//! - `dispatch` starts a configured headless worker on a task in its own
//!   worktree, subject to the billing policy in [`config`]; see [`dispatch`].
//!
//! Doing both halves in one call means a handoff is never recorded for a
//! commit that was not pushed.

pub mod agy_models;
pub mod brief;
pub mod budget;
pub mod checkpoints;
pub mod complete;
pub mod config;
pub mod credit;
pub mod dispatch;
pub mod experiment;
pub mod faults;
pub mod gateway;
pub mod gc;
pub mod git;
pub mod groups;
pub mod host;
pub mod jobfiles;
pub mod journal_sync;
pub mod lead_usage;
pub mod leads;
pub mod lease;
pub mod maintain;
pub mod mcp;
pub mod memory;
pub mod memory_cli;
pub mod notices;
pub mod pools;
pub mod procs;
pub mod progress;
pub mod push_repo;
pub mod review_tier;
pub mod review_usage;
pub mod roles;
pub mod sandbox;
pub mod sandbox_linux;
pub mod service;
pub mod session_lease;
pub mod shared_state;
pub mod sibling_refs;
pub mod submodule_stat;
pub mod supervisor;
pub mod tracker;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use autobahn_types::{
    AgentInfo, CodeRef, Handoff, HandoffAck, NewHandoff, SelectionAck, TaskState,
};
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
    /// Where `checkpoint` keeps its record between the push and the
    /// handoff ([`checkpoints`]). `None`: no record is kept, and an
    /// interrupted checkpoint is completed only by calling it again.
    pub state_dir: Option<PathBuf>,
}

impl Client {
    /// This client for another server: the same agent, token and
    /// directories, a new connection.
    pub fn for_server(&self, server: &str) -> Client {
        Client {
            tracker: self.tracker.for_server(server),
            agent: self.agent.clone(),
            default_dir: self.default_dir.clone(),
            machine: self.machine.clone(),
            state_dir: self.state_dir.clone(),
        }
    }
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
    /// The recorded handoff's id and code, not its body (`list_handoffs`
    /// reads that).
    pub handoff: Option<HandoffAck>,
    /// The task after release (when releasing), as `brief_task` shows it.
    pub task: Option<Value>,
}

#[derive(Debug, Clone, Default)]
pub struct PickupArgs {
    pub task: String,
    pub model: Option<String>,
    pub session_id: Option<String>,
    pub lease_minutes: Option<i64>,
    pub repo_path: Option<PathBuf>,
    /// Fetch shared memories via `GET /api/memories/context` (`[memory]
    /// enabled` in `client.toml`). Off by default: makes no request.
    pub memory_enabled: bool,
    /// Claim the task even though another session of the caller's actor
    /// holds its live lease (AB-3660). Without it, such a pickup is refused.
    pub take_over: bool,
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
    /// Shared memories selected for the task when `[memory] enabled = true`
    /// (`docs/memory.md` Section 6). Absent when disabled or when fetching
    /// failed; returned in full for both `detail: "brief"` and `"full"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memories: Option<memory::PickupMemories>,
    /// Warnings from fetching or selecting shared memories (404 on an older
    /// server, 5-second timeout or error, or omitted Tier 1 owner rules).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub memory_warnings: Vec<String>,
    /// The session of the caller's actor whose live lease a `take_over`
    /// pickup took.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taken_over_from: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct CompleteArgs {
    pub task: String,
    pub summary: String,
    /// `done` (default) or `review`.
    pub state: Option<TaskState>,
    pub model: Option<String>,
    pub session_id: Option<String>,
    pub repo_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CompleteResult {
    /// The task after `complete_task`, as `brief_task` shows it.
    pub task: Value,
    /// What was deleted in git, and what was kept and why. Absent when the
    /// task's work is not in a git repository.
    pub git: Option<complete::Cleanup>,
}

/// Arguments for [`Client::select_attempt`].
#[derive(Debug, Clone)]
pub struct SelectAttemptArgs {
    pub group: String,
    /// The attempt that goes forward, or `None` for none (sends the task to
    /// `ready`).
    pub chosen: Option<String>,
    /// Tiers of accepted attempt ids, best first. Required when three or
    /// more attempts are accepted.
    pub ranking: Option<Vec<Vec<String>>>,
    /// Why, at most 4 KiB.
    pub reason: String,
    /// Agent name; defaults to [`Client::agent`].
    pub agent: Option<String>,
    /// Model identifier.
    pub model: String,
}

/// The fields of a task `checkpoint` and `complete` return: identity, state
/// and lease, without the body or acceptance. A caller reads those with
/// `get_task`.
pub fn brief_task(t: &Value) -> Value {
    const KEEP: [&str; 11] = [
        "ref",
        "project",
        "title",
        "state",
        "priority",
        "assignee",
        "workstream",
        "labels",
        "lease_holder",
        "lease_expires_at",
        "updated_at",
    ];
    let mut out = serde_json::Map::new();
    if let Some(m) = t.as_object() {
        for k in KEEP {
            if let Some(v) = m.get(k) {
                out.insert(k.to_string(), v.clone());
            }
        }
    }
    Value::Object(out)
}

#[derive(Deserialize)]
struct Claim {
    task: Value,
    latest_handoff: Option<Handoff>,
}

#[derive(Deserialize)]
struct GroupListWire {
    items: Vec<GroupSummaryWire>,
}

#[derive(Deserialize)]
struct GroupSummaryWire {
    id: String,
}

#[derive(Deserialize)]
struct GroupDetailWire {
    group: GroupWire,
    attempts: Vec<GroupAttemptWire>,
    selection: Option<SelectionWire>,
}

#[derive(Deserialize)]
struct GroupWire {
    id: String,
    state: String,
    #[serde(default)]
    repo: String,
    #[serde(default)]
    slots: Vec<GroupSlotWire>,
}

#[derive(Deserialize)]
struct GroupSlotWire {
    state: String,
    job_id: Option<String>,
}

#[derive(Deserialize)]
struct GroupAttemptWire {
    id: String,
    job_id: Option<String>,
    code: Option<CodeRef>,
}

#[derive(Deserialize)]
struct SelectionWire {
    chosen: Option<String>,
}

/// Whether a group never ran: abandoned with no attempt and every remaining
/// slot canceled, matching the server's `newer_group` rule (AB-557).
fn group_never_ran(d: &GroupDetailWire) -> bool {
    d.group.state == "abandoned"
        && d.attempts.is_empty()
        && d.group.slots.iter().all(|s| s.state == "canceled")
}

fn attempt_branch(d: &GroupDetailWire, a: &GroupAttemptWire) -> Option<complete::GroupBranch> {
    let code = a.code.as_ref()?;
    let branch = code.branch.as_ref()?;
    let repo = if code.repo.is_empty() {
        d.group.repo.clone()
    } else {
        code.repo.clone()
    };
    Some(complete::GroupBranch {
        group_id: d.group.id.clone(),
        attempt_id: a.id.clone(),
        job_id: a.job_id.clone(),
        repo,
        branch: branch.clone(),
        commit: code.commit.clone(),
    })
}

/// Build a [`complete::GroupPlan`] from `get_group` details ordered newest
/// group first (the insertion order `list_groups` returns).
fn group_plan_from_details(details: Vec<GroupDetailWire>) -> complete::GroupPlan {
    let Some(newest) = details.iter().find(|d| !group_never_ran(d)) else {
        return complete::GroupPlan::None;
    };
    let Some(sel) = newest.selection.as_ref() else {
        let branches = details
            .iter()
            .flat_map(|d| d.attempts.iter().filter_map(|a| attempt_branch(d, a)))
            .collect();
        return complete::GroupPlan::Unselected {
            group_id: newest.group.id.clone(),
            branches,
        };
    };

    let chosen = if let Some(chosen_id) = sel.chosen.as_deref() {
        let found = newest
            .attempts
            .iter()
            .find(|a| a.id == chosen_id)
            .map(|a| (newest, a))
            .or_else(|| {
                details.iter().find_map(|d| {
                    d.attempts
                        .iter()
                        .find(|a| a.id == chosen_id)
                        .map(|a| (d, a))
                })
            });
        let Some((d, a)) = found else {
            return complete::GroupPlan::Unavailable(format!(
                "chosen attempt {chosen_id} of group {} was not returned by get_group",
                newest.group.id
            ));
        };
        let Some(code) = a.code.as_ref() else {
            return complete::GroupPlan::Unavailable(format!(
                "chosen attempt {chosen_id} of group {} has no recorded commit",
                newest.group.id
            ));
        };
        let repo = if code.repo.is_empty() {
            d.group.repo.clone()
        } else {
            code.repo.clone()
        };
        Some(complete::ChosenAttempt {
            group_id: d.group.id.clone(),
            attempt_id: a.id.clone(),
            job_id: a.job_id.clone(),
            repo,
            branch: code.branch.clone(),
            commit: code.commit.clone(),
        })
    } else {
        None
    };

    let mut not_chosen = Vec::new();
    let mut extra_job_ids = Vec::new();
    let mut seen_jobs = std::collections::HashSet::new();
    if let Some(jid) = chosen.as_ref().and_then(|c| c.job_id.as_ref()) {
        seen_jobs.insert(jid.clone());
    }
    for d in &details {
        for a in &d.attempts {
            if sel.chosen.as_deref() == Some(a.id.as_str()) {
                continue;
            }
            if let Some(jid) = &a.job_id {
                seen_jobs.insert(jid.clone());
            }
            if let Some(gb) = attempt_branch(d, a) {
                not_chosen.push(gb);
            } else if let Some(jid) = &a.job_id {
                extra_job_ids.push(jid.clone());
            }
        }
        for s in &d.group.slots {
            if let Some(jid) = &s.job_id
                && seen_jobs.insert(jid.clone())
            {
                extra_job_ids.push(jid.clone());
            }
        }
    }

    complete::GroupPlan::Selected {
        chosen,
        not_chosen,
        extra_job_ids,
    }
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
    /// pushed commit. Safe to interrupt and to call again
    /// (docs/design.md, "Interrupted tool calls"): a clean tree makes no
    /// commit, the push of a pushed commit changes nothing, and with a state
    /// directory the record of an interrupted call keeps a retry from
    /// recording the same handoff twice, and lets the next client start
    /// record it if no retry comes.
    pub async fn checkpoint(&self, a: CheckpointArgs) -> Result<CheckpointResult> {
        let records = self.state_dir.as_deref().map(checkpoints::Records::new);
        let _held = match &records {
            Some(r) => Some(r.lock(&a.task, checkpoints::LOCK_WAIT).await?),
            None => None,
        };
        let me = self.whoami_for_checkpoint().await?;
        let refused = |msg: String| anyhow::anyhow!("checkpoint refused, nothing committed: {msg}");
        let detail: Value = self
            .tracker
            .call("get_task", json!({ "task": a.task, "detail": "full" }))
            .await
            .map_err(|e| refused(format!("{e:#}")))?;
        let claim = checkpoints::last_claim(&detail);
        // The record an earlier, interrupted call of this checkpoint left:
        // same server, actor and body, and no claim of the task since (a
        // pickup since starts a new round, whose checkpoint must write).
        let prior = records
            .as_ref()
            .and_then(|r| r.read(&a.task))
            .filter(|r| r.server.trim_end_matches('/') == self.tracker.base().trim_end_matches('/'))
            .filter(|r| r.actor == me && r.handoff.body == a.body && r.claim == claim);
        // A retry of an interrupted release whose lease has since expired
        // and been swept: the task is already free, so the retry records
        // the handoff without a release. A first call is refused instead
        // (below), before anything is pushed.
        let lapsed = a.release && prior.is_some() && checkpoints::lapsed_release(&detail, &me);
        let release = a.release && !lapsed;
        // Refuse a checkpoint the server would refuse, before anything is
        // committed or pushed. The server checks again when the handoff is
        // recorded; this keeps a mistyped reference or a lost lease from
        // producing a push.
        if let Some(why) = checkpoints::refusal(&detail, &me, a.session_id.as_deref(), release) {
            let e = refused(why);
            // A retry of a call that recorded its handoff (a release leaves
            // no lease, so the check refuses it): return what was recorded.
            if let (Some(rec), Some(records)) = (prior, &records)
                && let Some(done) = self.already_recorded(&a, rec, records, &me).await
            {
                return Ok(done);
            }
            return Err(e);
        }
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
        let retry = prior.filter(|r| r.commit() == code.commit);
        let mut record = checkpoints::Record {
            version: checkpoints::VERSION,
            server: self.tracker.base().to_string(),
            actor: me.clone(),
            task: a.task.clone(),
            release: a.release,
            release_state: a.release_state,
            note: a.note.clone(),
            handoff: handoff.clone(),
            repo_root: repo.root.clone(),
            remote: target.remote.clone(),
            stage: checkpoints::Stage::Pushing,
            claim,
            updated_ms: 0,
        };
        if let Some(r) = &records {
            r.write(&mut record)?;
        }
        faults::pause("checkpoint_before_push").await?;
        repo.push(&target, "HEAD").await?;
        faults::pause("checkpoint_after_push").await?;
        // The response may be lost after the server applied the call, so
        // the handoff may or may not be recorded.
        let recorded = |e: anyhow::Error| {
            e.context(format!(
                "commit {} is pushed to {}, but the server call failed, so the handoff may not be \
                 recorded. Call checkpoint again with the same body: it records the handoff only \
                 if the server does not have it",
                code.commit,
                code.branch.as_deref().unwrap_or("?")
            ))
        };
        // A retry after an interrupted call whose handoff reached the server
        // records nothing more.
        let existing = match &retry {
            Some(_) => checkpoints::newest_handoff(&self.tracker, &a.task)
                .await
                .map_err(recorded)?
                .filter(|h| record.is(h, &me)),
            None => None,
        };
        if let Some(h) = existing {
            if let Some(r) = &records {
                r.recorded(&mut record);
            }
            return Ok(CheckpointResult {
                committed,
                code,
                handoff: Some(HandoffAck::from(&h)),
                // With release, the task as get_task showed it: released
                // by the earlier call, or free after its lease expired.
                task: a.release.then(|| brief_task(&detail["task"])),
            });
        }
        let sent = checkpoints::send(&self.tracker, &record, release)
            .await
            .map_err(recorded)?;
        faults::pause("checkpoint_after_record").await?;
        if let Some(r) = &records {
            r.recorded(&mut record);
        }
        if lapsed {
            // write_handoff returns the handoff; the task is as get_task
            // showed it, free and in ready or review.
            let h: HandoffAck = serde_json::from_value(sent)?;
            Ok(CheckpointResult {
                committed,
                code,
                handoff: Some(h),
                task: Some(brief_task(&detail["task"])),
            })
        } else if release {
            // release_task returns the task, not the handoff it recorded.
            // Fetch the newest one, and return it only if it is this one.
            let handoff = checkpoints::newest_handoff(&self.tracker, &a.task)
                .await
                .ok()
                .flatten()
                .filter(|h| record.is(h, &me))
                .map(|h| HandoffAck::from(&h));
            Ok(CheckpointResult {
                committed,
                code,
                handoff,
                task: Some(brief_task(&sent)),
            })
        } else {
            let h: HandoffAck = serde_json::from_value(sent)?;
            Ok(CheckpointResult {
                committed,
                code,
                handoff: Some(h),
                task: None,
            })
        }
    }

    /// For a retried checkpoint whose check refused it: the result of the
    /// earlier call, if that call's record `rec` names the commit the tree
    /// is on, the commit is on the remote, and the server's newest handoff
    /// is the record's.
    async fn already_recorded(
        &self,
        a: &CheckpointArgs,
        mut rec: checkpoints::Record,
        records: &checkpoints::Records,
        me: &str,
    ) -> Option<CheckpointResult> {
        let repo = Repo::open(self.dir(&a.repo_path)).await.ok()?;
        if repo.head().await.ok()? != rec.commit() || repo.status().await.ok()?.tracked_changes {
            return None;
        }
        if !checkpoints::on_remote(&repo, &rec.remote, rec.remote_branch(), rec.commit())
            .await
            .ok()?
        {
            return None;
        }
        let h = checkpoints::newest_handoff(&self.tracker, &a.task)
            .await
            .ok()
            .flatten()
            .filter(|h| rec.is(h, me))?;
        let task = if rec.release {
            self.tracker
                .call::<Value>("get_task", json!({ "task": a.task, "detail": "full" }))
                .await
                .ok()
                .map(|v| brief_task(&v["task"]))
        } else {
            None
        };
        records.recorded(&mut rec);
        Some(CheckpointResult {
            committed: None,
            code: rec.handoff.code.clone()?,
            handoff: Some(HandoffAck::from(&h)),
            task,
        })
    }

    async fn whoami_for_checkpoint(&self) -> Result<String> {
        let me: Value = self
            .tracker
            .call("whoami", json!({}))
            .await
            .map_err(|e| anyhow::anyhow!("checkpoint refused, nothing committed: {e:#}"))?;
        Ok(me["actor"]["display"]
            .as_str()
            .unwrap_or_default()
            .to_string())
    }

    /// Record which attempt of a finished (or abandoned) attempt group goes
    /// forward by calling the server's `select_attempt`. Deletes no branches:
    /// `complete` deletes group branches once the chosen one is merged.
    pub async fn select_attempt(&self, a: SelectAttemptArgs) -> Result<SelectionAck> {
        let agent = a.agent.unwrap_or_else(|| self.agent.clone());
        self.tracker
            .call(
                "select_attempt",
                json!({
                    "group": a.group,
                    "chosen": a.chosen,
                    "ranking": a.ranking,
                    "reason": a.reason,
                    "agent": agent,
                    "model": a.model,
                }),
            )
            .await
    }

    /// Complete the task on the server, then clean up its git branches.
    /// The cleanup never fails the call: the task is already complete, so
    /// a git problem is a warning in the result. Safe to call again: a
    /// task already done is not an error here, and the cleanup runs again.
    pub async fn complete(&self, a: CompleteArgs) -> Result<CompleteResult> {
        let done: Result<Value> = self
            .tracker
            .call(
                "complete_task",
                json!({
                    "task": a.task,
                    "summary": a.summary,
                    "state": a.state,
                    "agent": self.agent_info(a.model.clone(), a.session_id.clone()),
                }),
            )
            .await;
        let task = match done {
            Ok(t) => t,
            Err(e) if format!("{e:#}").contains("is already done") => self
                .tracker
                .call("get_task", json!({ "task": a.task, "detail": "full" }))
                .await
                .map(|v: Value| v.get("task").cloned().unwrap_or(v))?,
            Err(e) => return Err(e),
        };
        // Only a task that finished has nothing left to push to its branch.
        let finished = task["state"].as_str() == Some("done");
        let git = if finished {
            Some(self.cleanup(&task, &a.task, &a.repo_path).await)
        } else {
            None
        };
        Ok(CompleteResult {
            task: brief_task(&task),
            git,
        })
    }

    async fn cleanup(
        &self,
        task: &Value,
        asked: &str,
        repo_path: &Option<PathBuf>,
    ) -> complete::Cleanup {
        let reference = task["ref"].as_str().unwrap_or(asked);
        let branch = format!("task/{}", reference.to_ascii_lowercase());
        let project = task["project"].as_str().unwrap_or_default();
        let groups = self.group_plan(reference).await;
        let run = async {
            let repo = Repo::open(self.dir(repo_path)).await?;
            let remote = match self.project_repo(project).await? {
                Some(url) => match repo.remote_for(&url).await {
                    Ok(r) => r,
                    Err(e) => match groups.preferred_repo() {
                        Some(gurl) => repo.remote_for(gurl).await.map_err(|_| e)?,
                        None => return Err(e),
                    },
                },
                None => match groups.preferred_repo() {
                    Some(gurl) => match repo.remote_for(gurl).await {
                        Ok(r) => r,
                        Err(_) => repo.default_remote().await?,
                    },
                    None => repo.default_remote().await?,
                },
            };
            let jobs = self.state_dir.as_ref().map(|d| d.join("jobs"));
            complete::cleanup_with_groups(&repo, &remote, &branch, jobs.as_deref(), &groups).await
        };
        match run.await {
            Ok(c) => c,
            Err(e) => complete::Cleanup {
                warnings: vec![format!("git cleanup of {branch} did not run: {e:#}")],
                ..Default::default()
            },
        }
    }

    /// Read the task's attempt groups and selections from the server to decide
    /// which group branches `complete` may delete.
    async fn group_plan(&self, reference: &str) -> complete::GroupPlan {
        let list: GroupListWire = match self
            .tracker
            .call("list_groups", json!({ "task": reference }))
            .await
        {
            Ok(l) => l,
            Err(e) => {
                return complete::GroupPlan::Unavailable(format!(
                    "reading attempt groups of {reference} failed: {e:#}"
                ));
            }
        };
        if list.items.is_empty() {
            return complete::GroupPlan::None;
        }
        let mut details = Vec::with_capacity(list.items.len());
        for g in list.items {
            match self
                .tracker
                .call::<GroupDetailWire>("get_group", json!({ "group": g.id }))
                .await
            {
                Ok(d) => details.push(d),
                Err(e) => {
                    return complete::GroupPlan::Unavailable(format!(
                        "reading attempt group {} failed: {e:#}",
                        g.id
                    ));
                }
            }
        }
        group_plan_from_details(details)
    }

    /// Claim a task and check out the commit its latest handoff points at.
    /// The claim stands even if the checkout is skipped; the result says why.
    pub async fn pickup(&self, a: PickupArgs) -> Result<PickupResult> {
        let other = self.other_session(&a).await?;
        if let (Some(o), false) = (&other, a.take_over) {
            anyhow::bail!("pickup refused: {}", o.refusal(&a.task));
        }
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
        if let Some(o) = &other {
            self.tracker
                .call::<Value>(
                    "log_progress",
                    json!({ "task": a.task, "note": o.takeover_note() }),
                )
                .await
                .context(
                    "the task was claimed, but recording the takeover's progress note failed",
                )?;
        }
        // A retry of an interrupted pickup claims again (the same actor's
        // claim renews its lease) and does the checkout this one did not.
        faults::pause("pickup_after_claim").await?;
        let mut result = PickupResult {
            task: claim.task,
            latest_handoff: claim.latest_handoff,
            checked_out: None,
            checkout_skipped: None,
            task_branch: None,
            memories: None,
            memory_warnings: Vec::new(),
            taken_over_from: None,
        };
        result.taken_over_from = other.map(|o| o.session_id);
        if let Some(code) = result.latest_handoff.as_ref().and_then(|h| h.code.clone()) {
            match self.checkout(&a.repo_path, &code).await {
                Ok(()) => result.checked_out = Some(code),
                Err(e) => result.checkout_skipped = Some(format!("{e:#}")),
            }
        } else {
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
        }
        if a.memory_enabled {
            let reference = result.task["ref"].as_str().unwrap_or(&a.task).to_string();
            let repo = result
                .checked_out
                .as_ref()
                .map(|c| c.repo.as_str())
                .or_else(|| {
                    result
                        .latest_handoff
                        .as_ref()
                        .and_then(|h| h.code.as_ref())
                        .map(|c| c.repo.as_str())
                });
            match memory::fetch_context(
                &self.tracker,
                autobahn_types::memory::MemorySurface::Pickup,
                &reference,
                repo,
            )
            .await
            {
                memory::FetchOutcome::Ok(ctx) => {
                    if !ctx.omitted_owner_rule_ids.is_empty() {
                        result.memory_warnings.push(format!(
                            "owner rules omitted by memory cap: {}",
                            ctx.omitted_owner_rule_ids.join(", ")
                        ));
                    }
                    result.memories = Some(memory::PickupMemories::from_context(ctx));
                }
                memory::FetchOutcome::Unsupported(w) | memory::FetchOutcome::Error(w) => {
                    result.memory_warnings.push(w);
                }
            }
        }
        Ok(result)
    }

    /// Another session of the caller's actor holding the task's live lease
    /// ([`session_lease::other_session`]). Reads the task, and asks the
    /// server who the caller is only when the lease is held in a session
    /// other than the caller's.
    async fn other_session(&self, a: &PickupArgs) -> Result<Option<session_lease::OtherSession>> {
        let detail: Value = self
            .tracker
            .call("get_task", json!({ "task": a.task, "detail": "full" }))
            .await?;
        let t = &detail["task"];
        let session = t["lease_session_id"].as_str();
        if t["lease_holder"].is_null() || session.is_none() || session == a.session_id.as_deref() {
            return Ok(None);
        }
        let me: Value = self.tracker.call("whoami", json!({})).await?;
        let me = me["actor"]["display"].as_str().unwrap_or_default();
        Ok(session_lease::other_session(
            &detail,
            me,
            a.session_id.as_deref(),
            chrono::Utc::now().timestamp_millis(),
        ))
    }

    async fn checkout(&self, repo_path: &Option<PathBuf>, code: &CodeRef) -> Result<()> {
        let repo = Repo::open(self.dir(repo_path)).await?;
        let remote = repo.remote_for(&code.repo).await?;
        repo.checkout_handoff(&remote, code.branch.as_deref(), &code.commit)
            .await
    }

    /// The repository URL recorded on project `key`, if it has one.
    async fn project_repo(&self, key: &str) -> Result<Option<String>> {
        project_repo(&self.tracker, key).await
    }
}

/// The repository URL recorded on project `key` on `tracker`'s server, if
/// it has one.
pub(crate) async fn project_repo(tracker: &Tracker, key: &str) -> Result<Option<String>> {
    Ok(project_repos(tracker, key).await?.repo)
}

/// The repositories recorded on project `key` on `tracker`'s server: its
/// `repo` URL and the GitHub repositories (`owner/name`) in its `repos`.
pub(crate) async fn project_repos(tracker: &Tracker, key: &str) -> Result<dispatch::ProjectRepos> {
    let list: Value = tracker
        .call("list_projects", json!({ "include_inactive": true }))
        .await
        .context("looking up the project's repository")?;
    let p = list["items"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|p| p["key"].as_str() == Some(key));
    Ok(dispatch::ProjectRepos {
        repo: p
            .and_then(|p| p["repo"].as_str())
            .filter(|r| !r.is_empty())
            .map(String::from),
        repos: p
            .and_then(|p| p["repos"].as_array())
            .into_iter()
            .flatten()
            .filter_map(|r| r.as_str().map(String::from))
            .collect(),
    })
}

#[cfg(test)]
#[path = "../../../test-support/hygiene.rs"]
mod hygiene;

#[cfg(test)]
#[path = "../../../test-support/write_exe.rs"]
mod write_exe;

#[cfg(test)]
#[path = "../../../test-support/skip.rs"]
mod skip;
