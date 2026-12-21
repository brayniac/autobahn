//! Factory roles, stage 1, the server's half (docs/design.md, "Tokens and
//! authorization by role"): the role table, role and job tokens, what a job
//! token is bound to, and the lease rules by session id.

use std::borrow::Cow;

use autobahn_server::api;
use autobahn_server::clock::Clock;
use autobahn_server::error::Error;
use autobahn_server::mcp::Mcp;
use autobahn_server::model::{
    Actor, AgentInfo, AttemptOutcome, Detail, JobSide, JobTokens, KnowledgeSource, MemoryScope,
    MemorySourceKind, MemoryType, NewAttempt, NewHandoff, NewReview, Role, Task, TaskState,
    Verdict,
};
use autobahn_server::service::{
    ActorSettings, ClaimOptions, DocScope, KnowledgeQuery, MemoryFilter, MemoryRoute, NewMemory,
    NewTask, Service, TaskPatch,
};
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, ClientConfig};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use serde_json::{Value, json};

const START: i64 = 1_800_000_000_000;
const MINUTE: i64 = 60_000;
const SESSION_A: &str = "0b8f6d1e-1111-4222-8333-444455556666";
const SESSION_B: &str = "0b8f6d1e-7777-4888-8999-aaaabbbbcccc";

struct World {
    svc: Service,
    clock: Clock,
    alice: Actor,
    /// alice's agent with no role, trusted.
    lead: Actor,
    /// The role token's actor, and the token.
    integrator: Actor,
}

async fn world() -> World {
    let clock = Clock::manual(START);
    let svc = Service::open_with_clock("sqlite::memory:", clock.clone())
        .await
        .unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    let (lead, _) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    let integrator = role_actor(&svc, Role::Integrator).await;
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.create_project(&alice, "acme", "WEB", "Website", "", None)
        .await
        .unwrap();
    World {
        svc,
        clock,
        alice,
        lead,
        integrator,
    }
}

/// alice's actor for `role`, as a request with its role token has it.
async fn role_actor(svc: &Service, role: Role) -> Actor {
    let (_, token) = svc
        .create_role_token("alice", Some(role.as_str()), "", role)
        .await
        .unwrap();
    svc.authenticate(&token).await.unwrap()
}

fn job(n: u32) -> String {
    format!("19a2b3c4-100-{n}-0a1b2c3d")
}

fn agent(session: Option<&str>) -> AgentInfo {
    AgentInfo {
        agent: "claude-code".into(),
        model: Some("m".into()),
        session_id: session.map(String::from),
        machine: None,
    }
}

fn handoff(session: Option<&str>) -> NewHandoff {
    NewHandoff {
        body: "## Done\nwork".into(),
        code: None,
        agent: Some(agent(session)),
    }
}

fn attempt(task: &str, job: Option<&str>) -> NewAttempt {
    serde_json::from_value(json!({
        "task": task,
        "agent": { "agent": "claude-code", "model": "m" },
        "outcome": AttemptOutcome::Succeeded,
        "base_commit": "93d4dfc",
        "prompt": "p",
        "prompt_sources": [],
        "job_id": job,
    }))
    .unwrap()
}

fn review() -> NewReview {
    serde_json::from_value(json!({
        "verdict": Verdict::Accept,
        "findings": [],
        "claims": [],
        "agent": { "agent": "claude-code", "model": "r" },
    }))
    .unwrap()
}

fn memory(description: &str, task: Option<&str>) -> NewMemory {
    NewMemory {
        scope: MemoryScope::Project,
        customer: None,
        project: Some("WEB".into()),
        repo: None,
        mem_type: MemoryType::Project,
        authority: None,
        description: description.into(),
        body: format!("Body of {description}."),
        source_kind: MemorySourceKind::Conversation,
        source_ref: "session:1".into(),
        task: task.map(String::from),
        expires_with_source_task: false,
        model: None,
        reverify_after_days: None,
        supersedes_id: None,
        confirm_supersede_owner: false,
        allow_similar: true,
        distinct_reason: Some("a test".into()),
        route: MemoryRoute::Api,
    }
}

#[track_caller]
fn forbidden<T>(r: Result<T, Error>, needle: &str) {
    match r {
        Err(Error::Forbidden(m)) => assert!(m.contains(needle), "{m:?} lacks {needle:?}"),
        Err(e) => panic!("expected forbidden with {needle:?}, got {e:?}"),
        Ok(_) => panic!("expected forbidden with {needle:?}, got ok"),
    }
}

#[track_caller]
fn conflict<T>(r: Result<T, Error>, needle: &str) {
    match r {
        Err(Error::Conflict(m)) => assert!(m.contains(needle), "{m:?} lacks {needle:?}"),
        Err(e) => panic!("expected a conflict with {needle:?}, got {e:?}"),
        Ok(_) => panic!("expected a conflict with {needle:?}, got ok"),
    }
}

impl World {
    async fn task(&self) -> String {
        let new = NewTask {
            project: "WEB".into(),
            title: "Fix the footer".into(),
            state: Some(TaskState::Ready),
            ..Default::default()
        };
        self.svc
            .create_task(&self.alice, new)
            .await
            .unwrap()
            .reference
    }

    /// Mint job `n`'s tokens on `task` and authenticate both.
    async fn mint(&self, task: &str, n: u32) -> Pair {
        let t = self
            .svc
            .mint_job_token(&self.integrator, task, &job(n))
            .await
            .unwrap();
        Pair {
            supervisor: self.actor(&t.supervisor_token).await,
            worker: self.actor(t.worker_token.as_ref().unwrap()).await,
            tokens: t,
        }
    }

    /// [`World::mint`], and the supervisor's claim.
    async fn started(&self, task: &str, n: u32) -> Pair {
        let p = self.mint(task, n).await;
        self.claim(&p.supervisor, task, Some(&job(n)))
            .await
            .unwrap();
        p
    }

    async fn actor(&self, token: &str) -> Actor {
        self.svc.authenticate(token).await.unwrap()
    }

    async fn valid(&self, token: &str) -> bool {
        match self.svc.authenticate(token).await {
            Ok(_) => true,
            Err(Error::Unauthorized) => false,
            Err(e) => panic!("{e}"),
        }
    }

    async fn claim(&self, a: &Actor, task: &str, session: Option<&str>) -> Result<Task, Error> {
        self.svc
            .claim_task(a, task, None, Some(&agent(session)))
            .await
    }

    async fn release(
        &self,
        a: &Actor,
        task: &str,
        job: Option<&str>,
        h: Option<&NewHandoff>,
        force: bool,
    ) -> Result<Task, Error> {
        self.svc
            .release_task_job(a, task, None, None, h, force, job, None)
            .await
    }

    async fn lapse(&self, sweep: bool) {
        self.clock.advance(61 * MINUTE);
        if sweep {
            self.svc.sweep_expired_leases().await.unwrap();
        }
    }

    async fn lease(&self, task: &str) -> (Option<String>, Option<String>) {
        let t = self.svc.get_task(&self.alice, task).await.unwrap().task;
        (t.lease_holder, t.lease_session_id)
    }
}

struct Pair {
    tokens: JobTokens,
    supervisor: Actor,
    worker: Actor,
}

// ---- the role table ----------------------------------------------------------

/// The design's table: role, held, claim, accept, review, complete, flags.
const TABLE: [(&str, [bool; 6]); 13] = {
    const JOB: [bool; 6] = [true, true, false, false, false, false];
    [
        ("lead", [false, true, true, true, true, false]),
        ("researcher", [true, false, false, false, false, true]),
        ("maintainer", JOB),
        ("security_auditor", JOB),
        ("worker", JOB),
        ("reviewer", JOB),
        ("security_reviewer", JOB),
        ("integrator", JOB),
        ("experimenter", JOB),
        ("perf_engineer", JOB),
        ("planner", JOB),
        ("release_operator", JOB),
        ("auditor", JOB),
    ]
};

/// intake is held, can_claim, can_accept, files_flags, as stored.
async fn stored(svc: &Service, actor: &Actor) -> (bool, bool, bool, bool) {
    sqlx::query_as(
        "SELECT intake = 'held', can_claim, can_accept, files_flags FROM actors WHERE id = ?",
    )
    .bind(&actor.id)
    .fetch_one(svc.pool())
    .await
    .unwrap()
}

#[tokio::test]
async fn a_role_actors_stored_columns_equal_the_table() {
    let w = world().await;
    assert_eq!(TABLE.len(), Role::ALL.len());
    for (name, [held, claim, accept, review, complete, flags]) in TABLE {
        let role = Role::parse(name).unwrap();
        assert_eq!(
            (role.policy().can_review, role.policy().can_complete),
            (review, complete),
            "{name}"
        );
        let want = (held, claim, accept, flags);
        // Created with the role, and set on an actor with every flag the
        // other way round.
        let made = match role {
            Role::Integrator => w.integrator.clone(),
            _ => role_actor(&w.svc, role).await,
        };
        assert_eq!(stored(&w.svc, &made).await, want, "{name} created");
        let other = format!("other-{}", name.replace('_', "-"));
        let settings = ActorSettings {
            held: !held,
            can_accept: !accept,
            can_claim: !claim,
        };
        w.svc
            .create_token_with("alice", Some(&other), "", settings)
            .await
            .unwrap();
        w.svc
            .set_actor_files_flags("alice", Some(&other), !flags)
            .await
            .unwrap();
        let set = w
            .svc
            .set_actor_role("alice", Some(&other), Some(role))
            .await
            .unwrap();
        assert_eq!(set.role, Some(role));
        assert_eq!(stored(&w.svc, &set).await, want, "{name} set");

        // The single-setting commands are refused and change nothing.
        let o = Some(other.as_str());
        conflict(
            w.svc.set_actor_intake("alice", o, "trusted").await,
            "actor-role",
        );
        conflict(
            w.svc.set_actor_can_accept("alice", o, !accept).await,
            "actor-role",
        );
        conflict(
            w.svc.set_actor_can_claim("alice", o, !claim).await,
            "actor-role",
        );
        conflict(
            w.svc.set_actor_files_flags("alice", o, !flags).await,
            "actor-role",
        );
        assert_eq!(stored(&w.svc, &set).await, want, "{name} after refusals");
    }
}

/// Recording an attempt clears `can_accept` for an actor with no role; a lead
/// keeps its role's.
#[tokio::test]
async fn an_attempt_does_not_change_a_role_actors_columns() {
    let w = world().await;
    let role_lead = role_actor(&w.svc, Role::Lead).await;
    for (a, accepts) in [(&role_lead, true), (&w.lead, false)] {
        let t = w.task().await;
        w.claim(a, &t, None).await.unwrap();
        w.svc.record_attempt(a, &attempt(&t, None)).await.unwrap();
        assert_eq!(stored(&w.svc, a).await.2, accepts, "{}", a.display);
    }
}

#[tokio::test]
async fn token_create_refuses_an_actor_without_the_role() {
    let w = world().await;
    let make = |name: &'static str, role| w.svc.create_role_token("alice", Some(name), "", role);
    conflict(make("claude-code", Role::Worker).await, "no role");
    conflict(make("integrator", Role::Worker).await, "role integrator");
    let (again, _) = make("integrator", Role::Integrator).await.unwrap();
    assert_eq!(again.id, w.integrator.id);
}

/// `none` keeps the settings and opens them to the single commands again; a
/// change of role ends the actor's job tokens and not its own.
#[tokio::test]
async fn a_change_of_role_revokes_the_actors_job_tokens() {
    let w = world().await;
    let t = w.task().await;
    let p = w.mint(&t, 1).await;
    let set = |role| w.svc.set_actor_role("alice", Some("integrator"), role);
    set(Some(Role::Integrator)).await.unwrap();
    assert!(w.valid(&p.tokens.supervisor_token).await);
    let a = set(None).await.unwrap();
    assert_eq!((a.role, a.is_held(), a.can_accept), (None, true, false));
    assert!(!w.valid(&p.tokens.supervisor_token).await);
    assert!(!w.valid(p.tokens.worker_token.as_ref().unwrap()).await);
    w.svc
        .set_actor_intake("alice", Some("integrator"), "trusted")
        .await
        .unwrap();
}

/// A role a newer server wrote is not read as no role.
#[tokio::test]
async fn an_unknown_stored_role_is_refused() {
    let w = world().await;
    let (a, token) = w.svc.create_token("alice", Some("x"), "").await.unwrap();
    sqlx::query("UPDATE actors SET role = 'chef' WHERE id = ?")
        .bind(&a.id)
        .execute(w.svc.pool())
        .await
        .unwrap();
    assert!(w.svc.authenticate(&token).await.is_err());
}

/// Each refusal, for each role; a role with the authorization is not refused.
#[tokio::test]
async fn each_role_is_refused_what_the_table_does_not_give_it() {
    let w = world().await;
    let held = w
        .svc
        .create_token_with_intake("alice", Some("finder"), "", true)
        .await
        .unwrap()
        .0;
    for (n, (name, [_, claim, accept, review_ok, complete, _])) in TABLE.into_iter().enumerate() {
        let role = Role::parse(name).unwrap();
        let a = match role {
            Role::Integrator => w.integrator.clone(),
            _ => role_actor(&w.svc, role).await,
        };
        // claim_task, then complete_task by the lease's holder. A role that
        // runs jobs claims with a job's token.
        let t = w.task().await;
        let caller = if role.runs_jobs() {
            let m = w.svc.mint_job_token(&a, &t, &job(n as u32)).await.unwrap();
            w.actor(&m.supervisor_token).await
        } else {
            a.clone()
        };
        let claimed = w.claim(&caller, &t, None).await;
        if claim {
            assert_eq!(claimed.unwrap().lease_holder, Some(a.display.clone()));
        } else {
            forbidden(claimed, "cannot claim");
        }
        let done = w.svc.complete_task(&caller, &t, "s", None, None).await;
        if complete {
            assert_eq!(done.unwrap().state, "done");
        } else {
            forbidden(done, "cannot complete tasks");
        }

        // review_attempt.
        let t = w.task().await;
        w.claim(&held, &t, None).await.unwrap();
        let made = w.svc.record_attempt(&held, &attempt(&t, None)).await;
        let id = made.unwrap().id;
        let reviewed = w.svc.review_attempt(&a, &t, &id, &review()).await;
        if review_ok {
            reviewed.unwrap();
        } else {
            forbidden(reviewed, "cannot record reviews");
        }

        // accept_task and declining.
        for decline in [false, true] {
            let new = NewTask {
                project: "WEB".into(),
                title: "proposed".into(),
                ..Default::default()
            };
            let p = w.svc.create_task(&held, new).await.unwrap();
            assert!(p.proposed);
            let r = if decline {
                let patch = TaskPatch {
                    state: Some(TaskState::Canceled),
                    ..Default::default()
                };
                w.svc.update_task(&a, &p.reference, patch).await
            } else {
                let at = autobahn_server::model::ts::fmt(p.updated_at);
                w.svc.accept_task(&a, &p.reference, &at, None, None).await
            };
            match accept {
                true => drop(r.unwrap()),
                false => forbidden(r, "held actor"),
            }
        }
    }
}

/// The settings an actor with no role has decide, as before: a held one may
/// record a review and complete a task it holds.
#[tokio::test]
async fn an_actor_with_no_role_behaves_as_before() {
    let w = world().await;
    let (held, token) = w
        .svc
        .create_token_with_intake("alice", Some("finder"), "", true)
        .await
        .unwrap();
    let who = w.actor(&token).await;
    assert_eq!((who.role, &who.job, who.only_mints()), (None, &None, false));
    let t = w.task().await;
    w.claim(&w.lead, &t, None).await.unwrap();
    let a = w.svc.record_attempt(&w.lead, &attempt(&t, None)).await;
    w.svc
        .review_attempt(&held, &t, &a.unwrap().id, &review())
        .await
        .unwrap();
    let t = w.task().await;
    w.claim(&held, &t, None).await.unwrap();
    let done = w.svc.complete_task(&held, &t, "s", None, None).await;
    assert_eq!(done.unwrap().state, "done");
}

// ---- job tokens --------------------------------------------------------------

#[tokio::test]
async fn who_may_mint_and_for_what() {
    let w = world().await;
    let t = w.task().await;
    let other = w.task().await;
    let p = w.mint(&t, 1).await;
    for (a, side) in [
        (&p.supervisor, JobSide::Supervisor),
        (&p.worker, JobSide::Worker),
    ] {
        assert_eq!((&a.id, a.role), (&w.integrator.id, Some(Role::Integrator)));
        let j = a.job.as_ref().unwrap();
        assert_eq!((&j.job_id, j.job_side), (&job(1), side));
        forbidden(
            w.svc.mint_job_token(a, &t, &job(1)).await,
            "job token cannot mint",
        );
    }
    for a in [
        w.alice.clone(),
        w.lead.clone(),
        role_actor(&w.svc, Role::Lead).await,
        role_actor(&w.svc, Role::Researcher).await,
    ] {
        forbidden(w.svc.mint_job_token(&a, &t, &job(2)).await, "cannot mint");
        forbidden(w.svc.revoke_job_token(&a, &job(1)).await, "cannot revoke");
    }
    let mint = |t, j| w.svc.mint_job_token(&w.integrator, t, j);
    assert!(matches!(
        mint(&t, "not-a-job").await,
        Err(Error::Invalid(_))
    ));
    conflict(mint(&other, &job(1)).await, "another task");
    // Another role's token for the job, on the same task.
    let worker = role_actor(&w.svc, Role::Worker).await;
    conflict(
        w.svc.mint_job_token(&worker, &t, &job(1)).await,
        "another actor",
    );
    assert!(w.valid(&p.tokens.supervisor_token).await);
}

#[tokio::test]
async fn a_second_mint_replaces_only_the_supervisors_token() {
    let w = world().await;
    let t = w.task().await;
    let p = w.started(&t, 1).await;
    let worker_token = p.tokens.worker_token.clone().unwrap();
    let again = w
        .svc
        .mint_job_token(&w.integrator, &t, &job(1))
        .await
        .unwrap();
    assert_eq!(again.worker_token, None);
    assert!(!w.valid(&p.tokens.supervisor_token).await);
    assert!(w.valid(&again.supervisor_token).await);
    assert!(w.valid(&worker_token).await);

    // After a lapse the re-mint leaves the worker's token expired until the
    // supervisor's next claim.
    w.lapse(true).await;
    let again = w
        .svc
        .mint_job_token(&w.integrator, &t, &job(1))
        .await
        .unwrap();
    assert!(!w.valid(&worker_token).await);
    let s = w.actor(&again.supervisor_token).await;
    w.claim(&s, &t, Some(&job(1))).await.unwrap();
    assert!(w.valid(&worker_token).await);

    // Once both are revoked, a recovery gets a new pair.
    assert_eq!(w.svc.revoke_job_token(&s, &job(1)).await.unwrap(), 2);
    let pair = w.mint(&t, 1).await;
    assert!(pair.tokens.worker_token.is_some());
}

#[tokio::test]
async fn who_may_revoke() {
    let w = world().await;
    let (t1, t2) = (w.task().await, w.task().await);
    let p1 = w.mint(&t1, 1).await;
    let p2 = w.mint(&t2, 2).await;
    let revoke = async |a: &Actor, n| w.svc.revoke_job_token(a, &job(n)).await;
    forbidden(revoke(&p1.worker, 1).await, "worker cannot call");
    forbidden(revoke(&p1.supervisor, 2).await, "not 19a2b3c4-100-2");
    let other_role = role_actor(&w.svc, Role::Worker).await;
    forbidden(revoke(&other_role, 1).await, "not a job of");
    // The same role of another user.
    w.svc.create_user("bob", "Bob", false).await.unwrap();
    let (bobs, _) = w
        .svc
        .create_role_token("bob", Some("integrator"), "", Role::Integrator)
        .await
        .unwrap();
    forbidden(revoke(&bobs, 1).await, "not a job of");
    assert!(w.valid(&p1.tokens.supervisor_token).await);

    assert_eq!(revoke(&p1.supervisor, 1).await.unwrap(), 2);
    assert!(!w.valid(&p1.tokens.supervisor_token).await);
    assert!(!w.valid(p1.tokens.worker_token.as_ref().unwrap()).await);
    assert!(w.valid(&p2.tokens.supervisor_token).await);
    assert_eq!(revoke(&w.integrator, 2).await.unwrap(), 2);
    assert_eq!(revoke(&w.integrator, 2).await.unwrap(), 0);
}

#[tokio::test]
async fn a_job_token_expires_with_its_jobs_lease() {
    let w = world().await;
    let t = w.task().await;
    let p = w.mint(&t, 1).await;
    let worker = p.tokens.worker_token.clone().unwrap();
    // Minted before the claim: valid for 30 minutes.
    w.clock.advance(30 * MINUTE - 1);
    assert!(w.valid(&p.tokens.supervisor_token).await);
    w.clock.advance(1);
    assert!(!w.valid(&p.tokens.supervisor_token).await);

    // A claim within them, for 60 minutes, moves both.
    let t = w.task().await;
    let p = w.mint(&t, 2).await;
    let s = &p.supervisor;
    w.clock.advance(29 * MINUTE);
    w.svc.claim_task(s, &t, Some(60), None).await.unwrap();
    w.clock.advance(59 * MINUTE);
    let worker2 = p.tokens.worker_token.clone().unwrap();
    assert!(w.valid(&worker2).await);
    // Only the supervisor calls, for hours: the worker's stays valid.
    for i in 0..8 {
        if i % 2 == 0 {
            w.svc.log_progress(s, &t, "renewing").await.unwrap();
        } else {
            let h = handoff(Some(&job(2)));
            w.svc.write_handoff(s, &t, &h).await.unwrap();
        }
        w.clock.advance(29 * MINUTE);
        assert!(w.valid(&worker2).await, "{i}");
        assert!(w.valid(&p.tokens.supervisor_token).await, "{i}");
    }
    // Minted while the job's 60-minute lease is live: as long as the lease.
    w.svc.claim_task(s, &t, Some(60), None).await.unwrap();
    let again = w
        .svc
        .mint_job_token(&w.integrator, &t, &job(2))
        .await
        .unwrap();
    w.clock.advance(59 * MINUTE);
    assert!(w.valid(&again.supervisor_token).await);
    w.clock.advance(MINUTE);
    assert!(!w.valid(&again.supervisor_token).await);
    assert!(!w.valid(&worker2).await);

    // After the sweep, a new token is valid for the claim, and a revoked one
    // is not brought back by it.
    w.svc.sweep_expired_leases().await.unwrap();
    let m = w
        .svc
        .mint_job_token(&w.integrator, &t, &job(2))
        .await
        .unwrap();
    let s = w.actor(&m.supervisor_token).await;
    w.claim(&s, &t, None).await.unwrap();
    assert!(w.valid(&worker2).await);
    assert!(!w.valid(&again.supervisor_token).await);
    assert!(!w.valid(&worker).await, "job 1's token moved");
}

/// Every call that names a task or job, with a token of another job of the
/// same role.
#[tokio::test]
async fn a_job_token_is_refused_another_task_or_job() {
    let w = world().await;
    let (t1, t2) = (w.task().await, w.task().await);
    let p1 = w.started(&t1, 1).await;
    let p2 = w.started(&t2, 2).await;
    let (j1, j2) = (job(1), job(2));
    let other = "on another task";
    for a in [&p1.supervisor, &p1.worker] {
        let edit = TaskPatch {
            priority: Some(1),
            ..Default::default()
        };
        forbidden(w.svc.update_task(a, &t2, edit.clone()).await, other);
        w.svc.update_task(a, &t1, edit).await.unwrap();
        forbidden(w.svc.log_progress(a, &t2, "n").await, other);
        w.svc.log_progress(a, &t1, "n").await.unwrap();
        forbidden(w.svc.write_memory(a, memory("x", Some(&t2))).await, other);
        let by_ref = NewMemory {
            source_kind: MemorySourceKind::Task,
            source_ref: t2.clone(),
            ..memory("x", None)
        };
        forbidden(w.svc.write_memory(a, by_ref).await, other);
        w.svc
            .write_memory(a, memory(&format!("{:?}", a.job), Some(&t1)))
            .await
            .unwrap();
        forbidden(
            w.svc.complete_task(a, &t2, "s", None, None).await,
            "cannot complete tasks",
        );
    }
    let s = &p1.supervisor;
    forbidden(w.claim(s, &t2, Some(&j1)).await, other);
    forbidden(w.release(s, &t2, Some(&j1), None, false).await, other);
    forbidden(
        w.svc.write_handoff(s, &t2, &handoff(Some(&j1))).await,
        other,
    );
    forbidden(
        w.svc.record_attempt(s, &attempt(&t2, Some(&j1))).await,
        other,
    );
    // Its own task, for another job.
    let named = format!("not {j2}");
    let wrong = handoff(Some(&j2));
    forbidden(w.claim(s, &t1, Some(&j2)).await, &named);
    forbidden(w.release(s, &t1, Some(&j2), None, false).await, &named);
    forbidden(
        w.release(s, &t1, Some(&j1), Some(&wrong), false).await,
        &named,
    );
    forbidden(w.svc.write_handoff(s, &t1, &wrong).await, &named);
    forbidden(
        w.svc.record_attempt(s, &attempt(&t1, Some(&j2))).await,
        &named,
    );
    let mut key = attempt(&t1, Some(&j1));
    key.idempotency_key = Some(j2.clone());
    forbidden(w.svc.record_attempt(s, &key).await, &named);
    // Nothing moved the other job's lease, and its own calls go through.
    let held = |j: &String| (Some("alice/integrator".into()), Some(j.clone()));
    assert_eq!(w.lease(&t2).await, held(&j2));
    let s2 = &p2.supervisor;
    let done = w.svc.record_attempt(s2, &attempt(&t2, None)).await.unwrap();
    assert_eq!(done.job_id, Some(j2));
    w.release(s2, &t2, None, Some(&handoff(None)), false)
        .await
        .unwrap();
    assert_eq!(w.lease(&t2).await, (None, None));
}

#[tokio::test]
async fn the_worker_side_is_refused_what_the_supervisor_does() {
    let w = world().await;
    let t = w.task().await;
    let p = w.started(&t, 1).await;
    let j = job(1);
    let a = &p.worker;
    let no = "a job's worker cannot call";
    forbidden(w.claim(a, &t, Some(&j)).await, no);
    forbidden(w.release(a, &t, Some(&j), None, false).await, no);
    forbidden(w.svc.write_handoff(a, &t, &handoff(Some(&j))).await, no);
    forbidden(w.svc.record_attempt(a, &attempt(&t, Some(&j))).await, no);
    forbidden(w.svc.revoke_job_token(a, &j).await, no);
}

/// A job whose task another job of the role has since taken.
#[tokio::test]
async fn a_job_that_lost_its_task_cannot_act_on_it() {
    let w = world().await;
    let t = w.task().await;
    let p1 = w.started(&t, 1).await;
    let p2 = w.mint(&t, 2).await;
    let s1 = &p1.supervisor;
    conflict(
        w.claim(&p2.supervisor, &t, Some(&job(2))).await,
        "is held for job 19a2b3c4-100-1",
    );
    w.lapse(false).await;
    w.claim(&p2.supervisor, &t, Some(&job(2))).await.unwrap();
    let no = "is held for job 19a2b3c4-100-2";
    conflict(w.claim(s1, &t, None).await, no);
    conflict(w.release(s1, &t, Some(&job(1)), None, false).await, no);
    // force does not help a held actor.
    conflict(w.release(s1, &t, Some(&job(1)), None, true).await, no);
    conflict(w.svc.write_handoff(s1, &t, &handoff(None)).await, no);
    for a in [s1, &p1.worker] {
        conflict(w.svc.log_progress(a, &t, "n").await, no);
    }
    // It did claim the task, so its attempt is recorded.
    w.svc.record_attempt(s1, &attempt(&t, None)).await.unwrap();
    // A job that never claimed it has none to record.
    let p3 = w.mint(&t, 3).await;
    forbidden(
        w.svc
            .record_attempt(&p3.supervisor, &attempt(&t, None))
            .await,
        "has not claimed",
    );
    // Swept: job 1 is not the last claimant, job 2 is.
    w.lapse(true).await;
    conflict(
        w.svc.write_handoff(s1, &t, &handoff(None)).await,
        "were not its last holder",
    );
    conflict(w.svc.log_progress(s1, &t, "n").await, "holds no lease");
    w.svc
        .write_handoff(&p2.supervisor, &t, &handoff(None))
        .await
        .unwrap();
}

/// The lease and the claim event name the token's job when the call names
/// none, or its agent's own session.
#[tokio::test]
async fn a_job_tokens_claim_is_recorded_for_its_job() {
    let w = world().await;
    for (n, given) in [None, Some(agent(None)), Some(agent(Some(SESSION_A)))]
        .into_iter()
        .enumerate()
    {
        let t = w.task().await;
        let p = w.mint(&t, n as u32).await;
        let claimed = w
            .svc
            .claim_task(&p.supervisor, &t, None, given.as_ref())
            .await
            .unwrap();
        assert_eq!(claimed.lease_session_id, Some(job(n as u32)));
        let d = w.svc.get_task(&w.alice, &t).await.unwrap();
        let e = d.history.iter().find(|e| e.kind == "task_claimed").unwrap();
        assert_eq!(e.data["agent"]["session_id"], job(n as u32).as_str());
    }
}

// ---- leases without a job token ----------------------------------------------

/// dispatch with no role claims with the job id as its session id.
#[tokio::test]
async fn a_jobs_lease_is_not_another_sessions() {
    let w = world().await;
    let j = job(1);
    for sweep in [false, true] {
        let t = w.task().await;
        let c = w.claim(&w.lead, &t, Some(&j)).await.unwrap();
        assert_eq!(c.lease_session_id.as_ref(), Some(&j));
        for s in [None, Some(""), Some(SESSION_A), Some(job(2).as_str())] {
            conflict(w.claim(&w.lead, &t, s).await, "is held for job");
            conflict(
                w.release(&w.lead, &t, s, None, false).await,
                "is held for job",
            );
            let h = handoff(s);
            conflict(
                w.release(&w.lead, &t, None, Some(&h), false).await,
                "is held for job",
            );
            conflict(
                w.svc.write_handoff(&w.lead, &t, &h).await,
                "is held for job",
            );
        }
        // record_attempt against the live lease: this job, or one that has
        // claimed the task.
        for s in [None, Some(job(2))] {
            let a = attempt(&t, s.as_deref());
            assert!(matches!(
                w.svc.record_attempt(&w.lead, &a).await,
                Err(Error::Forbidden(_))
            ));
        }
        w.svc
            .record_attempt(&w.lead, &attempt(&t, Some(&j)))
            .await
            .unwrap();
        // The worker's own notes, which carry no session id, still renew.
        w.clock.advance(20 * MINUTE);
        w.svc.log_progress(&w.lead, &t, "n").await.unwrap();
        w.clock.advance(20 * MINUTE);
        w.claim(&w.lead, &t, Some(&j)).await.unwrap();
        w.svc
            .write_handoff(&w.lead, &t, &handoff(Some(&j)))
            .await
            .unwrap();
        // Lapsed: the job's own handoff is still its to write.
        w.lapse(sweep).await;
        for s in [None, Some(SESSION_A), Some(job(2).as_str())] {
            conflict(
                w.svc.write_handoff(&w.lead, &t, &handoff(s)).await,
                "were not its last holder",
            );
        }
        w.svc
            .write_handoff(&w.lead, &t, &handoff(Some(&j)))
            .await
            .unwrap();
        // And anyone may claim.
        w.claim(&w.lead, &t, Some(SESSION_A)).await.unwrap();
    }
}

/// `release_task` takes the session from `job`, else from the handoff. A job
/// canceled while queued sends only `job`.
#[tokio::test]
async fn a_jobs_release_names_it_in_job_or_in_the_handoff() {
    let w = world().await;
    let j = job(1);
    let own = handoff(Some(&j));
    let stray = handoff(Some(SESSION_A));
    for (named, h) in [
        (Some(j.as_str()), None),
        (None, Some(&own)),
        (Some(j.as_str()), Some(&stray)),
    ] {
        let t = w.task().await;
        w.claim(&w.lead, &t, Some(&j)).await.unwrap();
        let r = w.release(&w.lead, &t, named, h, false).await.unwrap();
        assert_eq!((r.state.as_str(), r.lease_session_id), ("ready", None));
    }
    // `job` comes first.
    let t = w.task().await;
    w.claim(&w.lead, &t, Some(&j)).await.unwrap();
    conflict(
        w.release(&w.lead, &t, Some(&job(2)), Some(&own), false)
            .await,
        "is held for job",
    );
    // A trusted actor's force is unchanged, on its own lease or another's.
    w.release(&w.lead, &t, None, None, true).await.unwrap();
    w.claim(&w.lead, &t, Some(&j)).await.unwrap();
    w.release(&w.alice, &t, None, None, true).await.unwrap();
}

/// A lead's `pickup`, `checkpoint` and `complete` from another session, or
/// from one that gave no id.
#[tokio::test]
async fn a_sessions_lease_is_any_session_of_its_actors() {
    let w = world().await;
    for (first, then) in [
        (Some(SESSION_A), Some(SESSION_B)),
        (Some(SESSION_A), None),
        (None, Some(SESSION_B)),
        (None, None),
    ] {
        let t = w.task().await;
        w.claim(&w.lead, &t, first).await.unwrap();
        w.clock.advance(20 * MINUTE);
        let c = w.claim(&w.lead, &t, then).await.unwrap();
        assert_eq!(c.lease_session_id.as_deref(), then);
        let d = w.svc.get_task(&w.alice, &t).await.unwrap();
        assert_eq!(d.history.last().unwrap().kind, "lease_renewed");
        w.svc
            .write_handoff(&w.lead, &t, &handoff(first))
            .await
            .unwrap();
        w.lapse(true).await;
        w.svc
            .write_handoff(&w.lead, &t, &handoff(then))
            .await
            .unwrap();
        w.claim(&w.lead, &t, first).await.unwrap();
        w.release(&w.lead, &t, None, Some(&handoff(then)), false)
            .await
            .unwrap();
        w.claim(&w.lead, &t, first).await.unwrap();
        let a = agent(then);
        let done = w.svc.complete_task(&w.lead, &t, "s", None, Some(&a)).await;
        assert_eq!(done.unwrap().lease_session_id, None);
    }
}

/// Every way a lease ends clears its session.
#[tokio::test]
async fn the_lease_session_ends_with_the_lease() {
    let w = world().await;
    let t = w.task().await;
    let claim = async || w.claim(&w.lead, &t, Some(&job(1))).await.unwrap();
    claim().await;
    w.lapse(true).await;
    assert_eq!(w.lease(&t).await, (None, None));
    claim().await;
    let blocked = TaskPatch {
        state: Some(TaskState::Blocked),
        ..Default::default()
    };
    w.svc.update_task(&w.lead, &t, blocked).await.unwrap();
    assert_eq!(w.lease(&t).await, (None, None));
}

// ---- memory suppression ------------------------------------------------------

#[tokio::test]
async fn a_jobs_suppression_hides_memories_from_that_job_only() {
    let w = world().await;
    w.svc
        .write_memory(&w.lead, memory("a fact", None))
        .await
        .unwrap();
    let finds = async |a: &Actor| {
        let q = KnowledgeQuery {
            query: None,
            scope: DocScope::default(),
            sources: vec![KnowledgeSource::Memory],
            memory: MemoryFilter::default(),
            detail: Detail::Full,
            limit: 10,
        };
        !w.svc.search(a, &q).await.unwrap().is_empty()
    };
    let suppress = async |a: &Actor, t: &str, on| {
        let o = ClaimOptions {
            suppress_memories: on,
            ..Default::default()
        };
        w.svc.claim_task_with(a, t, &o).await.unwrap();
    };
    let (t1, t2) = (w.task().await, w.task().await);
    let p1 = w.mint(&t1, 1).await;
    let p2 = w.mint(&t2, 2).await;
    suppress(&p1.supervisor, &t1, true).await;
    suppress(&p2.supervisor, &t2, false).await;
    for (p, sees) in [(&p1, false), (&p2, true)] {
        assert_eq!(finds(&p.supervisor).await, sees);
        assert_eq!(finds(&p.worker).await, sees);
    }
    // The job's own later claims keep it, live and after a sweep.
    suppress(&p1.supervisor, &t1, false).await;
    assert!(!finds(&p1.worker).await);
    w.lapse(true).await;
    suppress(&p1.supervisor, &t1, false).await;
    assert!(!finds(&p1.worker).await);
    // Another job of the role that takes the task next does not inherit it,
    // from a lapsed lease or a swept one.
    for (n, sweep) in [(3, false), (4, true)] {
        w.lapse(sweep).await;
        let p = w.mint(&t1, n).await;
        suppress(&p.supervisor, &t1, false).await;
        assert!(finds(&p.worker).await, "job {n}");
        suppress(&p.supervisor, &t1, true).await;
        assert!(!finds(&p.worker).await, "job {n}");
    }
    // With no job token it is the actor's, on any task and session.
    let t = w.task().await;
    suppress(&w.lead, &t, true).await;
    assert!(!finds(&w.lead).await);
    w.claim(&w.lead, &t, Some(SESSION_B)).await.unwrap();
    assert!(!finds(&w.lead).await);
}

// ---- over HTTP ---------------------------------------------------------------

/// A role's own token, over MCP and the JSON API: only whoami, mint and
/// revoke. Then a job's tokens from the mint to an unauthorized reply.
#[tokio::test]
async fn a_role_token_only_mints_over_http() {
    let w = world().await;
    let t = w.task().await;
    let app = api::router(w.svc.clone(), api::Config::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let call = async |token: &str, tool: &str, args: Value| -> Result<Value, String> {
        let cfg =
            StreamableHttpClientTransportConfig::with_uri(format!("{base}/mcp")).auth_header(token);
        let c = ClientConfig::default()
            .serve(StreamableHttpClientTransport::from_config(cfg))
            .await
            .map_err(|e| e.to_string())?;
        let p = CallToolRequestParams::new(tool.to_string())
            .with_arguments(args.as_object().unwrap().clone());
        let r = c.call_tool(p).await.map_err(|e| e.to_string())?;
        match r.is_error {
            Some(true) => Err(serde_json::to_string(&r.content).unwrap()),
            _ => Ok(r.structured_content.unwrap()),
        }
    };
    let get = async |token: &str, path: &str| {
        let r = reqwest::Client::new()
            .get(format!("{base}{path}"))
            .bearer_auth(token);
        r.send().await.unwrap().status().as_u16()
    };
    let (_, role) = w
        .svc
        .create_role_token("alice", Some("integrator"), "", Role::Integrator)
        .await
        .unwrap();

    let who = call(&role, "whoami", json!({})).await.unwrap();
    assert_eq!(who["actor"]["role"], "integrator");
    assert!(who["actor"].get("job_id").is_none(), "{who}");
    let open = ["whoami", "mint_job_token", "revoke_job_token"];
    let mut gated = 0;
    for tool in Mcp::tool_names() {
        if open.contains(&tool.as_str()) {
            continue;
        }
        // Arguments that satisfy the tools that need only a task, a project
        // or nothing; the rest are refused for their arguments.
        let args = json!({ "task": t, "project": "WEB", "query": "x", "note": "n" });
        let e = call(&role, &tool, args).await.unwrap_err();
        gated += usize::from(e.contains("may call only whoami"));
    }
    assert!(gated >= 20, "{gated}");
    let e = call(&role, "claim_task", json!({ "task": t })).await;
    assert!(e.unwrap_err().contains("may call only whoami"));
    assert_eq!(get(&role, "/api/me").await, 200);
    for path in ["/api/tasks", "/api/projects", "/api/nothing"] {
        assert_eq!(get(&role, path).await, 403, "{path}");
    }

    let args = json!({ "task": t, "job": job(1) });
    let m = call(&role, "mint_job_token", args).await.unwrap();
    assert_eq!((&m["task"], &m["job_id"]), (&json!(t), &json!(job(1))));
    let supervisor = m["supervisor_token"].as_str().unwrap();
    let worker = m["worker_token"].as_str().unwrap();
    let task_id = w.svc.resolve_task(&w.alice, &t).await.unwrap().id;
    for (token, side) in [(supervisor, "supervisor"), (worker, "worker")] {
        let who = call(token, "whoami", json!({})).await.unwrap();
        let a = &who["actor"];
        assert_eq!(a["job_id"], job(1).as_str(), "{who}");
        assert_eq!(a["task_id"], task_id.as_str());
        assert_eq!(a["job_side"], side);
        assert_eq!(get(token, "/api/tasks").await, 200);
    }
    let c = call(supervisor, "claim_task", json!({ "task": t }))
        .await
        .unwrap();
    assert_eq!(c["task"]["lease_session_id"], job(1).as_str());
    let edited = call(worker, "update_task", json!({ "task": t, "priority": 1 })).await;
    assert_eq!(edited.unwrap()["lease_session_id"], job(1).as_str());
    let r = call(supervisor, "revoke_job_token", json!({ "job": job(1) })).await;
    assert_eq!(r.unwrap(), json!({ "job_id": job(1), "revoked": 2 }));
    assert_eq!(get(supervisor, "/api/me").await, 401);
    assert_eq!(get(worker, "/api/me").await, 401);
}

// ---- the migration -----------------------------------------------------------

/// Migration 0027 on a database the previous version wrote, with rows in the
/// three tables it changes.
#[tokio::test]
async fn the_migration_keeps_existing_actors_tokens_and_leases() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}?mode=rwc", dir.path().join("db").display());
    let pool = sqlx::SqlitePool::connect(&url).await.unwrap();
    let mut before = sqlx::migrate!("./migrations");
    let old: Vec<_> = before
        .migrations
        .iter()
        .filter(|m| m.version < 27)
        .cloned()
        .collect();
    assert_eq!(old.len(), 26);
    before.migrations = Cow::Owned(old);
    before.run(&pool).await.unwrap();
    let hash = |t: &str| {
        use sha2::Digest;
        hex::encode(sha2::Sha256::digest(t.as_bytes()))
    };
    let live = chrono::Utc::now().timestamp_millis() + 60 * MINUTE;
    for sql in [
        "INSERT INTO users VALUES ('u', 'alice', 'Alice', 0, 1)".to_string(),
        "INSERT INTO actors (id, user_id, kind, name, created_at) \
         VALUES ('human', 'u', 'human', 'alice', 1)"
            .into(),
        "INSERT INTO actors (id, user_id, kind, name, created_at, intake, can_accept, \
         can_claim, files_flags) VALUES ('pi', 'u', 'agent', 'pi', 1, 'held', 0, 1, 1)"
            .into(),
        format!(
            "INSERT INTO tokens (id, actor_id, token_hash, label, created_at) \
             VALUES ('k1', 'pi', '{}', 'l', 1), ('k2', 'human', '{}', 'l', 1)",
            hash("ab_pi"),
            hash("ab_human")
        ),
        "INSERT INTO customers (id, slug, name, created_at) VALUES ('c', 'acme', 'A', 1)".into(),
        "INSERT INTO customer_members VALUES ('c', 'u')".into(),
        "INSERT INTO projects (id, customer_id, key, name, next_number, created_at, updated_at) \
         VALUES ('p', 'c', 'WEB', 'W', 2, 1, 1)"
            .into(),
        format!(
            "INSERT INTO tasks (id, project_id, number, title, state, lease_actor_id, \
             lease_expires_at, created_by, created_at, updated_at) \
             VALUES ('t', 'p', 1, 'T', 'in_progress', 'pi', {live}, 'human', 1, 1)"
        ),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(&pool)
            .await
            .unwrap();
    }
    pool.close().await;

    let svc = Service::open(&url).await.unwrap();
    let pi = svc.authenticate("ab_pi").await.unwrap();
    assert_eq!((pi.role, &pi.job), (None, &None));
    assert_eq!(stored(&svc, &pi).await, (true, true, false, true));
    let human = svc.authenticate("ab_human").await.unwrap();
    assert_eq!(stored(&svc, &human).await, (false, true, true, false));
    // The lease taken before the migration names no session, so its actor's
    // calls work as they did, until a job claims again.
    let t = svc.get_task(&human, "WEB-1").await.unwrap().task;
    assert_eq!(t.lease_session_id, None);
    svc.write_handoff(&pi, "WEB-1", &handoff(None))
        .await
        .unwrap();
    let c = svc
        .claim_task(&pi, "WEB-1", None, Some(&agent(Some(&job(1)))))
        .await
        .unwrap();
    assert_eq!(c.lease_session_id, Some(job(1)));
}
