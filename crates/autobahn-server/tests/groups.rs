//! Attempt groups, stage 1 (docs/design.md, "Attempt groups"): the
//! server's group and slot records, the claim and release rules, group
//! handoffs, and the refusals while a group is open.

use autobahn_server::clock::Clock;
use autobahn_server::error::Error;
use autobahn_server::model::{
    Actor, AgentInfo, AttemptOutcome, CodeRef, Group, GroupState, JobOutcome, NewAttempt,
    NewHandoff, NewReview, SiblingRef, SlotState, TaskState, Verdict,
};
use autobahn_server::service::{
    CatchUpQuery, ClaimOptions, GroupClaim, NewGroup, NewSelection, NewTask, Service, TaskPatch,
};

const START: i64 = 1_800_000_000_000;
const MINUTE: i64 = 60_000;
const BASE: &str = "93d4dfc0123456789abcdef0123456789abcdef0";
const REPO: &str = "https://example.com/acme/web.git";

struct World {
    svc: Service,
    clock: Clock,
    /// A person: member of acme.
    alice: Actor,
    /// The lead: alice's agent, which creates and abandons groups.
    lead: Actor,
    /// Worker actors.
    pi: Actor,
    claude: Actor,
}

async fn world() -> World {
    world_at("sqlite::memory:").await
}

async fn world_at(url: &str) -> World {
    let clock = Clock::manual(START);
    let svc = Service::open_with_clock(url, clock.clone()).await.unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    let (lead, _) = svc
        .create_token("alice", Some("claude-code"), "laptop")
        .await
        .unwrap();
    let (pi, _) = svc
        .create_token("alice", Some("pi-local"), "worker")
        .await
        .unwrap();
    let (claude, _) = svc
        .create_token("alice", Some("claude-worker"), "worker")
        .await
        .unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.create_project(&alice, "acme", "web", "Website", "", None)
        .await
        .unwrap();
    World {
        svc,
        clock,
        alice,
        lead,
        pi,
        claude,
    }
}

async fn task(w: &World) -> String {
    w.svc
        .create_task(
            &w.alice,
            NewTask {
                project: "WEB".into(),
                title: "Fix the footer".into(),
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .reference
}

fn job(n: u32) -> String {
    format!("19a2b3c4-100-{n}-0a1b2c3d")
}

fn gid(n: u32) -> String {
    format!("g19a2b3c4-100-{n}-0a1b2c3d")
}

fn agent(job: &str) -> AgentInfo {
    AgentInfo {
        agent: "pi".into(),
        model: Some("qwen".into()),
        session_id: Some(job.into()),
        machine: None,
    }
}

fn new_group(reference: &str, id: &str, workers: &[&str]) -> NewGroup {
    NewGroup {
        task: reference.into(),
        group: id.into(),
        repo: REPO.into(),
        base_commit: BASE.into(),
        handoff_id: None,
        prompt_sha256: "a".repeat(64),
        task_text_sha256: "b".repeat(64),
        workers: workers.iter().map(|w| w.to_string()).collect(),
    }
}

async fn create(w: &World, reference: &str, id: &str, workers: &[&str]) -> Group {
    w.svc
        .create_group(&w.lead, &new_group(reference, id, workers))
        .await
        .unwrap()
}

async fn claim(
    w: &World,
    actor: &Actor,
    reference: &str,
    group: &str,
    slot: i64,
    job: &str,
) -> Result<(), Error> {
    w.svc
        .claim_task_in(
            actor,
            reference,
            None,
            Some(&agent(job)),
            Some(&GroupClaim {
                group: group.into(),
                slot,
            }),
        )
        .await
        .map(|_| ())
}

fn handoff(job: &str, body: &str) -> NewHandoff {
    NewHandoff {
        body: body.into(),
        code: Some(CodeRef {
            repo: REPO.into(),
            branch: Some(format!("task/web-1-{job}")),
            commit: "abcdef1".into(),
        }),
        agent: Some(agent(job)),
    }
}

/// A release by the holder as a group job makes it: `job` set, with or
/// without a handoff and a job outcome.
async fn release(
    w: &World,
    actor: &Actor,
    reference: &str,
    job: &str,
    outcome: Option<JobOutcome>,
    with_handoff: bool,
) -> Result<(), Error> {
    let h = with_handoff.then(|| handoff(job, "## Done\nwork"));
    w.svc
        .release_task_job(
            actor,
            reference,
            Some(TaskState::Review),
            None,
            h.as_ref(),
            false,
            Some(job),
            outcome,
        )
        .await
        .map(|_| ())
}

async fn group_of(w: &World, reference: &str) -> Group {
    w.svc
        .get_task(&w.alice, reference)
        .await
        .unwrap()
        .group
        .expect("the task has a group")
}

async fn states(w: &World, reference: &str) -> (GroupState, Vec<SlotState>) {
    let g = group_of(w, reference).await;
    (g.state, g.slots.iter().map(|s| s.state).collect())
}

async fn events(w: &World, reference: &str, kind: &str) -> usize {
    w.svc
        .get_task(&w.alice, reference)
        .await
        .unwrap()
        .history
        .iter()
        .filter(|e| e.kind == kind)
        .count()
}

async fn sweep_after_expiry(w: &World) {
    w.clock.advance(31 * MINUTE);
    w.svc.sweep_expired_leases().await.unwrap();
}

fn conflict(r: Result<impl std::fmt::Debug, Error>, needle: &str) {
    match r {
        Err(Error::Conflict(m)) => assert!(m.contains(needle), "{m:?} lacks {needle:?}"),
        other => panic!("expected a conflict containing {needle:?}, got {other:?}"),
    }
}

fn attempt(reference: &str, job: Option<&str>, outcome: AttemptOutcome) -> NewAttempt {
    NewAttempt {
        task: reference.into(),
        agent: agent(job.unwrap_or("x")),
        worker: Some("pi-local".into()),
        outcome,
        error: None,
        base_commit: BASE.into(),
        code: None,
        handoff_id: None,
        duration_ms: Some(1000),
        prompt: "prompt".into(),
        prompt_sources: vec![],
        prompt_template: None,
        prompt_template_version: None,
        trajectory: None,
        trajectory_format: None,
        diff: None,
        usage: None,
        job_id: job.map(String::from),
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

// ---- create_group ---------------------------------------------------------

#[tokio::test]
async fn create_group_makes_planned_slots_and_is_idempotent() {
    let w = world().await;
    let t = task(&w).await;
    let g = create(&w, &t, &gid(1), &["claude", "pi-local"]).await;
    assert_eq!(g.state, GroupState::Open);
    assert_eq!(g.task, t);
    assert_eq!(
        g.slots
            .iter()
            .map(|s| (s.slot, s.worker.as_str(), s.state))
            .collect::<Vec<_>>(),
        [
            (0, "claude", SlotState::Planned),
            (1, "pi-local", SlotState::Planned)
        ]
    );
    assert_eq!(events(&w, &t, "group_created").await, 1);

    // A repeat with the same arguments returns the group and records nothing,
    // even while slot 0's job holds the lease.
    claim(&w, &w.claude, &t, &gid(1), 0, &job(1)).await.unwrap();
    let again = create(&w, &t, &gid(1), &["claude", "pi-local"]).await;
    assert_eq!(again.id, g.id);
    assert_eq!(events(&w, &t, "group_created").await, 1);

    // A repeat with other arguments is refused.
    conflict(
        w.svc
            .create_group(&w.lead, &new_group(&t, &gid(1), &["pi-local"]))
            .await,
        "exists with other arguments",
    );
}

#[tokio::test]
async fn create_group_refusals() {
    let w = world().await;

    // A malformed group id.
    let t = task(&w).await;
    match w
        .svc
        .create_group(&w.lead, &new_group(&t, &job(1), &["pi"]))
        .await
    {
        Err(Error::Invalid(_)) => {}
        other => panic!("a job id is not a group id: {other:?}"),
    }

    // A task with a lease, live or lapsed and not yet swept.
    w.svc.claim_task(&w.pi, &t, None, None).await.unwrap();
    conflict(
        w.svc
            .create_group(&w.lead, &new_group(&t, &gid(1), &["pi"]))
            .await,
        "has a lease",
    );
    w.clock.advance(31 * MINUTE);
    conflict(
        w.svc
            .create_group(&w.lead, &new_group(&t, &gid(1), &["pi"]))
            .await,
        "has a lease",
    );
    w.svc.sweep_expired_leases().await.unwrap();
    create(&w, &t, &gid(1), &["pi"]).await;

    // Another open group on the task.
    conflict(
        w.svc
            .create_group(&w.lead, &new_group(&t, &gid(2), &["pi"]))
            .await,
        "already has attempt group",
    );

    // Done and canceled tasks.
    for state in [TaskState::Done, TaskState::Canceled] {
        let t = task(&w).await;
        w.svc
            .update_task(
                &w.alice,
                &t,
                TaskPatch {
                    state: Some(state),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        conflict(
            w.svc
                .create_group(&w.lead, &new_group(&t, &gid(3), &["pi"]))
                .await,
            state.as_str(),
        );
    }

    // An experiment task.
    let t = task(&w).await;
    w.svc
        .update_task(
            &w.alice,
            &t,
            TaskPatch {
                labels: Some(vec!["experiment".into()]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    match w
        .svc
        .create_group(&w.lead, &new_group(&t, &gid(4), &["pi"]))
        .await
    {
        Err(Error::Invalid(m)) => assert!(m.contains("experiment"), "{m}"),
        other => panic!("an experiment task takes no group: {other:?}"),
    }

    // A proposed task.
    let (held, _) = w
        .svc
        .create_token_with_intake("alice", Some("triage"), "held", true)
        .await
        .unwrap();
    let t = w
        .svc
        .create_task(
            &held,
            NewTask {
                project: "WEB".into(),
                title: "proposed".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .reference;
    conflict(
        w.svc
            .create_group(&w.lead, &new_group(&t, &gid(5), &["pi"]))
            .await,
        "proposed",
    );
    // A held actor cannot create one.
    let t = task(&w).await;
    match w
        .svc
        .create_group(&held, &new_group(&t, &gid(6), &["pi"]))
        .await
    {
        Err(Error::Forbidden(_)) => {}
        other => panic!("a held actor creates no group: {other:?}"),
    }
}

// ---- claims ----------------------------------------------------------------

#[tokio::test]
async fn a_claim_without_the_group_is_refused_while_it_is_live() {
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, &gid(1), &["pi", "claude"]).await;
    // pickup and a single dispatch claim without a group.
    conflict(
        w.svc
            .claim_task_with_handoff(&w.alice, &t, None, None)
            .await,
        "only its jobs claim the task",
    );
    conflict(
        w.svc
            .claim_task(&w.pi, &t, None, Some(&agent(&job(9))))
            .await,
        "only its jobs claim the task",
    );
    // A group claim needs the job id as session id.
    match w
        .svc
        .claim_task_in(
            &w.pi,
            &t,
            None,
            None,
            Some(&GroupClaim {
                group: gid(1),
                slot: 0,
            }),
        )
        .await
    {
        Err(Error::Invalid(_)) => {}
        other => panic!("a group claim with no session id: {other:?}"),
    }
    // Once abandoned, a claim without the group is accepted again.
    w.svc.abandon_group(&w.lead, &gid(1), "no").await.unwrap();
    w.svc.claim_task(&w.alice, &t, None, None).await.unwrap();
}

#[tokio::test]
async fn a_first_claim_is_refused_while_the_task_has_a_lease() {
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, &gid(1), &["pi", "pi"]).await;
    claim(&w, &w.pi, &t, &gid(1), 0, &job(1)).await.unwrap();
    // Slot 0's job writes its handoff (the slot ends) and still holds the
    // lease. Slot 1's first claim is refused, though no slot is claimed and
    // the caller is the same worker actor as the holder.
    w.svc
        .write_handoff(&w.pi, &t, &handoff(&job(1), "checkpoint"))
        .await
        .unwrap();
    assert_eq!(
        states(&w, &t).await.1,
        [SlotState::Ended, SlotState::Planned]
    );
    conflict(
        claim(&w, &w.pi, &t, &gid(1), 1, &job(2)).await,
        "has a lease",
    );
    // Lapsed and not yet swept: still refused.
    w.clock.advance(31 * MINUTE);
    conflict(
        claim(&w, &w.pi, &t, &gid(1), 1, &job(2)).await,
        "has a lease",
    );
    w.svc.sweep_expired_leases().await.unwrap();
    claim(&w, &w.pi, &t, &gid(1), 1, &job(2)).await.unwrap();
    let g = group_of(&w, &t).await;
    assert_eq!(g.slots[1].state, SlotState::Claimed);
    assert_eq!(g.slots[1].job_id.as_deref(), Some(job(2).as_str()));
    assert!(g.slots[1].claimed_at.is_some());
    // The claim event names the group and the slot.
    let d = w.svc.get_task(&w.alice, &t).await.unwrap();
    let last = d
        .history
        .iter()
        .rev()
        .find(|e| e.kind == "task_claimed")
        .unwrap();
    assert_eq!(last.data["group"], serde_json::json!(gid(1)));
    assert_eq!(last.data["slot"], serde_json::json!(1));
}

#[tokio::test]
async fn a_first_claim_is_refused_while_another_slot_is_claimed() {
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, &gid(1), &["pi", "claude"]).await;
    claim(&w, &w.pi, &t, &gid(1), 0, &job(1)).await.unwrap();
    // The sweep clears the lease and leaves slot 0 claimed.
    sweep_after_expiry(&w).await;
    assert_eq!(
        states(&w, &t).await,
        (
            GroupState::Open,
            vec![SlotState::Claimed, SlotState::Planned]
        )
    );
    conflict(
        claim(&w, &w.claude, &t, &gid(1), 1, &job(2)).await,
        "slot 0 of group",
    );
    // The slot's own job re-claims its lapsed lease.
    claim(&w, &w.pi, &t, &gid(1), 0, &job(1)).await.unwrap();
    let g = group_of(&w, &t).await;
    assert_eq!(g.slots[0].state, SlotState::Claimed);
    // Another job cannot take a claimed slot.
    sweep_after_expiry(&w).await;
    conflict(
        claim(&w, &w.claude, &t, &gid(1), 0, &job(3)).await,
        "is claimed by another job",
    );
}

#[tokio::test]
async fn a_claim_of_the_next_slot_is_refused_between_cancel_and_release() {
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, &gid(1), &["pi", "claude"]).await;
    claim(&w, &w.pi, &t, &gid(1), 0, &job(1)).await.unwrap();
    // cancel_job on the group: abandon_group while the job holds the lease.
    let g = w
        .svc
        .abandon_group(&w.lead, &gid(1), "canceled by lead")
        .await
        .unwrap();
    assert_eq!(g.state, GroupState::Abandoning);
    // No task event while the lease is held.
    assert_eq!(events(&w, &t, "group_abandoned").await, 0);
    // Between the cancel and the release, the next slot is refused.
    conflict(
        claim(&w, &w.claude, &t, &gid(1), 1, &job(2)).await,
        "is abandoning",
    );
    // So is add_group_jobs.
    conflict(
        w.svc
            .add_group_jobs(&w.lead, &gid(1), "r1", &["pi".into()], None)
            .await,
        "abandoning",
    );
    // The job re-claims its own slot while abandoning.
    w.clock.advance(31 * MINUTE);
    claim(&w, &w.pi, &t, &gid(1), 0, &job(1)).await.unwrap();
    // The canceled job releases; the abandon is applied in that transaction.
    release(&w, &w.pi, &t, &job(1), Some(JobOutcome::Canceled), false)
        .await
        .unwrap();
    let g = group_of(&w, &t).await;
    assert_eq!(g.state, GroupState::Abandoned);
    assert_eq!(g.abandon_reason.as_deref(), Some("canceled by lead"));
    // Slot 1 (planned) was dropped; slot 0 is canceled.
    assert_eq!(
        g.slots
            .iter()
            .map(|s| (s.slot, s.state))
            .collect::<Vec<_>>(),
        [(0, SlotState::Canceled)]
    );
    assert_eq!(events(&w, &t, "group_abandoned").await, 1);
    // group_abandoned follows task_released.
    let d = w.svc.get_task(&w.alice, &t).await.unwrap();
    let kinds: Vec<&str> = d.history.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(
        &kinds[kinds.len() - 2..],
        ["task_released", "group_abandoned"]
    );
    conflict(
        claim(&w, &w.claude, &t, &gid(1), 1, &job(2)).await,
        "is abandoned",
    );
}

// ---- slot transitions -------------------------------------------------------

#[tokio::test]
async fn release_moves_the_holders_slot() {
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, &gid(1), &["pi", "pi", "pi", "pi"]).await;

    // job_outcome not_started: back to planned with a start failure.
    claim(&w, &w.pi, &t, &gid(1), 0, &job(1)).await.unwrap();
    release(&w, &w.pi, &t, &job(1), Some(JobOutcome::NotStarted), true)
        .await
        .unwrap();
    let g = group_of(&w, &t).await;
    assert_eq!(g.slots[0].state, SlotState::Planned);
    assert_eq!(g.slots[0].start_failures, 1);
    assert_eq!(g.slots[0].job_id, None);
    assert_eq!(g.slots[0].claimed_at, None);

    // No handoff and no job outcome: taken as not_started.
    claim(&w, &w.pi, &t, &gid(1), 0, &job(2)).await.unwrap();
    release(&w, &w.pi, &t, &job(2), None, false).await.unwrap();
    assert_eq!(group_of(&w, &t).await.slots[0].start_failures, 2);

    // A release with neither job nor handoff session id is refused against
    // the job's lease. Forced, it is attributed to the holder's newest claim.
    claim(&w, &w.pi, &t, &gid(1), 0, &job(3)).await.unwrap();
    conflict(
        w.svc
            .release_task(&w.pi, &t, Some(TaskState::Ready), None, None, false)
            .await,
        "gave no session id",
    );
    w.svc
        .release_task(&w.pi, &t, Some(TaskState::Ready), None, None, true)
        .await
        .unwrap();
    let g = group_of(&w, &t).await;
    assert_eq!(g.slots[0].state, SlotState::Planned);
    assert_eq!(g.slots[0].start_failures, 3);

    // job_outcome canceled.
    claim(&w, &w.pi, &t, &gid(1), 0, &job(4)).await.unwrap();
    release(&w, &w.pi, &t, &job(4), Some(JobOutcome::Canceled), false)
        .await
        .unwrap();
    assert_eq!(group_of(&w, &t).await.slots[0].state, SlotState::Canceled);

    // A handoff from the job ends the slot.
    claim(&w, &w.pi, &t, &gid(1), 1, &job(5)).await.unwrap();
    release(&w, &w.pi, &t, &job(5), None, true).await.unwrap();
    assert_eq!(group_of(&w, &t).await.slots[1].state, SlotState::Ended);

    // A handoff without `job` ends the slot of its session id.
    claim(&w, &w.pi, &t, &gid(1), 2, &job(6)).await.unwrap();
    w.svc
        .release_task(
            &w.pi,
            &t,
            Some(TaskState::Review),
            None,
            Some(&handoff(&job(6), "done")),
            false,
        )
        .await
        .unwrap();
    assert_eq!(group_of(&w, &t).await.slots[2].state, SlotState::Ended);
}

#[tokio::test]
async fn a_release_handoff_without_a_job_id_is_a_group_handoff() {
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, &gid(1), &["pi", "pi"]).await;
    claim(&w, &w.pi, &t, &gid(1), 0, &job(1)).await.unwrap();
    // Neither `job` nor a session id: refused, and with force the job is the
    // one of the holder's newest claim.
    let mut h = handoff(&job(1), "slot 0's work");
    h.agent.as_mut().unwrap().session_id = None;
    conflict(
        w.svc
            .release_task(&w.pi, &t, Some(TaskState::Review), None, Some(&h), false)
            .await,
        "gave no session id",
    );
    w.svc
        .release_task(&w.pi, &t, Some(TaskState::Review), None, Some(&h), true)
        .await
        .unwrap();
    assert_eq!(group_of(&w, &t).await.slots[0].state, SlotState::Ended);
    let (_, latest) = w
        .svc
        .claim_task_with_handoff_in(
            &w.pi,
            &t,
            &ClaimOptions {
                agent: Some(&agent(&job(2))),
                group: Some(&GroupClaim {
                    group: gid(1),
                    slot: 1,
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(latest.is_none(), "{latest:?}");
}

/// A `write_handoff` by the slot's holder whose session id is missing or
/// fills no slot: refused against the job's lease, live or lapsed. On a lease
/// taken before migration 0027, which names no session, it is stored as the
/// job's group handoff, with the slot left as it is.
#[tokio::test]
async fn a_written_handoff_without_a_job_id_is_a_group_handoff() {
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, &gid(1), &["pi", "pi"]).await;
    claim(&w, &w.pi, &t, &gid(1), 0, &job(1)).await.unwrap();
    let with = |session: Option<&str>| {
        let mut h = handoff(&job(1), "slot 0's work");
        h.agent.as_mut().unwrap().session_id = session.map(String::from);
        h
    };
    let mut no_agent = with(None);
    no_agent.agent = None;
    let strays = [with(None), with(Some("a-session")), no_agent];
    for h in &strays {
        conflict(w.svc.write_handoff(&w.pi, &t, h).await, "is held for job");
    }
    sqlx::query("UPDATE tasks SET lease_session_id = NULL")
        .execute(w.svc.pool())
        .await
        .unwrap();
    for h in strays {
        let h = w.svc.write_handoff(&w.pi, &t, &h).await.unwrap();
        assert_eq!(h.group.as_deref(), Some(gid(1).as_str()));
    }
    // A stray checkpoint does not end a running job's slot.
    assert_eq!(group_of(&w, &t).await.slots[0].state, SlotState::Claimed);
    // The lease lapsed: the last claim names the job.
    sweep_after_expiry(&w).await;
    conflict(
        w.svc.write_handoff(&w.pi, &t, &with(None)).await,
        "were not its last holder",
    );
    let (_, latest) = w
        .svc
        .claim_task_with_handoff_in(
            &w.pi,
            &t,
            &ClaimOptions {
                agent: Some(&agent(&job(1))),
                group: Some(&GroupClaim {
                    group: gid(1),
                    slot: 0,
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(latest.is_none(), "{latest:?}");

    // A task with no group: an ordinary handoff.
    let t2 = task(&w).await;
    w.svc.claim_task(&w.pi, &t2, None, None).await.unwrap();
    let h = w.svc.write_handoff(&w.pi, &t2, &with(None)).await.unwrap();
    assert_eq!(h.group, None);
}

/// A forced release whose handoff names a session that fills no slot belongs
/// to the job of the holder's newest claim. Without force it is refused.
#[tokio::test]
async fn a_release_handoff_with_a_foreign_session_is_a_group_handoff() {
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, &gid(1), &["pi", "pi"]).await;
    claim(&w, &w.pi, &t, &gid(1), 0, &job(1)).await.unwrap();
    let mut h = handoff(&job(1), "slot 0's work");
    h.agent.as_mut().unwrap().session_id = Some("a-session".into());
    conflict(
        w.svc
            .release_task(&w.pi, &t, Some(TaskState::Review), None, Some(&h), false)
            .await,
        "from session a-session",
    );
    w.svc
        .release_task(&w.pi, &t, Some(TaskState::Review), None, Some(&h), true)
        .await
        .unwrap();
    assert_eq!(group_of(&w, &t).await.slots[0].state, SlotState::Ended);
    let hs = w.svc.list_handoffs(&w.alice, &t, 10).await.unwrap();
    assert_eq!(hs[0].group.as_deref(), Some(gid(1).as_str()));
}

/// What an attempt says of its group job's start and its siblings is kept
/// for an attempt in a group only, and a malformed part is left out.
#[tokio::test]
async fn an_attempt_keeps_its_sibling_refs_and_default_branch_commit() {
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, &gid(1), &["pi", "pi"]).await;
    claim(&w, &w.pi, &t, &gid(1), 0, &job(1)).await.unwrap();
    let refs = |job: &str, sources: &[&str]| SiblingRef {
        job: job.into(),
        sources: sources.iter().map(|s| s.to_string()).collect(),
    };
    let mut a = attempt(&t, Some(&job(1)), AttemptOutcome::Succeeded);
    a.sibling_refs = Some(vec![
        refs(&job(9), &["server", "input", "x"]),
        refs("not-a-job", &["other"]),
    ]);
    a.default_branch_commit = Some("ABCDEF1".into());
    w.svc.record_attempt(&w.pi, &a).await.unwrap();
    let d = w.svc.get_group(&w.alice, &gid(1)).await.unwrap();
    assert_eq!(
        d.attempts[0].sibling_refs,
        Some(vec![refs(&job(9), &["input", "server"])])
    );
    assert_eq!(
        d.attempts[0].default_branch_commit.as_deref(),
        Some("abcdef1")
    );
}

#[tokio::test]
async fn only_the_holders_release_moves_a_slot() {
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, &gid(1), &["pi", "pi"]).await;
    let claimed = || async { group_of(&w, &t).await.slots[0].state };

    // A forced release by another actor.
    claim(&w, &w.pi, &t, &gid(1), 0, &job(1)).await.unwrap();
    w.svc
        .release_task(&w.alice, &t, None, None, None, true)
        .await
        .unwrap();
    assert_eq!(claimed().await, SlotState::Claimed);

    // A forced release by another actor that names the slot's job.
    claim(&w, &w.pi, &t, &gid(1), 0, &job(1)).await.unwrap();
    w.svc
        .release_task_job(
            &w.alice,
            &t,
            None,
            None,
            None,
            true,
            Some(&job(1)),
            Some(JobOutcome::Canceled),
        )
        .await
        .unwrap();
    assert_eq!(claimed().await, SlotState::Claimed);

    // An update_task state change.
    claim(&w, &w.pi, &t, &gid(1), 0, &job(1)).await.unwrap();
    w.svc
        .update_task(
            &w.alice,
            &t,
            TaskPatch {
                state: Some(TaskState::Blocked),
                force: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(claimed().await, SlotState::Claimed);

    // A lease sweep.
    claim(&w, &w.pi, &t, &gid(1), 0, &job(1)).await.unwrap();
    sweep_after_expiry(&w).await;
    assert_eq!(claimed().await, SlotState::Claimed);

    // The job's handoff after it lost the lease (its side-path handoff, as
    // the last claimant) ends the slot.
    w.svc
        .write_handoff(&w.pi, &t, &handoff(&job(1), "lost the lease"))
        .await
        .unwrap();
    assert_eq!(claimed().await, SlotState::Ended);
}

#[tokio::test]
async fn an_attempt_upload_ends_the_slot_and_carries_the_group() {
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, &gid(1), &["pi", "claude"]).await;
    claim(&w, &w.pi, &t, &gid(1), 0, &job(1)).await.unwrap();
    // The attempt arrives before any handoff or release.
    let a = w
        .svc
        .record_attempt(&w.pi, &attempt(&t, Some(&job(1)), AttemptOutcome::Failed))
        .await
        .unwrap();
    assert_eq!(a.group.as_deref(), Some(gid(1).as_str()));
    assert_eq!(group_of(&w, &t).await.slots[0].state, SlotState::Ended);
    // No task event besides attempt_recorded, so the job's lease check
    // still passes.
    let d = w.svc.get_task(&w.alice, &t).await.unwrap();
    assert_eq!(d.history.last().unwrap().kind, "attempt_recorded");
    // An attempt outside a group has none.
    let t2 = task(&w).await;
    w.svc.claim_task(&w.pi, &t2, None, None).await.unwrap();
    let a = w
        .svc
        .record_attempt(&w.pi, &attempt(&t2, Some(&job(7)), AttemptOutcome::Failed))
        .await
        .unwrap();
    assert_eq!(a.group, None);
}

#[tokio::test]
async fn two_samples_of_one_worker_actor_keep_their_own_slots() {
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, &gid(1), &["pi", "pi"]).await;
    claim(&w, &w.pi, &t, &gid(1), 0, &job(1)).await.unwrap();
    release(&w, &w.pi, &t, &job(1), None, true).await.unwrap();
    claim(&w, &w.pi, &t, &gid(1), 1, &job(2)).await.unwrap();
    // Slot 0's late attempt does not touch slot 1.
    let a0 = w
        .svc
        .record_attempt(
            &w.pi,
            &attempt(&t, Some(&job(1)), AttemptOutcome::Succeeded),
        )
        .await
        .unwrap();
    assert_eq!(a0.group.as_deref(), Some(gid(1).as_str()));
    assert_eq!(
        states(&w, &t).await,
        (GroupState::Open, vec![SlotState::Ended, SlotState::Claimed])
    );
    release(&w, &w.pi, &t, &job(2), None, true).await.unwrap();
    assert_eq!(
        states(&w, &t).await,
        (
            GroupState::Finished,
            vec![SlotState::Ended, SlotState::Ended]
        )
    );
    let hs = w.svc.list_handoffs(&w.alice, &t, 10).await.unwrap();
    assert_eq!(hs.len(), 2);
    assert!(
        hs.iter()
            .all(|h| h.group.as_deref() == Some(gid(1).as_str()))
    );
}

// ---- group handoffs ---------------------------------------------------------

#[tokio::test]
async fn newest_handoff_queries_skip_group_handoffs() {
    let w = world().await;
    let t = task(&w).await;
    // The task's own handoff, before the group.
    w.svc.claim_task(&w.alice, &t, None, None).await.unwrap();
    let h0 = w
        .svc
        .write_handoff(
            &w.alice,
            &t,
            &NewHandoff {
                body: "## Open questions\nnone".into(),
                code: None,
                agent: None,
            },
        )
        .await
        .unwrap();
    w.svc
        .release_task(&w.alice, &t, None, None, None, false)
        .await
        .unwrap();
    create(&w, &t, &gid(1), &["pi", "claude"]).await;
    claim(&w, &w.pi, &t, &gid(1), 0, &job(1)).await.unwrap();
    // Later handoffs get later timestamps, so the order does not rest on ids.
    w.clock.advance(1000);
    w.svc
        .release_task_job(
            &w.pi,
            &t,
            Some(TaskState::Review),
            None,
            Some(&handoff(&job(1), "## Open questions\nWhich colour?")),
            false,
            Some(&job(1)),
            None,
        )
        .await
        .unwrap();
    let hs = w.svc.list_handoffs(&w.alice, &t, 10).await.unwrap();
    assert_eq!(hs[0].group.as_deref(), Some(gid(1).as_str()));
    assert_eq!(hs[1].id, h0.id);
    assert_eq!(hs[1].group, None);

    // get_task's latest handoff.
    let d = w.svc.get_task(&w.alice, &t).await.unwrap();
    assert_eq!(d.latest_handoff.unwrap().id, h0.id);
    // The next slot's claim: the handoff the dispatch prompt would carry.
    let (_, latest) = w
        .svc
        .claim_task_with_handoff_in(
            &w.claude,
            &t,
            &ClaimOptions {
                agent: Some(&agent(&job(2))),
                group: Some(&GroupClaim {
                    group: gid(1),
                    slot: 1,
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(latest.unwrap().id, h0.id);
    w.clock.advance(1000);
    w.svc
        .release_task_job(
            &w.claude,
            &t,
            Some(TaskState::Review),
            None,
            Some(&handoff(&job(2), "## Open questions\nWhich colour?")),
            false,
            Some(&job(2)),
            None,
        )
        .await
        .unwrap();
    // Attention's open questions come from the task's handoff, not the
    // group's.
    let items = w.svc.attention(&w.alice, None).await.unwrap();
    assert!(
        !items
            .iter()
            .any(|i| i.detail.as_deref().is_some_and(|d| d.contains("colour"))),
        "a group handoff's open questions reached attention"
    );
    // pickup's claim once the group is finished.
    assert_eq!(group_of(&w, &t).await.state, GroupState::Finished);
    let (_, latest) = w
        .svc
        .claim_task_with_handoff(&w.alice, &t, None, None)
        .await
        .unwrap();
    assert_eq!(latest.unwrap().id, h0.id);
}

// ---- section 4 refusals and cancel -----------------------------------------

#[tokio::test]
async fn done_is_refused_while_a_group_is_open_or_abandoning() {
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, &gid(1), &["pi", "claude"]).await;
    let done = TaskPatch {
        state: Some(TaskState::Done),
        force: true,
        ..Default::default()
    };
    // Open, between jobs.
    conflict(
        w.svc.update_task(&w.alice, &t, done.clone()).await,
        "cannot move to done",
    );
    // A job holds the lease: complete_task, a release to done (forced and
    // not) and update_task are refused.
    claim(&w, &w.pi, &t, &gid(1), 0, &job(1)).await.unwrap();
    conflict(
        w.svc.complete_task(&w.pi, &t, "done", None, None).await,
        "cannot move to done",
    );
    conflict(
        w.svc
            .release_task_job(
                &w.pi,
                &t,
                Some(TaskState::Done),
                None,
                None,
                false,
                Some(&job(1)),
                None,
            )
            .await,
        "cannot move to done",
    );
    conflict(
        w.svc
            .release_task(&w.alice, &t, Some(TaskState::Done), None, None, true)
            .await,
        "cannot move to done",
    );
    conflict(
        w.svc.update_task(&w.alice, &t, done.clone()).await,
        "cannot move to done",
    );
    // Abandoning.
    w.svc.abandon_group(&w.lead, &gid(1), "stop").await.unwrap();
    conflict(
        w.svc.complete_task(&w.pi, &t, "done", None, None).await,
        "cannot move to done",
    );
    // Once abandoned, done is allowed.
    release(&w, &w.pi, &t, &job(1), None, true).await.unwrap();
    w.svc.update_task(&w.alice, &t, done).await.unwrap();
}

#[tokio::test]
async fn a_move_to_canceled_abandons_the_group() {
    let w = world().await;
    // update_task with state canceled, while a job holds the lease.
    let t = task(&w).await;
    create(&w, &t, &gid(1), &["pi", "claude"]).await;
    claim(&w, &w.pi, &t, &gid(1), 0, &job(1)).await.unwrap();
    w.svc
        .update_task(
            &w.alice,
            &t,
            TaskPatch {
                state: Some(TaskState::Canceled),
                force: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        states(&w, &t).await,
        (GroupState::Abandoned, vec![SlotState::Claimed])
    );
    assert_eq!(events(&w, &t, "group_abandoned").await, 1);

    // release_task to canceled, by the holder.
    let t = task(&w).await;
    create(&w, &t, &gid(2), &["pi", "claude"]).await;
    claim(&w, &w.pi, &t, &gid(2), 0, &job(2)).await.unwrap();
    w.svc
        .release_task(&w.alice, &t, Some(TaskState::Canceled), None, None, true)
        .await
        .unwrap();
    assert_eq!(group_of(&w, &t).await.state, GroupState::Abandoned);
}

// ---- group state transitions ----------------------------------------------

#[tokio::test]
async fn abandon_an_open_group_without_a_lease() {
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, &gid(1), &["pi", "claude"]).await;
    let g = w
        .svc
        .abandon_group(&w.lead, &gid(1), "wrong base")
        .await
        .unwrap();
    assert_eq!(g.state, GroupState::Abandoned);
    assert!(g.slots.is_empty(), "planned slots are dropped");
    assert_eq!(events(&w, &t, "group_abandoned").await, 1);
    // Idempotent once abandoned.
    w.svc
        .abandon_group(&w.lead, &gid(1), "again")
        .await
        .unwrap();
    assert_eq!(events(&w, &t, "group_abandoned").await, 1);
    // add_group_jobs on an abandoned group.
    conflict(
        w.svc
            .add_group_jobs(&w.lead, &gid(1), "r1", &["pi".into()], None)
            .await,
        "abandoned",
    );
    // A new group may follow.
    create(&w, &t, &gid(2), &["pi"]).await;
}

/// `abandoning` becomes `abandoned` in each transaction that clears the
/// task's lease.
#[tokio::test]
async fn a_pending_abandon_is_applied_when_the_lease_clears() {
    #[derive(Debug, Clone, Copy)]
    enum Clear {
        Release,
        ForcedRelease,
        Sweep,
        UpdateState,
        CompleteToReview,
        RepeatAbandonWithoutLease,
    }
    for (n, how) in [
        Clear::Release,
        Clear::ForcedRelease,
        Clear::Sweep,
        Clear::UpdateState,
        Clear::CompleteToReview,
        Clear::RepeatAbandonWithoutLease,
    ]
    .into_iter()
    .enumerate()
    {
        let w = world().await;
        let t = task(&w).await;
        let g = gid(n as u32);
        create(&w, &t, &g, &["pi", "claude"]).await;
        claim(&w, &w.pi, &t, &g, 0, &job(1)).await.unwrap();
        w.svc.abandon_group(&w.lead, &g, "stop").await.unwrap();
        // A repeat while the lease is held changes nothing.
        let again = w.svc.abandon_group(&w.lead, &g, "stop").await.unwrap();
        assert_eq!(again.state, GroupState::Abandoning, "{how:?}");
        match how {
            Clear::Release => release(&w, &w.pi, &t, &job(1), None, true).await.unwrap(),
            Clear::ForcedRelease => {
                w.svc
                    .release_task(&w.alice, &t, None, None, None, true)
                    .await
                    .unwrap();
            }
            Clear::Sweep => sweep_after_expiry(&w).await,
            Clear::UpdateState => {
                w.svc
                    .update_task(
                        &w.alice,
                        &t,
                        TaskPatch {
                            state: Some(TaskState::Blocked),
                            force: true,
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap();
            }
            Clear::CompleteToReview => {
                w.svc
                    .complete_task(&w.pi, &t, "over to review", Some(TaskState::Review), None)
                    .await
                    .unwrap();
            }
            Clear::RepeatAbandonWithoutLease => {
                // A lease cleared outside the transactions above (none
                // exists today): the repeated abandon_group applies it.
                sqlx::query("UPDATE tasks SET lease_actor_id = NULL, lease_expires_at = NULL")
                    .execute(w.svc.pool())
                    .await
                    .unwrap();
                w.svc.abandon_group(&w.lead, &g, "stop").await.unwrap();
            }
        }
        let grp = group_of(&w, &t).await;
        assert_eq!(grp.state, GroupState::Abandoned, "{how:?}");
        assert_eq!(grp.slots.len(), 1, "{how:?}: the planned slot is dropped");
        assert_eq!(events(&w, &t, "group_abandoned").await, 1, "{how:?}");
    }
}

/// A group claim over the lease of the job named `dead` (AB-3995).
async fn claim_over(
    w: &World,
    actor: &Actor,
    reference: &str,
    group: Option<(&str, i64)>,
    job: &str,
    dead: &str,
) -> Result<(), Error> {
    let a = agent(job);
    let gc = group.map(|(g, slot)| GroupClaim {
        group: g.into(),
        slot,
    });
    w.svc
        .claim_task_with(
            actor,
            reference,
            &ClaimOptions {
                agent: Some(&a),
                group: gc.as_ref(),
                over_failed_job: Some(dead),
                ..Default::default()
            },
        )
        .await
        .map(|_| ())
}

/// AB-3995: slot 0's job recorded its failed attempt and its release was
/// skipped. Slot 1's claim breaks the dead lease and starts at once: the
/// break runs before the group's "the task has a lease" check.
#[tokio::test]
async fn the_next_slot_breaks_a_failed_slots_dead_lease() {
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, &gid(1), &["pi", "claude"]).await;
    claim(&w, &w.pi, &t, &gid(1), 0, &job(1)).await.unwrap();
    w.svc
        .record_attempt(&w.pi, &attempt(&t, Some(&job(1)), AttemptOutcome::Failed))
        .await
        .unwrap();
    // Without the break, the lease refuses the slot as before.
    conflict(
        claim(&w, &w.claude, &t, &gid(1), 1, &job(2)).await,
        "has a lease",
    );
    claim_over(&w, &w.claude, &t, Some((&gid(1), 1)), &job(2), &job(1))
        .await
        .unwrap();
    let d = w.svc.get_task(&w.alice, &t).await.unwrap();
    assert_eq!(d.task.lease_session_id.as_deref(), Some(job(2).as_str()));
    assert_eq!(events(&w, &t, "lease_broken").await, 1);
    let (state, slots) = states(&w, &t).await;
    assert_eq!(state, GroupState::Open);
    assert_eq!(slots, [SlotState::Ended, SlotState::Claimed]);
}

/// The break shares the claim's transaction: a claim the group checks
/// refuse after the break leaves the dead lease where it was.
#[tokio::test]
async fn a_refused_claim_does_not_keep_its_break() {
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, &gid(1), &["pi", "claude"]).await;
    claim(&w, &w.pi, &t, &gid(1), 0, &job(1)).await.unwrap();
    w.svc
        .record_attempt(&w.pi, &attempt(&t, Some(&job(1)), AttemptOutcome::Failed))
        .await
        .unwrap();
    // Slot 0 has ended: another job's claim of it is refused after the
    // break, and so is a claim without the group.
    conflict(
        claim_over(&w, &w.claude, &t, Some((&gid(1), 0)), &job(2), &job(1)).await,
        "slot 0",
    );
    conflict(
        claim_over(&w, &w.claude, &t, None, &job(2), &job(1)).await,
        "has attempt group",
    );
    let d = w.svc.get_task(&w.alice, &t).await.unwrap();
    assert_eq!(d.task.state, "in_progress");
    assert_eq!(d.task.lease_session_id.as_deref(), Some(job(1).as_str()));
    assert_eq!(events(&w, &t, "lease_broken").await, 0);
}

/// An `abandoning` group waits for its task's lease to clear; breaking a
/// dead lease clears it, so the pending abandon is applied in the same
/// transaction and a claim without the group proceeds.
#[tokio::test]
async fn breaking_a_dead_lease_applies_a_pending_abandon() {
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, &gid(1), &["pi", "claude"]).await;
    claim(&w, &w.pi, &t, &gid(1), 0, &job(1)).await.unwrap();
    w.svc
        .record_attempt(&w.pi, &attempt(&t, Some(&job(1)), AttemptOutcome::Failed))
        .await
        .unwrap();
    w.svc.abandon_group(&w.lead, &gid(1), "stop").await.unwrap();
    assert_eq!(states(&w, &t).await.0, GroupState::Abandoning);
    claim_over(&w, &w.claude, &t, None, &job(2), &job(1))
        .await
        .unwrap();
    let (state, slots) = states(&w, &t).await;
    assert_eq!(state, GroupState::Abandoned);
    assert_eq!(slots, [SlotState::Ended]);
    assert_eq!(events(&w, &t, "group_abandoned").await, 1);
    let d = w.svc.get_task(&w.alice, &t).await.unwrap();
    assert_eq!(d.task.lease_session_id.as_deref(), Some(job(2).as_str()));
}

#[tokio::test]
async fn a_job_does_not_reclaim_its_slot_of_an_abandoned_group() {
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, &gid(1), &["pi", "pi"]).await;
    claim(&w, &w.pi, &t, &gid(1), 0, &job(1)).await.unwrap();
    w.svc.abandon_group(&w.lead, &gid(1), "stop").await.unwrap();
    // The sweep applies the abandon and leaves the slot claimed.
    sweep_after_expiry(&w).await;
    assert_eq!(
        states(&w, &t).await,
        (GroupState::Abandoned, vec![SlotState::Claimed])
    );
    conflict(
        claim(&w, &w.pi, &t, &gid(1), 0, &job(1)).await,
        "is abandoned; slot 0 is not re-claimed",
    );
}

#[tokio::test]
async fn an_abandoning_group_never_finishes() {
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, &gid(1), &["pi"]).await;
    claim(&w, &w.pi, &t, &gid(1), 0, &job(1)).await.unwrap();
    w.svc.abandon_group(&w.lead, &gid(1), "stop").await.unwrap();
    // The release ends the last slot and applies the abandon.
    release(&w, &w.pi, &t, &job(1), None, true).await.unwrap();
    assert_eq!(
        states(&w, &t).await,
        (GroupState::Abandoned, vec![SlotState::Ended])
    );
}

#[tokio::test]
async fn a_finished_group() {
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, &gid(1), &["pi"]).await;
    claim(&w, &w.pi, &t, &gid(1), 0, &job(1)).await.unwrap();
    release(&w, &w.pi, &t, &job(1), None, true).await.unwrap();
    assert_eq!(group_of(&w, &t).await.state, GroupState::Finished);
    // No event marks the finish.
    assert_eq!(events(&w, &t, "group_finished").await, 0);

    // A finished group allows a single claim (pickup), and while that lease
    // is set, abandon_group is refused.
    w.svc.claim_task(&w.alice, &t, None, None).await.unwrap();
    conflict(
        w.svc.abandon_group(&w.lead, &gid(1), "close").await,
        "has a lease",
    );
    // add_group_jobs is refused while the task has a lease.
    conflict(
        w.svc
            .add_group_jobs(&w.lead, &gid(1), "r1", &["claude".into()], None)
            .await,
        "has a lease",
    );
    w.svc
        .release_task(&w.alice, &t, None, None, None, false)
        .await
        .unwrap();

    // add_group_jobs reopens it.
    let added = w
        .svc
        .add_group_jobs(&w.lead, &gid(1), "r1", &["claude".into()], None)
        .await
        .unwrap();
    assert_eq!(added.slots, [1]);
    assert_eq!(added.group.state, GroupState::Open);
    claim(&w, &w.claude, &t, &gid(1), 1, &job(2)).await.unwrap();
    release(&w, &w.claude, &t, &job(2), None, true)
        .await
        .unwrap();
    assert_eq!(group_of(&w, &t).await.state, GroupState::Finished);

    // A finished group with no selection is abandoned with no lease.
    let g = w
        .svc
        .abandon_group(&w.lead, &gid(1), "close")
        .await
        .unwrap();
    assert_eq!(g.state, GroupState::Abandoned);
    assert_eq!(events(&w, &t, "group_abandoned").await, 1);
}

#[tokio::test]
async fn a_finished_group_does_not_reopen_beside_a_live_group() {
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, &gid(1), &["pi"]).await;
    claim(&w, &w.pi, &t, &gid(1), 0, &job(1)).await.unwrap();
    release(&w, &w.pi, &t, &job(1), None, true).await.unwrap();
    // A finished group with no selection does not block a new group.
    create(&w, &t, &gid(2), &["claude"]).await;
    conflict(
        w.svc
            .add_group_jobs(&w.lead, &gid(1), "r1", &["claude".into()], None)
            .await,
        "has another attempt group",
    );
}

#[tokio::test]
async fn a_group_with_a_selection_takes_no_abandon_or_jobs() {
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, &gid(1), &["pi"]).await;
    claim(&w, &w.pi, &t, &gid(1), 0, &job(1)).await.unwrap();
    release(&w, &w.pi, &t, &job(1), None, true).await.unwrap();
    // select_attempt is a later task; insert its row directly.
    let actor_id: String = sqlx::query_scalar("SELECT created_by FROM attempt_groups")
        .fetch_one(w.svc.pool())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO group_selections (id, group_id, actor_id, ranking, reason, created_at) \
         VALUES ('s1', ?, ?, '[]', 'none fit', 0)",
    )
    .bind(gid(1))
    .bind(actor_id)
    .execute(w.svc.pool())
    .await
    .unwrap();
    assert!(group_of(&w, &t).await.selected);
    conflict(
        w.svc.abandon_group(&w.lead, &gid(1), "close").await,
        "has a selection",
    );
    conflict(
        w.svc
            .add_group_jobs(&w.lead, &gid(1), "r1", &["pi".into()], None)
            .await,
        "has a selection",
    );
}

// ---- add_group_jobs ---------------------------------------------------------

#[tokio::test]
async fn add_group_jobs_is_idempotent_on_request() {
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, &gid(1), &["pi"]).await;
    let a = w
        .svc
        .add_group_jobs(
            &w.lead,
            &gid(1),
            "r1",
            &["claude".into(), "pi".into()],
            None,
        )
        .await
        .unwrap();
    assert_eq!(a.slots, [1, 2]);
    // A repeat returns the same slots and adds none.
    let b = w
        .svc
        .add_group_jobs(
            &w.lead,
            &gid(1),
            "r1",
            &["claude".into(), "pi".into()],
            None,
        )
        .await
        .unwrap();
    assert_eq!(b.slots, [1, 2]);
    assert_eq!(b.group.slots.len(), 3);
    assert_eq!(events(&w, &t, "group_jobs_added").await, 1);
    // Other arguments under the same request are refused.
    conflict(
        w.svc
            .add_group_jobs(&w.lead, &gid(1), "r1", &["claude".into()], None)
            .await,
        "other arguments",
    );
    // The repeat is answered before the lease check.
    claim(&w, &w.pi, &t, &gid(1), 0, &job(1)).await.unwrap();
    w.svc
        .add_group_jobs(
            &w.lead,
            &gid(1),
            "r1",
            &["claude".into(), "pi".into()],
            None,
        )
        .await
        .unwrap();
    // A new request while the lease is set is refused.
    conflict(
        w.svc
            .add_group_jobs(&w.lead, &gid(1), "r2", &["pi".into()], None)
            .await,
        "has a lease",
    );
}

#[tokio::test]
async fn replaces_moves_a_slot_to_replaced() {
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, &gid(1), &["pi", "pi", "pi", "pi"]).await;

    // claimed, with the lease null: a dead supervisor whose lease was swept.
    claim(&w, &w.pi, &t, &gid(1), 0, &job(1)).await.unwrap();
    sweep_after_expiry(&w).await;
    let a = w
        .svc
        .add_group_jobs(&w.lead, &gid(1), "r1", &["pi".into()], Some(&job(1)))
        .await
        .unwrap();
    assert_eq!(a.group.slots[0].state, SlotState::Replaced);
    let new = a.group.slots.iter().find(|s| s.slot == a.slots[0]).unwrap();
    assert_eq!(new.replaces_job_id.as_deref(), Some(job(1).as_str()));
    assert_eq!(new.state, SlotState::Planned);

    // canceled.
    claim(&w, &w.pi, &t, &gid(1), 1, &job(2)).await.unwrap();
    release(&w, &w.pi, &t, &job(2), Some(JobOutcome::Canceled), false)
        .await
        .unwrap();
    let a = w
        .svc
        .add_group_jobs(&w.lead, &gid(1), "r2", &["pi".into()], Some(&job(2)))
        .await
        .unwrap();
    assert_eq!(a.group.slots[1].state, SlotState::Replaced);

    // ended with a failed attempt.
    claim(&w, &w.pi, &t, &gid(1), 2, &job(3)).await.unwrap();
    w.svc
        .record_attempt(&w.pi, &attempt(&t, Some(&job(3)), AttemptOutcome::Failed))
        .await
        .unwrap();
    release(&w, &w.pi, &t, &job(3), None, true).await.unwrap();
    let a = w
        .svc
        .add_group_jobs(&w.lead, &gid(1), "r3", &["pi".into()], Some(&job(3)))
        .await
        .unwrap();
    assert_eq!(a.group.slots[2].state, SlotState::Replaced);

    // ended with a succeeded attempt: refused.
    claim(&w, &w.pi, &t, &gid(1), 3, &job(4)).await.unwrap();
    w.svc
        .record_attempt(
            &w.pi,
            &attempt(&t, Some(&job(4)), AttemptOutcome::Succeeded),
        )
        .await
        .unwrap();
    release(&w, &w.pi, &t, &job(4), None, true).await.unwrap();
    conflict(
        w.svc
            .add_group_jobs(&w.lead, &gid(1), "r4", &["pi".into()], Some(&job(4)))
            .await,
        "succeeded attempt",
    );
    // replaces with two workers is refused.
    match w
        .svc
        .add_group_jobs(
            &w.lead,
            &gid(1),
            "r5",
            &["pi".into(), "pi".into()],
            Some(&job(3)),
        )
        .await
    {
        Err(Error::Invalid(_)) => {}
        other => panic!("replaces takes one worker: {other:?}"),
    }
}

// ---- get_task --------------------------------------------------------------

#[tokio::test]
async fn get_task_shows_the_live_group_before_older_ones() {
    let w = world().await;
    let t = task(&w).await;
    assert!(w.svc.get_task(&w.alice, &t).await.unwrap().group.is_none());
    create(&w, &t, &gid(1), &["pi"]).await;
    w.svc.abandon_group(&w.lead, &gid(1), "x").await.unwrap();
    w.clock.advance(MINUTE);
    create(&w, &t, &gid(2), &["claude"]).await;
    let g = group_of(&w, &t).await;
    assert_eq!(g.id, gid(2));
    assert_eq!(g.base_commit, BASE);
    assert_eq!(g.repo, REPO);
}

// ---- select_attempt, list_groups, get_group -------------------------------

fn review(verdict: Verdict) -> NewReview {
    NewReview {
        verdict,
        findings: match verdict {
            Verdict::Reject => vec!["wrong".into()],
            Verdict::Accept => vec![],
        },
        claims: vec![],
        corrected_handoff: None,
        corrected_by: None,
        agent: Some(AgentInfo {
            agent: "claude-code".into(),
            model: Some("opus".into()),
            ..Default::default()
        }),
        prompt_template: None,
        prompt_template_version: None,
        usage: None,
        usage_window: None,
        usage_omitted: None,
    }
}

fn commit(n: u32) -> String {
    format!("abcdef{n}")
}

/// Run slot `n` as job `n`: claim, release with a handoff, upload a succeeded
/// attempt, and review it with `verdict`. Returns the attempt id.
async fn run_slot(w: &World, t: &str, n: u32, verdict: Option<Verdict>) -> String {
    claim(w, &w.pi, t, &gid(1), i64::from(n), &job(n))
        .await
        .unwrap();
    let mut h = handoff(&job(n), &format!("## Done\nwork of job {n}"));
    h.code.as_mut().unwrap().commit = commit(n);
    let code = h.code.clone();
    w.svc
        .release_task_job(
            &w.pi,
            t,
            Some(TaskState::Review),
            None,
            Some(&h),
            false,
            Some(&job(n)),
            None,
        )
        .await
        .unwrap();
    let mut a = attempt(t, Some(&job(n)), AttemptOutcome::Succeeded);
    a.code = code;
    let id = w.svc.record_attempt(&w.pi, &a).await.unwrap().id;
    if let Some(v) = verdict {
        w.svc
            .review_attempt(&w.lead, t, &id, &review(v))
            .await
            .unwrap();
    }
    id
}

/// A finished group of one job per verdict.
async fn finished_group(w: &World, verdicts: &[Verdict]) -> (String, Vec<String>) {
    let t = task(w).await;
    create(w, &t, &gid(1), &vec!["pi"; verdicts.len()]).await;
    let mut ids = Vec::new();
    for (n, v) in verdicts.iter().enumerate() {
        ids.push(run_slot(w, &t, n as u32, Some(*v)).await);
    }
    assert_eq!(group_of(w, &t).await.state, GroupState::Finished);
    (t, ids)
}

fn selection(chosen: Option<&str>, ranking: Option<&[&[&str]]>) -> NewSelection {
    NewSelection {
        group: gid(1),
        chosen: chosen.map(String::from),
        ranking: ranking.map(|r| {
            r.iter()
                .map(|t| t.iter().map(|a| a.to_string()).collect())
                .collect()
        }),
        reason: "smaller diff".into(),
        agent: "claude-code".into(),
        model: "opus".into(),
    }
}

fn invalid(r: Result<impl std::fmt::Debug, Error>, needle: &str) {
    match r {
        Err(Error::Invalid(m)) => assert!(m.contains(needle), "{m:?} lacks {needle:?}"),
        other => panic!("expected invalid containing {needle:?}, got {other:?}"),
    }
}

#[tokio::test]
async fn two_accepted_attempts_default_to_two_tiers() {
    let w = world().await;
    let (t, ids) = finished_group(&w, &[Verdict::Accept, Verdict::Accept]).await;
    let ack = w
        .svc
        .select_attempt(&w.lead, &selection(Some(&ids[1]), None))
        .await
        .unwrap();
    assert_eq!(ack.ranking, [vec![ids[1].clone()], vec![ids[0].clone()]]);
    assert_eq!(ack.chosen.as_deref(), Some(ids[1].as_str()));
    assert_eq!(ack.task, t);
    assert_eq!(ack.task_state, "review");
    let d = w.svc.get_group(&w.alice, &gid(1)).await.unwrap();
    assert!(d.group.selected);
    let s = d.selection.unwrap();
    assert_eq!(s.ranking, ack.ranking);
    assert_eq!(s.reason, "smaller diff");
    assert_eq!(s.model.as_deref(), Some("opus"));
    assert_eq!(events(&w, &t, "attempt_selected").await, 1);
}

#[tokio::test]
async fn three_accepted_attempts_need_a_full_ranking() {
    let w = world().await;
    let (t, ids) = finished_group(&w, &[Verdict::Accept, Verdict::Accept, Verdict::Accept]).await;
    let [a, b, c] = [ids[0].as_str(), ids[1].as_str(), ids[2].as_str()];
    for chosen in [Some(a), None] {
        invalid(
            w.svc
                .select_attempt(&w.lead, &selection(chosen, None))
                .await,
            "give a ranking",
        );
    }
    invalid(
        w.svc
            .select_attempt(&w.lead, &selection(Some(a), Some(&[&[a], &[b]])))
            .await,
        "missing",
    );
    invalid(
        w.svc
            .select_attempt(&w.lead, &selection(Some(a), Some(&[&[b], &[a], &[c]])))
            .await,
        "first tier",
    );
    invalid(
        w.svc
            .select_attempt(&w.lead, &selection(Some(a), Some(&[&[a], &[b, c, a]])))
            .await,
        "twice",
    );
    invalid(
        w.svc
            .select_attempt(&w.lead, &selection(Some(a), Some(&[&[a], &[], &[b, c]])))
            .await,
        "empty",
    );
    assert_eq!(events(&w, &t, "attempt_selected").await, 0);
    let ack = w
        .svc
        .select_attempt(&w.lead, &selection(Some(b), Some(&[&[b], &[c], &[a]])))
        .await
        .unwrap();
    assert_eq!(ack.ranking.len(), 3);
}

#[tokio::test]
async fn a_tie_in_the_first_tier() {
    let w = world().await;
    let (_, ids) = finished_group(&w, &[Verdict::Accept, Verdict::Accept]).await;
    let [a, b] = [ids[0].as_str(), ids[1].as_str()];
    let ack = w
        .svc
        .select_attempt(&w.lead, &selection(Some(b), Some(&[&[a, b]])))
        .await
        .unwrap();
    assert_eq!(ack.ranking, std::slice::from_ref(&ids));
    assert_eq!(ack.chosen.as_deref(), Some(b));
}

#[tokio::test]
async fn a_selection_naming_a_rejected_or_foreign_attempt_is_refused() {
    let w = world().await;
    // An attempt of the same task outside the group.
    let t = task(&w).await;
    w.svc.claim_task(&w.claude, &t, None, None).await.unwrap();
    w.svc
        .release_task(&w.claude, &t, Some(TaskState::Ready), None, None, false)
        .await
        .unwrap();
    let foreign = w
        .svc
        .record_attempt(&w.claude, &attempt(&t, None, AttemptOutcome::Succeeded))
        .await
        .unwrap()
        .id;
    w.svc
        .review_attempt(&w.lead, &t, &foreign, &review(Verdict::Accept))
        .await
        .unwrap();
    create(&w, &t, &gid(1), &["pi", "pi"]).await;
    let good = run_slot(&w, &t, 0, Some(Verdict::Accept)).await;
    let bad = run_slot(&w, &t, 1, Some(Verdict::Reject)).await;
    conflict(
        w.svc
            .select_attempt(&w.lead, &selection(Some(&bad), None))
            .await,
        "cannot be chosen",
    );
    match w
        .svc
        .select_attempt(&w.lead, &selection(Some(&foreign), None))
        .await
    {
        Err(Error::NotFound(_)) => {}
        other => panic!("a foreign chosen attempt: {other:?}"),
    }
    for other in [&bad, &foreign] {
        invalid(
            w.svc
                .select_attempt(
                    &w.lead,
                    &selection(Some(&good), Some(&[&[&good], &[other]])),
                )
                .await,
            "not an accepted attempt",
        );
    }
    assert_eq!(events(&w, &t, "attempt_selected").await, 0);
    let ack = w
        .svc
        .select_attempt(&w.lead, &selection(Some(&good), None))
        .await
        .unwrap();
    assert_eq!(ack.ranking, [vec![good]]);
}

#[tokio::test]
async fn the_selection_handoff_is_the_tasks_current_handoff() {
    let w = world().await;
    let (t, ids) = finished_group(&w, &[Verdict::Accept, Verdict::Accept]).await;
    assert!(
        w.svc
            .get_task(&w.alice, &t)
            .await
            .unwrap()
            .latest_handoff
            .is_none()
    );
    let ack = w
        .svc
        .select_attempt(&w.lead, &selection(Some(&ids[0]), None))
        .await
        .unwrap();
    let h = w
        .svc
        .get_task(&w.alice, &t)
        .await
        .unwrap()
        .latest_handoff
        .unwrap();
    assert_eq!(Some(&h.id), ack.handoff_id.as_ref());
    assert_eq!(h.group, None);
    let code = h.code.unwrap();
    assert_eq!(code.commit, commit(0));
    assert_eq!(code.branch, Some(format!("task/web-1-{}", job(0))));
    assert_eq!(
        h.body,
        format!(
            "Attempt group {}: attempt {} was selected. Reason: smaller diff\n\n\
             ## Done\nwork of job 0",
            gid(1),
            ids[0]
        )
    );
    // A pickup gets it.
    let (_, claimed) = w
        .svc
        .claim_task_with_handoff(&w.alice, &t, None, None)
        .await
        .unwrap();
    assert_eq!(claimed.unwrap().id, h.id);
    // A leased task takes no selection.
    conflict(
        w.svc
            .select_attempt(&w.lead, &selection(Some(&ids[1]), None))
            .await,
        "has a lease",
    );
    w.svc
        .release_task(&w.alice, &t, Some(TaskState::Review), None, None, false)
        .await
        .unwrap();
    // A later selection replaces it, and nothing is deleted.
    w.clock.advance(MINUTE);
    w.svc
        .select_attempt(&w.lead, &selection(Some(&ids[1]), None))
        .await
        .unwrap();
    let d = w.svc.get_group(&w.alice, &gid(1)).await.unwrap();
    assert_eq!(d.selection.unwrap().chosen.as_ref(), Some(&ids[1]));
    assert_eq!(d.attempts.len(), 2);
    let now = w.svc.get_task(&w.alice, &t).await.unwrap().latest_handoff;
    assert_eq!(now.unwrap().code.unwrap().commit, commit(1));
}

#[tokio::test]
async fn a_selection_of_none_sends_the_task_to_ready() {
    let w = world().await;
    let (t, _) = finished_group(&w, &[Verdict::Reject, Verdict::Reject]).await;
    let ack = w
        .svc
        .select_attempt(&w.lead, &selection(None, None))
        .await
        .unwrap();
    assert!(ack.ranking.is_empty());
    assert_eq!(ack.handoff_id, None);
    assert_eq!(ack.task_state, "ready");
    let d = w.svc.get_task(&w.alice, &t).await.unwrap();
    assert_eq!(d.task.state, "ready");
    assert!(d.latest_handoff.is_none());
}

#[tokio::test]
async fn select_attempt_refusals() {
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, &gid(1), &["pi", "pi"]).await;
    let a = run_slot(&w, &t, 0, Some(Verdict::Accept)).await;
    let pick = selection(Some(&a), None);
    conflict(w.svc.select_attempt(&w.lead, &pick).await, "is open");
    let b = run_slot(&w, &t, 1, None).await;
    conflict(w.svc.select_attempt(&w.lead, &pick).await, &b);
    w.svc
        .review_attempt(&w.lead, &t, &b, &review(Verdict::Accept))
        .await
        .unwrap();

    // Without can_accept, and an actor that ran a job of the group.
    let mut cannot = w.lead.clone();
    cannot.can_accept = false;
    for actor in [&cannot, &w.pi] {
        match w.svc.select_attempt(actor, &pick).await {
            Err(Error::Forbidden(_)) => {}
            other => panic!("selected by {}: {other:?}", actor.display),
        }
    }
    let mut blank = pick.clone();
    blank.reason = "  ".into();
    invalid(w.svc.select_attempt(&w.lead, &blank).await, "reason");
    let mut blank = pick.clone();
    blank.model = String::new();
    invalid(w.svc.select_attempt(&w.lead, &blank).await, "model");

    w.svc.select_attempt(&w.lead, &pick).await.unwrap();
    w.svc
        .complete_task(&w.alice, &t, "merged", None, None)
        .await
        .unwrap();
    conflict(w.svc.select_attempt(&w.lead, &pick).await, "is done");
}

#[tokio::test]
async fn an_abandoned_group_takes_a_selection_only_with_an_attempt() {
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, &gid(1), &["pi", "pi"]).await;
    w.svc.abandon_group(&w.lead, &gid(1), "stop").await.unwrap();
    conflict(
        w.svc.select_attempt(&w.lead, &selection(None, None)).await,
        "with no attempt",
    );

    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, &gid(1), &["pi", "pi"]).await;
    let a = run_slot(&w, &t, 0, Some(Verdict::Accept)).await;
    w.svc.abandon_group(&w.lead, &gid(1), "stop").await.unwrap();
    w.svc
        .select_attempt(&w.lead, &selection(Some(&a), None))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_replaced_attempt_needs_no_review_and_is_not_ranked() {
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, &gid(1), &["pi"]).await;
    claim(&w, &w.pi, &t, &gid(1), 0, &job(0)).await.unwrap();
    // The job's lease lapses with the slot claimed; the lead replaces it, and
    // its attempt arrives late.
    sweep_after_expiry(&w).await;
    w.svc
        .add_group_jobs(&w.lead, &gid(1), "r1", &["pi".into()], Some(&job(0)))
        .await
        .unwrap();
    let late = w
        .svc
        .record_attempt(
            &w.pi,
            &attempt(&t, Some(&job(0)), AttemptOutcome::Succeeded),
        )
        .await
        .unwrap()
        .id;
    let a = run_slot(&w, &t, 1, Some(Verdict::Accept)).await;
    w.svc
        .review_attempt(&w.lead, &t, &late, &review(Verdict::Accept))
        .await
        .unwrap();
    conflict(
        w.svc
            .select_attempt(&w.lead, &selection(Some(&late), None))
            .await,
        "cannot be chosen",
    );
    let ack = w
        .svc
        .select_attempt(&w.lead, &selection(Some(&a), None))
        .await
        .unwrap();
    assert_eq!(ack.ranking, [vec![a]]);
}

#[tokio::test]
async fn get_group_and_list_groups() {
    let w = world().await;
    let (t, ids) = finished_group(&w, &[Verdict::Accept, Verdict::Reject]).await;
    let d = w.svc.get_group(&w.alice, &gid(1)).await.unwrap();
    assert_eq!(d.group.task, t);
    assert_eq!(d.group.slots.len(), 2);
    assert!(d.selection.is_none());
    assert_eq!(
        d.attempts.iter().map(|a| a.id.clone()).collect::<Vec<_>>(),
        ids
    );
    let a = &d.attempts[1];
    assert_eq!(a.slot, Some(1));
    assert_eq!(a.job_id, Some(job(1)));
    assert_eq!(a.worker.as_deref(), Some("pi-local"));
    assert_eq!(a.started_at, d.group.slots[1].claimed_at);
    assert!(a.started_at.is_some());
    assert_eq!(a.outcome, AttemptOutcome::Succeeded);
    assert_eq!(a.code.as_ref().unwrap().commit, commit(1));
    assert_eq!(a.verdict, Some(Verdict::Reject));
    assert!(a.sibling_refs.is_none());
    // The newest review's verdict counts.
    w.svc
        .review_attempt(&w.lead, &t, &ids[1], &review(Verdict::Accept))
        .await
        .unwrap();
    let d = w.svc.get_group(&w.alice, &gid(1)).await.unwrap();
    assert_eq!(d.attempts[1].verdict, Some(Verdict::Accept));

    let other = task(&w).await;
    w.clock.advance(MINUTE);
    create(&w, &other, &gid(2), &["pi"]).await;
    let list = async |project, task: Option<&str>, state| {
        w.svc
            .list_groups(&w.alice, project, task, state)
            .await
            .unwrap()
            .into_iter()
            .map(|g| g.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(list(None, None, None).await, [gid(2), gid(1)]);
    assert_eq!(list(Some("WEB"), None, None).await.len(), 2);
    assert_eq!(list(None, Some(t.as_str()), None).await, [gid(1)]);
    assert_eq!(list(None, None, Some(GroupState::Open)).await, [gid(2)]);

    // A user outside the customer sees neither.
    w.svc.create_user("eve", "Eve", false).await.unwrap();
    let (eve, _) = w
        .svc
        .create_token("eve", Some("claude-code"), "laptop")
        .await
        .unwrap();
    assert!(
        w.svc
            .list_groups(&eve, None, None, None)
            .await
            .unwrap()
            .is_empty()
    );
    for r in [
        w.svc.get_group(&eve, &gid(1)).await.map(|_| ()),
        w.svc
            .select_attempt(&eve, &selection(None, None))
            .await
            .map(|_| ()),
    ] {
        match r {
            Err(Error::NotFound(m)) => assert!(m.contains("group"), "{m}"),
            other => panic!("visible to eve: {other:?}"),
        }
    }
}

#[tokio::test]
async fn catch_up_returns_the_group_kinds() {
    let w = world().await;
    let (t, ids) = finished_group(&w, &[Verdict::Accept]).await;
    w.svc
        .select_attempt(&w.lead, &selection(Some(&ids[0]), None))
        .await
        .unwrap();
    let other = task(&w).await;
    create(&w, &other, &gid(2), &["pi"]).await;
    w.svc.abandon_group(&w.lead, &gid(2), "stop").await.unwrap();
    let c = w
        .svc
        .catch_up(
            &w.alice,
            &CatchUpQuery {
                since: Some(START - 1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let got: Vec<(&str, &str)> = c
        .events
        .iter()
        .filter(|e| e.kind.starts_with("group_") || e.kind == "attempt_selected")
        .map(|e| (e.kind.as_str(), e.task.as_deref().unwrap()))
        .collect();
    assert_eq!(
        got,
        [
            ("group_created", t.as_str()),
            ("attempt_selected", t.as_str()),
            ("group_created", other.as_str()),
            ("group_abandoned", other.as_str()),
        ]
    );
}

#[tokio::test]
async fn an_actor_that_only_claimed_a_slot_cannot_select() {
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, &gid(1), &["claude"]).await;
    claim(&w, &w.claude, &t, &gid(1), 0, &job(0)).await.unwrap();
    release(&w, &w.claude, &t, &job(0), None, true)
        .await
        .unwrap();
    // No attempt is recorded: the claim alone makes it an actor of the job.
    match w
        .svc
        .select_attempt(&w.claude, &selection(None, None))
        .await
    {
        Err(Error::Forbidden(m)) => assert!(m.contains("ran a job"), "{m}"),
        other => panic!("selected by the job's actor: {other:?}"),
    }
}

/// The code of the task's current handoff.
async fn current(w: &World, t: &str) -> (String, CodeRef) {
    let h = w
        .svc
        .get_task(&w.alice, t)
        .await
        .unwrap()
        .latest_handoff
        .unwrap();
    (h.body, h.code.unwrap())
}

#[tokio::test]
async fn a_selection_of_none_takes_back_an_earlier_selection() {
    let w = world().await;
    let t = task(&w).await;
    // The group's base handoff is the task's handoff at creation.
    w.svc.claim_task(&w.lead, &t, None, None).await.unwrap();
    let mut h = handoff(&job(9), "## Done\nwork before the group");
    h.agent = None;
    h.code.as_mut().unwrap().branch = Some("task/web-1".into());
    let base = w.svc.write_handoff(&w.lead, &t, &h).await.unwrap().id;
    w.svc
        .release_task(&w.lead, &t, Some(TaskState::Ready), None, None, false)
        .await
        .unwrap();
    let mut g = new_group(&t, &gid(1), &["pi"]);
    g.handoff_id = Some(base);
    w.svc.create_group(&w.lead, &g).await.unwrap();
    let a = run_slot(&w, &t, 0, Some(Verdict::Accept)).await;
    w.clock.advance(MINUTE);
    w.svc
        .select_attempt(&w.lead, &selection(Some(&a), None))
        .await
        .unwrap();
    assert_eq!(current(&w, &t).await.1.commit, commit(0));

    // Twice: the second finds the first none's handoff current.
    for _ in 0..2 {
        w.clock.advance(MINUTE);
        let ack = w
            .svc
            .select_attempt(&w.lead, &selection(None, None))
            .await
            .unwrap();
        let latest = w.svc.get_task(&w.alice, &t).await.unwrap().latest_handoff;
        assert_eq!(ack.handoff_id, Some(latest.unwrap().id));
        let (body, code) = current(&w, &t).await;
        assert_eq!(
            code,
            CodeRef {
                repo: REPO.into(),
                branch: Some("task/web-1".into()),
                commit: BASE.into(),
            }
        );
        assert_eq!(
            body,
            format!(
                "Attempt group {}: no attempt was selected. Reason: smaller diff\n\n\
                 ## Done\nwork before the group",
                gid(1)
            )
        );
        let d = w.svc.get_group(&w.alice, &gid(1)).await.unwrap();
        assert_eq!(d.selection.unwrap().handoff_id, ack.handoff_id);
    }
}

#[tokio::test]
async fn a_selection_of_none_without_a_base_handoff_points_at_the_base_commit() {
    let w = world().await;
    let (t, ids) = finished_group(&w, &[Verdict::Accept]).await;
    w.svc
        .select_attempt(&w.lead, &selection(Some(&ids[0]), None))
        .await
        .unwrap();
    w.clock.advance(MINUTE);
    w.svc
        .select_attempt(&w.lead, &selection(None, None))
        .await
        .unwrap();
    let (body, code) = current(&w, &t).await;
    assert_eq!((code.branch, code.commit), (None, BASE.to_string()));
    assert!(body.ends_with("The group has no base handoff.\n"), "{body}");
}

#[tokio::test]
async fn a_selection_of_none_keeps_newer_work_current() {
    let w = world().await;
    let (t, ids) = finished_group(&w, &[Verdict::Accept]).await;
    w.svc
        .select_attempt(&w.lead, &selection(Some(&ids[0]), None))
        .await
        .unwrap();
    w.clock.advance(MINUTE);
    w.svc.claim_task(&w.alice, &t, None, None).await.unwrap();
    let mut h = handoff(&job(9), "## Done\nnewer work");
    h.agent = None;
    h.code.as_mut().unwrap().commit = commit(9);
    w.svc
        .release_task(&w.alice, &t, Some(TaskState::Review), None, Some(&h), false)
        .await
        .unwrap();
    w.clock.advance(MINUTE);
    let ack = w
        .svc
        .select_attempt(&w.lead, &selection(None, None))
        .await
        .unwrap();
    assert_eq!(ack.handoff_id, None);
    assert_eq!(current(&w, &t).await.1.commit, commit(9));
}

#[tokio::test]
async fn a_selection_beside_another_open_group_is_refused() {
    let w = world().await;
    let (t, _) = finished_group(&w, &[Verdict::Accept]).await;
    // A newer group is abandoned before any job ran (only a canceled slot and
    // no attempt), so the older group may reopen. A late attempt upload for
    // the canceled job then makes the newer group selectable while the older
    // group is open.
    create(&w, &t, &gid(2), &["pi", "pi"]).await;
    claim(&w, &w.pi, &t, &gid(2), 0, &job(1)).await.unwrap();
    release(&w, &w.pi, &t, &job(1), Some(JobOutcome::Canceled), false)
        .await
        .unwrap();
    w.svc.abandon_group(&w.lead, &gid(2), "x").await.unwrap();
    w.svc
        .add_group_jobs(&w.lead, &gid(1), "r1", &["pi".into()], None)
        .await
        .unwrap();
    w.svc
        .record_attempt(&w.pi, &attempt(&t, Some(&job(1)), AttemptOutcome::Failed))
        .await
        .unwrap();
    let mut pick = selection(None, None);
    pick.group = gid(2);
    conflict(
        w.svc.select_attempt(&w.lead, &pick).await,
        &format!("has attempt group {} (open)", gid(1)),
    );
    w.svc.abandon_group(&w.lead, &gid(1), "x").await.unwrap();
    w.svc.select_attempt(&w.lead, &pick).await.unwrap();
}

/// One slot run as job 0 that leaves two group handoffs, then an attempt that
/// names the older one. `session` is the older handoff's session id.
async fn selected_body_naming_the_older_handoff(session: Option<String>) -> String {
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, &gid(1), &["pi"]).await;
    claim(&w, &w.pi, &t, &gid(1), 0, &job(0)).await.unwrap();
    let older = handoff(&job(0), "## Done\nnamed by the attempt");
    let mut newer = handoff(&job(0), "## Done\nnewer");
    let older = match session {
        Some(_) => {
            let id = w.svc.write_handoff(&w.pi, &t, &older).await.unwrap().id;
            w.clock.advance(MINUTE);
            w.svc
                .release_task_job(
                    &w.pi,
                    &t,
                    Some(TaskState::Review),
                    None,
                    Some(&newer),
                    false,
                    Some(&job(0)),
                    None,
                )
                .await
                .unwrap();
            id
        }
        // Only a release can put a handoff with no session id in the group.
        None => {
            let mut older = older;
            older.agent.as_mut().unwrap().session_id = None;
            w.svc
                .release_task_job(
                    &w.pi,
                    &t,
                    Some(TaskState::Review),
                    None,
                    Some(&older),
                    false,
                    Some(&job(0)),
                    None,
                )
                .await
                .unwrap();
            let id = w.svc.list_handoffs(&w.alice, &t, 1).await.unwrap()[0]
                .id
                .clone();
            w.clock.advance(MINUTE);
            newer.body = "## Done\nnewer".into();
            w.svc.write_handoff(&w.pi, &t, &newer).await.unwrap();
            id
        }
    };
    let mut a = attempt(&t, Some(&job(0)), AttemptOutcome::Succeeded);
    a.code = newer.code.clone();
    a.handoff_id = Some(older);
    let id = w.svc.record_attempt(&w.pi, &a).await.unwrap().id;
    w.svc
        .review_attempt(&w.lead, &t, &id, &review(Verdict::Accept))
        .await
        .unwrap();
    w.svc
        .select_attempt(&w.lead, &selection(Some(&id), None))
        .await
        .unwrap();
    current(&w, &t).await.0
}

#[tokio::test]
async fn the_selection_carries_the_handoff_the_attempt_names() {
    for session in [Some(job(0)), None] {
        let body = selected_body_naming_the_older_handoff(session.clone()).await;
        assert!(
            body.ends_with("## Done\nnamed by the attempt"),
            "{session:?}: {body}"
        );
    }
}

#[tokio::test]
async fn a_group_older_than_the_tasks_newest_takes_no_selection() {
    let w = world().await;
    let (t, ids) = finished_group(&w, &[Verdict::Accept]).await;
    w.svc
        .select_attempt(&w.lead, &selection(Some(&ids[0]), None))
        .await
        .unwrap();
    // A second group, on the chosen attempt's commit, finishes unselected.
    w.clock.advance(MINUTE);
    let mut g2 = new_group(&t, &gid(2), &["pi"]);
    g2.base_commit = commit(0);
    w.svc.create_group(&w.lead, &g2).await.unwrap();
    let none = selection(None, Some(&[&[&ids[0]]]));
    // Refused while the newer group is open, and after it ends.
    let err = w.svc.select_attempt(&w.lead, &none).await.unwrap_err();
    assert!(
        err.to_string()
            .ends_with(&format!("select on {} once it ends", gid(2))),
        "{err}"
    );
    claim(&w, &w.pi, &t, &gid(2), 0, &job(1)).await.unwrap();
    release(&w, &w.pi, &t, &job(1), None, true).await.unwrap();
    assert_eq!(group_of(&w, &t).await.state, GroupState::Finished);
    let before = w.svc.get_task(&w.alice, &t).await.unwrap();
    let err = w.svc.select_attempt(&w.lead, &none).await.unwrap_err();
    assert!(
        err.to_string().ends_with(&format!("select on {}", gid(2))),
        "{err}"
    );
    let after = w.svc.get_task(&w.alice, &t).await.unwrap();
    assert_eq!(after.task.state, before.task.state);
    assert_eq!(
        after.latest_handoff.unwrap().id,
        before.latest_handoff.unwrap().id
    );
    assert_eq!(events(&w, &t, "attempt_selected").await, 1);
    // A third group abandoned before any job ran is ignored: G1 still points
    // at G2, and G2 itself takes a selection.
    create(&w, &t, &gid(3), &["pi"]).await;
    w.svc.abandon_group(&w.lead, &gid(3), "x").await.unwrap();
    let err = w.svc.select_attempt(&w.lead, &none).await.unwrap_err();
    assert!(
        err.to_string().ends_with(&format!("select on {}", gid(2))),
        "{err}"
    );
    let mut pick_g2 = selection(None, None);
    pick_g2.group = gid(2);
    w.svc.select_attempt(&w.lead, &pick_g2).await.unwrap();
}

#[tokio::test]
async fn an_older_group_is_selectable_when_a_newer_group_never_ran() {
    // 1. Newer group abandoned with no slot claimed (0 slots, 0 attempts), then
    //    another abandoned with only a canceled slot and no attempt: selecting
    //    on the older group succeeds both times. Once an attempt arrives for
    //    the canceled slot, the older group is refused.
    let w = world().await;
    let (t, ids) = finished_group(&w, &[Verdict::Accept]).await;
    create(&w, &t, &gid(2), &["pi"]).await;
    w.svc
        .abandon_group(&w.lead, &gid(2), "mistake")
        .await
        .unwrap();
    w.svc
        .select_attempt(&w.lead, &selection(Some(&ids[0]), None))
        .await
        .unwrap();

    create(&w, &t, &gid(3), &["pi", "pi"]).await;
    claim(&w, &w.pi, &t, &gid(3), 0, &job(1)).await.unwrap();
    release(&w, &w.pi, &t, &job(1), Some(JobOutcome::Canceled), false)
        .await
        .unwrap();
    w.svc
        .abandon_group(&w.lead, &gid(3), "canceled")
        .await
        .unwrap();
    w.svc
        .select_attempt(&w.lead, &selection(None, Some(&[&[&ids[0]]])))
        .await
        .unwrap();

    // An attempt upload arrives for the canceled slot; every slot is still
    // canceled, so only the attempt makes gid(3) block gid(1).
    w.svc
        .record_attempt(&w.pi, &attempt(&t, Some(&job(1)), AttemptOutcome::Failed))
        .await
        .unwrap();
    let err = w
        .svc
        .select_attempt(&w.lead, &selection(Some(&ids[0]), None))
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains(&format!("{} (abandoned)", gid(3)))
            && err.to_string().ends_with(&format!("select on {}", gid(3))),
        "{err}"
    );

    // 2. Abandoned with a claimed slot and no attempt (swept lease): refused.
    let w = world().await;
    let (t, ids) = finished_group(&w, &[Verdict::Accept]).await;
    create(&w, &t, &gid(2), &["pi"]).await;
    claim(&w, &w.pi, &t, &gid(2), 0, &job(1)).await.unwrap();
    w.svc.abandon_group(&w.lead, &gid(2), "stop").await.unwrap();
    assert_eq!(group_of(&w, &t).await.state, GroupState::Abandoning);
    sweep_after_expiry(&w).await;
    assert_eq!(
        states(&w, &t).await,
        (GroupState::Abandoned, vec![SlotState::Claimed])
    );
    conflict(
        w.svc
            .select_attempt(&w.lead, &selection(Some(&ids[0]), None))
            .await,
        &format!("{} (abandoned)", gid(2)),
    );

    // 3. Abandoned with an ended slot and no attempt: refused.
    let w = world().await;
    let (t, ids) = finished_group(&w, &[Verdict::Accept]).await;
    create(&w, &t, &gid(2), &["pi"]).await;
    claim(&w, &w.pi, &t, &gid(2), 0, &job(1)).await.unwrap();
    w.svc.abandon_group(&w.lead, &gid(2), "stop").await.unwrap();
    release(&w, &w.pi, &t, &job(1), None, true).await.unwrap();
    assert_eq!(
        states(&w, &t).await,
        (GroupState::Abandoned, vec![SlotState::Ended])
    );
    conflict(
        w.svc
            .select_attempt(&w.lead, &selection(Some(&ids[0]), None))
            .await,
        &format!("{} (abandoned)", gid(2)),
    );

    // 4. Abandoned with a replaced slot and no attempt: refused.
    let w = world().await;
    let (t, ids) = finished_group(&w, &[Verdict::Accept]).await;
    create(&w, &t, &gid(2), &["pi"]).await;
    claim(&w, &w.pi, &t, &gid(2), 0, &job(1)).await.unwrap();
    release(&w, &w.pi, &t, &job(1), Some(JobOutcome::Canceled), false)
        .await
        .unwrap();
    w.svc
        .add_group_jobs(&w.lead, &gid(2), "r1", &["pi".into()], Some(&job(1)))
        .await
        .unwrap();
    w.svc.abandon_group(&w.lead, &gid(2), "stop").await.unwrap();
    assert_eq!(
        states(&w, &t).await,
        (GroupState::Abandoned, vec![SlotState::Replaced])
    );
    conflict(
        w.svc
            .select_attempt(&w.lead, &selection(Some(&ids[0]), None))
            .await,
        &format!("{} (abandoned)", gid(2)),
    );
}

#[tokio::test]
async fn add_group_jobs_refuses_to_reopen_an_older_finished_group() {
    let w = world().await;
    let (t, _) = finished_group(&w, &[Verdict::Accept]).await;
    // A newer group abandoned before any job ran does not block reopening.
    create(&w, &t, &gid(2), &["pi"]).await;
    w.svc
        .abandon_group(&w.lead, &gid(2), "mistake")
        .await
        .unwrap();
    w.svc
        .add_group_jobs(&w.lead, &gid(1), "r1", &["pi".into()], None)
        .await
        .unwrap();
    claim(&w, &w.pi, &t, &gid(1), 1, &job(1)).await.unwrap();
    release(&w, &w.pi, &t, &job(1), None, true).await.unwrap();
    assert_eq!(
        w.svc
            .get_group(&w.alice, &gid(1))
            .await
            .unwrap()
            .group
            .state,
        GroupState::Finished
    );

    // A newer finished group blocks reopening the older finished group.
    create(&w, &t, &gid(3), &["pi"]).await;
    claim(&w, &w.pi, &t, &gid(3), 0, &job(2)).await.unwrap();
    release(&w, &w.pi, &t, &job(2), None, true).await.unwrap();
    assert_eq!(group_of(&w, &t).await.state, GroupState::Finished);
    conflict(
        w.svc
            .add_group_jobs(&w.lead, &gid(1), "r2", &["pi".into()], None)
            .await,
        &format!("{} (finished)", gid(3)),
    );

    // A newer abandoned group with an ended slot and no attempt also blocks.
    let w = world().await;
    let (t, _) = finished_group(&w, &[Verdict::Accept]).await;
    create(&w, &t, &gid(2), &["pi"]).await;
    claim(&w, &w.pi, &t, &gid(2), 0, &job(1)).await.unwrap();
    w.svc.abandon_group(&w.lead, &gid(2), "stop").await.unwrap();
    release(&w, &w.pi, &t, &job(1), None, true).await.unwrap();
    conflict(
        w.svc
            .add_group_jobs(&w.lead, &gid(1), "r1", &["pi".into()], None)
            .await,
        &format!("{} (abandoned)", gid(2)),
    );
}

#[tokio::test]
async fn a_newer_group_on_another_task_does_not_block_selection() {
    let w = world().await;
    let (t1, ids) = finished_group(&w, &[Verdict::Accept]).await;
    let t2 = task(&w).await;
    w.clock.advance(MINUTE);
    create(&w, &t2, &gid(2), &["pi"]).await;
    // T2 has a newer group, which must not block T1's selection or reopen.
    w.svc
        .add_group_jobs(&w.lead, &gid(1), "r1", &["pi".into()], None)
        .await
        .unwrap();
    claim(&w, &w.pi, &t1, &gid(1), 1, &job(1)).await.unwrap();
    release(&w, &w.pi, &t1, &job(1), None, true).await.unwrap();
    w.svc
        .select_attempt(&w.lead, &selection(Some(&ids[0]), None))
        .await
        .unwrap();
}

#[tokio::test]
async fn newer_group_and_task_group_follow_insertion_order() {
    // 1. Two groups created in the same millisecond with ids in reverse order.
    let w = world().await;
    let t = task(&w).await;
    assert!(gid(2) > gid(1));
    create(&w, &t, &gid(2), &["pi"]).await;
    claim(&w, &w.pi, &t, &gid(2), 0, &job(1)).await.unwrap();
    release(&w, &w.pi, &t, &job(1), None, true).await.unwrap();
    create(&w, &t, &gid(1), &["pi"]).await;
    claim(&w, &w.pi, &t, &gid(1), 0, &job(2)).await.unwrap();
    release(&w, &w.pi, &t, &job(2), None, true).await.unwrap();
    // get_task and select_attempt agree that gid(1) is the newest group.
    assert_eq!(group_of(&w, &t).await.id, gid(1));
    let mut pick_old = selection(None, None);
    pick_old.group = gid(2);
    let err = w.svc.select_attempt(&w.lead, &pick_old).await.unwrap_err();
    assert!(
        err.to_string().ends_with(&format!("select on {}", gid(1))),
        "{err}"
    );
    w.svc
        .select_attempt(&w.lead, &selection(None, None))
        .await
        .unwrap();

    // 2. Three groups with ids in reverse order and a clock step back:
    //    gid(9) at START, gid(8) at START + 1m, gid(7) at START - 1m.
    //    rowid puts gid(7) newest, while both created_at and id put gid(8)
    //    ahead of gid(7).
    let w = world().await;
    let t = task(&w).await;
    assert!(gid(9) > gid(8) && gid(8) > gid(7));
    create(&w, &t, &gid(9), &["pi"]).await;
    claim(&w, &w.pi, &t, &gid(9), 0, &job(1)).await.unwrap();
    release(&w, &w.pi, &t, &job(1), None, true).await.unwrap();

    w.clock.set(START + MINUTE);
    create(&w, &t, &gid(8), &["pi"]).await;
    claim(&w, &w.pi, &t, &gid(8), 0, &job(2)).await.unwrap();
    release(&w, &w.pi, &t, &job(2), None, true).await.unwrap();

    w.clock.set(START - MINUTE);
    create(&w, &t, &gid(7), &["pi"]).await;
    claim(&w, &w.pi, &t, &gid(7), 0, &job(3)).await.unwrap();
    release(&w, &w.pi, &t, &job(3), None, true).await.unwrap();

    assert_eq!(group_of(&w, &t).await.id, gid(7));
    let mut pick = selection(None, None);
    pick.group = gid(9);
    let err = w.svc.select_attempt(&w.lead, &pick).await.unwrap_err();
    assert!(
        err.to_string().ends_with(&format!("select on {}", gid(7))),
        "{err}"
    );
    pick.group = gid(8);
    let err = w.svc.select_attempt(&w.lead, &pick).await.unwrap_err();
    assert!(
        err.to_string().ends_with(&format!("select on {}", gid(7))),
        "{err}"
    );
    pick.group = gid(7);
    w.svc.select_attempt(&w.lead, &pick).await.unwrap();
}

#[tokio::test]
async fn a_newer_group_handoff_does_not_keep_the_selection_handoff_from_being_replaced() {
    let w = world().await;
    let (t, ids) = finished_group(&w, &[Verdict::Accept]).await;
    w.svc
        .select_attempt(&w.lead, &selection(Some(&ids[0]), None))
        .await
        .unwrap();
    // A handoff naming the group's job arrives after the selection. It is a
    // group handoff, so the selection's handoff is still the current one.
    w.clock.advance(MINUTE);
    w.svc
        .claim_task_with_handoff(&w.alice, &t, None, None)
        .await
        .unwrap();
    let late = w
        .svc
        .release_task(
            &w.alice,
            &t,
            Some(TaskState::Review),
            None,
            Some(&handoff(&job(0), "## Done\nlate")),
            false,
        )
        .await;
    late.unwrap();
    let ack = w
        .svc
        .select_attempt(&w.lead, &selection(None, None))
        .await
        .unwrap();
    assert!(ack.handoff_id.is_some());
    let h = w
        .svc
        .get_task(&w.alice, &t)
        .await
        .unwrap()
        .latest_handoff
        .unwrap();
    assert_eq!(Some(&h.id), ack.handoff_id.as_ref());
    assert_eq!(h.code.unwrap().commit, BASE);
}

#[tokio::test]
async fn a_group_that_never_ran_names_the_earlier_group_that_selects() {
    // G1 is finished and takes a selection. G2 is created after it and
    // abandoned before any job ran, so it never ran: `get_task` shows G2,
    // which takes no selection, and the refusal must say where G1 goes.
    let w = world().await;
    let (t, ids) = finished_group(&w, &[Verdict::Accept]).await;
    w.svc
        .select_attempt(&w.lead, &selection(Some(&ids[0]), None))
        .await
        .unwrap();
    create(&w, &t, &gid(2), &["pi"]).await;
    w.svc
        .abandon_group(&w.lead, &gid(2), "mistake")
        .await
        .unwrap();
    assert_eq!(group_of(&w, &t).await.id, gid(2));
    assert_eq!(group_of(&w, &t).await.state, GroupState::Abandoned);
    let mut pick = selection(Some(&ids[0]), None);
    pick.group = gid(2);
    let err = w.svc.select_attempt(&w.lead, &pick).await.unwrap_err();
    assert!(
        err.to_string()
            .ends_with(&format!("group {} (finished) takes a selection", gid(1))),
        "{err}"
    );
    // The earlier group does take a selection.
    w.svc
        .select_attempt(&w.lead, &selection(Some(&ids[0]), None))
        .await
        .unwrap();

    // With no earlier group to point at, the message says nothing more.
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, &gid(1), &["pi"]).await;
    w.svc
        .abandon_group(&w.lead, &gid(1), "mistake")
        .await
        .unwrap();
    let mut pick = selection(None, None);
    pick.group = gid(1);
    let err = w.svc.select_attempt(&w.lead, &pick).await.unwrap_err();
    assert!(
        err.to_string()
            .ends_with("was abandoned with no attempt; there is nothing to select"),
        "{err}"
    );

    // Scenario 1A: G2 was abandoned with an ended slot and no attempt yet, so
    // G2 itself blocks selection on G1. Selecting on G2 must not point at G1.
    let w = world().await;
    let (t, ids) = finished_group(&w, &[Verdict::Accept]).await;
    create(&w, &t, &gid(2), &["pi"]).await;
    claim(&w, &w.pi, &t, &gid(2), 0, &job(1)).await.unwrap();
    w.svc.abandon_group(&w.lead, &gid(2), "stop").await.unwrap();
    release(&w, &w.pi, &t, &job(1), None, true).await.unwrap();
    let mut pick = selection(Some(&ids[0]), None);
    pick.group = gid(2);
    let err = w.svc.select_attempt(&w.lead, &pick).await.unwrap_err();
    assert!(
        err.to_string()
            .ends_with("was abandoned with no attempt; there is nothing to select"),
        "{err}"
    );

    // Scenario 1B: G3 never ran, but intervening G2 ran a slot and has no
    // attempt yet, so G2 blocks selection on G1. Selecting on G3 must not
    // point at G1.
    create(&w, &t, &gid(3), &["pi"]).await;
    w.svc
        .abandon_group(&w.lead, &gid(3), "mistake")
        .await
        .unwrap();
    let mut pick = selection(Some(&ids[0]), None);
    pick.group = gid(3);
    let err = w.svc.select_attempt(&w.lead, &pick).await.unwrap_err();
    assert!(
        err.to_string()
            .ends_with("was abandoned with no attempt; there is nothing to select"),
        "{err}"
    );
}

#[tokio::test]
async fn list_groups_orders_by_insertion_order() {
    // Inserted gid(2), gid(3), gid(1), with created_at START, START + 2m and
    // START + 1m: `created_at DESC, id DESC` would list them
    // [gid(3), gid(1), gid(2)] and `id DESC` [gid(3), gid(2), gid(1)], neither
    // of which is insertion order.
    let w = world().await;
    let t = task(&w).await;
    // One group at a time: `create_group` needs the task's group to be over.
    for (id, at, job) in [
        (gid(2), START, job(1)),
        (gid(3), START + 2 * MINUTE, job(2)),
        (gid(1), START + MINUTE, job(3)),
    ] {
        w.clock.set(at);
        create(&w, &t, &id, &["pi"]).await;
        claim(&w, &w.pi, &t, &id, 0, &job).await.unwrap();
        release(&w, &w.pi, &t, &job, None, true).await.unwrap();
    }
    let list = w
        .svc
        .list_groups(&w.alice, None, None, None)
        .await
        .unwrap()
        .into_iter()
        .map(|g| g.id)
        .collect::<Vec<_>>();
    assert_eq!(list, [gid(1), gid(3), gid(2)]);

    // Two groups created in the same millisecond, ids out of order: the row id
    // still decides.
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, &gid(2), &["pi"]).await;
    w.svc.abandon_group(&w.lead, &gid(2), "stop").await.unwrap();
    create(&w, &t, &gid(1), &["pi"]).await;
    let list = w
        .svc
        .list_groups(&w.alice, None, Some(&t), None)
        .await
        .unwrap()
        .into_iter()
        .map(|g| g.id)
        .collect::<Vec<_>>();
    assert_eq!(list, [gid(1), gid(2)]);
}

#[tokio::test]
async fn add_group_jobs_refusing_an_older_finished_group_says_what_to_do_next() {
    // A newer finished group: the next step is a selection on it.
    let w = world().await;
    let (t, _) = finished_group(&w, &[Verdict::Accept]).await;
    create(&w, &t, &gid(2), &["pi"]).await;
    claim(&w, &w.pi, &t, &gid(2), 0, &job(1)).await.unwrap();
    release(&w, &w.pi, &t, &job(1), None, true).await.unwrap();
    conflict(
        w.svc
            .add_group_jobs(&w.lead, &gid(1), "r1", &["pi".into()], None)
            .await,
        &format!(
            "{} (finished); group {} cannot reopen because its attempts could not be \
             selected; select on {}",
            gid(2),
            gid(1),
            gid(2)
        ),
    );

    // A newer group abandoned with an ended slot and no attempt: the next step
    // is its attempt, or a new group.
    let w = world().await;
    let (t, _) = finished_group(&w, &[Verdict::Accept]).await;
    create(&w, &t, &gid(2), &["pi"]).await;
    claim(&w, &w.pi, &t, &gid(2), 0, &job(1)).await.unwrap();
    w.svc.abandon_group(&w.lead, &gid(2), "stop").await.unwrap();
    release(&w, &w.pi, &t, &job(1), None, true).await.unwrap();
    assert_eq!(
        states(&w, &t).await,
        (GroupState::Abandoned, vec![SlotState::Ended])
    );
    conflict(
        w.svc
            .add_group_jobs(&w.lead, &gid(1), "r1", &["pi".into()], None)
            .await,
        &format!(
            "{} (abandoned); group {} cannot reopen because its attempts could not be selected; \
             select on {} once its attempt arrives, or start a new group",
            gid(2),
            gid(1),
            gid(2)
        ),
    );

    // A newer open group: the next step names it.
    let w = world().await;
    let (t, _) = finished_group(&w, &[Verdict::Accept]).await;
    create(&w, &t, &gid(2), &["pi"]).await;
    conflict(
        w.svc
            .add_group_jobs(&w.lead, &gid(1), "r1", &["pi".into()], None)
            .await,
        &format!(
            "{} (open); group {} cannot reopen; select on {} once it ends",
            gid(2),
            gid(1),
            gid(2)
        ),
    );
}

/// AB-4670: a selection handoff is composed by the server from the chosen
/// attempt's handoff and written as the lead. A drop line in a held worker's
/// handoff is carried into its body as text, and the handoff does not drop
/// a role (docs/design.md, "Resuming a parked role job").
#[tokio::test]
async fn a_selection_handoff_never_drops_a_role() {
    let w = world().await;
    let held = w
        .svc
        .set_actor_intake("alice", Some("pi-local"), "held")
        .await
        .unwrap();
    assert!(held.is_held());
    let t = task(&w).await;
    create(&w, &t, &gid(1), &["pi"]).await;
    claim(&w, &held, &t, &gid(1), 0, &job(0)).await.unwrap();
    let line = autobahn_types::experiment::DROP_ROLE_LINE;
    let mut h = handoff(&job(0), &format!("## Done\nwork\n{line}\n"));
    h.code.as_mut().unwrap().commit = commit(0);
    let code = h.code.clone();
    w.svc
        .release_task_job(
            &held,
            &t,
            Some(TaskState::Review),
            None,
            Some(&h),
            false,
            Some(&job(0)),
            None,
        )
        .await
        .unwrap();
    let mut a = attempt(&t, Some(&job(0)), AttemptOutcome::Succeeded);
    a.code = code;
    let id = w.svc.record_attempt(&held, &a).await.unwrap().id;
    w.svc
        .review_attempt(&w.lead, &t, &id, &review(Verdict::Accept))
        .await
        .unwrap();
    w.svc
        .select_attempt(&w.lead, &selection(Some(&id), None))
        .await
        .unwrap();
    let stored = w.svc.list_handoffs(&w.alice, &t, 1).await.unwrap();
    assert!(stored[0].group.is_none(), "{:?}", stored[0]);
    assert_eq!(stored[0].author, w.lead.display);
    assert!(
        autobahn_types::experiment::has_drop_role_line(&stored[0].body),
        "{:?}",
        stored[0].body
    );
    assert!(!stored[0].drops_role, "{:?}", stored[0]);
}

// ---- group_jobs.ended_at (AB-4043) -----------------------------------------

/// Each slot's `ended_at`, by slot number.
async fn ended_at(svc: &Service, group: &str) -> Vec<Option<i64>> {
    sqlx::query_scalar("SELECT ended_at FROM group_jobs WHERE group_id = ? ORDER BY slot")
        .bind(group)
        .fetch_all(svc.pool())
        .await
        .unwrap()
}

/// Every writer of `group_jobs.state` sets `ended_at` when the slot first
/// leaves `planned` or `claimed` for `ended`, `canceled` or `replaced`, and
/// no other move sets or changes it (docs/pipeline.md section 3.2).
#[tokio::test]
async fn every_slot_writer_sets_ended_at_on_the_first_end_only() {
    let w = world().await;
    let t = task(&w).await;
    let g = gid(1);
    // create_group: planned slots, no end.
    create(&w, &t, &g, &["pi", "pi", "pi", "pi", "pi", "pi"]).await;
    assert_eq!(ended_at(&w.svc, &g).await, [None; 6]);

    // fill_slot (claim), then release_slot's return to planned: no end.
    claim(&w, &w.pi, &t, &g, 0, &job(1)).await.unwrap();
    assert_eq!(ended_at(&w.svc, &g).await[0], None);
    release(&w, &w.pi, &t, &job(1), Some(JobOutcome::NotStarted), false)
        .await
        .unwrap();
    assert_eq!(group_of(&w, &t).await.slots[0].state, SlotState::Planned);
    assert_eq!(ended_at(&w.svc, &g).await[0], None);

    // release_slot, a release with a handoff: ended.
    claim(&w, &w.pi, &t, &g, 0, &job(2)).await.unwrap();
    w.clock.advance(MINUTE);
    let t_released = w.clock.now();
    release(&w, &w.pi, &t, &job(2), None, true).await.unwrap();

    // release_slot, job_outcome canceled: canceled.
    claim(&w, &w.pi, &t, &g, 1, &job(3)).await.unwrap();
    w.clock.advance(MINUTE);
    let t_canceled = w.clock.now();
    release(&w, &w.pi, &t, &job(3), Some(JobOutcome::Canceled), false)
        .await
        .unwrap();

    // end_job_slot from write_handoff naming the job; the release after it
    // leaves the ended slot alone.
    claim(&w, &w.pi, &t, &g, 2, &job(4)).await.unwrap();
    w.clock.advance(MINUTE);
    let t_handoff = w.clock.now();
    w.svc
        .write_handoff(&w.pi, &t, &handoff(&job(4), "## Done\nwork"))
        .await
        .unwrap();
    w.clock.advance(MINUTE);
    release(&w, &w.pi, &t, &job(4), None, true).await.unwrap();

    // end_job_slot from record_attempt.
    claim(&w, &w.pi, &t, &g, 3, &job(5)).await.unwrap();
    w.clock.advance(MINUTE);
    let t_attempt = w.clock.now();
    w.svc
        .record_attempt(&w.pi, &attempt(&t, Some(&job(5)), AttemptOutcome::Failed))
        .await
        .unwrap();
    w.clock.advance(MINUTE);
    release(&w, &w.pi, &t, &job(5), None, true).await.unwrap();

    let slots: Vec<SlotState> = group_of(&w, &t)
        .await
        .slots
        .iter()
        .map(|s| s.state)
        .collect();
    assert_eq!(
        slots[..4],
        [
            SlotState::Ended,
            SlotState::Canceled,
            SlotState::Ended,
            SlotState::Ended
        ]
    );
    assert_eq!(
        ended_at(&w.svc, &g).await[..5],
        [
            Some(t_released),
            Some(t_canceled),
            Some(t_handoff),
            Some(t_attempt),
            None
        ]
    );

    // add_group_jobs with replaces, from claimed: replaced now.
    claim(&w, &w.pi, &t, &g, 4, &job(6)).await.unwrap();
    sweep_after_expiry(&w).await;
    let t_replaced = w.clock.now();
    w.svc
        .add_group_jobs(&w.lead, &g, "r1", &["pi".into()], Some(&job(6)))
        .await
        .unwrap();
    // From canceled and from ended: replaced, the end time kept.
    w.clock.advance(MINUTE);
    w.svc
        .add_group_jobs(&w.lead, &g, "r2", &["pi".into()], Some(&job(3)))
        .await
        .unwrap();
    w.svc
        .add_group_jobs(&w.lead, &g, "r3", &["pi".into()], Some(&job(5)))
        .await
        .unwrap();
    let slots: Vec<SlotState> = group_of(&w, &t)
        .await
        .slots
        .iter()
        .map(|s| s.state)
        .collect();
    assert_eq!(slots[1], SlotState::Replaced);
    assert_eq!(slots[3], SlotState::Replaced);
    assert_eq!(slots[4], SlotState::Replaced);
    // add_group_jobs' new slots (6, 7, 8) and the untouched slot 5 are
    // planned, with no end.
    assert_eq!(
        ended_at(&w.svc, &g).await,
        [
            Some(t_released),
            Some(t_canceled),
            Some(t_handoff),
            Some(t_attempt),
            Some(t_replaced),
            None,
            None,
            None,
            None
        ]
    );
}

/// A finished group that add_group_jobs reopens keeps its earlier slots'
/// end times; the new slot gets its own when it ends.
#[tokio::test]
async fn a_reopened_group_keeps_its_earlier_slots_end_times() {
    let w = world().await;
    let t = task(&w).await;
    let g = gid(1);
    create(&w, &t, &g, &["pi"]).await;
    claim(&w, &w.pi, &t, &g, 0, &job(1)).await.unwrap();
    w.clock.advance(MINUTE);
    let first = w.clock.now();
    release(&w, &w.pi, &t, &job(1), None, true).await.unwrap();
    assert_eq!(group_of(&w, &t).await.state, GroupState::Finished);

    w.clock.advance(10 * MINUTE);
    let added = w
        .svc
        .add_group_jobs(&w.lead, &g, "r1", &["claude".into()], None)
        .await
        .unwrap();
    assert_eq!(added.group.state, GroupState::Open);
    assert_eq!(ended_at(&w.svc, &g).await, [Some(first), None]);

    claim(&w, &w.claude, &t, &g, 1, &job(2)).await.unwrap();
    w.clock.advance(MINUTE);
    let second = w.clock.now();
    release(&w, &w.claude, &t, &job(2), None, true)
        .await
        .unwrap();
    assert_eq!(group_of(&w, &t).await.state, GroupState::Finished);
    assert_eq!(ended_at(&w.svc, &g).await, [Some(first), Some(second)]);
}

/// Migration 0039's backfill: a slot already `ended`, `canceled` or
/// `replaced` gets its earliest attempt's `created_at`, else the later of
/// the group's `updated_at` and its own `claimed_at`; a planned or claimed
/// slot gets none. The database is taken
/// back to before 0039 with CHANGELOG.md's rollback statements, and opening
/// it again applies 0039 to the existing rows.
#[tokio::test]
async fn migration_0039_backfills_ended_at_from_the_attempt_else_the_group() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}?mode=rwc", dir.path().join("db").display());
    let w = world_at(&url).await;
    let t = task(&w).await;
    let g = gid(1);
    create(&w, &t, &g, &["pi", "pi", "pi", "pi", "pi", "pi"]).await;
    // Slot 0 ends with an attempt, at t_attempt.
    claim(&w, &w.pi, &t, &g, 0, &job(1)).await.unwrap();
    w.clock.advance(MINUTE);
    let t_attempt = w.clock.now();
    w.svc
        .record_attempt(&w.pi, &attempt(&t, Some(&job(1)), AttemptOutcome::Failed))
        .await
        .unwrap();
    w.clock.advance(MINUTE);
    // A later attempt of the same job does not count.
    w.svc
        .record_attempt(&w.pi, &attempt(&t, Some(&job(1)), AttemptOutcome::Failed))
        .await
        .unwrap();
    release(&w, &w.pi, &t, &job(1), None, true).await.unwrap();
    // Slot 1 ends with a handoff and no attempt; slot 2 is canceled; slot 3
    // is claimed and replaced. Slot 4 stays claimed (its lease swept) and
    // slot 5 planned, so the group stays open.
    claim(&w, &w.pi, &t, &g, 1, &job(2)).await.unwrap();
    w.clock.advance(MINUTE);
    release(&w, &w.pi, &t, &job(2), None, true).await.unwrap();
    // The group's updated_at, set below: after slot 1's claim and before
    // those of slots 2 and 3, as when the group was reopened in between.
    w.clock.advance(MINUTE);
    let group_updated = w.clock.now();
    w.clock.advance(MINUTE);
    let claimed_2 = w.clock.now();
    claim(&w, &w.pi, &t, &g, 2, &job(3)).await.unwrap();
    w.clock.advance(MINUTE);
    release(&w, &w.pi, &t, &job(3), Some(JobOutcome::Canceled), false)
        .await
        .unwrap();
    let claimed_3 = w.clock.now();
    claim(&w, &w.pi, &t, &g, 3, &job(4)).await.unwrap();
    sweep_after_expiry(&w).await;
    w.svc
        .add_group_jobs(&w.lead, &g, "r1", &["pi".into()], Some(&job(4)))
        .await
        .unwrap();
    claim(&w, &w.pi, &t, &g, 4, &job(5)).await.unwrap();
    sweep_after_expiry(&w).await;
    sqlx::query("UPDATE attempt_groups SET updated_at = ? WHERE id = ?")
        .bind(group_updated)
        .bind(&g)
        .execute(w.svc.pool())
        .await
        .unwrap();
    let states: Vec<SlotState> = group_of(&w, &t)
        .await
        .slots
        .iter()
        .map(|s| s.state)
        .collect();
    assert_eq!(
        states,
        [
            SlotState::Ended,
            SlotState::Ended,
            SlotState::Canceled,
            SlotState::Replaced,
            SlotState::Claimed,
            SlotState::Planned,
            SlotState::Planned
        ]
    );
    w.svc.pool().close().await;

    // CHANGELOG.md's rollback of 0039.
    let pool = sqlx::SqlitePool::connect(&url).await.unwrap();
    for sql in [
        "ALTER TABLE group_jobs DROP COLUMN ended_at",
        "DELETE FROM _sqlx_migrations WHERE version = 39",
    ] {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    pool.close().await;

    let svc = Service::open(&url).await.unwrap();
    assert_eq!(
        ended_at(&svc, &g).await,
        [
            Some(t_attempt),
            Some(group_updated),
            Some(claimed_2),
            Some(claimed_3),
            None,
            None,
            None
        ]
    );
}
