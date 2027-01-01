//! The record a `checkpoint` keeps between its push and the handoff it
//! records (docs/design.md, "Interrupted tool calls").
//!
//! `checkpoint` writes `<state_dir>/checkpoints/<task>.json` after its
//! commit and before its push, naming the commit, the remote branch and the
//! handoff it is about to record. When the server call succeeds the record
//! is marked `recorded`. If the client is killed or exits between the push
//! and the server call, the record stays `pushing`, and:
//!
//! - the next client start completes it ([`resume`]): if the commit reached
//!   the remote and the caller may still hand off, it records the handoff
//!   (or the release) the call would have made;
//! - a retry of the same `checkpoint` reads it and does not record a second
//!   handoff when the server already has this one.
//!
//! A `recorded` record is kept for [`RECORDED_TTL`] so a retry made after a
//! completed call whose response was lost is recognised too.
//!
//! Each record has a lock file next to it; a checkpoint holds it for the
//! whole call and [`resume`] skips a record whose lock is held.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use autobahn_types::{Handoff, NewHandoff, TaskState};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::git::Repo;
use crate::procs;
use crate::tracker::{Tracker, is_refusal};

/// The directory under the state directory.
pub const DIR: &str = "checkpoints";
/// The record format this client writes.
pub const VERSION: u32 = 1;
/// How long a `recorded` record is kept.
pub const RECORDED_TTL: Duration = Duration::from_secs(24 * 3600);
/// How long a `.rejected.json` record is kept after it was last written.
pub const REJECTED_TTL: Duration = Duration::from_secs(30 * 24 * 3600);
/// How long a checkpoint waits for another holder of the record's lock (a
/// client start completing it) before it refuses.
pub const LOCK_WAIT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// Written before the push; the handoff may not be recorded.
    Pushing,
    /// The server call succeeded.
    Recorded,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    pub version: u32,
    /// The server's base URL, as the client was started with it.
    pub server: String,
    /// The display name of the actor that made the checkpoint.
    pub actor: String,
    pub task: String,
    pub release: bool,
    #[serde(default)]
    pub release_state: Option<TaskState>,
    #[serde(default)]
    pub note: Option<String>,
    /// The handoff, with the code it points at.
    pub handoff: NewHandoff,
    /// The repository the push was made from.
    pub repo_root: PathBuf,
    /// The remote name pushed to.
    pub remote: String,
    pub stage: Stage,
    /// The id of the task's last `task_claimed` event when the checkpoint
    /// started. A retry is recognised only while it is still the last.
    #[serde(default)]
    pub claim: Option<i64>,
    pub updated_ms: u64,
}

impl Record {
    pub fn commit(&self) -> &str {
        self.handoff
            .code
            .as_ref()
            .map(|c| c.commit.as_str())
            .unwrap_or("")
    }

    pub fn remote_branch(&self) -> &str {
        self.handoff
            .code
            .as_ref()
            .and_then(|c| c.branch.as_deref())
            .unwrap_or("")
    }

    /// Whether `h` is this record's handoff, written by `actor`.
    pub fn is(&self, h: &Handoff, actor: &str) -> bool {
        h.author == actor
            && h.body == self.handoff.body
            && h.code.as_ref().map(|c| c.commit.as_str()) == Some(self.commit())
    }
}

/// The checkpoint records of one state directory.
#[derive(Debug, Clone)]
pub struct Records {
    dir: PathBuf,
}

/// A held record lock.
pub struct Held {
    _lock: std::fs::File,
}

fn now_ms() -> u64 {
    crate::jobfiles::now_ms()
}

impl Records {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            dir: state_dir.join(DIR),
        }
    }

    /// A task reference as a file name: its lowercase bytes in hex, so any
    /// reference is a valid name and two spellings of one ref share it.
    fn key(task: &str) -> String {
        task.to_ascii_lowercase()
            .bytes()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn path(&self, task: &str) -> PathBuf {
        self.dir.join(format!("{}.json", Self::key(task)))
    }

    fn lock_path_of(json: &Path) -> PathBuf {
        json.with_extension("lock")
    }

    /// Take `task`'s lock, waiting up to `wait`.
    pub async fn lock(&self, task: &str, wait: Duration) -> Result<Held> {
        std::fs::create_dir_all(&self.dir)
            .with_context(|| format!("creating {}", self.dir.display()))?;
        let p = Self::lock_path_of(&self.path(task));
        let started = tokio::time::Instant::now();
        loop {
            if let Some(f) = procs::try_lock(&p)? {
                return Ok(Held { _lock: f });
            }
            if started.elapsed() >= wait {
                bail!(
                    "another checkpoint of {task} is in progress on this machine ({} is locked)",
                    p.display()
                );
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// `task`'s record, if there is a readable one.
    pub fn read(&self, task: &str) -> Option<Record> {
        read_file(&self.path(task)).ok()
    }

    /// Write `r` (atomically: a temporary file renamed into place).
    pub fn write(&self, r: &mut Record) -> Result<()> {
        r.updated_ms = now_ms();
        std::fs::create_dir_all(&self.dir)?;
        let p = self.path(&r.task);
        let tmp = p.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(r)?)
            .with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::rename(&tmp, &p).with_context(|| format!("writing {}", p.display()))?;
        Ok(())
    }

    /// Mark `r` recorded.
    pub fn recorded(&self, r: &mut Record) {
        r.stage = Stage::Recorded;
        if let Err(e) = self.write(r) {
            tracing::warn!("checkpoint of {}: {e:#}", r.task);
        }
    }

    fn json_files(&self) -> Vec<PathBuf> {
        let Ok(rd) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut v: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.extension().is_some_and(|x| x == "json")
                    && !p
                        .file_name()
                        .is_some_and(|n| n.to_string_lossy().ends_with(".rejected.json"))
            })
            .collect();
        v.sort();
        v
    }

    /// Remove the `.rejected.json` records last written more than
    /// [`REJECTED_TTL`] before `now`. Returns the paths removed.
    fn expire_rejected(&self, now: std::time::SystemTime) -> Vec<PathBuf> {
        let Ok(rd) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut removed = Vec::new();
        for p in rd.flatten().map(|e| e.path()) {
            if !p
                .file_name()
                .is_some_and(|n| n.to_string_lossy().ends_with(".rejected.json"))
            {
                continue;
            }
            let old = std::fs::metadata(&p)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|m| now.duration_since(m).ok())
                .is_some_and(|age| age > REJECTED_TTL);
            if old && std::fs::remove_file(&p).is_ok() {
                removed.push(p);
            }
        }
        removed
    }
}

fn read_file(p: &Path) -> Result<Record> {
    let b = std::fs::read(p)?;
    let r: Record = serde_json::from_slice(&b)?;
    if r.version > VERSION {
        bail!("written by a newer client (version {})", r.version);
    }
    Ok(r)
}

fn reject(p: &Path) {
    let name = p
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let _ = std::fs::rename(p, p.with_file_name(format!("{name}.rejected.json")));
}

/// Why the server would refuse a handoff from `me` on the task in `detail`
/// (`get_task`'s answer), or `None` if it would take it. With `release`, the
/// caller must hold the lease. `session` is the session id the handoff names.
/// These are the server's rules for `write_handoff` and `release_task`: a
/// lease a job holds, or held last, is that job's, not its actor's
/// (docs/design.md, "Task leases").
pub fn refusal(detail: &Value, me: &str, session: Option<&str>, release: bool) -> Option<String> {
    let t = &detail["task"];
    let reference = t["ref"].as_str().unwrap_or("the task");
    if let Some(state) = t["state"]
        .as_str()
        .filter(|s| autobahn_types::task_state_closed(s))
    {
        return Some(format!(
            "{reference} is {state}; a closed task takes no handoff"
        ));
    }
    let claim = detail["history"]
        .as_array()
        .and_then(|h| h.iter().rev().find(|e| e["kind"] == "task_claimed"));
    let last_claimant = claim.and_then(|e| e["actor"].as_str());
    // A server from before leases recorded a session sends no such key, and
    // has no such rule.
    let of_job = |s: Option<&Value>| -> Option<String> {
        t.get("lease_session_id")?;
        let job = s?.as_str().filter(|s| autobahn_types::is_job_id(s))?;
        (session != Some(job)).then(|| {
            format!(
                "{reference} is held, or was held last, for job {job} of your actor ({me}), not \
                 for this session; pickup first, once the job has ended"
            )
        })
    };
    match t["lease_holder"].as_str() {
        Some(h) if h == me => of_job(t.get("lease_session_id")),
        Some(h) => Some(format!(
            "{reference} is leased by {h}, not you ({me}); pickup first"
        )),
        None if release => Some(format!("{reference} has no lease to release; pickup first")),
        None if last_claimant == Some(me) => {
            of_job(claim.map(|e| &e["data"]["agent"]["session_id"]))
        }
        None => Some(format!(
            "you do not hold the lease on {reference} and were not its last holder; pickup first"
        )),
    }
}

/// Whether a release by `me` on the task in `detail` (`get_task`'s answer)
/// can no longer happen and is no longer needed: the task is open, nobody
/// holds its lease (it expired and was swept, so the task is back in ready
/// or review), and `me` made its last claim. The handoff can still be
/// recorded, with `write_handoff`.
pub fn lapsed_release(detail: &Value, me: &str) -> bool {
    let t = &detail["task"];
    let last_claimant = detail["history"]
        .as_array()
        .and_then(|h| h.iter().rev().find(|e| e["kind"] == "task_claimed"))
        .and_then(|e| e["actor"].as_str());
    !t["state"]
        .as_str()
        .is_some_and(autobahn_types::task_state_closed)
        && t["lease_holder"].is_null()
        && last_claimant == Some(me)
}

/// The id of the last `task_claimed` event in `detail` (`get_task`'s
/// answer).
pub fn last_claim(detail: &Value) -> Option<i64> {
    detail["history"]
        .as_array()?
        .iter()
        .rev()
        .find(|e| e["kind"] == "task_claimed")
        .and_then(|e| e["id"].as_i64())
}

/// Whether `commit` is on `remote`'s `branch`: the branch's tip, or an
/// ancestor of it. A tip that is not in the local object store (someone
/// pushed on top since) is fetched first; if that fetch fails the answer is
/// an error, not `false`, so a caller keeps its record for a later try.
pub async fn on_remote(repo: &Repo, remote: &str, branch: &str, commit: &str) -> Result<bool> {
    let refname = format!("refs/heads/{branch}");
    let listed = repo.git(&["ls-remote", "--", remote, &refname]).await?;
    let tip = listed.split_whitespace().next().unwrap_or("");
    if tip.is_empty() {
        return Ok(false);
    }
    if tip == commit {
        return Ok(true);
    }
    let known = |c: String| async move { repo.git(&["cat-file", "-e", &c]).await.is_ok() };
    if !known(format!("{tip}^{{commit}}")).await {
        repo.git(&[
            "fetch",
            "-q",
            "--no-tags",
            "--no-write-fetch-head",
            "--",
            remote,
            &refname,
        ])
        .await
        .with_context(|| format!("fetching {remote} {refname} to look for {commit}"))?;
        if !known(format!("{tip}^{{commit}}")).await {
            bail!("{remote} {refname} is at {tip}, which a fetch did not bring");
        }
    }
    // Both commits are local now, so a failure means "not an ancestor".
    Ok(repo
        .git(&["merge-base", "--is-ancestor", commit, tip])
        .await
        .is_ok())
}

/// The newest handoff on `task`.
pub async fn newest_handoff(tracker: &Tracker, task: &str) -> Result<Option<Handoff>> {
    let v: Value = tracker
        .call("list_handoffs", json!({ "task": task, "limit": 1 }))
        .await?;
    Ok(serde_json::from_value::<Vec<Handoff>>(v["items"].clone())
        .ok()
        .and_then(|v| v.into_iter().next()))
}

/// Record `r`'s handoff on the server, with `release_task` when `release`
/// is set and `write_handoff` otherwise.
pub async fn send(tracker: &Tracker, r: &Record, release: bool) -> Result<Value> {
    if release {
        tracker
            .call(
                "release_task",
                json!({
                    "task": r.task,
                    "state": r.release_state,
                    "note": r.note,
                    "handoff": r.handoff,
                }),
            )
            .await
    } else {
        let mut args = serde_json::to_value(&r.handoff)?;
        args["task"] = json!(r.task);
        tracker.call("write_handoff", args).await
    }
}

/// Complete the checkpoint records under `state_dir` that a client left
/// `pushing`, for the actor `tracker` acts as on `server`. Run at client
/// start. Returns what was done, per record.
///
/// For each record whose lock is free:
///
/// - `recorded` and older than [`RECORDED_TTL`]: removed.
/// - Written for another server or actor: left.
/// - The commit is not on the remote: nothing was published, so the record
///   is removed (the commit stays in the local branch).
/// - The server's newest handoff is the record's: marked `recorded`.
/// - The task was claimed since the checkpoint started (by anyone, the
///   actor included): renamed `<name>.rejected.json`, so an older handoff
///   is not put on top of what the new claim recorded.
/// - The caller may still hand off: the handoff (or release) is recorded.
///   A release whose lease expired and was swept is recorded as a handoff
///   without the release ([`lapsed_release`]); the task is already free.
/// - The server would refuse it (the task is closed, say), or refuses the
///   call: renamed `<name>.rejected.json`.
/// - No answer, or git fails: left for the next start.
///
/// Before that, `.rejected.json` records older than [`REJECTED_TTL`] are
/// removed.
pub async fn resume(state_dir: &Path, server: &str, tracker: &Tracker) -> Vec<String> {
    let records = Records::new(state_dir);
    let mut done: Vec<String> = records
        .expire_rejected(std::time::SystemTime::now())
        .into_iter()
        .map(|p| format!("removed {}, rejected over 30 days ago", p.display()))
        .collect();
    let mut me: Option<String> = None;
    for p in records.json_files() {
        let Ok(Some(_lock)) = procs::try_lock(&Records::lock_path_of(&p)) else {
            continue;
        };
        let mut r = match read_file(&p) {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("{}: unreadable checkpoint record: {e:#}", p.display());
                reject(&p);
                continue;
            }
        };
        if r.stage == Stage::Recorded {
            if now_ms().saturating_sub(r.updated_ms) > RECORDED_TTL.as_millis() as u64 {
                let _ = std::fs::remove_file(&p);
            }
            continue;
        }
        if r.server.trim_end_matches('/') != server.trim_end_matches('/') {
            continue;
        }
        if me.is_none() {
            match tracker.call::<Value>("whoami", json!({})).await {
                Ok(v) => me = v["actor"]["display"].as_str().map(String::from),
                Err(e) => {
                    tracing::warn!("checkpoint records not completed: whoami failed: {e:#}");
                    return done;
                }
            }
        }
        let me = me.as_deref().unwrap_or_default();
        if r.actor != me {
            continue;
        }
        match resume_one(&records, tracker, &mut r, me).await {
            Ok(Outcome::Done(what)) => {
                let what = format!("checkpoint of {} at {}: {what}", r.task, r.commit());
                tracing::info!("{what}");
                done.push(what);
            }
            Ok(Outcome::Reject(why)) => {
                let what = format!(
                    "checkpoint of {} at {}: not recorded, {why}; kept as {}.rejected.json",
                    r.task,
                    r.commit(),
                    p.file_stem().unwrap_or_default().to_string_lossy()
                );
                tracing::warn!("{what}");
                reject(&p);
                done.push(what);
            }
            Err(e) => tracing::warn!(
                "checkpoint of {} at {}: left for the next start: {e:#}",
                r.task,
                r.commit()
            ),
        }
    }
    done
}

enum Outcome {
    Done(String),
    Reject(String),
}

async fn resume_one(
    records: &Records,
    tracker: &Tracker,
    r: &mut Record,
    me: &str,
) -> Result<Outcome> {
    if !r.repo_root.is_dir() {
        return Ok(Outcome::Reject(format!(
            "its repository {} is gone",
            r.repo_root.display()
        )));
    }
    let repo = Repo::open(&r.repo_root).await?;
    if !on_remote(&repo, &r.remote, r.remote_branch(), r.commit()).await? {
        let _ = std::fs::remove_file(records.path(&r.task));
        return Ok(Outcome::Done(
            "the commit is not on the remote, so nothing was recorded and the record was removed"
                .into(),
        ));
    }
    if let Some(h) = newest_handoff(tracker, &r.task).await?
        && r.is(&h, me)
    {
        records.recorded(r);
        return Ok(Outcome::Done("the handoff was already recorded".into()));
    }
    let detail: Value = tracker
        .call("get_task", json!({ "task": r.task, "detail": "full" }))
        .await?;
    if r.claim != last_claim(&detail) {
        return Ok(Outcome::Reject(
            "the task was claimed again after the checkpoint started".into(),
        ));
    }
    let lapsed = r.release && lapsed_release(&detail, me);
    let release = r.release && !lapsed;
    let session = r
        .handoff
        .agent
        .as_ref()
        .and_then(|a| a.session_id.as_deref());
    if let Some(why) = refusal(&detail, me, session, release) {
        return Ok(Outcome::Reject(why));
    }
    match send(tracker, r, release).await {
        Ok(_) => {
            records.recorded(r);
            Ok(Outcome::Done(if release {
                "a later client start released the task with the handoff".into()
            } else if lapsed {
                format!(
                    "a later client start recorded the handoff; the lease had expired, so the \
                     task was already {} and was not released{}",
                    detail["task"]["state"].as_str().unwrap_or("free"),
                    match r.release_state {
                        Some(s) =>
                            format!(" to {}", serde_json::to_value(s)?.as_str().unwrap_or("?")),
                        None => String::new(),
                    }
                )
            } else {
                "a later client start recorded the handoff".into()
            }))
        }
        Err(e) if is_refusal(&e) => Ok(Outcome::Reject(format!("the server refused it: {e:#}"))),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_the_lowercase_ref_in_hex() {
        assert_eq!(Records::key("AB-1"), "61622d31");
        assert_eq!(Records::key("ab-1"), Records::key("AB-1"));
    }

    #[test]
    fn refusal_follows_the_servers_rules() {
        let d = |holder: Value, claimant: &str| {
            json!({
                "task": { "ref": "AB-1", "state": "in_progress", "lease_holder": holder },
                "history": [ { "kind": "task_claimed", "actor": claimant } ],
            })
        };
        assert!(refusal(&d(json!("me"), "me"), "me", None, true).is_none());
        assert!(refusal(&d(json!("you"), "you"), "me", None, false).is_some());
        assert!(refusal(&d(Value::Null, "me"), "me", None, false).is_none());
        assert!(refusal(&d(Value::Null, "me"), "me", None, true).is_some());
        assert!(refusal(&d(Value::Null, "you"), "me", None, false).is_some());

        // A lease of a job of the same actor, live or lapsed.
        let job = "6b296b6f-50644-3-ceb82003";
        let of = |holder: Value, session: Value| {
            json!({
                "task": { "ref": "AB-1", "state": "in_progress", "lease_holder": holder,
                          "lease_session_id": if holder.is_null() { Value::Null } else { session.clone() } },
                "history": [ { "kind": "task_claimed", "actor": "me",
                               "data": { "agent": { "session_id": session } } } ],
            })
        };
        for holder in [json!("me"), Value::Null] {
            let d = of(holder.clone(), json!(job));
            for other in [
                None,
                Some("a-claude-session"),
                Some("6b296b6f-50644-4-ceb82003"),
            ] {
                let why = refusal(&d, "me", other, false).unwrap();
                assert!(why.contains(job), "{why}");
            }
            assert_eq!(refusal(&d, "me", Some(job), false), None);
            // Not a job's: another session of the actor may continue it.
            let d = of(holder.clone(), json!("a-claude-session"));
            assert_eq!(refusal(&d, "me", Some("another"), false), None);
            assert_eq!(
                refusal(&of(holder.clone(), Value::Null), "me", None, false),
                None
            );
            // A server without the field has no such rule.
            let mut old = of(holder, json!(job));
            old["task"]
                .as_object_mut()
                .unwrap()
                .remove("lease_session_id");
            assert_eq!(refusal(&old, "me", None, false), None);
        }
    }

    #[tokio::test]
    async fn a_start_removes_only_old_rejected_records() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(DIR);
        std::fs::create_dir_all(&dir).unwrap();
        let now = std::time::SystemTime::now();
        let age = |name: &str, secs: u64| {
            let p = dir.join(name);
            std::fs::write(&p, "{}").unwrap();
            let f = std::fs::File::options().write(true).open(&p).unwrap();
            f.set_modified(now - Duration::from_secs(secs)).unwrap();
            p
        };
        let day = 24 * 3600;
        let old = age("61.rejected.json", 31 * day);
        let young = age("62.rejected.json", 29 * day);
        let lock = age("61.lock", 31 * day);
        // No `pushing` record, so the tracker is never called.
        let tracker = Tracker::new("http://127.0.0.1:9", "t");
        let done = resume(tmp.path(), "http://127.0.0.1:9", &tracker).await;
        assert!(!old.exists());
        assert!(young.exists());
        assert!(lock.exists());
        assert_eq!(done.len(), 1, "{done:?}");
    }

    #[test]
    fn a_release_lapses_only_for_the_last_claimant_of_a_free_open_task() {
        let d = |state: &str, holder: Value, claimant: &str| {
            json!({
                "task": { "ref": "AB-1", "state": state, "lease_holder": holder },
                "history": [ { "kind": "task_claimed", "actor": claimant } ],
            })
        };
        assert!(lapsed_release(&d("ready", Value::Null, "me"), "me"));
        assert!(lapsed_release(&d("review", Value::Null, "me"), "me"));
        assert!(!lapsed_release(&d("ready", Value::Null, "you"), "me"));
        assert!(!lapsed_release(&d("in_progress", json!("me"), "me"), "me"));
        assert!(!lapsed_release(&d("done", Value::Null, "me"), "me"));
    }
}
