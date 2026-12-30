//! Who owns a job's lease, decided from the task's history, and the step
//! every job owner runs before a push to the task branch or a release
//! (docs/design.md, "Job supervisors", "Stage 2: recovery that finishes
//! jobs", S1 and S2).

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use autobahn_types::AgentInfo;
use serde_json::{Value, json};

use crate::jobfiles::{self, LeaseLost, State};
use crate::tracker::{Tracker, is_refusal, is_unauthorized};

/// The skew margin (S2): a renewal or claim must leave the lease at least
/// this long by this machine's clock before a push or release.
pub const SKEW_MARGIN: Duration = Duration::from_secs(5 * 60);

/// The note every release a job makes starts with (S1).
pub fn release_note(job_id: &str) -> String {
    format!("autobahn job {job_id}")
}

/// [`release_note`] followed by `": "` and `rest`.
pub fn release_note_with(job_id: &str, rest: &str) -> String {
    format!("autobahn job {job_id}: {rest}")
}

/// Whether a release's `note` is job `job_id`'s.
fn is_job_note(note: Option<&str>, job_id: &str) -> bool {
    let p = release_note(job_id);
    note.is_some_and(|n| n == p || n.strip_prefix(&p).is_some_and(|r| r.starts_with(':')))
}

/// The facts about a job the classification needs.
#[derive(Debug, Clone)]
pub struct Who {
    pub job_id: String,
    pub worker_actor: String,
    /// A stage-1 owner had the job (S11).
    pub stage1_owned: bool,
    /// The task's state when it was dispatched.
    pub prior_state: String,
}

impl Who {
    pub fn of(job_id: &str, st: &State) -> Self {
        Self {
            job_id: job_id.to_string(),
            worker_actor: st.worker_actor.clone(),
            stage1_owned: st.stage1_owned,
            prior_state: st.prior_state.clone(),
        }
    }

    fn by_worker(&self, e: &Value) -> bool {
        e["actor"].as_str() == Some(self.worker_actor.as_str())
    }

    fn session(e: &Value) -> Option<&str> {
        e["data"]["agent"]["session_id"].as_str()
    }

    /// A `task_claimed` or `lease_renewed` of this job.
    fn is_claim(&self, e: &Value) -> bool {
        matches!(e["kind"].as_str(), Some("task_claimed" | "lease_renewed"))
            && self.by_worker(e)
            && Self::session(e) == Some(self.job_id.as_str())
    }

    /// The job's own release: by the worker's actor with the job's note.
    fn is_own_release(&self, e: &Value) -> bool {
        e["kind"] == "task_released"
            && self.by_worker(e)
            && is_job_note(e["data"]["note"].as_str(), &self.job_id)
    }

    /// One of the job's handoffs: tagged with the job's session id, or, for
    /// a job a stage-1 owner had, any by the worker's actor.
    fn is_handoff(&self, e: &Value) -> bool {
        e["kind"] == "handoff_written"
            && (Self::session(e) == Some(self.job_id.as_str())
                || (self.stage1_owned && self.by_worker(e) && Self::session(e).is_none()))
    }

    /// Whether `e` leaves the job's ownership intact. Only an event that
    /// takes the lease or the task counts against the job: a claim or
    /// renewal that is not the job's, a release, a completion, a
    /// `handoff_written` (part of a release, or the job's own; [`classify`]
    /// sorts those out), a `group_abandoned` (the sweep records it after
    /// `lease_expired`, so a job that wakes reads the abandon as a lost
    /// lease), a `lease_expired` with an actor (the sweep records it with
    /// none; one with an actor is not the sweep, so it is defensive), or a
    /// `task_updated` that re-scopes the task. A `task_updated` re-scopes
    /// when its data has a `state` or `reproposed` (`update_task` clears
    /// the lease with `LEASE_CLEARED`), or a `title`, `body` or
    /// `acceptance`: the lease may still name the job, since the server
    /// lets any session of the holder's actor edit without `force`, but the
    /// job is working from text that has changed. A label, priority,
    /// assignee, workstream or `blocked_on` edit changes neither.
    /// Any other event on a claimed task — a `progress` note or
    /// `owner_answer_applied` by another actor, an attempt record —
    /// changes neither the lease nor the task, so it is not read as a
    /// loss: whether the lease still names the job is decided from these
    /// lease events and, before any push, from the renewal response's
    /// holder and session ([`holds`]; AB-3841).
    fn allowed(&self, e: &Value) -> bool {
        match e["kind"].as_str() {
            Some("task_claimed" | "lease_renewed") => self.is_claim(e),
            Some("task_released" | "task_completed" | "handoff_written" | "group_abandoned") => {
                false
            }
            Some("task_updated") => RESCOPE.iter().all(|k| e["data"][*k].is_null()),
            Some("lease_expired") => e["actor"].is_null(),
            _ => true,
        }
    }
}

/// The `task_updated` data keys that mean the task was re-scoped under the
/// job: a state move or re-proposal (both clear the lease), or a change to
/// the text the job works from.
const RESCOPE: [&str; 5] = ["state", "reproposed", "title", "body", "acceptance"];

/// S1's classification of one `get_task` response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Class {
    /// The history has no claim by the job.
    NoClaim,
    /// Every event after the job's first claim is allowed; `swept` when a
    /// `lease_expired` follows its newest claim.
    Own { swept: bool },
    /// The first event after the claim that is not allowed is the job's own
    /// release (or the handoff that belongs to it).
    Released { handoff_id: Option<String> },
    /// Every event after the claim that is not allowed is one of the job's
    /// handoffs that belongs to no release.
    OwnHandoff,
    /// Anything else: the first event after the claim that is not allowed.
    Touched {
        event_id: i64,
        kind: String,
        actor: Option<String>,
    },
}

impl Class {
    /// What `lease_lost` records for this result.
    pub fn lost(&self) -> LeaseLost {
        match self {
            Class::Touched {
                event_id,
                kind,
                actor,
            } => LeaseLost {
                event_id: Some(*event_id),
                kind: Some(kind.clone()),
                actor: actor.clone(),
                reason: None,
            },
            Class::NoClaim => LeaseLost {
                reason: Some("the history has no claim by the job".into()),
                ..LeaseLost::default()
            },
            Class::OwnHandoff => LeaseLost {
                reason: Some(
                    "the job wrote a handoff with no release after its claim (its lease had \
                     expired)"
                        .into(),
                ),
                ..LeaseLost::default()
            },
            Class::Released { .. } => LeaseLost {
                reason: Some("the job already released the task".into()),
                ..LeaseLost::default()
            },
            Class::Own { .. } => LeaseLost::default(),
        }
    }
}

/// The history's events, ordered by id.
fn events(v: &Value) -> Vec<&Value> {
    let mut h: Vec<&Value> = v["history"].as_array().into_iter().flatten().collect();
    h.sort_by_key(|e| e["id"].as_i64());
    h
}

fn id_of(e: &Value) -> i64 {
    e["id"].as_i64().unwrap_or(0)
}

/// The task states a stage-1 owner could have released into.
fn stage1_states(prior: &str) -> [&str; 4] {
    let lost = match prior {
        "review" | "blocked" => prior,
        _ => "ready",
    };
    let release = match prior {
        "backlog" | "ready" | "review" | "blocked" => prior,
        _ => "ready",
    };
    ["review", "blocked", lost, release]
}

/// The stage-1 fallback (S1): a release with no note by the worker's actor
/// that is the first event after the job's claim under stage 1's own event
/// filter (claims, releases, completions, `lease_expired`, and
/// `task_updated` with a state). Returns its `handoff_id`.
fn stage1_release(v: &Value, w: &Who) -> Option<Option<String>> {
    let evs = events(v);
    let claim = evs.iter().find(|e| {
        e["kind"] == "task_claimed" && w.by_worker(e) && Who::session(e) == Some(w.job_id.as_str())
    })?;
    let claim = id_of(claim);
    let first = evs.iter().find(|e| {
        id_of(e) > claim
            && match e["kind"].as_str() {
                Some(
                    "task_claimed" | "lease_renewed" | "task_released" | "task_completed"
                    | "lease_expired",
                ) => true,
                Some("task_updated") => !e["data"]["state"].is_null(),
                _ => false,
            }
    })?;
    let states = stage1_states(&w.prior_state);
    (first["kind"] == "task_released"
        && w.by_worker(first)
        && first["data"]["state"]
            .as_str()
            .is_some_and(|s| states.contains(&s)))
    .then(|| first["data"]["handoff_id"].as_str().map(str::to_string))
}

/// The ids of the handoffs recorded by the job's own releases.
fn own_release_handoffs(evs: &[&Value], w: &Who) -> HashSet<String> {
    evs.iter()
        .filter(|e| w.is_own_release(e))
        .filter_map(|e| e["data"]["handoff_id"].as_str().map(str::to_string))
        .collect()
}

/// The ids of the handoffs recorded by any release.
fn release_handoffs(evs: &[&Value]) -> HashSet<String> {
    evs.iter()
        .filter(|e| e["kind"] == "task_released")
        .filter_map(|e| e["data"]["handoff_id"].as_str().map(str::to_string))
        .collect()
}

fn handoff_id(e: &Value) -> Option<&str> {
    e["data"]["handoff_id"].as_str()
}

/// S1: classify the history of `v`, a `get_task` response with the full
/// history.
pub fn classify(v: &Value, w: &Who) -> Class {
    let evs = events(v);
    let Some(c0) = evs.iter().position(|e| w.is_claim(e)) else {
        return Class::NoClaim;
    };
    if w.stage1_owned
        && let Some(h) = stage1_release(v, w)
    {
        return Class::Released { handoff_id: h };
    }
    let after = &evs[c0 + 1..];
    let not_allowed: Vec<&Value> = after.iter().copied().filter(|e| !w.allowed(e)).collect();
    let Some(first) = not_allowed.first() else {
        let cn = after
            .iter()
            .rev()
            .find(|e| w.is_claim(e))
            .map(|e| id_of(e))
            .unwrap_or(id_of(evs[c0]));
        let swept = after
            .iter()
            .any(|e| e["kind"] == "lease_expired" && id_of(e) > cn);
        return Class::Own { swept };
    };
    if w.is_own_release(first) {
        return Class::Released {
            handoff_id: first["data"]["handoff_id"].as_str().map(str::to_string),
        };
    }
    let own = own_release_handoffs(&evs, w);
    if first["kind"] == "handoff_written" && handoff_id(first).is_some_and(|h| own.contains(h)) {
        return Class::Released {
            handoff_id: handoff_id(first).map(str::to_string),
        };
    }
    let released = release_handoffs(&evs);
    if not_allowed
        .iter()
        .all(|e| w.is_handoff(e) && !handoff_id(e).is_some_and(|h| released.contains(h)))
    {
        return Class::OwnHandoff;
    }
    Class::Touched {
        event_id: id_of(first),
        kind: first["kind"].as_str().unwrap_or("?").to_string(),
        actor: first["actor"].as_str().map(str::to_string),
    }
}

/// S3 step 2: why the side-branch handoff must not be written, decided on a
/// `get_task` response made just before it. `lost` is the job's
/// `lease_lost`.
pub fn side_handoff_skip(v: &Value, w: &Who, lost: Option<&LeaseLost>) -> Option<String> {
    let class = classify(v, w);
    if class == Class::OwnHandoff {
        return Some("the job's own handoff is the newest after its claim".into());
    }
    let evs = events(v);
    let c0 = evs.iter().find(|e| w.is_claim(e)).map(|e| id_of(e))?;
    let from = lost.and_then(|l| l.event_id).unwrap_or(c0);
    let released = release_handoffs(&evs);
    let own_released = own_release_handoffs(&evs, w);
    if evs.iter().any(|e| {
        id_of(e) > from && w.is_handoff(e) && !handoff_id(e).is_some_and(|h| released.contains(h))
    }) {
        return Some(
            "an earlier owner of this job already wrote the handoff naming the side branch".into(),
        );
    }
    let other = evs.iter().find(|e| {
        id_of(e) > c0
            && w.by_worker(e)
            && match e["kind"].as_str() {
                Some("task_claimed" | "lease_renewed") => {
                    Who::session(e) != Some(w.job_id.as_str())
                }
                Some("task_released") => {
                    !w.is_own_release(e)
                        && !(w.stage1_owned && matches!(class, Class::Released { .. }))
                }
                Some("handoff_written") => {
                    !w.is_handoff(e) && !handoff_id(e).is_some_and(|h| own_released.contains(h))
                }
                _ => false,
            }
    });
    other.map(|e| {
        format!(
            "another session of {} acted on the task after the job's claim (event {}, {})",
            w.worker_actor,
            id_of(e),
            e["kind"].as_str().unwrap_or("?")
        )
    })
}

/// What [`Secure::run`] found.
#[derive(Debug, Clone)]
pub enum Secured {
    /// The lease is the job's, live for at least the skew margin: push or
    /// release.
    Go,
    /// An earlier try of this job's release was applied.
    Released { handoff_id: Option<String> },
    /// The lease is lost; `lease_lost` is written.
    Lost(LeaseLost),
    /// The server gave no response within the retry budget (S2 step 5),
    /// or refused the token the call was sent with.
    NoResponse(NoAnswer),
}

/// A call the server gave no answer the job can act on: no response within
/// the retry budget, or a 401 for the token, which is not an answer to the
/// call either. Both are retried by the next recovery, but a refused token
/// needs the owner to correct it in client.toml, so it is told apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoAnswer {
    /// The error, with its causes.
    pub error: String,
    /// Whether the server refused the token (HTTP 401).
    pub token_refused: bool,
}

impl NoAnswer {
    pub fn of(e: &anyhow::Error) -> NoAnswer {
        NoAnswer {
            error: format!("{e:#}"),
            token_refused: is_unauthorized(e),
        }
    }

    /// What `call` got, for a log line: "<call> got no response", or that
    /// the server refused the token.
    pub fn of_call(&self, call: &str) -> String {
        if self.token_refused {
            format!("{call}: the server refused the token (HTTP 401)")
        } else {
            format!("{call} got no response")
        }
    }

    /// This answer, its error prefixed with the step it came from.
    pub fn during(self, step: &str) -> NoAnswer {
        NoAnswer {
            error: format!("{step}: {}", self.error),
            ..self
        }
    }

    /// What went wrong before `what`, for a message: "the server did not
    /// respond before the push", or that it refused the token, followed by
    /// `advice`, which says where the token is corrected. Without the
    /// error, so it carries no server URL or response body.
    pub fn before(&self, what: &str, advice: &str) -> String {
        if self.token_refused {
            format!("the server refused the token before {what} (HTTP 401); {advice}")
        } else {
            format!("the server did not respond before {what}")
        }
    }
}

impl std::fmt::Display for NoAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.error)
    }
}

impl From<&NoAnswer> for NoAnswer {
    fn from(e: &NoAnswer) -> NoAnswer {
        e.clone()
    }
}

impl From<&anyhow::Error> for NoAnswer {
    fn from(e: &anyhow::Error) -> NoAnswer {
        NoAnswer::of(e)
    }
}

/// What S2 needs: the server, the job, and its state file.
#[derive(Clone)]
pub struct Secure {
    pub tracker: Arc<Tracker>,
    pub task: String,
    pub who: Who,
    pub agent: AgentInfo,
    pub ctl: PathBuf,
    pub state: Arc<Mutex<State>>,
    /// The attempt group and slot the job fills. A re-claim must name them:
    /// the server refuses a plain claim while the group is open.
    pub group: Option<(String, i64)>,
    /// Test hook: added to this machine's clock in the skew margin test.
    pub clock_offset_ms: i64,
    /// Test hook: a pause point after the claim (`after_reclaim`).
    pub pause_after_reclaim: Option<PathBuf>,
}

/// Whether the server refused a `log_progress` because the job's lease ended:
/// it expired, or, for a call with a job token, the sweeper has cleared it.
fn is_expired_refusal(e: &anyhow::Error) -> bool {
    let m = format!("{e:#}");
    is_refusal(e) && (m.contains("expired; claim_task again") || m.contains("holds no lease on"))
}

/// Whether the server refused a `log_progress` because the lease is not the
/// job's now: [`is_expired_refusal`], or another job or session holds it.
pub fn is_lease_refusal(e: &anyhow::Error) -> bool {
    is_expired_refusal(e) || (is_refusal(e) && format!("{e:#}").contains(" is held for "))
}

/// Whether the task `t` is leased by `who`'s job: its actor holds the lease,
/// and the lease's session, which a server from before leases recorded it
/// does not send, is the job.
pub fn holds(t: &Value, who: &Who) -> bool {
    t["lease_holder"].as_str() == Some(who.worker_actor.as_str())
        && t["lease_session_id"]
            .as_str()
            .is_none_or(|s| s == who.job_id)
}

/// `lease_expires_at` of a task (RFC 3339) in ms since the epoch.
fn expires_ms(t: &Value) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(t["lease_expires_at"].as_str()?)
        .ok()
        .map(|d| d.timestamp_millis())
}

impl Secure {
    /// Record `lost` in `state.json`, unless a lease loss is recorded
    /// already (it is never cleared or replaced).
    pub fn record_lost(&self, lost: &LeaseLost) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.lease_lost.is_none() {
            st.lease_lost = Some(lost.clone());
            if let Err(e) = jobfiles::write_state(&self.ctl, &mut st, false) {
                tracing::error!("job {}: writing state.json: {e:#}", self.who.job_id);
            }
        }
    }

    async fn get(&self) -> Result<Value, (bool, NoAnswer)> {
        match self
            .tracker
            .call::<Value>("get_task", json!({ "task": self.task, "detail": "full" }))
            .await
        {
            Ok(v) => Ok(v),
            Err(e) => Err((is_refusal(&e), NoAnswer::of(&e))),
        }
    }

    async fn claim(&self) -> Result<Value, (bool, NoAnswer)> {
        let mut agent = self.agent.clone();
        agent.session_id = Some(self.who.job_id.clone());
        let mut args = json!({
            "task": self.task,
            "lease_minutes": crate::dispatch::LEASE_MINUTES,
            "agent": agent,
        });
        if let Some((group, slot)) = &self.group {
            args["group"] = json!(group);
            args["slot"] = json!(slot);
        }
        match self.tracker.call::<Value>("claim_task", args).await {
            Ok(v) => Ok(v["task"].clone()),
            Err(e) => Err((is_refusal(&e), NoAnswer::of(&e))),
        }
    }

    /// S2 before a push to the task branch or a release: classify, renew or
    /// re-claim, classify again, and check the lease is the job's for at
    /// least the skew margin. With `renew_note`, a periodic renewal: the
    /// margin is not checked.
    pub async fn run(&self, renew_note: &str, check_margin: bool) -> Secured {
        let mut margin_retried = false;
        // Each pass ends in a result, or in a claim or renewal whose effect
        // the next pass's classification decides. Bounded, so a server that
        // keeps changing its answer cannot hold the owner forever.
        for _ in 0..8 {
            let v = match self.get().await {
                Ok(v) => v,
                Err((true, e)) => {
                    let lost = LeaseLost {
                        reason: Some(format!("get_task was refused: {e}")),
                        ..LeaseLost::default()
                    };
                    self.record_lost(&lost);
                    return Secured::Lost(lost);
                }
                Err((false, e)) => return Secured::NoResponse(e),
            };
            let class = classify(&v, &self.who);
            let response = match &class {
                Class::Released { handoff_id } => {
                    return Secured::Released {
                        handoff_id: handoff_id.clone(),
                    };
                }
                Class::NoClaim | Class::Touched { .. } | Class::OwnHandoff => {
                    let lost = class.lost();
                    self.record_lost(&lost);
                    return Secured::Lost(lost);
                }
                Class::Own { swept: false } => {
                    match self
                        .tracker
                        .call::<Value>(
                            "log_progress",
                            json!({ "task": self.task, "note": renew_note }),
                        )
                        .await
                    {
                        Ok(t) => t,
                        Err(e) if is_expired_refusal(&e) => match self.claim().await {
                            Ok(t) => {
                                if let Err(e) = self.after_claim().await {
                                    let lost = LeaseLost {
                                        reason: Some(format!("{e:#}")),
                                        ..LeaseLost::default()
                                    };
                                    self.record_lost(&lost);
                                    return Secured::Lost(lost);
                                }
                                t
                            }
                            // Refused (someone claimed meanwhile) or sent
                            // with no response: classify again.
                            Err((_, _)) => continue,
                        },
                        Err(e) if is_refusal(&e) => {
                            let lost = LeaseLost {
                                reason: Some(format!("the lease renewal was refused: {e:#}")),
                                ..LeaseLost::default()
                            };
                            self.record_lost(&lost);
                            return Secured::Lost(lost);
                        }
                        Err(e) => return Secured::NoResponse(NoAnswer::of(&e)),
                    }
                }
                Class::Own { swept: true } => match self.claim().await {
                    Ok(t) => {
                        if let Err(e) = self.after_claim().await {
                            let lost = LeaseLost {
                                reason: Some(format!("{e:#}")),
                                ..LeaseLost::default()
                            };
                            self.record_lost(&lost);
                            return Secured::Lost(lost);
                        }
                        t
                    }
                    Err((_, _)) => continue,
                },
            };
            // Step 3: classify again.
            let v = match self.get().await {
                Ok(v) => v,
                Err((true, e)) => {
                    let lost = LeaseLost {
                        reason: Some(format!("get_task was refused: {e}")),
                        ..LeaseLost::default()
                    };
                    self.record_lost(&lost);
                    return Secured::Lost(lost);
                }
                Err((false, e)) => return Secured::NoResponse(e),
            };
            match classify(&v, &self.who) {
                Class::Own { swept: false } => {}
                // Another pass decides it.
                _ => continue,
            }
            if !holds(&response, &self.who) {
                continue;
            }
            if check_margin {
                let now = jobfiles::now_ms() as i64 + self.clock_offset_ms;
                let left = expires_ms(&response).map(|e| e - now).unwrap_or(0);
                if left < SKEW_MARGIN.as_millis() as i64 {
                    if !margin_retried {
                        margin_retried = true;
                        continue;
                    }
                    let lost = LeaseLost {
                        reason: Some(format!(
                            "the lease expires in {} s by this machine's clock",
                            left.max(0) / 1000
                        )),
                        ..LeaseLost::default()
                    };
                    self.record_lost(&lost);
                    return Secured::Lost(lost);
                }
            }
            return Secured::Go;
        }
        let lost = LeaseLost {
            reason: Some("the lease could not be secured: the task kept changing".into()),
            ..LeaseLost::default()
        };
        self.record_lost(&lost);
        Secured::Lost(lost)
    }

    /// The `after_reclaim` pause point, if a test set one. `Err` when a
    /// test set one and never released it: the message names the job and
    /// its phase ([`crate::faults::HOOK_DEADLINE`]).
    async fn after_claim(&self) -> Result<()> {
        if let Some(p) = &self.pause_after_reclaim {
            let from = {
                let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                st.recovering_from.as_ref().unwrap_or(&st.phase).to_string()
            };
            crate::dispatch::pause_at(p, &format!("job {} in phase {from}", self.who.job_id))
                .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The server's refusals of `log_progress`, as `service/tasks.rs` words
    /// them, and the same text from something that is not a refusal.
    #[test]
    fn lease_refusals_are_read_from_the_servers_words() {
        let refusal = |m: &str| anyhow::Error::new(crate::tracker::ToolError(m.into()));
        let expired = [
            "your lease on WEB-1 expired; claim_task again",
            "job 19a2b3c4-100-1-0a1b2c3d holds no lease on WEB-1",
        ];
        for m in expired {
            assert!(is_expired_refusal(&refusal(m)), "{m}");
            assert!(is_lease_refusal(&refusal(m)), "{m}");
        }
        let held = "the lease on WEB-1 is held for w (session x), and this call is from w";
        assert!(!is_expired_refusal(&refusal(held)));
        assert!(is_lease_refusal(&refusal(held)));
        for m in expired.iter().chain([&held]) {
            assert!(
                !is_lease_refusal(&anyhow::anyhow!("{m}")),
                "not a refusal: {m}"
            );
        }
        assert!(!is_lease_refusal(&refusal("task WEB-1 not found")));
    }

    fn ev(id: i64, kind: &str, actor: Option<&str>, data: Value) -> Value {
        json!({ "id": id, "kind": kind, "actor": actor, "data": data })
    }

    fn claim(id: i64, job: &str) -> Value {
        ev(
            id,
            "task_claimed",
            Some("w"),
            json!({ "agent": { "session_id": job } }),
        )
    }

    fn who(stage1: bool) -> Who {
        Who {
            job_id: "j".into(),
            worker_actor: "w".into(),
            stage1_owned: stage1,
            prior_state: "ready".into(),
        }
    }

    fn task(h: Vec<Value>) -> Value {
        json!({ "history": h, "task": {} })
    }

    #[test]
    fn own_and_swept() {
        let w = who(false);
        assert_eq!(classify(&task(vec![]), &w), Class::NoClaim);
        let t = task(vec![
            claim(1, "j"),
            ev(2, "progress", Some("w"), json!({})),
            ev(3, "attempt_recorded", Some("x"), json!({})),
        ]);
        assert_eq!(classify(&t, &w), Class::Own { swept: false });
        let t = task(vec![claim(1, "j"), ev(2, "lease_expired", None, json!({}))]);
        assert_eq!(classify(&t, &w), Class::Own { swept: true });
        // A re-claim after the sweep.
        let t = task(vec![
            claim(1, "j"),
            ev(2, "lease_expired", None, json!({})),
            claim(3, "j"),
        ]);
        assert_eq!(classify(&t, &w), Class::Own { swept: false });
    }

    #[test]
    fn edits_state_moves_and_other_sessions_touch() {
        let w = who(false);
        // `update_task` with a state or a re-proposal clears the lease on
        // the server; a title, body or acceptance edit changes the text
        // the job works from. Each is a loss.
        for data in [
            json!({ "state": { "from": "in_progress", "to": "blocked" } }),
            json!({ "reproposed": true }),
            json!({ "title": "t" }),
            json!({ "body": true }),
            json!({ "acceptance": true }),
        ] {
            let t = task(vec![
                claim(1, "j"),
                ev(2, "task_updated", Some("x"), data.clone()),
            ]);
            assert!(
                matches!(classify(&t, &w), Class::Touched { event_id: 2, .. }),
                "{data}"
            );
        }
        let t = task(vec![claim(1, "j"), claim(2, "other")]);
        assert!(matches!(
            classify(&t, &w),
            Class::Touched { event_id: 2, .. }
        ));
        let t = task(vec![
            claim(1, "j"),
            ev(2, "task_completed", Some("x"), json!({})),
        ]);
        assert!(matches!(
            classify(&t, &w),
            Class::Touched { event_id: 2, .. }
        ));
    }

    /// AB-3841: another actor's writes on a claimed task that take nothing
    /// from the lease are not a loss: a progress note, an applied owner
    /// answer.
    #[test]
    fn anothers_progress_and_answers_are_not_a_loss() {
        let w = who(false);
        let t = task(vec![
            claim(1, "j"),
            ev(2, "progress", Some("x"), json!({ "note": "n" })),
            ev(
                3,
                "owner_answer_applied",
                Some("x"),
                json!({ "question": "WEB-1#q1" }),
            ),
        ]);
        assert_eq!(classify(&t, &w), Class::Own { swept: false });
    }

    /// AB-3841: an `update_task` edit that neither clears the lease nor
    /// changes the task's text is not a loss, by the worker's own actor or
    /// another one.
    #[test]
    fn label_and_other_metadata_edits_are_not_a_loss() {
        let w = who(false);
        for data in [
            json!({ "labels": { "from": [], "to": ["x"] } }),
            json!({ "priority": { "from": 2, "to": 1 } }),
            json!({ "assignee": "p" }),
            json!({ "workstream": { "from": null, "to": "ws" } }),
            json!({ "blocked_on": { "from": null, "to": "person" } }),
            json!({ "labels": { "from": [], "to": ["x"] }, "forced_over_lease": "w" }),
        ] {
            for actor in ["w", "x"] {
                let t = task(vec![
                    claim(1, "j"),
                    ev(2, "task_updated", Some(actor), data.clone()),
                ]);
                assert_eq!(classify(&t, &w), Class::Own { swept: false }, "{data}");
            }
        }
    }

    /// The sweep records `group_abandoned` after `lease_expired`, so a job
    /// that wakes reads the abandon as a lost lease, not as `Own`.
    #[test]
    fn a_group_abandon_is_a_loss() {
        let w = who(false);
        let t = task(vec![
            claim(1, "j"),
            ev(2, "lease_expired", None, json!({})),
            ev(3, "group_abandoned", None, json!({ "group": "g" })),
        ]);
        assert!(matches!(
            classify(&t, &w),
            Class::Touched { event_id: 3, .. }
        ));
    }

    /// A `lease_expired` with an actor is not the sweep's, so it is not
    /// read as the job's own expiry.
    #[test]
    fn a_lease_expired_with_an_actor_is_a_loss() {
        let w = who(false);
        let t = task(vec![
            claim(1, "j"),
            ev(2, "lease_expired", Some("x"), json!({})),
        ]);
        assert!(matches!(
            classify(&t, &w),
            Class::Touched { event_id: 2, .. }
        ));
    }

    #[test]
    fn the_jobs_release_by_note() {
        let w = who(false);
        let rel = |id, note: Option<&str>| {
            ev(
                id,
                "task_released",
                Some("w"),
                json!({ "state": "review", "note": note, "handoff_id": "h1" }),
            )
        };
        let hw = ev(
            2,
            "handoff_written",
            Some("w"),
            json!({ "handoff_id": "h1", "agent": { "session_id": "j" } }),
        );
        let t = task(vec![
            claim(1, "j"),
            hw.clone(),
            rel(3, Some("autobahn job j")),
        ]);
        assert_eq!(
            classify(&t, &w),
            Class::Released {
                handoff_id: Some("h1".into())
            }
        );
        let t = task(vec![
            claim(1, "j"),
            hw.clone(),
            rel(3, Some("autobahn job j: x")),
        ]);
        assert!(matches!(classify(&t, &w), Class::Released { .. }));
        // No note, or another job's: not the job's release (S38).
        let t = task(vec![claim(1, "j"), rel(3, None)]);
        assert!(matches!(classify(&t, &w), Class::Touched { .. }));
        let t = task(vec![claim(1, "j"), rel(3, Some("autobahn job jj"))]);
        assert!(matches!(classify(&t, &w), Class::Touched { .. }));
        // The stage-1 fallback accepts a release with no note.
        let t = task(vec![claim(1, "j"), rel(3, None)]);
        assert!(matches!(classify(&t, &who(true)), Class::Released { .. }));
    }

    #[test]
    fn a_lone_handoff_is_own_handoff() {
        let w = who(false);
        let t = task(vec![
            claim(1, "j"),
            ev(2, "lease_expired", None, json!({})),
            ev(
                3,
                "handoff_written",
                Some("w"),
                json!({ "handoff_id": "h", "agent": { "session_id": "j" } }),
            ),
        ]);
        assert_eq!(classify(&t, &w), Class::OwnHandoff);
    }

    #[test]
    fn side_handoff_skips() {
        let w = who(false);
        let edit = ev(2, "task_updated", Some("x"), json!({ "body": "b" }));
        let lost = LeaseLost {
            event_id: Some(2),
            ..LeaseLost::default()
        };
        let t = task(vec![claim(1, "j"), edit.clone()]);
        assert_eq!(side_handoff_skip(&t, &w, Some(&lost)), None);
        let t = task(vec![
            claim(1, "j"),
            edit.clone(),
            ev(
                3,
                "handoff_written",
                Some("w"),
                json!({ "handoff_id": "h", "agent": { "session_id": "j" } }),
            ),
        ]);
        assert!(side_handoff_skip(&t, &w, Some(&lost)).is_some());
        // Another session's release, or its untagged handoff.
        let t = task(vec![
            claim(1, "j"),
            edit.clone(),
            ev(
                3,
                "task_released",
                Some("w"),
                json!({ "state": "review", "note": null }),
            ),
        ]);
        assert!(side_handoff_skip(&t, &w, Some(&lost)).is_some());
        let t = task(vec![
            claim(1, "j"),
            edit,
            ev(
                3,
                "handoff_written",
                Some("w"),
                json!({ "handoff_id": "h", "agent": null }),
            ),
        ]);
        assert!(side_handoff_skip(&t, &w, Some(&lost)).is_some());
    }
}
