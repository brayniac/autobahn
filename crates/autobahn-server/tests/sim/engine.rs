//! The simulator: the real `Service` on an in-memory SQLite database and a
//! manual clock, driven by a list of events, with a reference model of the
//! task state machine checked against the database after every event.
//!
//! An event names actors and tasks by index (resolved modulo the number that
//! exist when it runs), so any subsequence of an event list is still a valid
//! list. The shrinker relies on that.

use std::collections::{BTreeSet, HashMap};

use autobahn_server::clock::Clock;
use autobahn_server::error::Error;
use autobahn_server::model::{
    Actor, AgentInfo, AttemptOutcome, NewAttempt, NewHandoff, NewReview, TaskState, Verdict,
};
use autobahn_server::service::{NewTask, Service, TaskPatch};

pub const START: i64 = 1_700_000_000_000;
const MINUTE: i64 = 60_000;
const DEFAULT_LEASE: i64 = 30;
/// Humans alice, bob and carol, and alice's agent actor `alice/bot`.
pub const ACTORS: usize = 4;
const INITIAL_TASKS: usize = 2;

/// Targets `release_task`, `update_task` and `complete_task` are asked for.
const STATES: [TaskState; 6] = [
    TaskState::Backlog,
    TaskState::Ready,
    TaskState::Review,
    TaskState::Blocked,
    TaskState::Done,
    TaskState::Canceled,
];

#[derive(Debug, Clone, PartialEq)]
pub enum Ev {
    CreateTask {
        actor: u8,
        ready: bool,
    },
    Claim {
        actor: u8,
        task: u8,
        minutes: u8,
    },
    Progress {
        actor: u8,
        task: u8,
    },
    Handoff {
        actor: u8,
        task: u8,
    },
    Release {
        actor: u8,
        task: u8,
        state: u8,
        force: bool,
        handoff: bool,
    },
    Complete {
        actor: u8,
        task: u8,
        review: bool,
    },
    Update {
        actor: u8,
        task: u8,
        state: u8,
        force: bool,
    },
    Sweep,
    /// `key` is the idempotency key; the same actor sending the same key
    /// again is a retried upload. `handoff` names the actor's own handoff
    /// on the task (or a nonexistent one if it has none).
    Attempt {
        actor: u8,
        task: u8,
        key: Option<u8>,
        handoff: bool,
    },
    /// `which` picks one of the task's attempts; `bogus` names none; `other`
    /// names an attempt of a different task, which must be NotFound.
    Review {
        actor: u8,
        task: u8,
        which: u8,
        bogus: bool,
        other: bool,
    },
    NewToken {
        actor: u8,
    },
    UseToken {
        actor: u8,
        which: u8,
    },
    RevokeToken {
        actor: u8,
        which: u8,
    },
    Advance {
        ms: i64,
    },
}

#[derive(Debug)]
pub struct Failure {
    /// Index of the event after which the check failed.
    pub step: usize,
    /// Which invariant. The shrinker keeps a failure of the same kind.
    pub kind: &'static str,
    pub msg: String,
}

pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng(seed)
    }
    fn next(&mut self) -> u64 {
        // splitmix64
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn u8(&mut self, n: u8) -> u8 {
        self.below(n as u64) as u8
    }
    fn coin(&mut self, one_in: u64) -> bool {
        self.below(one_in) == 0
    }
}

/// A random event list for `seed`. Depends on the seed only, not on any
/// state, so a failing list replays exactly.
pub fn generate(seed: u64, len: usize) -> Vec<Ev> {
    let mut r = Rng::new(seed);
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        let actor = r.u8(ACTORS as u8);
        let task = r.u8(8);
        let ev = match r.below(100) {
            0..=5 => Ev::CreateTask {
                actor,
                ready: r.coin(2),
            },
            6..=24 => Ev::Claim {
                actor,
                task,
                minutes: [1, 5, 10, 30][r.below(4) as usize],
            },
            25..=29 => Ev::Progress { actor, task },
            30..=39 => Ev::Handoff { actor, task },
            40..=46 => Ev::Release {
                actor,
                task,
                state: r.u8(STATES.len() as u8),
                force: r.coin(4),
                handoff: r.coin(2),
            },
            47..=53 => Ev::Complete {
                actor,
                task,
                review: r.coin(2),
            },
            54..=58 => Ev::Update {
                actor,
                task,
                state: r.u8(STATES.len() as u8),
                force: r.coin(3),
            },
            59..=63 => Ev::Sweep,
            64..=75 => Ev::Attempt {
                actor,
                task,
                key: if r.coin(3) { None } else { Some(r.u8(4)) },
                handoff: r.coin(3),
            },
            76..=82 => Ev::Review {
                actor,
                task,
                which: r.u8(4),
                bogus: r.coin(8),
                other: r.coin(5),
            },
            83..=85 => Ev::NewToken { actor },
            86..=88 => Ev::UseToken {
                actor,
                which: r.u8(3),
            },
            89..=90 => Ev::RevokeToken {
                actor,
                which: r.u8(3),
            },
            _ => Ev::Advance {
                // Straddles the 30 minute default lease and the 1-30 minute
                // leases claims ask for. One and thirty minutes land exactly
                // on a lease's expiry, so the expiry boundary is exercised.
                ms: [
                    1_000,
                    MINUTE,
                    4 * MINUTE,
                    9 * MINUTE,
                    29 * MINUTE,
                    30 * MINUTE,
                    31 * MINUTE,
                    600 * MINUTE,
                ][r.below(8) as usize],
            },
        };
        out.push(ev);
    }
    out
}

#[derive(Clone)]
struct MTask {
    id: String,
    reference: String,
    state: TaskState,
    lease: Option<(usize, i64)>,
    assignee: Option<usize>,
    /// The state the task was claimed from when it last moved to
    /// in_progress; read only while it is in_progress.
    in_progress_from: Option<TaskState>,
    /// Actors with at least one `task_claimed` event.
    claimers: BTreeSet<usize>,
    last_claimant: Option<usize>,
    handoffs: Vec<(String, usize)>,
    attempts: Vec<(String, usize)>,
}

impl MTask {
    fn closed(&self) -> bool {
        matches!(self.state, TaskState::Done | TaskState::Canceled)
    }
    fn live_lease(&self, now: i64) -> Option<(usize, i64)> {
        self.lease.filter(|&(_, exp)| exp > now)
    }
    fn foreign_live(&self, actor: usize, now: i64) -> bool {
        self.live_lease(now).is_some_and(|(h, _)| h != actor)
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Row {
    state: String,
    lease_actor: Option<String>,
    lease_exp: Option<i64>,
    assignee: Option<String>,
}

type TaskRow = (String, String, Option<String>, Option<i64>, Option<String>);

struct Sim {
    svc: Service,
    clock: Clock,
    actors: Vec<Actor>,
    tokens: Vec<Vec<(String, bool)>>,
    tasks: Vec<MTask>,
    keys: HashMap<(usize, u8), (usize, String)>,
    /// (id, attempt id, reviewer id) of every review the model accepted.
    reviews: BTreeSet<(String, String, String)>,
    last_event_at: i64,
    last_event_id: i64,
}

type Outcome<T> = Result<T, Error>;

/// A harness query failed: report it as a failure with a seed, not a panic.
fn db(e: sqlx::Error) -> (&'static str, String) {
    ("internal-error", format!("harness query: {e}"))
}

fn fail<T>(kind: &'static str, msg: impl Into<String>) -> Result<T, (&'static str, String)> {
    Err((kind, msg.into()))
}

/// Whether `r` agrees with the model's verdict. An internal error is never
/// a legitimate answer.
fn expect<T>(what: &str, want_ok: bool, r: &Outcome<T>) -> Result<(), (&'static str, String)> {
    match (want_ok, r) {
        (true, Ok(_))
        | (
            false,
            Err(
                Error::Conflict(_)
                | Error::Forbidden(_)
                | Error::NotFound(_)
                | Error::Invalid(_)
                | Error::Unauthorized,
            ),
        ) => Ok(()),
        (true, Err(e)) => fail(
            "rejected",
            format!("{what}: model allows it, service says {e}"),
        ),
        (false, Ok(_)) => fail(
            "accepted",
            format!("{what}: model forbids it, service accepted"),
        ),
        (false, Err(e)) => fail("internal-error", format!("{what}: {e:?}")),
    }
}

impl Sim {
    async fn new() -> Self {
        let clock = Clock::manual(START);
        let svc = Service::open_with_clock("sqlite::memory:", clock.clone())
            .await
            .unwrap();
        let mut actors = Vec::new();
        for h in ["alice", "bob", "carol"] {
            actors.push(svc.create_user(h, h, false).await.unwrap());
        }
        svc.create_customer(None, "acme", "Acme").await.unwrap();
        for h in ["alice", "bob", "carol"] {
            svc.add_member("acme", h).await.unwrap();
        }
        svc.create_project(&actors[0], "acme", "SIM", "Sim", "", None)
            .await
            .unwrap();
        let mut tokens = Vec::new();
        for a in &actors {
            let (_, t) = svc.create_token(&a.handle, None, "t0").await.unwrap();
            tokens.push(vec![(t, false)]);
        }
        let (bot, t) = svc.create_token("alice", Some("bot"), "t0").await.unwrap();
        actors.push(bot);
        tokens.push(vec![(t, false)]);
        let mut sim = Sim {
            svc,
            clock,
            actors,
            tokens,
            tasks: Vec::new(),
            keys: HashMap::new(),
            reviews: BTreeSet::new(),
            last_event_at: 0,
            last_event_id: 0,
        };
        for i in 0..INITIAL_TASKS {
            sim.create_task(0, i % 2 == 0).await.unwrap();
        }
        sim
    }

    async fn create_task(
        &mut self,
        actor: usize,
        ready: bool,
    ) -> Result<(), (&'static str, String)> {
        let state = if ready {
            TaskState::Ready
        } else {
            TaskState::Backlog
        };
        let t = self
            .svc
            .create_task(
                &self.actors[actor],
                NewTask {
                    project: "SIM".into(),
                    title: "t".into(),
                    state: Some(state),
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| ("internal-error", format!("create_task: {e:?}")))?;
        self.tasks.push(MTask {
            id: t.id,
            reference: t.reference,
            state,
            lease: None,
            assignee: None,
            in_progress_from: None,
            claimers: BTreeSet::new(),
            last_claimant: None,
            handoffs: Vec::new(),
            attempts: Vec::new(),
        });
        Ok(())
    }

    async fn rows(&self) -> Result<HashMap<String, Row>, (&'static str, String)> {
        let rows: Vec<TaskRow> = sqlx::query_as(
            "SELECT id, state, lease_actor_id, lease_expires_at, assignee_actor_id FROM tasks",
        )
        .fetch_all(self.svc.pool())
        .await
        .map_err(db)?;
        Ok(rows
            .into_iter()
            .map(|(id, state, lease_actor, lease_exp, assignee)| {
                (
                    id,
                    Row {
                        state,
                        lease_actor,
                        lease_exp,
                        assignee,
                    },
                )
            })
            .collect())
    }

    /// Apply one event: check the service's answer against the model, update
    /// the model, and return the event's kind for the transition check.
    async fn apply(&mut self, ev: &Ev) -> Result<&'static str, (&'static str, String)> {
        let now = self.clock.now();
        let ntasks = self.tasks.len();
        let pick = |t: u8| t as usize % ntasks;
        let kind = match *ev {
            Ev::CreateTask { actor, ready } => {
                self.create_task(actor as usize % ACTORS, ready).await?;
                "create"
            }
            Ev::Claim {
                actor,
                task,
                minutes,
            } => {
                let (a, ti) = (actor as usize % ACTORS, pick(task));
                let t = &self.tasks[ti];
                let want = !t.closed() && !t.foreign_live(a, now);
                let r = self
                    .svc
                    .claim_task(&self.actors[a], &t.reference, Some(minutes as i64), None)
                    .await;
                expect("claim_task", want, &r)?;
                if want {
                    let t = &mut self.tasks[ti];
                    let renewed = t.live_lease(now).is_some_and(|(h, _)| h == a);
                    t.lease = Some((a, now + minutes as i64 * MINUTE));
                    t.assignee = Some(a);
                    if matches!(
                        t.state,
                        TaskState::Backlog | TaskState::Ready | TaskState::Review
                    ) {
                        t.in_progress_from = Some(t.state);
                        t.state = TaskState::InProgress;
                    }
                    t.claimers.insert(a);
                    if !renewed {
                        t.last_claimant = Some(a);
                    }
                }
                "claim"
            }
            Ev::Progress { actor, task } => {
                let (a, ti) = (actor as usize % ACTORS, pick(task));
                let t = &self.tasks[ti];
                // A holder whose expired lease is still on the row (not yet
                // swept) is refused; a live holder's lease is extended;
                // anyone else, including a holder already swept, only logs.
                let expired_holder = t.lease.is_some_and(|(h, exp)| h == a && exp <= now);
                let r = self
                    .svc
                    .log_progress(&self.actors[a], &t.reference, "note")
                    .await;
                expect("log_progress", !expired_holder, &r)?;
                let t = &mut self.tasks[ti];
                if let Some((h, exp)) = t.lease
                    && h == a
                    && exp > now
                {
                    t.lease = Some((h, exp.max(now + DEFAULT_LEASE * MINUTE)));
                }
                "progress"
            }
            Ev::Handoff { actor, task } => {
                let (a, ti) = (actor as usize % ACTORS, pick(task));
                let t = &self.tasks[ti];
                let holds = t.live_lease(now).is_some_and(|(h, _)| h == a);
                // Documented: the holder of a live lease, or the last
                // claimant while nobody holds one. Closed tasks take no
                // handoff (docs/design.md, Handoffs).
                let late = !t.closed() && t.live_lease(now).is_none() && t.last_claimant == Some(a);
                let want = holds || late;
                let r = self
                    .svc
                    .write_handoff(&self.actors[a], &t.reference, &handoff_body())
                    .await;
                expect("write_handoff", want, &r)?;
                if let Ok(h) = &r {
                    let t = &mut self.tasks[ti];
                    t.handoffs.push((h.id.clone(), a));
                    if holds && let Some((h, exp)) = t.lease {
                        t.lease = Some((h, exp.max(now + DEFAULT_LEASE * MINUTE)));
                    }
                }
                "handoff"
            }
            Ev::Release {
                actor,
                task,
                state,
                force,
                handoff,
            } => {
                let (a, ti) = (actor as usize % ACTORS, pick(task));
                let target = STATES[state as usize % STATES.len()];
                let t = &self.tasks[ti];
                // Matches current service behaviour; docs/design.md does not
                // specify it. `mine` ignores expiry, so the holder of an
                // expired, unswept lease can release it without force.
                let mine = t.lease.is_some_and(|(h, _)| h == a);
                let want = !t.closed() && (mine || force);
                let h = handoff.then(handoff_body);
                let r = self
                    .svc
                    .release_task(
                        &self.actors[a],
                        &t.reference,
                        Some(target),
                        None,
                        h.as_ref(),
                        force,
                    )
                    .await;
                expect("release_task", want, &r)?;
                if want {
                    let t = &mut self.tasks[ti];
                    t.lease = None;
                    t.state = target;
                    if matches!(target, TaskState::Ready | TaskState::Backlog) {
                        t.assignee = None;
                    }
                    if handoff {
                        // The handoff's id is not returned; take it from the
                        // task_released event, not from the handoffs table,
                        // so a release that drops its handoff is caught.
                        let id: Option<String> = sqlx::query_scalar(
                            "SELECT json_extract(data, '$.handoff_id') FROM events \
                             WHERE task_id = ? AND kind = 'task_released' ORDER BY id DESC LIMIT 1",
                        )
                        .bind(&t.id)
                        .fetch_optional(self.svc.pool())
                        .await
                        .map_err(db)?
                        .flatten();
                        let Some(id) = id else {
                            return fail(
                                "internal-error",
                                format!("{}: release with a handoff recorded none", t.reference),
                            );
                        };
                        t.handoffs.push((id, a));
                    }
                }
                "release"
            }
            Ev::Complete {
                actor,
                task,
                review,
            } => {
                let (a, ti) = (actor as usize % ACTORS, pick(task));
                let target = if review {
                    TaskState::Review
                } else {
                    TaskState::Done
                };
                let t = &self.tasks[ti];
                let want = !t.foreign_live(a, now) && !t.closed();
                let r = self
                    .svc
                    .complete_task(&self.actors[a], &t.reference, "done", Some(target), None)
                    .await;
                expect("complete_task", want, &r)?;
                if want {
                    let t = &mut self.tasks[ti];
                    t.lease = None;
                    t.state = target;
                    t.assignee = t.assignee.or(Some(a));
                }
                "complete"
            }
            Ev::Update {
                actor,
                task,
                state,
                force,
            } => {
                let (a, ti) = (actor as usize % ACTORS, pick(task));
                let target = STATES[state as usize % STATES.len()];
                let t = &self.tasks[ti];
                let want = !t.foreign_live(a, now) || force;
                let r = self
                    .svc
                    .update_task(
                        &self.actors[a],
                        &t.reference,
                        TaskPatch {
                            state: Some(target),
                            force,
                            ..Default::default()
                        },
                    )
                    .await;
                expect("update_task", want, &r)?;
                if want {
                    let t = &mut self.tasks[ti];
                    t.state = target;
                    t.lease = None;
                }
                "update"
            }
            Ev::Sweep => {
                let expected = self
                    .tasks
                    .iter()
                    .filter(|t| t.lease.is_some_and(|(_, exp)| exp <= now))
                    .count() as u64;
                let n = self
                    .svc
                    .sweep_expired_leases()
                    .await
                    .map_err(|e| ("internal-error", format!("sweep: {e:?}")))?;
                if n != expected {
                    return fail(
                        "sweep-count",
                        format!("swept {n}, model expected {expected}"),
                    );
                }
                for t in &mut self.tasks {
                    if t.lease.is_some_and(|(_, exp)| exp <= now) {
                        t.lease = None;
                        if t.state == TaskState::InProgress {
                            if t.in_progress_from == Some(TaskState::Review) {
                                t.state = TaskState::Review;
                            } else {
                                t.state = TaskState::Ready;
                                t.assignee = None;
                            }
                        }
                    }
                }
                "sweep"
            }
            Ev::Attempt {
                actor,
                task,
                key,
                handoff,
            } => {
                let (a, ti) = (actor as usize % ACTORS, pick(task));
                let t = &self.tasks[ti];
                let prior = key.and_then(|k| self.keys.get(&(a, k)).cloned());
                let own_handoff = t
                    .handoffs
                    .iter()
                    .rev()
                    .find(|(_, h)| *h == a)
                    .map(|(id, _)| id.clone());
                let handoff_id = handoff.then(|| {
                    own_handoff
                        .clone()
                        .unwrap_or_else(|| "no-such-handoff".into())
                });
                let want = match &prior {
                    Some((pt, _)) => *pt == ti,
                    None => t.claimers.contains(&a) && (!handoff || own_handoff.is_some()),
                };
                let new = NewAttempt {
                    job_id: None,
                    served_models: None,
                    agent_session_id: None,
                    task: t.reference.clone(),
                    agent: AgentInfo {
                        agent: "pi".into(),
                        model: Some("m".into()),
                        ..Default::default()
                    },
                    worker: None,
                    outcome: AttemptOutcome::Succeeded,
                    error: None,
                    base_commit: "abc1234".into(),
                    code: None,
                    handoff_id,
                    duration_ms: None,
                    prompt: "p".into(),
                    prompt_sources: vec![],
                    prompt_template: None,
                    prompt_template_version: None,
                    trajectory: None,
                    trajectory_format: None,
                    diff: None,
                    usage: None,
                    sibling_refs: None,
                    default_branch_commit: None,
                    delivered_memories: vec![],
                    memory_arm: None,
                    memory_fetch_status: None,
                    idempotency_key: key.map(|k| format!("k{k}")),
                };
                let r = self.svc.record_attempt(&self.actors[a], &new).await;
                expect("record_attempt", want, &r)?;
                if let Ok(att) = &r {
                    match prior {
                        Some((_, id)) if att.id != id => {
                            return fail(
                                "attempt-dup",
                                format!(
                                    "retry with the same key returned {}, first upload was {id}",
                                    att.id
                                ),
                            );
                        }
                        Some(_) => {}
                        None => {
                            self.tasks[ti].attempts.push((att.id.clone(), a));
                            if let Some(k) = key {
                                self.keys.insert((a, k), (ti, att.id.clone()));
                            }
                        }
                    }
                }
                "attempt"
            }
            Ev::Review {
                actor,
                task,
                which,
                bogus,
                other,
            } => {
                let (a, ti) = (actor as usize % ACTORS, pick(task));
                let t = &self.tasks[ti];
                // An attempt of another task, if any task has one.
                let foreign = (1..ntasks)
                    .map(|d| &self.tasks[(ti + d) % ntasks])
                    .find(|o| !o.attempts.is_empty())
                    .map(|o| o.attempts[which as usize % o.attempts.len()].0.clone());
                // An attempt that is not this task's must be NotFound.
                let mut not_found = true;
                let (id, want) = if other && let Some(id) = foreign {
                    (id, false)
                } else if bogus || t.attempts.is_empty() {
                    ("no-such-attempt".to_string(), false)
                } else {
                    not_found = false;
                    let (id, by) = &t.attempts[which as usize % t.attempts.len()];
                    (id.clone(), *by != a)
                };
                let review = NewReview {
                    usage_window: None,
                    usage_omitted: None,
                    verdict: Verdict::Accept,
                    findings: vec![],
                    claims: vec![],
                    corrected_handoff: None,
                    corrected_by: None,
                    agent: Some(AgentInfo {
                        agent: "claude".into(),
                        model: Some("m".into()),
                        ..Default::default()
                    }),
                    prompt_template: None,
                    prompt_template_version: None,
                    usage: None,
                };
                let r = self
                    .svc
                    .review_attempt(&self.actors[a], &t.reference, &id, &review)
                    .await;
                expect("review_attempt", want, &r)?;
                if not_found && !matches!(r, Err(Error::NotFound(_))) {
                    return fail("review-scope", format!("review of {id}: {r:?}"));
                }
                if let Ok(rv) = &r {
                    self.reviews
                        .insert((rv.id.clone(), id.clone(), self.actors[a].id.clone()));
                }
                "review"
            }
            Ev::NewToken { actor } => {
                let a = actor as usize % ACTORS;
                let act = &self.actors[a];
                let agent = (act.kind == "agent")
                    .then(|| act.display.split('/').nth(1).unwrap().to_string());
                let (got, token) = self
                    .svc
                    .create_token(&act.handle, agent.as_deref(), "t")
                    .await
                    .map_err(|e| ("internal-error", format!("create_token: {e:?}")))?;
                if got.id != act.id {
                    return fail("token", "create_token returned another actor");
                }
                self.tokens[a].push((token, false));
                "token"
            }
            Ev::UseToken { actor, which } => {
                let a = actor as usize % ACTORS;
                let i = which as usize % self.tokens[a].len();
                let (tok, revoked) = self.tokens[a][i].clone();
                let r = self.svc.authenticate(&tok).await;
                expect("authenticate", !revoked, &r)?;
                if let Ok(got) = &r
                    && got.id != self.actors[a].id
                {
                    return fail("token", "token resolved to another actor");
                }
                "token"
            }
            Ev::RevokeToken { actor, which } => {
                let a = actor as usize % ACTORS;
                let i = which as usize % self.tokens[a].len();
                let (tok, revoked) = self.tokens[a][i].clone();
                let r = self.svc.revoke_token(&tok).await;
                expect("revoke_token", !revoked, &r)?;
                self.tokens[a][i].1 = true;
                "token"
            }
            Ev::Advance { ms } => {
                self.clock.advance(ms);
                "advance"
            }
        };
        Ok(kind)
    }

    /// Checks that hold after every event. `before` is the task table before
    /// the event.
    async fn check(
        &mut self,
        kind: &'static str,
        before: &HashMap<String, Row>,
    ) -> Result<(), (&'static str, String)> {
        let after = self.rows().await?;
        for t in &self.tasks {
            let Some(row) = after.get(&t.id) else {
                return fail("internal-error", format!("{} has no task row", t.reference));
            };
            let r = &t.reference;
            // The lease columns are set together, so at most one lease exists.
            if row.lease_actor.is_some() != row.lease_exp.is_some() {
                return fail("lease-shape", format!("{r}: half a lease: {row:?}"));
            }
            if matches!(row.state.as_str(), "done" | "canceled") && row.lease_actor.is_some() {
                return fail(
                    "closed-leased",
                    format!("{r} is {} with a lease", row.state),
                );
            }
            if row.state == "in_progress" && row.lease_actor.is_none() {
                return fail(
                    "in-progress-unleased",
                    format!("{r} is in_progress with no lease"),
                );
            }
            // The database agrees with the model.
            let want = Row {
                state: t.state.as_str().into(),
                lease_actor: t.lease.map(|(h, _)| self.actors[h].id.clone()),
                lease_exp: t.lease.map(|(_, e)| e),
                assignee: t.assignee.map(|h| self.actors[h].id.clone()),
            };
            if *row != want {
                return fail("model-diverged", format!("{r}: db {row:?}, model {want:?}"));
            }
            // At most one unexpired lease per task: the lease is one pair of
            // columns, and exclusivity is checked by the equality above
            // against the model plus the claim_task accept/reject prediction.
            // State machine.
            if let Some(b) = before.get(&t.id) {
                let (from, to) = (b.state.as_str(), row.state.as_str());
                let ok = match kind {
                    "claim" => {
                        to == from
                            || (matches!(from, "backlog" | "ready" | "review")
                                && to == "in_progress")
                    }
                    "sweep" => {
                        to == from || (from == "in_progress" && matches!(to, "ready" | "review"))
                    }
                    "release" => {
                        to == from || (!matches!(from, "done" | "canceled") && to != "in_progress")
                    }
                    "complete" => {
                        to == from
                            || (!matches!(from, "done" | "canceled")
                                && matches!(to, "done" | "review"))
                    }
                    "update" => to == from || to != "in_progress",
                    _ => to == from,
                };
                if !ok {
                    return fail("transition", format!("{r}: {from} -> {to} by {kind}"));
                }
            }
        }
        // Handoffs, attempts and reviews: stored content matches the model
        // (id, task, author), and each retried upload is stored once.
        let pool = self.svc.pool().clone();
        let triples = |sql: &'static str| {
            let pool = pool.clone();
            async move {
                sqlx::query_as::<_, (String, String, String)>(sql)
                    .fetch_all(&pool)
                    .await
                    .map(|v| v.into_iter().collect::<BTreeSet<_>>())
                    .map_err(db)
            }
        };
        let who = |a: usize| self.actors[a].id.clone();
        let mut handoffs = BTreeSet::new();
        let mut attempts = BTreeSet::new();
        for t in &self.tasks {
            for (id, a) in &t.handoffs {
                handoffs.insert((id.clone(), t.id.clone(), who(*a)));
            }
            for (id, a) in &t.attempts {
                attempts.insert((id.clone(), t.id.clone(), who(*a)));
            }
        }
        let stored = triples("SELECT id, task_id, actor_id FROM handoffs").await?;
        if stored != handoffs {
            return fail(
                "handoff-content",
                format!("stored handoffs {stored:?}, model {handoffs:?}"),
            );
        }
        let stored = triples("SELECT id, task_id, actor_id FROM attempts").await?;
        if stored != attempts {
            return fail(
                "attempt-dup",
                format!("stored attempts {stored:?}, model {attempts:?}"),
            );
        }
        let stored = triples("SELECT id, attempt_id, actor_id FROM reviews").await?;
        if stored != self.reviews {
            return fail(
                "review-content",
                format!("stored reviews {stored:?}, model {:?}", self.reviews),
            );
        }
        let n = |sql: &'static str| {
            let pool = pool.clone();
            async move {
                sqlx::query_scalar::<_, i64>(sql)
                    .fetch_one(&pool)
                    .await
                    .map(|n| n as usize)
                    .map_err(db)
            }
        };
        let dup = n(
            "SELECT COUNT(*) FROM (SELECT 1 FROM attempts WHERE idempotency_key IS NOT NULL \
                     GROUP BY actor_id, idempotency_key HAVING COUNT(*) > 1)",
        )
        .await?;
        if dup != 0 {
            return fail(
                "attempt-dup",
                format!("{dup} idempotency keys stored twice"),
            );
        }
        let orphans = n(
            "SELECT COUNT(*) FROM reviews r LEFT JOIN attempts a ON a.id = r.attempt_id \
                         WHERE a.id IS NULL OR a.actor_id = r.actor_id",
        )
        .await?;
        if orphans != 0 {
            return fail(
                "review-orphan",
                format!("{orphans} reviews of a missing or own attempt"),
            );
        }
        // The event log only moves forward: events added by this step are no
        // older than the newest one before it.
        let (id, at, oldest_new): (i64, i64, Option<i64>) = sqlx::query_as(
            "SELECT COALESCE(MAX(id), 0), COALESCE(MAX(at), 0), \
             (SELECT MIN(at) FROM events WHERE id > ?) FROM events",
        )
        .bind(self.last_event_id)
        .fetch_one(self.svc.pool())
        .await
        .map_err(db)?;
        if oldest_new.is_some_and(|o| o < self.last_event_at) {
            return fail("event-order", "event timestamps went backwards");
        }
        self.last_event_at = at;
        self.last_event_id = id;
        Ok(())
    }
}

fn handoff_body() -> NewHandoff {
    NewHandoff {
        body: "## Goal\nx".into(),
        code: None,
        agent: None,
    }
}

/// Run `events` against a fresh service. Returns the first failed check.
pub async fn run(events: &[Ev]) -> Result<(), Failure> {
    let mut sim = Sim::new().await;
    for (step, ev) in events.iter().enumerate() {
        let res = match sim.rows().await {
            Ok(before) => match sim.apply(ev).await {
                Ok(kind) => sim.check(kind, &before).await,
                Err(e) => Err(e),
            },
            Err(e) => Err(e),
        };
        if let Err((kind, msg)) = res {
            return Err(Failure { step, kind, msg });
        }
    }
    Ok(())
}

/// Reduce `events` to a shorter list that still fails with the same kind of
/// failure: drop halves, then quarters, down to single events, until no
/// removal keeps the failure.
pub async fn shrink(mut events: Vec<Ev>, kind: &'static str) -> Vec<Ev> {
    // Nothing after the failing step matters.
    if let Err(f) = run(&events).await {
        events.truncate(f.step + 1);
    }
    let mut chunk = events.len().div_ceil(2).max(1);
    loop {
        let mut i = 0;
        let mut removed = false;
        while i < events.len() {
            let end = (i + chunk).min(events.len());
            let mut cand = events.clone();
            cand.drain(i..end);
            if matches!(run(&cand).await, Err(f) if f.kind == kind) {
                events = cand;
                removed = true;
            } else {
                i = end;
            }
        }
        if chunk == 1 && !removed {
            return events;
        }
        if chunk > 1 {
            chunk = chunk.div_ceil(2);
        }
    }
}
