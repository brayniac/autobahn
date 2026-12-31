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
    ActorSettings, ClaimOptions, DocScope, GroupClaim, KnowledgeQuery, MemoryFilter, MemoryRoute,
    NewGroup, NewMemory, NewSelection, NewTask, Service, TaskPatch,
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

fn new_group(task: &str, id: &str) -> NewGroup {
    NewGroup {
        task: task.into(),
        group: id.into(),
        repo: "https://example.com/web.git".into(),
        base_commit: "93d4dfc".into(),
        handoff_id: None,
        prompt_sha256: "a".repeat(64),
        task_text_sha256: "b".repeat(64),
        workers: vec!["pi".into()],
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

/// actor-role, or a revocation, that commits after a caller authenticated and
/// before its write.
#[tokio::test]
async fn a_caller_whose_role_or_token_changed_mints_and_revokes_nothing() {
    let w = world().await;
    let t = w.task().await;
    let early = &w.integrator;
    for role in [Some(Role::Lead), Some(Role::Worker), None] {
        let set = |r| w.svc.set_actor_role("alice", Some("integrator"), r);
        set(role).await.unwrap();
        conflict(
            w.svc.mint_job_token(early, &t, &job(1)).await,
            "the role of alice/integrator changed",
        );
        conflict(
            w.svc.revoke_job_token(early, &job(1)).await,
            "the role of alice/integrator changed",
        );
        set(Some(Role::Integrator)).await.unwrap();
    }
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM tokens WHERE job_id IS NOT NULL")
        .fetch_one(w.svc.pool())
        .await
        .unwrap();
    assert_eq!(n, 0);

    // A supervisor's token that a second mint replaced.
    let p = w.mint(&t, 1).await;
    let again = w.svc.mint_job_token(early, &t, &job(1)).await.unwrap();
    assert!(matches!(
        w.svc.revoke_job_token(&p.supervisor, &job(1)).await,
        Err(Error::Unauthorized)
    ));
    assert!(w.valid(&again.supervisor_token).await);
    // The role's own token.
    w.svc
        .revoke_token_by_id(early.token_id.as_ref().unwrap())
        .await
        .unwrap();
    assert!(matches!(
        w.svc.mint_job_token(early, &t, &job(2)).await,
        Err(Error::Unauthorized)
    ));
    assert!(matches!(
        w.svc.revoke_job_token(early, &job(1)).await,
        Err(Error::Unauthorized)
    ));
    assert!(w.valid(&again.supervisor_token).await);
}

/// An unrevoked job token row on an actor whose role runs no jobs.
#[tokio::test]
async fn a_job_token_of_an_actor_that_runs_no_jobs_is_refused() {
    let w = world().await;
    let t = w.task().await;
    let p = w.mint(&t, 1).await;
    let worker = p.tokens.worker_token.as_ref().unwrap();
    for (role, ok) in [
        (Some("lead"), false),
        (Some("researcher"), false),
        (None, false),
        (Some("integrator"), true),
    ] {
        sqlx::query("UPDATE actors SET role = ? WHERE id = ?")
            .bind(role)
            .bind(&w.integrator.id)
            .execute(w.svc.pool())
            .await
            .unwrap();
        for token in [&p.tokens.supervisor_token, worker] {
            assert_eq!(w.valid(token).await, ok, "{role:?}");
        }
    }
}

/// A job token's row that lost its side or its task is not a role token.
#[tokio::test]
async fn a_job_token_row_with_a_part_missing_is_refused() {
    let w = world().await;
    for (n, sql) in [
        "UPDATE tokens SET job_side = NULL WHERE job_id IS NOT NULL",
        "UPDATE tokens SET task_id = NULL WHERE job_id IS NOT NULL",
    ]
    .into_iter()
    .enumerate()
    {
        let t = w.task().await;
        let p = w.mint(&t, n as u32).await;
        sqlx::query(sql).execute(w.svc.pool()).await.unwrap();
        assert!(!w.valid(&p.tokens.supervisor_token).await, "{sql}");
        assert!(!w.valid(p.tokens.worker_token.as_ref().unwrap()).await);
    }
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

/// A lease that is not this job's does not lengthen its tokens.
#[tokio::test]
async fn a_new_token_takes_its_expiry_from_its_own_jobs_lease_only() {
    let w = world().await;
    // Another job of the same actor, then another actor's lease that names
    // this job.
    let (t1, t2) = (w.task().await, w.task().await);
    let p1 = w.mint(&t1, 1).await;
    let long = |a, t, s| w.svc.claim_task(a, t, Some(240), s);
    long(&p1.supervisor, &t1, None).await.unwrap();
    let named = agent(Some(&job(3)));
    long(&w.lead, &t2, Some(&named)).await.unwrap();
    for (t, n) in [(&t1, 2), (&t2, 3)] {
        let m = w.svc.mint_job_token(&w.integrator, t, &job(n)).await;
        assert_eq!(
            m.unwrap().expires_at,
            autobahn_server::model::ts::fmt(START + 30 * MINUTE),
            "job {n}"
        );
    }
}

/// An expired job token is not listed as active. Its job's next claim can
/// make it valid, so it can still be revoked.
#[tokio::test]
async fn token_list_leaves_out_expired_job_tokens() {
    let w = world().await;
    let t = w.task().await;
    let p = w.mint(&t, 1).await;
    let jobs = async |all| -> Vec<_> {
        let l = w.svc.list_tokens(None, all).await.unwrap();
        l.into_iter()
            .filter(|t| t.label.starts_with("job "))
            .collect()
    };
    let live = jobs(false).await;
    assert_eq!(live.len(), 2);
    assert!(
        live.iter()
            .all(|t| t.expires_at == Some(START + 30 * MINUTE))
    );
    let own = w.svc.list_tokens(None, false).await.unwrap();
    assert!(own.iter().any(|t| t.expires_at.is_none()));
    w.clock.advance(30 * MINUTE);
    assert_eq!(jobs(false).await, []);
    assert_eq!(jobs(true).await.len(), 2);
    let label = format!("job {} supervisor", job(1));
    w.svc.revoke_token_by_label(&label).await.unwrap();
    let worker = &p.worker;
    w.svc
        .revoke_token_by_id(worker.token_id.as_ref().unwrap())
        .await
        .unwrap();
    assert!(jobs(true).await.iter().all(|t| t.revoked_at.is_some()));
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

/// An actor that created groups before it had a role is their creator still.
#[tokio::test]
async fn a_job_token_cannot_change_a_group_on_another_task() {
    let w = world().await;
    let make = w.svc.create_token("alice", Some("builder"), "");
    let (_, token) = make.await.unwrap();
    let builder = w.actor(&token).await;
    let (t1, t2) = (w.task().await, w.task().await);
    let (g1, g2) = (format!("g{}", job(1)), format!("g{}", job(2)));
    for (t, g) in [(&t1, &g1), (&t2, &g2)] {
        w.svc
            .create_group(&builder, &new_group(t, g))
            .await
            .unwrap();
    }
    w.svc
        .set_actor_role("alice", Some("builder"), Some(Role::Worker))
        .await
        .unwrap();
    let role = w.actor(&token).await;
    let m = w.svc.mint_job_token(&role, &t1, &job(3)).await.unwrap();
    let other = "on another task";
    let pi = ["pi".to_string()];
    for token in [&m.supervisor_token, m.worker_token.as_ref().unwrap()] {
        let a = &w.actor(token).await;
        forbidden(w.svc.abandon_group(a, &g2, "no").await, other);
        forbidden(w.svc.add_group_jobs(a, &g2, "r", &pi, None).await, other);
        // The other calls that take a group id and write.
        forbidden(
            w.svc.create_group(a, &new_group(&t2, &g2)).await,
            "cannot create attempt groups",
        );
        let choose = NewSelection {
            group: g2.clone(),
            chosen: None,
            ranking: None,
            reason: "r".into(),
            agent: "a".into(),
            model: "m".into(),
        };
        forbidden(
            w.svc.select_attempt(a, &choose).await,
            "cannot select an attempt",
        );
    }
    let s = &w.actor(&m.supervisor_token).await;
    let slot = GroupClaim {
        group: g2.clone(),
        slot: 0,
    };
    forbidden(
        w.svc.claim_task_in(s, &t2, None, None, Some(&slot)).await,
        other,
    );
    assert!(matches!(
        w.svc.claim_task_in(s, &t1, None, None, Some(&slot)).await,
        Err(Error::NotFound(_))
    ));
    // Its own task's group is its creator's to change.
    w.svc.add_group_jobs(s, &g1, "r", &pi, None).await.unwrap();
    w.svc.abandon_group(s, &g1, "no").await.unwrap();
}

/// The handoff names no job; the token does.
#[tokio::test]
async fn a_job_tokens_handoff_ends_its_group_slot() {
    let w = world().await;
    let t = w.task().await;
    let g = format!("g{}", job(9));
    w.svc
        .create_group(&w.alice, &new_group(&t, &g))
        .await
        .unwrap();
    let p = w.mint(&t, 1).await;
    let s = &p.supervisor;
    let slot = GroupClaim { group: g, slot: 0 };
    w.svc
        .claim_task_in(s, &t, None, None, Some(&slot))
        .await
        .unwrap();
    let state = async || {
        let d = w.svc.get_task(&w.alice, &t).await.unwrap();
        d.group.unwrap().slots[0].state.as_str()
    };
    assert_eq!(state().await, "claimed");
    w.svc.write_handoff(s, &t, &handoff(None)).await.unwrap();
    assert_eq!(state().await, "ended");
}

/// The lease, the claim event and a stored handoff name the token's job when
/// the call names none, or its agent's own session.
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

        let h = NewHandoff {
            agent: given,
            ..handoff(None)
        };
        let s = &p.supervisor;
        let written = w.svc.write_handoff(s, &t, &h).await.unwrap();
        let mut a = attempt(&t, None);
        a.agent.session_id = h.agent.as_ref().and_then(|a| a.session_id.clone());
        w.svc.record_attempt(s, &a).await.unwrap();
        w.release(s, &t, None, Some(&h), false).await.unwrap();
        let released = w.svc.get_task(&w.alice, &t).await.unwrap();
        let e = released.history.iter();
        let e = e.rev().find(|e| e.kind == "attempt_recorded").unwrap();
        assert_eq!(e.data["agent"]["session_id"], job(n as u32).as_str());
        for stored in [written, released.latest_handoff.unwrap()] {
            let a = stored.agent.unwrap();
            assert_eq!(a.session_id, Some(job(n as u32)));
            let name = if n == 0 {
                "alice/integrator"
            } else {
                "claude-code"
            };
            assert_eq!(a.agent, name);
        }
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

/// A dispatch over its actor's own `pickup` lease is recorded as a renewal,
/// which is that job's claim as much as a first one is.
#[tokio::test]
async fn a_jobs_renewal_of_a_sessions_lease_is_its_claim() {
    let w = world().await;
    let t = w.task().await;
    w.claim(&w.lead, &t, Some(SESSION_A)).await.unwrap();
    w.claim(&w.lead, &t, Some(&job(1))).await.unwrap();
    w.lapse(true).await;
    w.claim(&w.lead, &t, Some(&job(2))).await.unwrap();
    let d = w.svc.get_task(&w.alice, &t).await.unwrap();
    let named =
        |e: &&autobahn_server::model::Event| e.data["agent"]["session_id"] == job(1).as_str();
    let kinds: Vec<_> = d.history.iter().filter(named).map(|e| &e.kind).collect();
    assert_eq!(kinds, ["lease_renewed"]);
    let record = async |n| {
        w.svc
            .record_attempt(&w.lead, &attempt(&t, Some(&job(n))))
            .await
    };
    record(1).await.unwrap();
    forbidden(record(3).await, "has not claimed");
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

    // propose-tasks, on a flag whose lease lapsed and was not swept.
    w.svc
        .set_actor_files_flags("alice", None, true)
        .await
        .unwrap();
    let new = NewTask {
        project: "WEB".into(),
        title: "A flag".into(),
        state: Some(TaskState::Ready),
        labels: vec!["research-flag".into()],
        ..Default::default()
    };
    let t = w.svc.create_task(&w.alice, new).await.unwrap().reference;
    w.claim(&w.lead, &t, Some(&job(2))).await.unwrap();
    sqlx::query("UPDATE tasks SET state = 'ready' WHERE title = 'A flag'")
        .execute(w.svc.pool())
        .await
        .unwrap();
    w.lapse(false).await;
    assert_eq!(w.lease(&t).await.1, Some(job(2)));
    let r = w.svc.propose_tasks("research-flag", None, false).await;
    assert_eq!(r.unwrap().projects[0].proposed, std::slice::from_ref(&t));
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

/// The paths of the JSON API, from the router's source, so that a route added
/// later is in the test. A parameter becomes `x`.
fn api_paths() -> Vec<String> {
    let src = include_str!("../src/api.rs");
    let src = &src[src.find("let api = Router::new()").unwrap()..];
    let src = &src[..src.find(".nest(\"/api\"").unwrap()];
    src.split(".route(")
        .skip(1)
        .map(|r| {
            let path = r.split('"').nth(1).unwrap();
            let parts = path.split('/').map(|p| match p.starts_with('{') {
                true => "x",
                false => p,
            });
            format!("/api{}", parts.collect::<Vec<_>>().join("/"))
        })
        .collect()
}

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
    // Every tool but three is refused by the gate, before its arguments are
    // read. The names are written here, not taken from the server.
    let open = ["whoami", "mint_job_token", "revoke_job_token"];
    for tool in Mcp::tool_names() {
        let gated = match call(&role, &tool, json!({})).await {
            Ok(_) => false,
            Err(e) => e.contains("may call only whoami, mint_job_token and revoke_job_token"),
        };
        assert_eq!(gated, !open.contains(&tool.as_str()), "{tool}");
    }
    let mut paths = api_paths();
    assert!(paths.contains(&"/api/me".into()) && paths.contains(&"/api/tasks/x".into()));
    paths.push("/api/nothing".into());
    for path in &paths {
        let want = if path == "/api/me" { 200 } else { 403 };
        assert_eq!(get(&role, path).await, want, "{path}");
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
        assert_eq!(a["task"], t.as_str());
        assert_eq!(a["task_id"], task_id.as_str());
        assert!(a.get("token_id").is_none(), "{who}");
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
        format!(
            "INSERT INTO events (at, actor_id, customer_id, project_id, task_id, kind, data) \
             VALUES (1, 'pi', 'c', 'p', 't', 'task_claimed', '{}')",
            json!({ "agent": agent(Some(&job(1))) })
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
    // The lease taken before the migration has no session id, so while it
    // lives its actor's calls need not name the job that took it.
    let t = svc.get_task(&human, "WEB-1").await.unwrap().task;
    assert_eq!(t.lease_session_id, None);
    svc.write_handoff(&pi, "WEB-1", &handoff(None))
        .await
        .unwrap();
    // Once it lapsed, the last claim decides, and its event names the job.
    sqlx::query("UPDATE tasks SET lease_expires_at = 2")
        .execute(svc.pool())
        .await
        .unwrap();
    conflict(
        svc.write_handoff(&pi, "WEB-1", &handoff(None)).await,
        "were not its last holder",
    );
    svc.write_handoff(&pi, "WEB-1", &handoff(Some(&job(1))))
        .await
        .unwrap();
    let c = svc
        .claim_task(&pi, "WEB-1", None, Some(&agent(Some(&job(1)))))
        .await
        .unwrap();
    assert_eq!(c.lease_session_id, Some(job(1)));
}

// ---- the role and the drop line a handoff stores -----------------------------

/// AB-4670: a handoff stores a role only when it is written with a job token.
/// An actor that has a role but writes with its own long-lived token (a
/// `lead`, whose token is not limited to mint and revoke) stores none.
#[tokio::test]
async fn a_handoff_without_a_job_token_stores_no_role() {
    let w = world().await;
    let lead = role_actor(&w.svc, Role::Lead).await;
    assert_eq!(lead.role, Some(Role::Lead));
    assert!(lead.job.is_none());
    let t = w.task().await;
    w.claim(&lead, &t, None).await.unwrap();
    let written = w
        .svc
        .write_handoff(&lead, &t, &handoff(None))
        .await
        .unwrap();
    w.release(&lead, &t, None, Some(&handoff(None)), false)
        .await
        .unwrap();
    let stored = w.svc.list_handoffs(&w.alice, &t, 10).await.unwrap();
    assert_eq!(stored.len(), 2);
    assert_eq!(stored[1].id, written.id);
    for h in &stored {
        assert_eq!(h.role, None, "{h:?}");
    }
    // A job of a role stores its role.
    let t = w.task().await;
    let p = w.started(&t, 1).await;
    w.svc
        .write_handoff(&p.supervisor, &t, &handoff(None))
        .await
        .unwrap();
    let stored = w.svc.list_handoffs(&w.alice, &t, 1).await.unwrap();
    assert_eq!(stored[0].role.as_deref(), Some("integrator"));
}

/// AB-4670: the line `autobahn-role: none` is stored as `drops_role` only in
/// a handoff of a trusted actor that may accept tasks, written with no job
/// token; for a held actor, a worker actor or a job it is text.
#[tokio::test]
async fn only_a_trusted_actor_that_may_accept_drops_a_role() {
    let w = world().await;
    let settings = |held, can_accept| ActorSettings {
        held,
        can_accept,
        can_claim: true,
    };
    let actor = |name: &'static str, s: ActorSettings| {
        let svc = &w.svc;
        async move {
            let (_, tok) = svc
                .create_token_with("alice", Some(name), "", s)
                .await
                .unwrap();
            svc.authenticate(&tok).await.unwrap()
        }
    };
    let held = actor("held", settings(true, true)).await;
    let held_worker = actor("held-pi", settings(true, false)).await;
    let worker = actor("pi", settings(false, false)).await;
    let lead_role = role_actor(&w.svc, Role::Lead).await;
    let drop = |body: &str| NewHandoff {
        body: body.into(),
        ..handoff(None)
    };
    let line = autobahn_types::experiment::DROP_ROLE_LINE;
    let cases: [(&Actor, String, bool); 7] = [
        (&w.lead, format!("## Done\n{line}\n"), true),
        (&lead_role, format!("## Done\n{line}\n"), true),
        (&w.lead, format!("## Done\n```\n{line}\n```\n"), false),
        (&w.lead, "## Done\nwork\n".into(), false),
        (&held, format!("## Done\n{line}\n"), false),
        (&held_worker, format!("## Done\n{line}\n"), false),
        (&worker, format!("## Done\n{line}\n"), false),
    ];
    for (a, body, drops) in cases {
        let t = w.task().await;
        w.claim(a, &t, None).await.unwrap();
        let h = w.svc.write_handoff(a, &t, &drop(&body)).await.unwrap();
        let stored = w.svc.list_handoffs(&w.alice, &t, 1).await.unwrap();
        assert_eq!(stored[0].id, h.id);
        assert_eq!(stored[0].drops_role, drops, "{} {body:?}", a.display);
    }
    // A job's handoff never drops its role.
    let t = w.task().await;
    let p = w.started(&t, 1).await;
    w.svc
        .write_handoff(&p.supervisor, &t, &drop(&format!("{line}\n")))
        .await
        .unwrap();
    let stored = w.svc.list_handoffs(&w.alice, &t, 1).await.unwrap();
    assert!(!stored[0].drops_role);
    assert_eq!(stored[0].role.as_deref(), Some("integrator"));
}
