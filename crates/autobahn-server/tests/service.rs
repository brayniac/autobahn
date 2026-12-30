use autobahn_server::error::Error;
use autobahn_server::model::{
    Actor, AgentInfo, AttemptOutcome, CodeRef, NewAttempt, NewHandoff, TaskDetail, TaskState,
};
use autobahn_server::service::{ClaimOptions, DocScope, NewTask, Service, TaskFilter, TaskPatch};

struct World {
    svc: Service,
    /// Admin, not a member of any customer.
    admin: Actor,
    /// Member of acme.
    alice: Actor,
    /// alice's agent.
    alice_bot: Actor,
    /// Member of acme.
    bob: Actor,
    /// Member of globex only.
    carol: Actor,
}

async fn world() -> World {
    let svc = Service::open("sqlite::memory:").await.unwrap();
    let admin = svc.create_user("root", "Root", true).await.unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    let (alice_bot, _) = svc
        .create_token("alice", Some("claude-code"), "laptop")
        .await
        .unwrap();
    let bob = svc.create_user("bob", "Bob", false).await.unwrap();
    let carol = svc.create_user("carol", "Carol", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.create_customer(None, "globex", "Globex").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.add_member("acme", "bob").await.unwrap();
    svc.add_member("globex", "carol").await.unwrap();
    svc.create_project(&alice, "acme", "web", "Website", "The marketing site", None)
        .await
        .unwrap();
    svc.create_project(&carol, "globex", "OPS", "Ops", "", None)
        .await
        .unwrap();
    World {
        svc,
        admin,
        alice,
        alice_bot,
        bob,
        carol,
    }
}

async fn task(w: &World, title: &str) -> String {
    w.svc
        .create_task(
            &w.alice,
            NewTask {
                project: "WEB".into(),
                title: title.into(),
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .reference
}

/// Force a task's lease into the past, as if its holder stopped renewing.
async fn expire_lease(w: &World, reference: &str) {
    let number: i64 = reference.rsplit_once('-').unwrap().1.parse().unwrap();
    let n = sqlx::query(
        "UPDATE tasks SET lease_expires_at = 1 WHERE number = ? AND lease_actor_id IS NOT NULL",
    )
    .bind(number)
    .execute(w.svc.pool())
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(n, 1);
}

#[tokio::test]
async fn project_keys_are_uppercased_and_tasks_numbered_per_project() {
    let w = world().await;
    assert_eq!(task(&w, "one").await, "WEB-1");
    assert_eq!(task(&w, "two").await, "WEB-2");
    let ops = w
        .svc
        .create_task(
            &w.carol,
            NewTask {
                project: "ops".into(),
                title: "x".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(ops.reference, "OPS-1");
    assert_eq!(ops.state, "backlog");
}

#[tokio::test]
async fn non_members_cannot_see_a_customer() {
    let w = world().await;
    let r = task(&w, "secret").await;
    w.svc
        .write_doc(
            &w.alice,
            &DocScope {
                project: Some("WEB".into()),
                customer: None,
            },
            "notes",
            "Notes",
            "acme secret",
            "",
            None,
        )
        .await
        .unwrap();

    // carol is in globex only.
    assert!(matches!(
        w.svc.resolve_task(&w.carol, &r).await,
        Err(Error::NotFound(_))
    ));
    assert!(matches!(
        w.svc.project_brief(&w.carol, "WEB").await,
        Err(Error::NotFound(_))
    ));
    assert!(matches!(
        w.svc.resolve_customer(&w.carol, "acme").await,
        Err(Error::NotFound(_))
    ));
    let projects = w.svc.list_projects(&w.carol, None, true).await.unwrap();
    assert_eq!(
        projects.iter().map(|p| p.key.as_str()).collect::<Vec<_>>(),
        ["OPS"]
    );
    let hits = w
        .svc
        .search_knowledge(&w.carol, "secret", &DocScope::default(), 10)
        .await
        .unwrap();
    assert!(hits.is_empty());
    let tasks = w
        .svc
        .search_tasks(
            &w.carol,
            &TaskFilter {
                query: Some("secret".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(tasks.is_empty());
    let events = w
        .svc
        .recent_activity(&w.carol, None, None, 100, false)
        .await
        .unwrap();
    assert!(events.iter().all(|e| e.customer == "globex"), "{events:?}");

    // An agent has its user's access; an admin sees everything.
    assert!(w.svc.resolve_task(&w.alice_bot, &r).await.is_ok());
    assert!(w.svc.resolve_task(&w.admin, &r).await.is_ok());
    assert_eq!(
        w.svc
            .search_knowledge(&w.admin, "secret", &DocScope::default(), 10)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn only_admins_create_customers() {
    let w = world().await;
    assert!(matches!(
        w.svc.create_customer(Some(&w.alice), "x", "X").await,
        Err(Error::Forbidden(_))
    ));
    assert!(
        w.svc
            .create_customer(Some(&w.admin), "x", "X")
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn claim_is_exclusive_until_released() {
    let w = world().await;
    let r = task(&w, "build it").await;

    let t = w
        .svc
        .claim_task(&w.alice_bot, &r, None, None)
        .await
        .unwrap();
    assert_eq!(t.state, "in_progress");
    assert_eq!(t.assignee.as_deref(), Some("alice/claude-code"));
    assert_eq!(t.lease_holder.as_deref(), Some("alice/claude-code"));

    // A second actor, even the same user's human actor, cannot claim it.
    let err = w.svc.claim_task(&w.bob, &r, None, None).await.unwrap_err();
    assert!(
        matches!(&err, Error::Conflict(m) if m.contains("leased by alice/claude-code")),
        "{err}"
    );
    assert!(matches!(
        w.svc.claim_task(&w.alice, &r, None, None).await,
        Err(Error::Conflict(_))
    ));

    // The holder can renew.
    assert!(
        w.svc
            .claim_task(&w.alice_bot, &r, Some(60), None)
            .await
            .is_ok()
    );

    // Bob cannot release or complete it.
    assert!(matches!(
        w.svc
            .release_task(&w.bob, &r, None, None, None, false)
            .await,
        Err(Error::Conflict(_))
    ));
    assert!(matches!(
        w.svc.complete_task(&w.bob, &r, "done", None, None).await,
        Err(Error::Conflict(_))
    ));

    let t = w
        .svc
        .release_task(&w.alice_bot, &r, None, Some("stuck on auth"), None, false)
        .await
        .unwrap();
    assert_eq!(t.state, "ready");
    assert_eq!(t.assignee, None);
    assert_eq!(t.lease_holder, None);

    let t = w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
    assert_eq!(t.lease_holder.as_deref(), Some("bob"));

    let kinds: Vec<String> = w
        .svc
        .get_task(&w.bob, &r)
        .await
        .unwrap()
        .history
        .into_iter()
        .map(|e| e.kind)
        .collect();
    assert_eq!(
        kinds,
        [
            "task_created",
            "task_claimed",
            "lease_renewed",
            "task_released",
            "task_claimed"
        ]
    );
}

#[tokio::test]
async fn expired_lease_can_be_taken_and_is_swept() {
    let w = world().await;
    let r = task(&w, "build it").await;
    w.svc
        .claim_task(&w.alice_bot, &r, None, None)
        .await
        .unwrap();
    expire_lease(&w, &r).await;

    // Bob can take an expired lease before the sweeper runs.
    let t = w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
    assert_eq!(t.lease_holder.as_deref(), Some("bob"));

    // The sweeper returns an expired in_progress task to ready, unassigned.
    expire_lease(&w, &r).await;
    assert_eq!(w.svc.sweep_expired_leases().await.unwrap(), 1);
    let detail = w.svc.get_task(&w.alice, &r).await.unwrap();
    assert_eq!(detail.task.state, "ready");
    assert_eq!(detail.task.assignee, None);
    assert_eq!(detail.task.lease_holder, None);
    let last = detail.history.last().unwrap();
    assert_eq!(last.kind, "lease_expired");
    assert_eq!(last.actor, None);
    assert_eq!(last.data["holder"], "bob");

    // Nothing left to sweep; a live lease is untouched.
    assert_eq!(w.svc.sweep_expired_leases().await.unwrap(), 0);
    w.svc.claim_task(&w.alice, &r, None, None).await.unwrap();
    assert_eq!(w.svc.sweep_expired_leases().await.unwrap(), 0);
}

/// A dispatch-style claim's agent: the lease's session id is the job's id.
fn job_agent(job: &str) -> AgentInfo {
    AgentInfo {
        agent: "pi".into(),
        model: Some("m".into()),
        session_id: Some(job.into()),
        machine: None,
    }
}

/// The attempt a job's supervisor records when its worker fails.
fn failed_attempt(task: &str, job: &str) -> NewAttempt {
    NewAttempt {
        task: task.into(),
        agent: job_agent(job),
        worker: None,
        outcome: AttemptOutcome::Failed,
        error: Some("worker exited with exit status: 3".into()),
        base_commit: "93d4dfc".into(),
        code: None,
        handoff_id: None,
        duration_ms: None,
        prompt: "p".into(),
        prompt_sources: vec![],
        prompt_template: None,
        prompt_template_version: None,
        trajectory: None,
        trajectory_format: None,
        diff: None,
        usage: None,
        job_id: Some(job.into()),
        served_models: None,
        agent_session_id: None,
        sibling_refs: None,
        default_branch_commit: None,
        delivered_memories: vec![],
        memory_arm: None,
        memory_fetch_status: None,
        idempotency_key: None,
    }
}

const JOB_1: &str = "6b000001-11-1-aaaaaaaa";
const JOB_2: &str = "6b000002-22-1-bbbbbbbb";
const JOB_3: &str = "6b000003-33-1-cccccccc";

/// AB-3995: a lease whose holding job has recorded a failed attempt
/// protects nothing; a claim naming that job breaks it and proceeds.
#[tokio::test]
async fn a_claim_naming_a_failed_jobs_lease_breaks_it() {
    let w = world().await;
    let r = task(&w, "build it").await;
    w.svc
        .claim_task(&w.alice_bot, &r, None, Some(&job_agent(JOB_1)))
        .await
        .unwrap();
    let a = w
        .svc
        .record_attempt(&w.alice_bot, &failed_attempt(&r, JOB_1))
        .await
        .unwrap();

    // Another actor's dispatch claims over the dead lease.
    let t = w
        .svc
        .claim_task_with(
            &w.bob,
            &r,
            &ClaimOptions {
                agent: Some(&job_agent(JOB_2)),
                over_failed_job: Some(JOB_1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(t.lease_holder.as_deref(), Some("bob"));
    assert_eq!(t.lease_session_id.as_deref(), Some(JOB_2));

    // The history shows the break, naming the broken lease and the failed
    // attempt, before the new claim.
    let kinds: Vec<String> = w
        .svc
        .get_task(&w.bob, &r)
        .await
        .unwrap()
        .history
        .iter()
        .map(|e| e.kind.clone())
        .collect();
    assert_eq!(
        kinds,
        [
            "task_created",
            "task_claimed",
            "attempt_recorded",
            "lease_broken",
            "task_claimed"
        ]
    );
    let detail = w.svc.get_task(&w.bob, &r).await.unwrap();
    let broke = detail
        .history
        .iter()
        .find(|e| e.kind == "lease_broken")
        .unwrap();
    assert_eq!(broke.data["job"], JOB_1);
    assert_eq!(broke.data["attempt_id"], a.id);
    assert_eq!(broke.data["holder"], "alice/claude-code");
}

/// A holder with no terminal attempt recorded may be alive and mid-upload:
/// the claim is refused exactly as without `over_failed_job`, for another
/// actor and for another job of the same actor, and a succeeded attempt
/// does not qualify either.
#[tokio::test]
async fn a_lease_without_a_failed_attempt_is_not_broken() {
    let w = world().await;
    let r = task(&w, "build it").await;
    w.svc
        .claim_task(&w.alice_bot, &r, None, Some(&job_agent(JOB_1)))
        .await
        .unwrap();

    // No attempt at all.
    let err = w
        .svc
        .claim_task_with(
            &w.bob,
            &r,
            &ClaimOptions {
                over_failed_job: Some(JOB_1),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&err, Error::Conflict(m) if m.contains("leased by alice/claude-code")),
        "{err}"
    );
    // The lease's own actor, from another job.
    let agent = job_agent(JOB_2);
    let err = w
        .svc
        .claim_task_with(
            &w.alice_bot,
            &r,
            &ClaimOptions {
                agent: Some(&agent),
                over_failed_job: Some(JOB_1),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&err, Error::Conflict(m) if m.contains(JOB_1)),
        "{err}"
    );
    // A succeeded attempt is not a failed one: the job may still be
    // releasing into review.
    let mut a = failed_attempt(&r, JOB_1);
    a.outcome = AttemptOutcome::Succeeded;
    a.error = None;
    w.svc.record_attempt(&w.alice_bot, &a).await.unwrap();
    let err = w
        .svc
        .claim_task_with(
            &w.bob,
            &r,
            &ClaimOptions {
                over_failed_job: Some(JOB_1),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(&err, Error::Conflict(_)), "{err}");
    // Naming a job that does not hold the lease breaks nothing.
    let err = w
        .svc
        .claim_task_with(
            &w.bob,
            &r,
            &ClaimOptions {
                over_failed_job: Some(JOB_3),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(&err, Error::Conflict(_)), "{err}");
    let detail = w.svc.get_task(&w.alice, &r).await.unwrap();
    assert_eq!(
        detail.task.lease_holder.as_deref(),
        Some("alice/claude-code")
    );
    assert!(detail.history.iter().all(|e| e.kind != "lease_broken"));
}

/// Two dispatches racing to break one dead lease: the claim verifies and
/// breaks inside one write transaction, so exactly one wins and one
/// `lease_broken` event is recorded; the loser gets the usual conflict.
#[tokio::test]
async fn two_claims_over_one_dead_lease_break_it_once() {
    let w = world().await;
    let r = task(&w, "build it").await;
    w.svc
        .claim_task(&w.alice_bot, &r, None, Some(&job_agent(JOB_1)))
        .await
        .unwrap();
    w.svc
        .record_attempt(&w.alice_bot, &failed_attempt(&r, JOB_1))
        .await
        .unwrap();

    let (alice_agent, bob_agent) = (job_agent(JOB_2), job_agent(JOB_3));
    let alice_options = ClaimOptions {
        agent: Some(&alice_agent),
        over_failed_job: Some(JOB_1),
        ..Default::default()
    };
    let bob_options = ClaimOptions {
        agent: Some(&bob_agent),
        over_failed_job: Some(JOB_1),
        ..Default::default()
    };
    let alice_claim = w.svc.claim_task_with(&w.alice, &r, &alice_options);
    let bob_claim = w.svc.claim_task_with(&w.bob, &r, &bob_options);
    let (a, b) = tokio::join!(alice_claim, bob_claim);
    assert_eq!(
        a.is_ok() as u8 + b.is_ok() as u8,
        1,
        "exactly one claim wins: {a:?} / {b:?}"
    );
    let err = [a, b].into_iter().find_map(|x| x.err()).unwrap();
    assert!(matches!(&err, Error::Conflict(_)), "{err}");
    let detail = w.svc.get_task(&w.alice, &r).await.unwrap();
    assert_eq!(
        detail
            .history
            .iter()
            .filter(|e| e.kind == "lease_broken")
            .count(),
        1
    );
}

/// A canceled job records a failed attempt (its error says canceled), so
/// its lease is breakable the same way.
#[tokio::test]
async fn a_canceled_jobs_lease_is_breakable_the_same_way() {
    let w = world().await;
    let r = task(&w, "build it").await;
    w.svc
        .claim_task(&w.alice_bot, &r, None, Some(&job_agent(JOB_1)))
        .await
        .unwrap();
    let mut a = failed_attempt(&r, JOB_1);
    a.error = Some("canceled".into());
    let a = w.svc.record_attempt(&w.alice_bot, &a).await.unwrap();
    let t = w
        .svc
        .claim_task_with(
            &w.bob,
            &r,
            &ClaimOptions {
                agent: Some(&job_agent(JOB_2)),
                over_failed_job: Some(JOB_1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(t.lease_holder.as_deref(), Some("bob"));
    let detail = w.svc.get_task(&w.bob, &r).await.unwrap();
    let broke = detail
        .history
        .iter()
        .find(|e| e.kind == "lease_broken")
        .unwrap();
    assert_eq!(broke.data["attempt_id"], a.id);
}

/// An expired lease needs no break: the claim takes it as before, and no
/// `lease_broken` event is recorded even when `over_failed_job` names it.
#[tokio::test]
async fn an_expired_dead_lease_is_taken_without_a_break() {
    let w = world().await;
    let r = task(&w, "build it").await;
    w.svc
        .claim_task(&w.alice_bot, &r, None, Some(&job_agent(JOB_1)))
        .await
        .unwrap();
    w.svc
        .record_attempt(&w.alice_bot, &failed_attempt(&r, JOB_1))
        .await
        .unwrap();
    expire_lease(&w, &r).await;
    let t = w
        .svc
        .claim_task_with(
            &w.bob,
            &r,
            &ClaimOptions {
                agent: Some(&job_agent(JOB_2)),
                over_failed_job: Some(JOB_1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(t.lease_holder.as_deref(), Some("bob"));
    let detail = w.svc.get_task(&w.bob, &r).await.unwrap();
    assert!(detail.history.iter().all(|e| e.kind != "lease_broken"));
}

/// The evidence must come from the lease's own holder. `record_attempt`
/// lets any actor that once claimed the task record an attempt naming any
/// job, so another actor's failed attempt naming the live job, or a held
/// actor's, breaks nothing.
#[tokio::test]
async fn a_failed_attempt_by_another_actor_does_not_break_the_lease() {
    let w = world().await;
    w.svc
        .create_token("alice", Some("papers"), "laptop")
        .await
        .unwrap();
    let held = w
        .svc
        .set_actor_intake("alice", Some("papers"), "held")
        .await
        .unwrap();
    let r = task(&w, "build it").await;
    // bob and the held actor each claimed the task once, so each may
    // record an attempt at it.
    for a in [&w.bob, &held] {
        w.svc.claim_task(a, &r, None, None).await.unwrap();
        w.svc
            .release_task(a, &r, None, None, None, false)
            .await
            .unwrap();
    }
    w.svc
        .claim_task(&w.alice_bot, &r, None, Some(&job_agent(JOB_1)))
        .await
        .unwrap();
    for (n, a) in [&w.bob, &held].into_iter().enumerate() {
        let mut attempt = failed_attempt(&r, JOB_1);
        attempt.agent = AgentInfo {
            session_id: None,
            ..job_agent(JOB_1)
        };
        w.svc.record_attempt(a, &attempt).await.unwrap();
        let agent = job_agent([JOB_2, JOB_3][n]);
        let err = w
            .svc
            .claim_task_with(
                a,
                &r,
                &ClaimOptions {
                    agent: Some(&agent),
                    over_failed_job: Some(JOB_1),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(
            matches!(&err, Error::Conflict(m) if m.contains("leased by alice/claude-code")),
            "{err}"
        );
    }
    let detail = w.svc.get_task(&w.alice, &r).await.unwrap();
    assert_eq!(detail.task.lease_session_id.as_deref(), Some(JOB_1));
    assert!(detail.history.iter().all(|e| e.kind != "lease_broken"));
}

/// A task claimed from `review` goes back to `review` with its assignee
/// when its dead lease is broken, as the sweeper sends an expired one, so
/// the claim over it records `review` as its origin and reports it.
#[tokio::test]
async fn a_broken_lease_restores_the_state_the_dead_job_claimed_from() {
    let w = world().await;
    let r = task_in_review(&w, "check my commit").await;
    let t = w
        .svc
        .claim_task(&w.alice_bot, &r, None, Some(&job_agent(JOB_1)))
        .await
        .unwrap();
    assert_eq!(t.in_progress_from.as_deref(), Some("review"));
    w.svc
        .record_attempt(&w.alice_bot, &failed_attempt(&r, JOB_1))
        .await
        .unwrap();
    let t = w
        .svc
        .claim_task_with(
            &w.bob,
            &r,
            &ClaimOptions {
                agent: Some(&job_agent(JOB_2)),
                over_failed_job: Some(JOB_1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(t.state, "in_progress");
    assert_eq!(t.in_progress_from.as_deref(), Some("review"));
    let detail = w.svc.get_task(&w.bob, &r).await.unwrap();
    let broke = detail
        .history
        .iter()
        .find(|e| e.kind == "lease_broken")
        .unwrap();
    assert_eq!(broke.data["state"], "in_progress");
    assert_eq!(broke.data["to"], "review");
    let claimed = detail.history.last().unwrap();
    assert_eq!(claimed.kind, "task_claimed");
    assert_eq!(claimed.data["from_state"], "review");
    // The new job fails too: its lease expires, and the task is back in
    // review, assigned.
    expire_lease(&w, &r).await;
    w.svc.sweep_expired_leases().await.unwrap();
    let t = w.svc.get_task(&w.bob, &r).await.unwrap().task;
    assert_eq!(t.state, "review");
    assert_eq!(t.assignee.as_deref(), Some("bob"));
    assert_eq!(t.in_progress_from, None);
}

/// A task claimed from `ready` goes back to `ready`, unassigned, before the
/// new claim: the history's claim says `ready`.
#[tokio::test]
async fn a_broken_lease_of_a_ready_task_claims_from_ready() {
    let w = world().await;
    let r = task(&w, "build it").await;
    w.svc
        .claim_task(&w.alice_bot, &r, None, Some(&job_agent(JOB_1)))
        .await
        .unwrap();
    w.svc
        .record_attempt(&w.alice_bot, &failed_attempt(&r, JOB_1))
        .await
        .unwrap();
    let t = w
        .svc
        .claim_task_with(
            &w.bob,
            &r,
            &ClaimOptions {
                agent: Some(&job_agent(JOB_2)),
                over_failed_job: Some(JOB_1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(t.in_progress_from.as_deref(), Some("ready"));
    let detail = w.svc.get_task(&w.bob, &r).await.unwrap();
    let broke = detail
        .history
        .iter()
        .find(|e| e.kind == "lease_broken")
        .unwrap();
    assert_eq!(broke.data["to"], "ready");
    assert_eq!(detail.history.last().unwrap().data["from_state"], "ready");
}

/// A task in `review` after a worker (alice) claimed it and released it to
/// review, as autobahn-client's dispatch does when a job succeeds.
async fn task_in_review(w: &World, title: &str) -> String {
    let r = task(w, title).await;
    w.svc.claim_task(&w.alice, &r, None, None).await.unwrap();
    let t = w
        .svc
        .release_task(&w.alice, &r, Some(TaskState::Review), None, None, false)
        .await
        .unwrap();
    assert_eq!(t.state, "review");
    assert_eq!(t.assignee.as_deref(), Some("alice"));
    r
}

#[tokio::test]
async fn claim_from_review_moves_to_in_progress() {
    let w = world().await;
    let r = task_in_review(&w, "check my commit").await;
    let t = w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
    assert_eq!(t.state, "in_progress");
    assert_eq!(t.assignee.as_deref(), Some("bob"));
    assert_eq!(t.lease_holder.as_deref(), Some("bob"));
    let last = w
        .svc
        .get_task(&w.bob, &r)
        .await
        .unwrap()
        .history
        .pop()
        .unwrap();
    assert_eq!(last.kind, "task_claimed");
    assert_eq!(last.data["from_state"], "review");
    // Renewing keeps it in progress.
    let t = w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
    assert_eq!(t.state, "in_progress");
}

#[tokio::test]
async fn release_after_claim_from_review() {
    let w = world().await;
    // Default release: back to ready and unassigned, as for any release.
    let r = task_in_review(&w, "findings").await;
    w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
    let t = w
        .svc
        .release_task(&w.bob, &r, None, Some("two findings"), None, false)
        .await
        .unwrap();
    assert_eq!(t.state, "ready");
    assert_eq!(t.assignee, None);
    assert_eq!(t.lease_holder, None);

    // A reviewer who stops without a verdict can put it back in review.
    let r = task_in_review(&w, "not finished reviewing").await;
    w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
    let t = w
        .svc
        .release_task(&w.bob, &r, Some(TaskState::Review), None, None, false)
        .await
        .unwrap();
    assert_eq!(t.state, "review");
    assert_eq!(t.lease_holder, None);
}

#[tokio::test]
async fn complete_after_claim_from_review() {
    let w = world().await;
    let r = task_in_review(&w, "accept").await;
    w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
    let t = w
        .svc
        .complete_task(&w.bob, &r, "checked the diff and ran the tests", None, None)
        .await
        .unwrap();
    assert_eq!(t.state, "done");
    assert_eq!(t.lease_holder, None);
    assert_eq!(t.assignee.as_deref(), Some("bob"));

    let r = task_in_review(&w, "hand to another reviewer").await;
    w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
    let t = w
        .svc
        .complete_task(
            &w.bob,
            &r,
            "needs a second look",
            Some(TaskState::Review),
            None,
        )
        .await
        .unwrap();
    assert_eq!(t.state, "review");
    assert_eq!(t.lease_holder, None);
}

#[tokio::test]
async fn lease_expiry_after_claim_from_review_returns_it_to_review() {
    let w = world().await;
    let r = task_in_review(&w, "reviewer goes quiet").await;
    w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
    expire_lease(&w, &r).await;
    assert_eq!(w.svc.sweep_expired_leases().await.unwrap(), 1);
    let t = w.svc.resolve_task(&w.bob, &r).await.unwrap();
    assert_eq!(t.state, "review");
    assert_eq!(t.assignee.as_deref(), Some("bob"));
    assert_eq!(t.lease_holder, None);
    let last = w
        .svc
        .get_task(&w.bob, &r)
        .await
        .unwrap()
        .history
        .pop()
        .unwrap();
    assert_eq!(last.kind, "lease_expired");
    assert_eq!(last.data["state"], "in_progress");

    // Reclaiming an expired, unswept lease keeps the state it was first
    // claimed from: the task is already in_progress at the second claim.
    w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
    expire_lease(&w, &r).await;
    let t = w.svc.claim_task(&w.alice, &r, None, None).await.unwrap();
    assert_eq!(t.state, "in_progress");
    expire_lease(&w, &r).await;
    assert_eq!(w.svc.sweep_expired_leases().await.unwrap(), 1);
    let t = w.svc.resolve_task(&w.bob, &r).await.unwrap();
    assert_eq!(t.state, "review");
    assert_eq!(t.assignee.as_deref(), Some("alice"));

    // A later stretch claimed from ready expires to ready: the review claim
    // does not carry over.
    w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
    w.svc
        .release_task(&w.bob, &r, None, None, None, false)
        .await
        .unwrap();
    w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
    expire_lease(&w, &r).await;
    assert_eq!(w.svc.sweep_expired_leases().await.unwrap(), 1);
    let t = w.svc.resolve_task(&w.bob, &r).await.unwrap();
    assert_eq!(t.state, "ready");
    assert_eq!(t.assignee, None);
}

#[tokio::test]
async fn sweeper_keeps_state_of_a_task_not_in_progress() {
    let w = world().await;
    let r = task(&w, "blocked").await;
    w.svc
        .update_task(
            &w.alice,
            &r,
            TaskPatch {
                state: Some(TaskState::Blocked),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    // Claiming a blocked task keeps it blocked.
    let t = w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
    assert_eq!(t.state, "blocked");
    expire_lease(&w, &r).await;
    assert_eq!(w.svc.sweep_expired_leases().await.unwrap(), 1);
    let t = w.svc.resolve_task(&w.bob, &r).await.unwrap();
    assert_eq!(t.state, "blocked");
    assert_eq!(t.assignee.as_deref(), Some("bob"));
    assert_eq!(t.lease_holder, None);
}

#[tokio::test]
async fn log_progress_extends_but_never_shortens_or_revives_the_lease() {
    let w = world().await;
    let r = task(&w, "x").await;
    let long = w
        .svc
        .claim_task(&w.alice, &r, Some(240), None)
        .await
        .unwrap()
        .lease_expires_at
        .unwrap();
    let after = w
        .svc
        .log_progress(&w.alice, &r, "halfway")
        .await
        .unwrap()
        .lease_expires_at
        .unwrap();
    assert_eq!(after, long);

    // A note from a non-holder does not touch the lease.
    let t = w.svc.log_progress(&w.bob, &r, "fyi").await.unwrap();
    assert_eq!(t.lease_expires_at, Some(long));

    // Once the lease has expired, progress does not revive it.
    expire_lease(&w, &r).await;
    let err = w
        .svc
        .log_progress(&w.alice, &r, "still going")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("claim_task again"), "{err}");
}

#[tokio::test]
async fn update_respects_lease_unless_forced() {
    let w = world().await;
    let r = task(&w, "x").await;
    w.svc
        .claim_task(&w.alice_bot, &r, None, None)
        .await
        .unwrap();

    let patch = TaskPatch {
        state: Some(TaskState::Blocked),
        ..Default::default()
    };
    assert!(matches!(
        w.svc.update_task(&w.bob, &r, patch.clone()).await,
        Err(Error::Conflict(_))
    ));

    let t = w
        .svc
        .update_task(
            &w.bob,
            &r,
            TaskPatch {
                force: true,
                ..patch
            },
        )
        .await
        .unwrap();
    assert_eq!(t.state, "blocked");
    assert_eq!(t.lease_holder, None);
    let last = w
        .svc
        .get_task(&w.bob, &r)
        .await
        .unwrap()
        .history
        .pop()
        .unwrap();
    assert_eq!(last.data["forced_over_lease"], "alice/claude-code");

    // in_progress is only reachable through claim_task.
    let p = TaskPatch {
        state: Some(TaskState::InProgress),
        ..Default::default()
    };
    assert!(matches!(
        w.svc.update_task(&w.bob, &r, p).await,
        Err(Error::Invalid(_))
    ));
}

/// The data of the newest event on a task.
async fn last_event(w: &World, r: &str) -> serde_json::Value {
    w.svc
        .get_task(&w.alice, r)
        .await
        .unwrap()
        .history
        .pop()
        .unwrap()
        .data
}

/// A title, body or acceptance passed unchanged is not recorded in the
/// `task_updated` event, as labels and workstream are not: the client's job
/// supervisor reads each of these keys as a re-scope, and so a lost lease
/// (AB-3909). A changed value is recorded.
#[tokio::test]
async fn update_records_title_body_and_acceptance_only_when_changed() {
    let w = world().await;
    let r = w
        .svc
        .create_task(
            &w.alice,
            NewTask {
                project: "WEB".into(),
                title: "T".into(),
                body: "B".into(),
                acceptance: "A".into(),
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .reference;
    let same = TaskPatch {
        title: Some(" T ".into()),
        body: Some("B".into()),
        acceptance: Some("A".into()),
        labels: Some(vec!["ui".into()]),
        ..Default::default()
    };
    w.svc.update_task(&w.alice, &r, same).await.unwrap();
    let d = last_event(&w, &r).await;
    for k in ["title", "body", "acceptance"] {
        assert!(d[k].is_null(), "{k} recorded unchanged: {d}");
    }
    assert_eq!(d["labels"]["to"], serde_json::json!(["ui"]), "{d}");

    let t = w
        .svc
        .update_task(
            &w.alice,
            &r,
            TaskPatch {
                title: Some("T2".into()),
                body: Some("B".into()),
                acceptance: Some("A".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(t.title, "T2");
    let d = last_event(&w, &r).await;
    assert_eq!(d["title"], "T2", "{d}");
    assert!(d["body"].is_null() && d["acceptance"].is_null(), "{d}");

    w.svc
        .update_task(
            &w.alice,
            &r,
            TaskPatch {
                title: Some("T2".into()),
                body: Some("B2".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let d = last_event(&w, &r).await;
    assert_eq!(d["body"], true, "{d}");
    assert!(d["title"].is_null() && d["acceptance"].is_null(), "{d}");

    let t = w
        .svc
        .update_task(
            &w.alice,
            &r,
            TaskPatch {
                body: Some("B2".into()),
                acceptance: Some("A2".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!((t.body.as_str(), t.acceptance.as_str()), ("B2", "A2"));
    let d = last_event(&w, &r).await;
    assert_eq!(d["acceptance"], true, "{d}");
    assert!(d["title"].is_null() && d["body"].is_null(), "{d}");
}

#[tokio::test]
async fn assignee_must_have_access_to_the_customer() {
    let w = world().await;
    let r = task(&w, "x").await;
    let assign = |name: &str| TaskPatch {
        assignee: Some(name.into()),
        ..Default::default()
    };
    assert!(matches!(
        w.svc.update_task(&w.alice, &r, assign("carol")).await,
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        w.svc.update_task(&w.alice, &r, assign("nobody")).await,
        Err(Error::NotFound(_))
    ));
    let t = w
        .svc
        .update_task(&w.alice, &r, assign("alice/claude-code"))
        .await
        .unwrap();
    assert_eq!(t.assignee.as_deref(), Some("alice/claude-code"));
    let t = w.svc.update_task(&w.alice, &r, assign("")).await.unwrap();
    assert_eq!(t.assignee, None);
}

#[tokio::test]
async fn complete_records_summary_and_closes() {
    let w = world().await;
    let r = task(&w, "x").await;
    // Completing an unleased task is allowed and assigns it to the completer.
    let t = w
        .svc
        .complete_task(&w.bob, &r, "fixed in #12", None, None)
        .await
        .unwrap();
    assert_eq!(t.state, "done");
    assert_eq!(t.assignee.as_deref(), Some("bob"));
    assert!(matches!(
        w.svc.complete_task(&w.bob, &r, "again", None, None).await,
        Err(Error::Conflict(_))
    ));
    assert!(matches!(
        w.svc.claim_task(&w.bob, &r, None, None).await,
        Err(Error::Conflict(_))
    ));
    let last = w
        .svc
        .get_task(&w.bob, &r)
        .await
        .unwrap()
        .history
        .pop()
        .unwrap();
    assert_eq!(last.data["summary"], "fixed in #12");
}

#[tokio::test]
async fn search_and_mine() {
    let w = world().await;
    let a = task(&w, "Migrate the database to postgres").await;
    let _b = task(&w, "Fix header layout").await;
    let found = w
        .svc
        .search_tasks(
            &w.bob,
            &TaskFilter {
                query: Some("postg".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        found
            .iter()
            .map(|t| t.reference.as_str())
            .collect::<Vec<_>>(),
        [a.as_str()]
    );

    // FTS5 syntax in user input is quoted, not interpreted.
    for q in ["\"unterminated", "NEAR(", "a OR", "*", "col:x"] {
        w.svc
            .search_tasks(
                &w.bob,
                &TaskFilter {
                    query: Some(q.into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_or_else(|e| panic!("{q:?}: {e}"));
    }

    // "mine" includes tasks held by any of the user's actors.
    w.svc
        .claim_task(&w.alice_bot, &a, None, None)
        .await
        .unwrap();
    let mine = w
        .svc
        .search_tasks(
            &w.alice,
            &TaskFilter {
                mine: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(mine.len(), 1);
    let bobs = w
        .svc
        .search_tasks(
            &w.bob,
            &TaskFilter {
                mine: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(bobs.is_empty());
}

#[tokio::test]
async fn doc_versions_and_conflicts() {
    let w = world().await;
    let scope = DocScope {
        project: Some("WEB".into()),
        customer: None,
    };
    let v1 = w
        .svc
        .write_doc(
            &w.alice,
            &scope,
            "runbooks/deploy",
            "Deploy",
            "run make deploy",
            "first",
            Some(0),
        )
        .await
        .unwrap();
    assert_eq!(v1.version, 1);
    let v2 = w
        .svc
        .write_doc(
            &w.bob,
            &scope,
            "runbooks/deploy",
            "Deploy",
            "run make ship",
            "",
            Some(1),
        )
        .await
        .unwrap();
    assert_eq!(v2.version, 2);
    assert_eq!(v2.updated_by, "bob");

    // A writer who read version 1 is told it changed.
    let err = w
        .svc
        .write_doc(
            &w.alice,
            &scope,
            "runbooks/deploy",
            "Deploy",
            "x",
            "",
            Some(1),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&err, Error::Conflict(m) if m.contains("version 2")),
        "{err}"
    );
    // Creating with base_version 0 when it exists also conflicts.
    assert!(matches!(
        w.svc
            .write_doc(
                &w.alice,
                &scope,
                "runbooks/deploy",
                "Deploy",
                "x",
                "",
                Some(0)
            )
            .await,
        Err(Error::Conflict(_))
    ));

    let old = w
        .svc
        .read_doc(&w.alice, &scope, "runbooks/deploy", Some(1))
        .await
        .unwrap();
    assert_eq!(old.body, "run make deploy");
    assert_eq!(old.summary.updated_by, "alice");
    let cur = w
        .svc
        .read_doc(&w.alice, &scope, "runbooks/deploy", None)
        .await
        .unwrap();
    assert_eq!(cur.body, "run make ship");

    // Search sees only the current version.
    let hits = w
        .svc
        .search_knowledge(&w.alice, "ship", &DocScope::default(), 10)
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert!(hits[0].snippet.contains("[ship]"), "{}", hits[0].snippet);
    assert!(
        w.svc
            .search_knowledge(&w.alice, "deploy make", &scope, 10)
            .await
            .unwrap()
            .len()
            == 1
    );
    assert!(
        w.svc
            .search_knowledge(&w.alice, "zzz", &scope, 10)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn customer_and_project_docs_with_same_path_are_distinct() {
    let w = world().await;
    let customer = DocScope {
        customer: Some("acme".into()),
        project: None,
    };
    let project = DocScope {
        customer: None,
        project: Some("WEB".into()),
    };
    w.svc
        .write_doc(
            &w.alice,
            &customer,
            "contacts",
            "Contacts",
            "customer level",
            "",
            None,
        )
        .await
        .unwrap();
    w.svc
        .write_doc(
            &w.alice,
            &project,
            "contacts",
            "Contacts",
            "project level",
            "",
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        w.svc
            .read_doc(&w.alice, &customer, "contacts", None)
            .await
            .unwrap()
            .body,
        "customer level"
    );
    assert_eq!(
        w.svc
            .read_doc(&w.alice, &project, "contacts", None)
            .await
            .unwrap()
            .body,
        "project level"
    );
    assert_eq!(w.svc.list_docs(&w.alice, &customer).await.unwrap().len(), 1);
    // A customer-scoped search covers the customer's projects too.
    assert_eq!(
        w.svc
            .search_knowledge(&w.alice, "level", &customer, 10)
            .await
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn doc_paths_are_validated() {
    let w = world().await;
    let scope = DocScope {
        customer: Some("acme".into()),
        project: None,
    };
    for bad in ["", "../etc/passwd", "a//b", "Upper", "a/b/", "/abs", "a b"] {
        assert!(
            matches!(
                w.svc
                    .write_doc(&w.alice, &scope, bad, "t", "b", "", None)
                    .await,
                Err(Error::Invalid(_))
            ),
            "{bad:?} accepted"
        );
    }
}

#[tokio::test]
async fn project_brief_collects_state() {
    let w = world().await;
    let a = task(&w, "a").await;
    task(&w, "b").await;
    w.svc.claim_task(&w.alice, &a, None, None).await.unwrap();
    w.svc
        .write_doc(
            &w.alice,
            &DocScope {
                project: Some("WEB".into()),
                customer: None,
            },
            "overview",
            "Overview",
            "x",
            "",
            None,
        )
        .await
        .unwrap();
    let b = w.svc.project_brief(&w.bob, "web").await.unwrap();
    assert_eq!(b.project.open_tasks, 2);
    assert_eq!(b.counts.get("in_progress"), Some(&1));
    assert_eq!(b.counts.get("ready"), Some(&1));
    assert_eq!(b.open_tasks[0].reference, a, "in_progress sorts first");
    assert_eq!(b.docs.len(), 1);
    assert_eq!(b.recent_events[0].kind, "doc_written");
}

#[tokio::test]
async fn tokens_authenticate_until_revoked() {
    let w = world().await;
    let (_, token) = w.svc.create_token("bob", None, "cli").await.unwrap();
    let a = w.svc.authenticate(&token).await.unwrap();
    assert_eq!(a.id, w.bob.id);
    assert!(matches!(
        w.svc.authenticate("ab_wrong").await,
        Err(Error::Unauthorized)
    ));
    w.svc.revoke_token(&token).await.unwrap();
    assert!(matches!(
        w.svc.authenticate(&token).await,
        Err(Error::Unauthorized)
    ));
}

#[tokio::test]
async fn tokens_list_and_revoke_by_id_or_label() {
    let w = world().await;
    let (_, bob_cli) = w.svc.create_token("bob", None, "cli").await.unwrap();
    w.svc
        .create_token("bob", Some("pi"), "shared")
        .await
        .unwrap();
    w.svc
        .create_token("carol", Some("codex"), "shared")
        .await
        .unwrap();

    // world() made alice's laptop token; four in all, bob's two by user.
    let all = w.svc.list_tokens(None, false).await.unwrap();
    assert_eq!(all.len(), 4, "{all:?}");
    let bobs = w.svc.list_tokens(Some("bob"), false).await.unwrap();
    let mut actors: Vec<&str> = bobs.iter().map(|t| t.actor.as_str()).collect();
    actors.sort();
    assert_eq!(actors, ["human", "pi"]);
    assert!(bobs.iter().all(|t| t.handle == "bob"));

    // An ambiguous label is refused and names both ids.
    let err = w.svc.revoke_token_by_label("shared").await.unwrap_err();
    let shared: Vec<String> = all
        .iter()
        .filter(|t| t.label == "shared")
        .map(|t| t.id.clone())
        .collect();
    match err {
        Error::Conflict(msg) => assert!(shared.iter().all(|id| msg.contains(id)), "{msg}"),
        other => panic!("expected a conflict, got {other:?}"),
    }
    assert_eq!(w.svc.list_tokens(None, false).await.unwrap().len(), 4);

    // A unique label revokes that token only.
    let t = w.svc.revoke_token_by_label("cli").await.unwrap();
    assert_eq!((t.handle.as_str(), t.actor.as_str()), ("bob", "human"));
    assert!(matches!(
        w.svc.authenticate(&bob_cli).await,
        Err(Error::Unauthorized)
    ));
    assert!(matches!(
        w.svc.revoke_token_by_label("cli").await,
        Err(Error::NotFound(_))
    ));

    // By id; revoked tokens show only with include_revoked.
    w.svc.revoke_token_by_id(&shared[0]).await.unwrap();
    assert!(matches!(
        w.svc.revoke_token_by_id(&shared[0]).await,
        Err(Error::NotFound(_))
    ));
    assert_eq!(w.svc.list_tokens(None, false).await.unwrap().len(), 2);
    let with_revoked = w.svc.list_tokens(None, true).await.unwrap();
    assert_eq!(with_revoked.len(), 4);
    assert_eq!(
        with_revoked
            .iter()
            .filter(|t| t.revoked_at.is_some())
            .count(),
        2
    );
    // The remaining shared token can now be revoked by label.
    w.svc.revoke_token_by_label("shared").await.unwrap();

    // An empty label never matches the tokens created without one.
    w.svc.create_token("carol", None, "").await.unwrap();
    assert!(matches!(
        w.svc.revoke_token_by_label("").await,
        Err(Error::Invalid(_))
    ));
    assert_eq!(
        w.svc.list_tokens(Some("carol"), false).await.unwrap().len(),
        1
    );
    // An unknown user is an error, not an empty list.
    assert!(matches!(
        w.svc.list_tokens(Some("nobody"), false).await,
        Err(Error::NotFound(_))
    ));
    // Labels with control characters, and an agent named human, are refused.
    assert!(matches!(
        w.svc.create_token("bob", Some("pi"), "a\tb").await,
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        w.svc.create_token("bob", Some("human"), "x").await,
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        w.svc.create_token("bob", Some("pi"), "-").await,
        Err(Error::Invalid(_))
    ));
}

#[tokio::test]
async fn export_writes_current_versions_and_removes_stale_files() {
    let w = world().await;
    let dir = tempfile::tempdir().unwrap();
    let customer = DocScope {
        customer: Some("acme".into()),
        project: None,
    };
    let project = DocScope {
        customer: None,
        project: Some("WEB".into()),
    };
    w.svc
        .write_doc(&w.alice, &customer, "contacts", "Contacts", "old", "", None)
        .await
        .unwrap();
    w.svc
        .write_doc(
            &w.alice,
            &customer,
            "contacts",
            "Contacts",
            "new",
            "",
            Some(1),
        )
        .await
        .unwrap();
    w.svc
        .write_doc(
            &w.alice,
            &project,
            "runbooks/deploy",
            "Deploy \"prod\"",
            "make ship",
            "",
            None,
        )
        .await
        .unwrap();

    std::fs::create_dir_all(dir.path().join("acme/docs")).unwrap();
    std::fs::write(dir.path().join(".autobahn-export"), "").unwrap();
    std::fs::write(dir.path().join("acme/docs/stale.md"), "gone").unwrap();

    let n = autobahn_server::export::export(&w.svc, dir.path(), false)
        .await
        .unwrap();
    assert_eq!(n, 2);
    let contacts = std::fs::read_to_string(dir.path().join("acme/docs/contacts.md")).unwrap();
    assert!(
        contacts.contains("version: 2") && contacts.ends_with("new\n"),
        "{contacts}"
    );
    let deploy =
        std::fs::read_to_string(dir.path().join("acme/projects/WEB/runbooks/deploy.md")).unwrap();
    assert!(
        deploy.starts_with("---\ntitle: \"Deploy \\\"prod\\\"\"\n"),
        "{deploy}"
    );
    assert!(!dir.path().join("acme/docs/stale.md").exists());
}

fn handoff(body: &str, commit: &str) -> NewHandoff {
    NewHandoff {
        body: body.into(),
        code: Some(CodeRef {
            repo: "git@github.com:acme/web.git".into(),
            branch: Some("login".into()),
            commit: commit.into(),
        }),
        agent: Some(AgentInfo {
            agent: "claude-code".into(),
            model: Some("claude-opus-5-5".into()),
            session_id: Some("s-1".into()),
            machine: Some("laptop".into()),
        }),
    }
}

#[tokio::test]
async fn handoff_passes_from_one_worker_to_the_next() {
    let w = world().await;
    let r = task(&w, "add login").await;
    w.svc
        .claim_task(&w.alice_bot, &r, None, None)
        .await
        .unwrap();

    // A checkpoint keeps the lease.
    let cp = w
        .svc
        .write_handoff(&w.alice_bot, &r, &handoff("## Goal\ncheckpoint", "abc1234"))
        .await
        .unwrap();
    assert_eq!(cp.author, "alice/claude-code");
    assert_eq!(cp.task, r);
    let t = w.svc.resolve_task(&w.alice, &r).await.unwrap();
    assert_eq!(t.lease_holder.as_deref(), Some("alice/claude-code"));

    // Releasing with a handoff stores it; the commit is normalized to lowercase.
    w.svc
        .release_task(
            &w.alice_bot,
            &r,
            None,
            Some("out of time"),
            Some(&handoff("## Goal\nfinal", "DEF5678")),
            false,
        )
        .await
        .unwrap();

    // The next worker gets the newest handoff on claim and in get_task.
    let (t, latest) = w
        .svc
        .claim_task_with_handoff(&w.bob, &r, None, None)
        .await
        .unwrap();
    assert_eq!(t.lease_holder.as_deref(), Some("bob"));
    let latest = latest.unwrap();
    assert_eq!(latest.body, "## Goal\nfinal");
    let code = latest.code.as_ref().unwrap();
    assert_eq!(code.commit, "def5678");
    assert_eq!(code.branch.as_deref(), Some("login"));
    assert_eq!(
        latest.agent.as_ref().unwrap().model.as_deref(),
        Some("claude-opus-5-5")
    );
    let detail = w.svc.get_task(&w.bob, &r).await.unwrap();
    assert_eq!(detail.latest_handoff, Some(latest.clone()));

    let all = w.svc.list_handoffs(&w.bob, &r, 10).await.unwrap();
    let bodies: Vec<&str> = all.iter().map(|h| h.body.as_str()).collect();
    assert_eq!(bodies, ["## Goal\nfinal", "## Goal\ncheckpoint"]);

    // The release event points at the handoff it stored.
    let released = detail
        .history
        .iter()
        .find(|e| e.kind == "task_released")
        .unwrap();
    assert_eq!(released.data["handoff_id"], latest.id.as_str());

    // Another customer's member cannot see the handoffs.
    assert!(matches!(
        w.svc.list_handoffs(&w.carol, &r, 10).await,
        Err(Error::NotFound(_))
    ));
}

#[tokio::test]
async fn write_handoff_requires_a_live_lease() {
    let w = world().await;
    let r = task(&w, "add login").await;
    let h = handoff("notes", "abc1234");

    // No lease at all.
    assert!(matches!(
        w.svc.write_handoff(&w.alice_bot, &r, &h).await,
        Err(Error::Conflict(_))
    ));
    // Someone else's lease.
    w.svc
        .claim_task(&w.alice_bot, &r, None, None)
        .await
        .unwrap();
    assert!(matches!(
        w.svc.write_handoff(&w.bob, &r, &h).await,
        Err(Error::Conflict(_))
    ));
    assert!(
        w.svc
            .list_handoffs(&w.alice, &r, 10)
            .await
            .unwrap()
            .is_empty()
    );

    // Your own lease after it expired and was swept: the last holder can
    // still save its handoff, without getting the lease back.
    expire_lease(&w, &r).await;
    w.svc.sweep_expired_leases().await.unwrap();
    w.svc.write_handoff(&w.alice_bot, &r, &h).await.unwrap();
    let t = w.svc.resolve_task(&w.alice, &r).await.unwrap();
    assert_eq!(t.lease_holder, None);
    assert_eq!(t.state, "ready");

    // Once someone else claims it, the previous holder cannot write.
    w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
    assert!(matches!(
        w.svc.write_handoff(&w.alice_bot, &r, &h).await,
        Err(Error::Conflict(_))
    ));
    // Nor after bob's lease lapses: bob is now the last claimant.
    expire_lease(&w, &r).await;
    w.svc.sweep_expired_leases().await.unwrap();
    assert!(matches!(
        w.svc.write_handoff(&w.alice_bot, &r, &h).await,
        Err(Error::Conflict(_))
    ));
}

#[tokio::test]
async fn closed_tasks_cannot_be_released() {
    let w = world().await;
    let r = task(&w, "add login").await;
    w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
    w.svc
        .complete_task(&w.bob, &r, "done", None, None)
        .await
        .unwrap();
    let h = handoff("x", "abc1234");
    assert!(matches!(
        w.svc
            .release_task(&w.alice, &r, None, None, Some(&h), true)
            .await,
        Err(Error::Conflict(_))
    ));
    let t = w.svc.resolve_task(&w.alice, &r).await.unwrap();
    assert_eq!(t.state, "done");
    assert!(
        w.svc
            .list_handoffs(&w.alice, &r, 10)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn oversized_handoff_and_agent_fields_are_rejected() {
    let w = world().await;
    let r = task(&w, "add login").await;
    let long = "x".repeat(300);
    let bad_agent = AgentInfo {
        agent: "pi".into(),
        model: Some(long.clone()),
        session_id: None,
        machine: None,
    };
    let empty_agent = AgentInfo::default();
    for a in [&bad_agent, &empty_agent] {
        assert!(matches!(
            w.svc.claim_task(&w.bob, &r, None, Some(a)).await,
            Err(Error::Invalid(_))
        ));
    }
    w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
    let big = handoff(&"y".repeat(64 * 1024 + 1), "abc1234");
    let mut long_branch = handoff("x", "abc1234");
    long_branch.code.as_mut().unwrap().branch = Some(long.clone());
    for h in [&big, &long_branch] {
        assert!(matches!(
            w.svc.write_handoff(&w.bob, &r, h).await,
            Err(Error::Invalid(_))
        ));
    }
    assert!(matches!(
        w.svc
            .complete_task(&w.bob, &r, "done", None, Some(&bad_agent))
            .await,
        Err(Error::Invalid(_))
    ));
    // Exactly at the limit is accepted.
    let max = handoff(&"y".repeat(64 * 1024), "abc1234");
    w.svc.write_handoff(&w.bob, &r, &max).await.unwrap();
}

#[tokio::test]
async fn reclaiming_an_expired_lease_is_a_new_claim() {
    let w = world().await;
    let r = task(&w, "add login").await;
    w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
    w.svc
        .write_handoff(&w.bob, &r, &handoff("cp", "abc1234"))
        .await
        .unwrap();
    // Expired but not yet swept; bob claims again, then abandons it.
    expire_lease(&w, &r).await;
    w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
    expire_lease(&w, &r).await;
    w.svc.sweep_expired_leases().await.unwrap();
    let d = w.svc.get_task(&w.bob, &r).await.unwrap();
    let claims = d
        .history
        .iter()
        .filter(|e| e.kind == "task_claimed")
        .count();
    assert_eq!(claims, 2);
    let exp = d
        .history
        .iter()
        .rfind(|e| e.kind == "lease_expired")
        .unwrap();
    assert_eq!(exp.data["handoff_since_claim"], false);
}

#[tokio::test]
async fn invalid_handoff_is_rejected_and_release_is_rolled_back() {
    let w = world().await;
    let r = task(&w, "add login").await;
    w.svc
        .claim_task(&w.alice_bot, &r, None, None)
        .await
        .unwrap();

    let empty = handoff("  ", "abc1234");
    let short_sha = handoff("x", "abc12");
    let not_hex = handoff("x", "zzzzzzz");
    let mut no_agent_name = handoff("x", "abc1234");
    no_agent_name.agent.as_mut().unwrap().agent = " ".into();
    let mut no_repo = handoff("x", "abc1234");
    no_repo.code.as_mut().unwrap().repo = "".into();
    for h in [&empty, &short_sha, &not_hex, &no_agent_name, &no_repo] {
        assert!(
            matches!(
                w.svc.write_handoff(&w.alice_bot, &r, h).await,
                Err(Error::Invalid(_))
            ),
            "{h:?}"
        );
    }

    // A release whose handoff is invalid leaves the task leased.
    assert!(matches!(
        w.svc
            .release_task(&w.alice_bot, &r, None, None, Some(&not_hex), false)
            .await,
        Err(Error::Invalid(_))
    ));
    let t = w.svc.resolve_task(&w.alice, &r).await.unwrap();
    assert_eq!(t.lease_holder.as_deref(), Some("alice/claude-code"));
    assert!(
        w.svc
            .list_handoffs(&w.alice, &r, 10)
            .await
            .unwrap()
            .is_empty()
    );

    // A handoff with no code reference is allowed (non-code tasks).
    let plain = NewHandoff {
        body: "talked to the customer".into(),
        code: None,
        agent: None,
    };
    let h = w.svc.write_handoff(&w.alice_bot, &r, &plain).await.unwrap();
    assert_eq!(h.code, None);
    assert_eq!(h.agent, None);
}

#[tokio::test]
async fn lease_expiry_records_whether_the_holder_left_a_handoff() {
    let w = world().await;
    let r = task(&w, "add login").await;
    let last_expiry = |d: TaskDetail| {
        d.history
            .iter()
            .rev()
            .find(|e| e.kind == "lease_expired")
            .unwrap()
            .data["handoff_since_claim"]
            .clone()
    };

    // Claimed, abandoned with no handoff.
    w.svc
        .claim_task(&w.alice_bot, &r, None, None)
        .await
        .unwrap();
    expire_lease(&w, &r).await;
    w.svc.sweep_expired_leases().await.unwrap();
    assert_eq!(
        last_expiry(w.svc.get_task(&w.alice, &r).await.unwrap()),
        false
    );

    // Claimed, checkpointed, then abandoned.
    w.svc
        .claim_task(&w.alice_bot, &r, None, None)
        .await
        .unwrap();
    w.svc
        .write_handoff(&w.alice_bot, &r, &handoff("cp", "abc1234"))
        .await
        .unwrap();
    expire_lease(&w, &r).await;
    w.svc.sweep_expired_leases().await.unwrap();
    assert_eq!(
        last_expiry(w.svc.get_task(&w.alice, &r).await.unwrap()),
        true
    );

    // The same actor claims again and abandons it: the earlier handoff
    // belongs to the earlier claim and does not count.
    w.svc
        .claim_task(&w.alice_bot, &r, None, None)
        .await
        .unwrap();
    expire_lease(&w, &r).await;
    w.svc.sweep_expired_leases().await.unwrap();
    assert_eq!(
        last_expiry(w.svc.get_task(&w.alice, &r).await.unwrap()),
        false
    );
}

#[tokio::test]
async fn agent_info_is_recorded_on_claim_and_complete() {
    let w = world().await;
    let r = task(&w, "add login").await;
    let agent = AgentInfo {
        agent: "pi".into(),
        model: Some("qwen3-coder".into()),
        session_id: None,
        machine: None,
    };
    w.svc
        .claim_task(&w.alice_bot, &r, None, Some(&agent))
        .await
        .unwrap();
    w.svc
        .complete_task(&w.alice_bot, &r, "done", None, Some(&agent))
        .await
        .unwrap();
    let d = w.svc.get_task(&w.alice, &r).await.unwrap();
    for kind in ["task_claimed", "task_completed"] {
        let e = d.history.iter().find(|e| e.kind == kind).unwrap();
        assert_eq!(e.data["agent"]["agent"], "pi", "{kind}");
        assert_eq!(e.data["agent"]["model"], "qwen3-coder", "{kind}");
    }
}

#[tokio::test]
async fn project_repo_can_be_set_and_cleared() {
    let w = world().await;
    let p = w
        .svc
        .create_project(
            &w.alice,
            "acme",
            "API",
            "API",
            "",
            Some(" git@github.com:acme/api.git "),
        )
        .await
        .unwrap();
    assert_eq!(p.repo.as_deref(), Some("git@github.com:acme/api.git"));

    // None leaves it alone; an empty string clears it.
    let p = w
        .svc
        .update_project(
            &w.alice,
            "API",
            Some("API v2"),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(p.repo.as_deref(), Some("git@github.com:acme/api.git"));
    let p = w
        .svc
        .update_project(&w.alice, "API", None, None, None, Some(""), None, None)
        .await
        .unwrap();
    assert_eq!(p.repo, None);

    assert!(matches!(
        w.svc
            .update_project(&w.alice, "API", None, None, None, Some("a b"), None, None)
            .await,
        Err(Error::Invalid(_))
    ));
}

#[tokio::test]
async fn project_repos_are_normalized_replaced_and_kept() {
    let w = world().await;
    let p = w.svc.get_project(&w.alice, "WEB").await.unwrap();
    assert!(p.repos.is_empty());
    let set = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let p = w
        .svc
        .update_project(
            &w.alice,
            "WEB",
            None,
            None,
            None,
            None,
            Some(&set(&[
                " acme/api ",
                "https://github.com/acme/infra.git",
                "ACME/api",
            ])),
            None,
        )
        .await
        .unwrap();
    assert_eq!(p.repos, set(&["acme/api", "acme/infra"]));
    // None leaves the list alone.
    let p = w
        .svc
        .update_project(
            &w.alice,
            "WEB",
            Some("Web v3"),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(p.repos, set(&["acme/api", "acme/infra"]));
    for bad in ["acme", "acme/api/x", "a b/c", "../x", "acme/.."] {
        assert!(
            matches!(
                w.svc
                    .update_project(
                        &w.alice,
                        "WEB",
                        None,
                        None,
                        None,
                        None,
                        Some(&set(&[bad])),
                        None
                    )
                    .await,
                Err(Error::Invalid(_))
            ),
            "{bad} accepted"
        );
    }
    // An empty list clears it.
    let p = w
        .svc
        .update_project(&w.alice, "WEB", None, None, None, None, Some(&[]), None)
        .await
        .unwrap();
    assert!(p.repos.is_empty());
}

#[tokio::test]
async fn handoff_rejects_unsafe_branch_names_and_credentialed_urls() {
    let w = world().await;
    let r = task(&w, "add login").await;
    w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
    let mut evil = handoff("x", "abc1234");
    evil.code.as_mut().unwrap().branch = Some("--upload-pack=touch /tmp/x".into());
    let mut creds = handoff("x", "abc1234");
    creds.code.as_mut().unwrap().repo = "https://user:ghp_secret@github.com/acme/web".into();
    for h in [&evil, &creds] {
        assert!(
            matches!(
                w.svc.write_handoff(&w.bob, &r, h).await,
                Err(Error::Invalid(_))
            ),
            "{h:?}"
        );
    }
}

/// Found by the simulator (tests/sim/regressions.rs): the last claimant could
/// write a handoff onto a task that had since been completed.
#[tokio::test]
async fn write_handoff_refused_on_a_closed_task() {
    let w = world().await;
    let r = task(&w, "add login").await;
    let h = handoff("notes", "abc1234");
    w.svc
        .claim_task(&w.alice_bot, &r, None, None)
        .await
        .unwrap();
    w.svc
        .complete_task(&w.alice_bot, &r, "done", None, None)
        .await
        .unwrap();
    match w.svc.write_handoff(&w.alice_bot, &r, &h).await {
        Err(Error::Conflict(m)) => assert_eq!(
            m,
            format!("{r} is done; a closed task takes no handoff. Reopen it with update_task")
        ),
        other => panic!("{other:?}"),
    }
    assert!(
        w.svc
            .list_handoffs(&w.alice, &r, 10)
            .await
            .unwrap()
            .is_empty()
    );
}

fn web() -> TaskFilter {
    TaskFilter {
        project: Some("web".into()),
        ..Default::default()
    }
}

#[tokio::test]
async fn rename_changes_refs_and_old_refs_keep_resolving() {
    let w = world().await;
    let r1 = task(&w, "one").await;
    assert_eq!(r1, "WEB-1");
    let r = w.svc.rename_project("web", "site", false).await.unwrap();
    assert_eq!((r.from.as_str(), r.to.as_str()), ("WEB", "SITE"));
    assert_eq!(r.aliases, ["WEB"]);
    assert!(!r.forced && r.leased.is_empty());

    // Reads by the new and the old key answer with the new key.
    for reference in ["SITE-1", "WEB-1", "web-1"] {
        let t = w.svc.get_task(&w.alice, reference).await.unwrap().task;
        assert_eq!(t.reference, "SITE-1", "{reference}");
        assert_eq!(t.project, "SITE");
    }
    for key in ["SITE", "WEB"] {
        let brief = w.svc.project_brief(&w.alice, key).await.unwrap();
        assert_eq!(brief.project.key, "SITE");
        assert_eq!(brief.open_tasks[0].reference, "SITE-1");
        let found = w
            .svc
            .search_tasks(
                &w.alice,
                &TaskFilter {
                    project: Some(key.into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].reference, "SITE-1");
    }
    assert_eq!(w.svc.search_tasks(&w.alice, &web()).await.unwrap().len(), 1);

    // Writes by the old key.
    let claimed = w
        .svc
        .claim_task(&w.alice_bot, "WEB-1", None, None)
        .await
        .unwrap();
    assert_eq!(claimed.reference, "SITE-1");
    let t = w
        .svc
        .log_progress(&w.alice_bot, "web-1", "working")
        .await
        .unwrap();
    assert_eq!(t.reference, "SITE-1");
    let doc = w
        .svc
        .write_doc(
            &w.alice,
            &DocScope {
                project: Some("WEB".into()),
                customer: None,
            },
            "notes",
            "Notes",
            "body",
            "",
            None,
        )
        .await
        .unwrap();
    assert_eq!(doc.project.as_deref(), Some("SITE"));

    // New tasks take the new key, by either key.
    for key in ["WEB", "SITE"] {
        let t = w
            .svc
            .create_task(
                &w.alice,
                NewTask {
                    project: key.into(),
                    title: "new".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(t.reference.starts_with("SITE-"), "{}", t.reference);
    }

    // The rename is recorded.
    let events = w
        .svc
        .recent_activity(&w.admin, None, Some("SITE"), 100, false)
        .await
        .unwrap();
    let e = events
        .iter()
        .find(|e| e.kind == "project_renamed")
        .expect("project_renamed event");
    assert_eq!(e.data["from"], "WEB");
    assert_eq!(e.data["to"], "SITE");
    assert_eq!(e.data["forced"], false);
    assert_eq!(e.project.as_deref(), Some("SITE"));

    // An old ref is still invisible to a non-member.
    assert!(matches!(
        w.svc.get_task(&w.carol, "WEB-1").await,
        Err(Error::NotFound(_))
    ));
    // A former key cannot be taken by a new project.
    assert!(matches!(
        w.svc
            .create_project(&w.alice, "acme", "WEB", "Again", "", None)
            .await,
        Err(Error::Conflict(_))
    ));
}

#[tokio::test]
async fn rename_is_refused_when_the_new_key_is_taken_or_invalid() {
    let w = world().await;
    // Another project's key, in another customer.
    assert!(matches!(
        w.svc.rename_project("WEB", "OPS", false).await,
        Err(Error::Conflict(_))
    ));
    // Another project's former key.
    w.svc.rename_project("OPS", "OPS2", false).await.unwrap();
    assert!(matches!(
        w.svc.rename_project("WEB", "OPS", false).await,
        Err(Error::Conflict(_))
    ));
    // Creation's key rules.
    for bad in ["A", "1AB", "WE-B", "TOOLONGKEY12"] {
        assert!(
            matches!(
                w.svc.rename_project("WEB", bad, false).await,
                Err(Error::Invalid(_))
            ),
            "{bad}"
        );
    }
    // The key it already has, and a project that does not exist.
    assert!(matches!(
        w.svc.rename_project("WEB", "web", false).await,
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        w.svc.rename_project("NOPE", "NEW", false).await,
        Err(Error::NotFound(_))
    ));
    // Nothing changed.
    assert_eq!(w.svc.get_project(&w.alice, "WEB").await.unwrap().key, "WEB");
}

#[tokio::test]
async fn rename_is_refused_during_a_live_lease_unless_forced() {
    let w = world().await;
    let a = task(&w, "a").await;
    let b = task(&w, "b").await;
    let c = task(&w, "c").await;
    w.svc.claim_task(&w.alice, &a, None, None).await.unwrap();
    w.svc.claim_task(&w.bob, &c, None, None).await.unwrap();
    w.svc.claim_task(&w.bob, &b, None, None).await.unwrap();
    // An expired lease does not block.
    expire_lease_of(&w, &b).await;

    let err = w
        .svc
        .rename_project("WEB", "SITE", false)
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(matches!(err, Error::Conflict(_)), "{msg}");
    assert!(msg.contains("WEB-1") && msg.contains("WEB-3"), "{msg}");
    assert!(!msg.contains("WEB-2"), "{msg}");
    assert_eq!(w.svc.get_project(&w.alice, "WEB").await.unwrap().key, "WEB");

    let r = w.svc.rename_project("WEB", "SITE", true).await.unwrap();
    assert!(r.forced);
    assert_eq!(r.leased, ["WEB-1", "WEB-3"]);
    let events = w
        .svc
        .recent_activity(&w.admin, None, Some("SITE"), 100, false)
        .await
        .unwrap();
    let e = events.iter().find(|e| e.kind == "project_renamed").unwrap();
    assert_eq!(e.data["forced"], true);
    assert_eq!(e.data["leased"], serde_json::json!(["WEB-1", "WEB-3"]));
    // The lease holder carries on under the old ref.
    let t = w
        .svc
        .log_progress(&w.alice, "WEB-1", "still here")
        .await
        .unwrap();
    assert_eq!(t.reference, "SITE-1");
}

/// Expire the lease on `reference` only, by task id.
async fn expire_lease_of(w: &World, reference: &str) {
    let id = w.svc.get_task(&w.admin, reference).await.unwrap().task.id;
    sqlx::query("UPDATE tasks SET lease_expires_at = 1 WHERE id = ?")
        .bind(id)
        .execute(w.svc.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn renaming_back_to_a_former_key_leaves_no_self_alias() {
    let w = world().await;
    task(&w, "one").await;
    w.svc.rename_project("WEB", "SITE", false).await.unwrap();
    w.svc.rename_project("SITE", "HOME", false).await.unwrap();
    // OLD may be any former key.
    let r = w.svc.rename_project("SITE", "WEB", false).await.unwrap();
    assert_eq!((r.from.as_str(), r.to.as_str()), ("HOME", "WEB"));
    assert_eq!(r.aliases, ["HOME", "SITE"]);
    let aliases: Vec<String> =
        sqlx::query_scalar("SELECT key FROM project_key_aliases ORDER BY key")
            .fetch_all(w.svc.pool())
            .await
            .unwrap();
    assert_eq!(aliases, ["HOME", "SITE"]);
    for reference in ["WEB-1", "SITE-1", "HOME-1"] {
        assert_eq!(
            w.svc
                .get_task(&w.alice, reference)
                .await
                .unwrap()
                .task
                .reference,
            "WEB-1"
        );
    }
    assert_eq!(task(&w, "two").await, "WEB-2");
}

/// Two projects in different customers. Once WEB is renamed to SITE, neither
/// customer can take WEB, in any case, for a new project or by renaming the
/// other project; renaming SITE back in lower case works.
#[tokio::test]
async fn a_former_key_stays_reserved_across_customers_and_case() {
    let w = world().await;
    task(&w, "one").await;
    w.svc.rename_project("Web", "site", false).await.unwrap();
    for key in ["WEB", "web", "Web"] {
        assert!(
            matches!(
                w.svc
                    .create_project(&w.carol, "globex", key, "Mine", "", None)
                    .await,
                Err(Error::Conflict(_))
            ),
            "{key}"
        );
        assert!(
            matches!(
                w.svc.rename_project("ops", key, false).await,
                Err(Error::Conflict(_))
            ),
            "{key}"
        );
    }
    // Carol still cannot see the renamed project by either key.
    for key in ["web", "SITE"] {
        assert!(matches!(
            w.svc.project_brief(&w.carol, key).await,
            Err(Error::NotFound(_))
        ));
    }
    let r = w.svc.rename_project("site", "web", false).await.unwrap();
    assert_eq!((r.from.as_str(), r.to.as_str()), ("SITE", "WEB"));
    assert_eq!(r.aliases, ["SITE"]);
    assert_eq!(w.svc.get_project(&w.carol, "OPS").await.unwrap().key, "OPS");
    assert_eq!(
        w.svc
            .get_task(&w.alice, "site-1")
            .await
            .unwrap()
            .task
            .reference,
        "WEB-1"
    );
}

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;

/// Page `f` to the end, calling `between` after each page that has a
/// successor. Returns the refs in the order read.
async fn read_pages(
    w: &World,
    f: &TaskFilter,
    mut between: impl AsyncFnMut(&[String]),
) -> Vec<String> {
    let mut cursor = String::new();
    let mut seen = Vec::new();
    for _ in 0..100 {
        let (page, next) = w.svc.search_tasks_page(&w.alice, f, &cursor).await.unwrap();
        assert!(page.len() as i64 <= f.limit.unwrap_or(50));
        seen.extend(page.into_iter().map(|t| t.reference));
        if next.is_empty() {
            return seen;
        }
        between(&seen).await;
        cursor = next;
    }
    panic!("the cursor never emptied: {seen:?}");
}

#[tokio::test]
async fn a_cursor_reads_every_task_once_while_tasks_are_added_and_changed() {
    let w = world().await;
    let mut before = Vec::new();
    for i in 0..10 {
        before.push(task(&w, &format!("task {i}")).await);
    }
    let f = TaskFilter {
        limit: Some(3),
        ..web()
    };
    // The limit still bounds a read without a cursor.
    assert_eq!(w.svc.search_tasks(&w.alice, &f).await.unwrap().len(), 3);

    let mut added = Vec::new();
    let seen = read_pages(&w, &f, async |seen| {
        // Priority 0 sorts first in search_tasks' order, which would shift
        // every later task down one place.
        let t = w
            .svc
            .create_task(
                &w.alice,
                NewTask {
                    project: "WEB".into(),
                    title: "added during the read".into(),
                    priority: Some(0),
                    state: Some(TaskState::Ready),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        added.push(t.reference);
        // Change the order keys of a task already read and of one not yet
        // read.
        let unread = before.iter().rfind(|r| !seen.contains(r));
        for reference in [Some(&seen[0]), unread].into_iter().flatten() {
            w.svc
                .update_task(
                    &w.alice,
                    reference,
                    TaskPatch {
                        priority: Some(if added.len() % 2 == 0 { 3 } else { 0 }),
                        state: Some(TaskState::Backlog),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        }
        // Stop adding, so the read ends.
    })
    .await;

    let mut unique = seen.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), seen.len(), "repeats in {seen:?}");
    // Every task present at the start comes first, in creation order; what
    // was added is after them.
    assert_eq!(seen[..before.len()], before[..], "{seen:?}");
    assert!(
        seen[before.len()..].iter().all(|r| added.contains(r)),
        "{seen:?}"
    );
}

#[tokio::test]
async fn a_cursor_applies_the_filter_and_visibility_to_every_page() {
    let w = world().await;
    let mut open = Vec::new();
    for i in 0..5 {
        let r = task(&w, &format!("task {i}")).await;
        if i == 2 {
            w.svc.claim_task(&w.alice, &r, None, None).await.unwrap();
            w.svc
                .complete_task(&w.alice, &r, "done", None, None)
                .await
                .unwrap();
        } else {
            open.push(r);
        }
    }
    // Another customer's task, which alice must not see on any page.
    w.svc
        .create_task(
            &w.carol,
            NewTask {
                project: "OPS".into(),
                title: "hidden".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let f = TaskFilter {
        open_only: true,
        limit: Some(2),
        ..Default::default()
    };
    // A last page that is exactly full is still the last.
    let (_, next) = w.svc.search_tasks_page(&w.alice, &f, "").await.unwrap();
    assert!(!next.is_empty());
    let (second, end) = w.svc.search_tasks_page(&w.alice, &f, &next).await.unwrap();
    assert_eq!((second.len(), end.as_str()), (2, ""));
    assert_eq!(read_pages(&w, &f, async |_| {}).await, open);

    // Nor is another spelling of a task id: ids compare as text, so it would
    // be a different position. `next` has a hex letter or not by chance, so
    // the uppercase case uses an id that always has one.
    for cursor in [
        "WEB-2".to_string(),
        "0199ABCD-0000-7000-8000-000000000000".to_string(),
        next.replace('-', ""),
        format!("{{{next}}}"),
        format!("urn:uuid:{next}"),
    ] {
        let e = w.svc.search_tasks_page(&w.alice, &f, &cursor).await;
        assert!(matches!(e, Err(Error::Invalid(_))), "{cursor}: {e:?}");
    }
}

#[tokio::test]
async fn search_knowledge_question_with_stopwords_ranks_right_doc_first() {
    let w = world().await;
    let scope = DocScope {
        project: Some("WEB".into()),
        customer: None,
    };
    // Distractor doc: has lots of stopwords and only one weak word.
    w.svc
        .write_doc(
            &w.alice,
            &scope,
            "handoffs/weekly",
            "Weekly Handoff",
            "Why did the team work on the build and on the queue when it was slow.",
            "",
            None,
        )
        .await
        .unwrap();
    // Target doc: holds "scheduler", "latency" and "arm64", but NOT "regress",
    // "why" or "did". No single doc holds every word of the question.
    w.svc
        .write_doc(
            &w.alice,
            &scope,
            "perf/arm64-notes",
            "Scheduler Latency on ARM64",
            "## Findings\nScheduler latency increased on arm64 hosts after enabling tickless idle.",
            "",
            None,
        )
        .await
        .unwrap();
    // Unrelated doc.
    w.svc
        .write_doc(
            &w.alice,
            &scope,
            "runbooks/backups",
            "Backups",
            "Nightly snapshots run at 02:00 UTC.",
            "",
            None,
        )
        .await
        .unwrap();

    let hits = w
        .svc
        .search_knowledge(
            &w.alice,
            "why did the scheduler latency regress on arm64",
            &scope,
            10,
        )
        .await
        .unwrap();
    assert!(!hits.is_empty());
    assert_eq!(hits[0].path, "perf/arm64-notes", "{hits:?}");
    assert_eq!(hits[0].section_heading.as_deref(), Some("Findings"));

    // All-stopwords query still searches without error.
    let stop_hits = w
        .svc
        .search_knowledge(&w.alice, "why did the on", &scope, 10)
        .await
        .unwrap();
    assert!(!stop_hits.is_empty(), "{stop_hits:?}");
    assert_eq!(stop_hits[0].path, "handoffs/weekly");
}

#[tokio::test]
async fn search_knowledge_ranks_two_rare_words_above_repeated_common_word_in_longer_doc() {
    let w = world().await;
    let scope = DocScope {
        project: Some("WEB".into()),
        customer: None,
    };
    // Populate a small corpus where "widget" is common across many docs.
    for i in 0..8 {
        w.svc
            .write_doc(
                &w.alice,
                &scope,
                &format!("notes/common-{i}"),
                &format!("Common Note {i}"),
                "Routine widget maintenance check and status summary.",
                "",
                None,
            )
            .await
            .unwrap();
    }
    // A much longer doc repeating the common word "widget" many times.
    let long_body = format!(
        "## Background\n{} {}",
        "widget ".repeat(25),
        "filler context paragraph describing routine operations and checklists. ".repeat(30),
    );
    w.svc
        .write_doc(
            &w.alice,
            &scope,
            "notes/long-common",
            "Long Operations Guide",
            &long_body,
            "",
            None,
        )
        .await
        .unwrap();
    // A concise doc matching two rare query words ("quorum" and "epoch").
    w.svc
        .write_doc(
            &w.alice,
            &scope,
            "notes/rare-pair",
            "Cluster Election",
            "## Recovery\nAdvance the epoch before forming a new quorum.",
            "",
            None,
        )
        .await
        .unwrap();

    let hits = w
        .svc
        .search_knowledge(&w.alice, "widget quorum epoch", &scope, 10)
        .await
        .unwrap();
    assert!(hits.len() >= 2, "{hits:?}");
    assert_eq!(hits[0].path, "notes/rare-pair", "{hits:?}");

    // Title weight is higher than body weight for equal-length docs.
    w.svc
        .write_doc(
            &w.alice,
            &scope,
            "notes/in-body",
            "General Reference",
            "Details about fenwick indexing strategy.",
            "",
            None,
        )
        .await
        .unwrap();
    w.svc
        .write_doc(
            &w.alice,
            &scope,
            "notes/in-title",
            "Fenwick Reference",
            "Details about tree indexing strategy.",
            "",
            None,
        )
        .await
        .unwrap();
    let title_hits = w
        .svc
        .search_knowledge(&w.alice, "fenwick", &scope, 10)
        .await
        .unwrap();
    assert_eq!(title_hits.len(), 2, "{title_hits:?}");
    assert_eq!(title_hits[0].path, "notes/in-title", "{title_hits:?}");
}

#[tokio::test]
async fn search_knowledge_returns_matching_section_and_ignores_fenced_headings() {
    let w = world().await;
    let scope = DocScope {
        project: Some("WEB".into()),
        customer: None,
    };
    let body = "\
Preamble text with quartz before any heading.

## Setup
Prepare the environment:
```sh
# Fake Heading Inside Fence
## Second Fake Heading
echo zirconium
```
Still under setup with cobalt.

## Rollback
Restore the previous snapshot safely.
";
    w.svc
        .write_doc(
            &w.alice,
            &scope,
            "guides/deploy",
            "Deploy Guide",
            body,
            "",
            None,
        )
        .await
        .unwrap();

    // Preamble before first heading has no section_heading.
    let preamble = w
        .svc
        .search_knowledge(&w.alice, "quartz", &scope, 10)
        .await
        .unwrap();
    assert_eq!(preamble.len(), 1);
    assert_eq!(preamble[0].section_heading, None);
    assert!(preamble[0].section_text.contains("quartz"));
    assert!(!preamble[0].section_truncated);

    // Match inside fenced code block after `# Fake Heading Inside Fence` stays in Setup.
    let fenced = w
        .svc
        .search_knowledge(&w.alice, "zirconium", &scope, 10)
        .await
        .unwrap();
    assert_eq!(fenced.len(), 1);
    assert_eq!(fenced[0].section_heading.as_deref(), Some("Setup"));
    assert!(fenced[0].section_text.contains("zirconium"));
    assert!(!fenced[0].section_truncated);

    // Match after fence still belongs to Setup.
    let after_fence = w
        .svc
        .search_knowledge(&w.alice, "cobalt", &scope, 10)
        .await
        .unwrap();
    assert_eq!(after_fence.len(), 1);
    assert_eq!(after_fence[0].section_heading.as_deref(), Some("Setup"));

    // Match in later real heading names that heading.
    let rollback = w
        .svc
        .search_knowledge(&w.alice, "snapshot", &scope, 10)
        .await
        .unwrap();
    assert_eq!(rollback.len(), 1);
    assert_eq!(rollback[0].section_heading.as_deref(), Some("Rollback"));
    assert_eq!(
        rollback[0].section_text,
        "Restore the previous snapshot safely."
    );
    assert!(!rollback[0].section_truncated);

    // Section longer than 1,500 chars is capped and flagged as truncated, and a
    // section longer than 4,000 chars splits at paragraph boundaries.
    let p1 = format!("First paragraph alpha_chunk. {}", "a ".repeat(1_100));
    let p2 = format!("Second paragraph beta_chunk. {}", "b ".repeat(1_100));
    let long_md = format!("## Giant Section\n{p1}\n\n{p2}");
    w.svc
        .write_doc(
            &w.alice,
            &scope,
            "guides/long",
            "Long Guide",
            &long_md,
            "",
            None,
        )
        .await
        .unwrap();
    let long_hits = w
        .svc
        .search_knowledge(&w.alice, "beta_chunk", &scope, 10)
        .await
        .unwrap();
    assert_eq!(long_hits.len(), 1);
    assert_eq!(
        long_hits[0].section_heading.as_deref(),
        Some("Giant Section")
    );
    assert!(
        long_hits[0]
            .section_text
            .starts_with("Second paragraph beta_chunk.")
    );
    assert!(long_hits[0].section_truncated);
    assert!(
        long_hits[0].section_text.chars().count() <= 1_501,
        "len={}",
        long_hits[0].section_text.chars().count()
    );
}

#[tokio::test]
async fn search_knowledge_deduplicates_per_doc_and_limit_counts_docs() {
    let w = world().await;
    let scope = DocScope {
        project: Some("WEB".into()),
        customer: None,
    };
    let multi = "\
## Intro
Brief mention of caching.

## Caching Strategy
Deep discussion of caching eviction and caching warmup for hot shards.

## Notes
Another note about caching.

## Appendix
Final remark on caching.
";
    w.svc
        .write_doc(
            &w.alice,
            &scope,
            "arch/cache-one",
            "Cache One",
            multi,
            "",
            None,
        )
        .await
        .unwrap();
    w.svc
        .write_doc(
            &w.alice,
            &scope,
            "arch/cache-two",
            "Cache Two",
            "## Overview\nSecondary caching guide.\n\n## More\nMore caching notes.",
            "",
            None,
        )
        .await
        .unwrap();
    w.svc
        .write_doc(
            &w.alice,
            &scope,
            "arch/cache-three",
            "Cache Three",
            "## Summary\nThird caching reference.",
            "",
            None,
        )
        .await
        .unwrap();

    // One doc with 4 matching sections yields 1 hit, and limit=2 returns 2 distinct docs.
    let top2 = w
        .svc
        .search_knowledge(&w.alice, "caching", &scope, 2)
        .await
        .unwrap();
    assert_eq!(top2.len(), 2, "{top2:?}");
    assert_ne!(top2[0].path, top2[1].path);

    let all = w
        .svc
        .search_knowledge(&w.alice, "caching", &scope, 10)
        .await
        .unwrap();
    assert_eq!(all.len(), 3, "{all:?}");
    let one = all.iter().find(|h| h.path == "arch/cache-one").unwrap();
    assert_eq!(one.section_heading.as_deref(), Some("Caching Strategy"));
}

#[tokio::test]
async fn search_knowledge_drops_old_version_text_after_write_doc() {
    let w = world().await;
    let scope = DocScope {
        project: Some("WEB".into()),
        customer: None,
    };
    w.svc
        .write_doc(
            &w.alice,
            &scope,
            "runbooks/upgrade",
            "Upgrade",
            "## Old Steps\nRun legacy_amber_script before restart.",
            "v1",
            Some(0),
        )
        .await
        .unwrap();
    assert_eq!(
        w.svc
            .search_knowledge(&w.alice, "legacy_amber_script", &scope, 10)
            .await
            .unwrap()
            .len(),
        1
    );

    w.svc
        .write_doc(
            &w.alice,
            &scope,
            "runbooks/upgrade",
            "Upgrade",
            "## New Steps\nRun modern_cobalt_tool before restart.",
            "v2",
            Some(1),
        )
        .await
        .unwrap();
    assert!(
        w.svc
            .search_knowledge(&w.alice, "legacy_amber_script", &scope, 10)
            .await
            .unwrap()
            .is_empty()
    );
    let hits = w
        .svc
        .search_knowledge(&w.alice, "modern_cobalt_tool", &scope, 10)
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].section_heading.as_deref(), Some("New Steps"));
}

#[tokio::test]
async fn search_knowledge_accepts_fts5_syntax_without_error() {
    let w = world().await;
    let scope = DocScope {
        project: Some("WEB".into()),
        customer: None,
    };
    w.svc
        .write_doc(
            &w.alice,
            &scope,
            "notes/syntax",
            "Syntax",
            "## Examples\nSample text with near and or words for testing.",
            "",
            None,
        )
        .await
        .unwrap();

    for q in [
        "\"unclosed quote",
        "\"hello\" \"world\"",
        "*",
        "sample*",
        "NEAR(",
        "NEAR(sample text, 2)",
        "OR",
        "AND OR NOT",
        "-",
        "- sample",
        "sample - text",
        "\"\" * NEAR( OR -",
    ] {
        let res = w.svc.search_knowledge(&w.alice, q, &scope, 10).await;
        assert!(res.is_ok(), "query {q:?} errored: {res:?}");
    }
}

#[tokio::test]
async fn search_knowledge_short_terms_match_exactly() {
    let w = world().await;
    let scope = DocScope {
        project: Some("WEB".into()),
        customer: None,
    };
    w.svc
        .write_doc(
            &w.alice,
            &scope,
            "notes/io",
            "IO Notes",
            "## Polling\nCheck io latency when buffers drain.",
            "",
            None,
        )
        .await
        .unwrap();
    w.svc
        .write_doc(
            &w.alice,
            &scope,
            "notes/iops",
            "Storage Metrics",
            "## Counters\nTrack iops and ioctl counts.",
            "",
            None,
        )
        .await
        .unwrap();

    // 2-character term "io" matches exact token only, not "iops"/"ioctl".
    let hits = w
        .svc
        .search_knowledge(&w.alice, "io", &scope, 10)
        .await
        .unwrap();
    assert_eq!(hits.len(), 1, "{hits:?}");
    assert_eq!(hits[0].path, "notes/io");

    // 3-character term "lat" still matches prefix "latency".
    let prefix_hits = w
        .svc
        .search_knowledge(&w.alice, "lat", &scope, 10)
        .await
        .unwrap();
    assert_eq!(prefix_hits.len(), 1, "{prefix_hits:?}");
    assert_eq!(prefix_hits[0].path, "notes/io");
}

#[tokio::test]
async fn search_knowledge_never_returns_other_customers_section_text() {
    let w = world().await;
    w.svc
        .write_doc(
            &w.alice,
            &DocScope {
                project: Some("WEB".into()),
                customer: None,
            },
            "secrets/keys",
            "Acme Secrets",
            "## Private Vault\nacme_private_marker shared_dispatch_topic",
            "",
            None,
        )
        .await
        .unwrap();
    w.svc
        .write_doc(
            &w.carol,
            &DocScope {
                project: Some("OPS".into()),
                customer: None,
            },
            "ops/notes",
            "Globex Ops",
            "## Public Ops\nglobex_ops_marker shared_dispatch_topic",
            "",
            None,
        )
        .await
        .unwrap();

    // Carol (globex only) searches with a query that matches both docs.
    let hits = w
        .svc
        .search_knowledge(
            &w.carol,
            "acme_private_marker shared_dispatch_topic",
            &DocScope::default(),
            10,
        )
        .await
        .unwrap();
    assert_eq!(hits.len(), 1, "{hits:?}");
    assert_eq!(hits[0].customer, "globex");
    assert!(!hits[0].section_text.contains("acme_private_marker"));
    assert!(!hits[0].snippet.contains("acme_private_marker"));
    assert_ne!(hits[0].section_heading.as_deref(), Some("Private Vault"));

    // Explicit scope on acme is refused even for a punctuation-only query.
    assert!(matches!(
        w.svc
            .search_knowledge(
                &w.carol,
                "-",
                &DocScope {
                    customer: Some("acme".into()),
                    project: None,
                },
                10,
            )
            .await,
        Err(Error::NotFound(_))
    ));
}

#[tokio::test]
async fn upgrade_from_migration_0019_indexes_existing_docs_once() {
    use std::borrow::Cow;

    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}?mode=rwc", dir.path().join("db").display());
    {
        let pool = sqlx::SqlitePool::connect(&url).await.unwrap();
        let mut m = sqlx::migrate!("./migrations");
        let before: Vec<_> = m
            .migrations
            .iter()
            .filter(|x| x.version < 20)
            .cloned()
            .collect();
        assert_eq!(before.len(), 19);
        m.migrations = Cow::Owned(before);
        m.run(&pool).await.unwrap();

        sqlx::query(
            "INSERT INTO users (id, handle, display_name, is_admin, created_at) \
             VALUES ('u1', 'alice', 'Alice', 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO actors (id, user_id, kind, name, created_at) \
             VALUES ('a1', 'u1', 'human', 'alice', 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO customers (id, slug, name, created_at) VALUES ('c1', 'acme', 'Acme', 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO customer_members (customer_id, user_id) VALUES ('c1', 'u1')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO projects (id, customer_id, key, name, created_at, updated_at) \
             VALUES ('p1', 'c1', 'WEB', 'Website', 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();

        // Doc 1 with two versions: only v2 (current_version) should be indexed.
        sqlx::query(
            "INSERT INTO docs (id, customer_id, project_id, path, title, current_version, created_at, updated_at) \
             VALUES ('d1', 'c1', 'p1', 'arch/net', 'Network Guide', 2, 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO doc_versions (doc_id, version, title, body, message, actor_id, created_at) \
             VALUES ('d1', 1, 'Network Guide', '## Old\nobsolete_v1_token', 'v1', 'a1', 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO doc_versions (doc_id, version, title, body, message, actor_id, created_at) \
             VALUES ('d1', 2, 'Network Guide', 'Intro preamble.\n\n## Throughput\ncurrent_v2_token details', 'v2', 'a1', 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO docs_fts (doc_id, title, body) VALUES ('d1', 'Network Guide', 'current_v2_token')",
        )
        .execute(&pool)
        .await
        .unwrap();

        // Doc 2 with empty body, searchable by title.
        sqlx::query(
            "INSERT INTO docs (id, customer_id, project_id, path, title, current_version, created_at, updated_at) \
             VALUES ('d2', 'c1', 'p1', 'empty', 'Placeholder Title', 1, 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO doc_versions (doc_id, version, title, body, message, actor_id, created_at) \
             VALUES ('d2', 1, 'Placeholder Title', '', 'v1', 'a1', 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;
    }

    // First start after upgrade migrates and backfills existing docs.
    let rows_after_first: i64 = {
        let svc = Service::open(&url).await.unwrap();
        let alice = svc.actor_by_id("a1").await.unwrap();

        // Old docs_fts table was dropped.
        let old_exists: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE name = 'docs_fts'")
                .fetch_one(svc.pool())
                .await
                .unwrap();
        assert_eq!(old_exists, 0);

        // Current version found with section heading; old version not found.
        let hits = svc
            .search_knowledge(&alice, "current_v2_token", &DocScope::default(), 10)
            .await
            .unwrap();
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0].path, "arch/net");
        assert_eq!(hits[0].section_heading.as_deref(), Some("Throughput"));
        assert_eq!(hits[0].section_text, "current_v2_token details");

        assert!(
            svc.search_knowledge(&alice, "obsolete_v1_token", &DocScope::default(), 10)
                .await
                .unwrap()
                .is_empty()
        );

        let title_hits = svc
            .search_knowledge(&alice, "Placeholder", &DocScope::default(), 10)
            .await
            .unwrap();
        assert_eq!(title_hits.len(), 1, "{title_hits:?}");
        assert_eq!(title_hits[0].path, "empty");

        // Doc 1 has 2 sections (preamble + Throughput) and Doc 2 has 1 section -> 3 rows.
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM doc_sections_fts")
            .fetch_one(svc.pool())
            .await
            .unwrap();
        assert_eq!(count, 3);
        count
    };

    // Second start does nothing and does not duplicate rows.
    let svc2 = Service::open(&url).await.unwrap();
    let rows_after_second: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM doc_sections_fts")
        .fetch_one(svc2.pool())
        .await
        .unwrap();
    assert_eq!(rows_after_second, rows_after_first);
    let alice = svc2.actor_by_id("a1").await.unwrap();
    let hits = svc2
        .search_knowledge(&alice, "current_v2_token", &DocScope::default(), 10)
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].section_heading.as_deref(), Some("Throughput"));
}

#[tokio::test]
async fn search_knowledge_respects_project_customer_and_unscoped_filters() {
    let w = world().await;
    // Give alice access to both customers so visibility does not hide anything;
    // add a second project under acme.
    w.svc.add_member("globex", "alice").await.unwrap();
    w.svc
        .create_project(&w.alice, "acme", "API", "API Service", "", None)
        .await
        .unwrap();

    let web_scope = DocScope {
        project: Some("WEB".into()),
        customer: None,
    };
    let api_scope = DocScope {
        project: Some("API".into()),
        customer: None,
    };
    let acme_scope = DocScope {
        project: None,
        customer: Some("acme".into()),
    };
    let globex_scope = DocScope {
        project: None,
        customer: Some("globex".into()),
    };
    let ops_scope = DocScope {
        project: Some("OPS".into()),
        customer: None,
    };

    for (scope, path, title) in [
        (&web_scope, "notes/web", "Web Notes"),
        (&api_scope, "notes/api", "Api Notes"),
        (&acme_scope, "notes/acme-root", "Acme Root Notes"),
        (&ops_scope, "notes/ops", "Ops Notes"),
    ] {
        w.svc
            .write_doc(
                &w.alice,
                scope,
                path,
                title,
                "## Scope\nShared scope_marker_zeta details.",
                "",
                None,
            )
            .await
            .unwrap();
    }

    let key_set = |hits: Vec<autobahn_server::model::DocHit>| {
        let mut keys: Vec<(String, Option<String>, String)> = hits
            .into_iter()
            .map(|h| (h.customer, h.project, h.path))
            .collect();
        keys.sort();
        keys
    };

    // Project scope returns only that project's doc.
    let web_hits = w
        .svc
        .search_knowledge(&w.alice, "scope_marker_zeta", &web_scope, 10)
        .await
        .unwrap();
    assert_eq!(
        key_set(web_hits),
        vec![("acme".into(), Some("WEB".into()), "notes/web".into())]
    );

    let api_hits = w
        .svc
        .search_knowledge(&w.alice, "scope_marker_zeta", &api_scope, 10)
        .await
        .unwrap();
    assert_eq!(
        key_set(api_hits),
        vec![("acme".into(), Some("API".into()), "notes/api".into())]
    );

    // Customer scope returns that customer's own docs and all its projects' docs,
    // excluding other customers.
    let acme_hits = w
        .svc
        .search_knowledge(&w.alice, "scope_marker_zeta", &acme_scope, 10)
        .await
        .unwrap();
    assert_eq!(
        key_set(acme_hits),
        vec![
            ("acme".into(), None, "notes/acme-root".into()),
            ("acme".into(), Some("API".into()), "notes/api".into()),
            ("acme".into(), Some("WEB".into()), "notes/web".into()),
        ]
    );

    let globex_hits = w
        .svc
        .search_knowledge(&w.alice, "scope_marker_zeta", &globex_scope, 10)
        .await
        .unwrap();
    assert_eq!(
        key_set(globex_hits),
        vec![("globex".into(), Some("OPS".into()), "notes/ops".into())]
    );

    // No scope returns every visible matching doc across all customers.
    let all_hits = w
        .svc
        .search_knowledge(&w.alice, "scope_marker_zeta", &DocScope::default(), 10)
        .await
        .unwrap();
    assert_eq!(
        key_set(all_hits),
        vec![
            ("acme".into(), None, "notes/acme-root".into()),
            ("acme".into(), Some("API".into()), "notes/api".into()),
            ("acme".into(), Some("WEB".into()), "notes/web".into()),
            ("globex".into(), Some("OPS".into()), "notes/ops".into()),
        ]
    );
}

#[tokio::test]
async fn search_knowledge_weights_section_heading_above_body() {
    let w = world().await;
    let scope = DocScope {
        project: Some("WEB".into()),
        customer: None,
    };
    // Equal total token count, identical title, identical heading and body
    // lengths. `notes/a-body` sorts before `notes/z-heading` on a tie, so a
    // heading weight strictly greater than body weight is required for
    // `notes/z-heading` to rank first.
    w.svc
        .write_doc(
            &w.alice,
            &scope,
            "notes/a-body",
            "Shared Guide",
            "## General Notes\nDetails about quasar routing behavior.",
            "",
            None,
        )
        .await
        .unwrap();
    w.svc
        .write_doc(
            &w.alice,
            &scope,
            "notes/z-heading",
            "Shared Guide",
            "## Quasar Notes\nDetails about packet routing behavior.",
            "",
            None,
        )
        .await
        .unwrap();

    let hits = w
        .svc
        .search_knowledge(&w.alice, "quasar", &scope, 10)
        .await
        .unwrap();
    assert_eq!(hits.len(), 2, "{hits:?}");
    assert_eq!(hits[0].path, "notes/z-heading", "{hits:?}");
    assert_eq!(hits[0].section_heading.as_deref(), Some("Quasar Notes"));
}

#[tokio::test]
async fn search_knowledge_limit_keeps_the_best_docs() {
    let w = world().await;
    let scope = DocScope {
        project: Some("WEB".into()),
        customer: None,
    };
    // The best match is written last and its path sorts last, so neither
    // insertion order nor path order selects it.
    let docs = [
        (
            "notes/a",
            "Routing with one mention of quasar among other words.",
        ),
        (
            "notes/b",
            "Storage with one mention of quasar among other words.",
        ),
        (
            "notes/c",
            "Logging with one mention of quasar among other words.",
        ),
        ("notes/z", "quasar quasar quasar"),
    ];
    for (path, body) in docs {
        w.svc
            .write_doc(&w.alice, &scope, path, "Shared Guide", body, "", None)
            .await
            .unwrap();
    }
    let hits = w
        .svc
        .search_knowledge(&w.alice, "quasar", &scope, 1)
        .await
        .unwrap();
    assert_eq!(hits.len(), 1, "{hits:?}");
    assert_eq!(hits[0].path, "notes/z", "{hits:?}");
}

#[tokio::test]
async fn search_knowledge_caps_query_terms_and_section_heading() {
    let w = world().await;
    let scope = DocScope {
        project: Some("WEB".into()),
        customer: None,
    };
    w.svc
        .write_doc(
            &w.alice,
            &scope,
            "notes/term-64",
            "Term 64",
            "## Kept\nContains qterm063 inside the 64-term cap.",
            "",
            None,
        )
        .await
        .unwrap();
    w.svc
        .write_doc(
            &w.alice,
            &scope,
            "notes/term-65",
            "Term 65",
            "## Dropped\nContains qterm064 past the 64-term cap.",
            "",
            None,
        )
        .await
        .unwrap();

    let query: String = (0..80)
        .map(|i| format!("the qterm{i:03}"))
        .collect::<Vec<_>>()
        .join(" ");
    let hits = w
        .svc
        .search_knowledge(&w.alice, &query, &scope, 10)
        .await
        .unwrap();
    assert_eq!(hits.len(), 1, "{hits:?}");
    assert_eq!(hits[0].path, "notes/term-64");

    // A 100,000-character heading line is capped in DocHit.
    let huge_heading = format!("HugeHeading {}", "x".repeat(100_000));
    w.svc
        .write_doc(
            &w.alice,
            &scope,
            "notes/huge-heading",
            "Huge Heading",
            &format!("## {huge_heading}\nBody mentions giant_heading_marker."),
            "",
            None,
        )
        .await
        .unwrap();
    let heading_hits = w
        .svc
        .search_knowledge(&w.alice, "giant_heading_marker", &scope, 10)
        .await
        .unwrap();
    assert_eq!(heading_hits.len(), 1);
    let returned_heading = heading_hits[0].section_heading.as_deref().unwrap();
    assert!(returned_heading.starts_with("HugeHeading "));
    assert!(returned_heading.ends_with('…'));
    assert_eq!(returned_heading.chars().count(), 201);
}

#[tokio::test]
async fn two_processes_opening_unfilled_db_backfill_once() {
    use std::process::Command;

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("concurrent.db");
    let url = format!("sqlite://{}?mode=rwc", db.display());

    // Populate a database with 300 docs (600 sections) and then clear
    // `doc_sections_fts` so two fresh processes both see an unfilled table
    // when they run `Service::open`.
    const DOC_COUNT: usize = 300;
    {
        let svc = Service::open(&url).await.unwrap();
        let alice = svc.create_user("alice", "Alice", false).await.unwrap();
        svc.create_customer(None, "acme", "Acme").await.unwrap();
        svc.add_member("acme", "alice").await.unwrap();
        svc.create_project(&alice, "acme", "WEB", "Website", "", None)
            .await
            .unwrap();
        let mut tx = svc.pool().begin().await.unwrap();
        let customer_id: String =
            sqlx::query_scalar("SELECT id FROM customers WHERE slug = 'acme'")
                .fetch_one(&mut *tx)
                .await
                .unwrap();
        let project_id: String = sqlx::query_scalar("SELECT id FROM projects WHERE key = 'WEB'")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        for i in 0..DOC_COUNT {
            let doc_id = format!("d-{i:04}");
            let path = format!("notes/doc-{i:04}");
            let title = format!("Doc {i}");
            let body = format!(
                "Preamble for doc {i}.\n\n## Details\nSection text for concurrent_backfill_{i}."
            );
            sqlx::query(
                "INSERT INTO docs (id, customer_id, project_id, path, title, current_version, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, 1, 0, 0)",
            )
            .bind(&doc_id)
            .bind(&customer_id)
            .bind(&project_id)
            .bind(&path)
            .bind(&title)
            .execute(&mut *tx)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO doc_versions (doc_id, version, title, body, message, actor_id, created_at) \
                 VALUES (?, 1, ?, ?, '', ?, 0)",
            )
            .bind(&doc_id)
            .bind(&title)
            .bind(&body)
            .bind(&alice.id)
            .execute(&mut *tx)
            .await
            .unwrap();
        }
        sqlx::query("DELETE FROM doc_sections_fts")
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        svc.pool().close().await;
    }

    let bin = env!("CARGO_BIN_EXE_autobahn-server");
    let p1 = Command::new(bin)
        .arg("--db")
        .arg(&db)
        .arg("token-list")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let p2 = Command::new(bin)
        .arg("--db")
        .arg(&db)
        .arg("token-list")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();

    let o1 = p1.wait_with_output().unwrap();
    let o2 = p2.wait_with_output().unwrap();
    assert!(
        o1.status.success(),
        "p1 failed: {}",
        String::from_utf8_lossy(&o1.stderr)
    );
    assert!(
        o2.status.success(),
        "p2 failed: {}",
        String::from_utf8_lossy(&o2.stderr)
    );

    let svc = Service::open(&url).await.unwrap();
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM doc_sections_fts")
        .fetch_one(svc.pool())
        .await
        .unwrap();
    assert_eq!(count, (DOC_COUNT * 2) as i64);

    let actor_id: String = sqlx::query_scalar("SELECT id FROM actors LIMIT 1")
        .fetch_one(svc.pool())
        .await
        .unwrap();
    let alice = svc.actor_by_id(&actor_id).await.unwrap();
    let hits = svc
        .search_knowledge(&alice, "concurrent_backfill_299", &DocScope::default(), 10)
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].path, "notes/doc-0299");
}

#[tokio::test]
#[ignore = "a measurement; 400 docs and 6,000 sections"]
async fn search_knowledge_bench_common_words() {
    use std::time::Instant;

    let dir = tempfile::tempdir().unwrap();
    let url = format!(
        "sqlite://{}?mode=rwc",
        dir.path().join("bench.db").display()
    );
    let svc = Service::open(&url).await.unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.create_project(&alice, "acme", "WEB", "Website", "", None)
        .await
        .unwrap();
    let scope = DocScope {
        project: Some("WEB".into()),
        customer: None,
    };

    // 400 docs x 15 sections = 6,000 sections, each ~2,400 chars with two
    // common query words ("throughput" and "latency") in every section.
    let filler = "The service processes queued packets across worker threads while tracking throughput and latency counters on each node. ";
    // filler is 120 bytes; 20 repetitions = 2,400 chars per section.
    let sec_body = filler.repeat(20);
    assert_eq!(sec_body.chars().count(), 2_400);

    let mut full_body = String::new();
    for s in 0..15 {
        full_body.push_str(&format!("## Section {s}\n{sec_body}\n\n"));
    }

    let build_start = Instant::now();
    for d in 0..400 {
        svc.write_doc(
            &alice,
            &scope,
            &format!("bench/doc-{d:03}"),
            &format!("Bench Doc {d}"),
            &full_body,
            "",
            None,
        )
        .await
        .unwrap();
    }
    let section_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM doc_sections_fts")
        .fetch_one(svc.pool())
        .await
        .unwrap();
    assert_eq!(section_count, 6_000);
    eprintln!(
        "built corpus: 400 docs, {section_count} sections in {:.3} s",
        build_start.elapsed().as_secs_f64()
    );

    // Warmup
    let hits = svc
        .search_knowledge(&alice, "throughput latency", &DocScope::default(), 10)
        .await
        .unwrap();
    assert_eq!(hits.len(), 10);

    let mut times = Vec::new();
    for i in 0..5 {
        let t0 = Instant::now();
        let hits = svc
            .search_knowledge(&alice, "throughput latency", &DocScope::default(), 10)
            .await
            .unwrap();
        let dt = t0.elapsed();
        assert_eq!(hits.len(), 10);
        eprintln!("run {i}: {:.4} s", dt.as_secs_f64());
        times.push(dt.as_secs_f64());
    }
    times.sort_by(|a, b| a.total_cmp(b));
    eprintln!(
        "median: {:.4} s (min {:.4} s, max {:.4} s)",
        times[2], times[0], times[4]
    );
}
