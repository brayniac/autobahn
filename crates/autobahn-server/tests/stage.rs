//! The derived SDLC stage (docs/pipeline.md, AB-4044): one case per row of
//! the derivation table in section 2, per walked case of section 2.2 and per
//! conflict case of section 5, plus a canceled queued job on an accepted
//! task, all through the public service calls. Each case pins the stage,
//! `needs_owner` and a detail substring, so removing a row of the table (or
//! reordering the precedence) fails the case built for it.

use autobahn_server::clock::Clock;
use autobahn_server::model::{
    Actor, AgentInfo, AttemptOutcome, CodeRef, JobOutcome, NewAttempt, NewHandoff, NewReview, Task,
    TaskState, Verdict,
};
use autobahn_server::service::questions::{NewQuestion, QuestionOption};
use autobahn_server::service::stage::RESEARCH_LABELS;
use autobahn_server::service::{
    ActorSettings, GroupClaim, NewGroup, NewSelection, NewTask, Service, TaskFilter, TaskPatch,
};

/// 2026-12-25T00:00:00Z.
const T0: i64 = 1_798_156_800_000;
const MIN: i64 = 60_000;
const BASE: &str = "93d4dfc0123456789abcdef0123456789abcdef0";
const REPO: &str = "https://example.com/acme/web.git";
const EXP_A: &str = "01a251ef-0000-7000-8000-000000000001";
const EXP_B: &str = "01a251f1-0000-7000-8000-000000000002";

struct World {
    svc: Service,
    clock: Clock,
    /// A person, member of acme (project WEB).
    alice: Actor,
    /// alice's lead agent.
    lead: Actor,
    /// alice's worker agent, which jobs run as.
    pi: Actor,
    /// A held actor, whose tasks are proposed.
    papers: Actor,
}

async fn world() -> World {
    let clock = Clock::manual(T0);
    let svc = Service::open_with_clock("sqlite::memory:", clock.clone())
        .await
        .unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    let (lead, _) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    let (pi, _) = svc
        .create_token("alice", Some("pi-local"), "worker")
        .await
        .unwrap();
    let (papers, _) = svc
        .create_token_with(
            "alice",
            Some("papers"),
            "",
            ActorSettings {
                held: true,
                can_accept: false,
                can_claim: false,
            },
        )
        .await
        .unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.create_project(&alice, "acme", "WEB", "Web", "", None)
        .await
        .unwrap();
    World {
        svc,
        clock,
        alice,
        lead,
        pi,
        papers,
    }
}

async fn task_with(w: &World, title: &str, state: TaskState, labels: &[&str]) -> String {
    w.svc
        .create_task(
            &w.alice,
            NewTask {
                project: "WEB".into(),
                title: title.into(),
                state: Some(state),
                labels: labels.iter().map(|l| l.to_string()).collect(),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .reference
}

async fn task(w: &World, title: &str) -> String {
    task_with(w, title, TaskState::Ready, &[]).await
}

async fn set_state(w: &World, r: &str, state: TaskState) {
    patch(
        w,
        r,
        TaskPatch {
            state: Some(state),
            force: true,
            ..Default::default()
        },
    )
    .await;
}

async fn patch(w: &World, r: &str, p: TaskPatch) {
    w.svc.update_task(&w.alice, r, p).await.unwrap();
}

fn job(n: u32) -> String {
    format!("19a2b3c4-100-{n}-0a1b2c3d")
}

fn gid(n: u32) -> String {
    format!("g{}", job(n))
}

fn agent(session: &str) -> AgentInfo {
    AgentInfo {
        agent: "pi".into(),
        model: Some("qwen".into()),
        session_id: Some(session.into()),
        machine: None,
    }
}

fn handoff(session: &str, body: &str) -> NewHandoff {
    NewHandoff {
        body: body.into(),
        code: Some(CodeRef {
            repo: REPO.into(),
            branch: Some(format!("task/{session}")),
            commit: "abcdef1".into(),
        }),
        agent: Some(agent(session)),
    }
}

fn attempt(t: &str, job: &str, outcome: AttemptOutcome) -> NewAttempt {
    NewAttempt {
        task: t.into(),
        agent: agent(job),
        worker: Some("pi-local".into()),
        outcome,
        error: None,
        base_commit: BASE.into(),
        code: Some(CodeRef {
            repo: REPO.into(),
            branch: Some(format!("task/{job}")),
            commit: "abcdef1".into(),
        }),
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

fn review(verdict: Verdict) -> NewReview {
    NewReview {
        findings: match verdict {
            Verdict::Accept => vec![],
            Verdict::Reject => vec!["does not build".into()],
        },
        verdict,
        claims: vec![],
        corrected_handoff: None,
        corrected_by: None,
        agent: Some(AgentInfo {
            agent: "claude-code".into(),
            model: Some("claude".into()),
            session_id: None,
            machine: None,
        }),
        prompt_template: None,
        prompt_template_version: None,
        usage: None,
        usage_window: None,
        usage_omitted: None,
    }
}

fn question(text: &str) -> NewQuestion {
    NewQuestion {
        question: text.into(),
        context: None,
        options: vec![
            QuestionOption {
                id: "a".into(),
                label: "Option a".into(),
                detail: None,
            },
            QuestionOption {
                id: "b".into(),
                label: "Option b".into(),
                detail: None,
            },
        ],
        recommendation: "a".into(),
        ..Default::default()
    }
}

/// Claim `t` as the dispatched job `job(n)`.
async fn claim_job(w: &World, t: &str, n: u32) {
    w.svc
        .claim_task(&w.pi, t, None, Some(&agent(&job(n))))
        .await
        .unwrap();
}

/// Release job `n`'s lease on `t` into `state` with a handoff of `body`.
async fn release_job(w: &World, t: &str, n: u32, state: TaskState, body: &str) {
    w.svc
        .release_task_job(
            &w.pi,
            t,
            Some(state),
            None,
            Some(&handoff(&job(n), body)),
            false,
            Some(&job(n)),
            None,
        )
        .await
        .unwrap();
}

/// A job's whole run: claim, release to review with a handoff, upload the
/// attempt. Returns the attempt id.
async fn run_job(w: &World, t: &str, n: u32, outcome: AttemptOutcome) -> String {
    claim_job(w, t, n).await;
    w.clock.advance(MIN);
    release_job(w, t, n, TaskState::Review, "## Done\nwork").await;
    w.svc
        .record_attempt(&w.pi, &attempt(t, &job(n), outcome))
        .await
        .unwrap()
        .id
}

/// A task in review whose newest attempt (of job `n`) is accepted: the
/// merge gate's open position.
async fn accepted_task(w: &World, title: &str, n: u32) -> String {
    let t = task(w, title).await;
    let a = run_job(w, &t, n, AttemptOutcome::Succeeded).await;
    w.clock.advance(MIN);
    w.svc
        .review_attempt(&w.lead, &t, &a, &review(Verdict::Accept))
        .await
        .unwrap();
    t
}

/// The derived fields of `t`, through the public `get_task`.
async fn stage_of(w: &World, t: &str) -> (String, String, bool) {
    let d = w.svc.get_task(&w.alice, t).await.unwrap();
    fields(&d.task)
}

fn fields(t: &Task) -> (String, String, bool) {
    (
        t.stage.clone().expect("stage set"),
        t.stage_detail.clone().expect("stage_detail set"),
        t.needs_owner.expect("needs_owner set"),
    )
}

/// Assert stage, a detail substring and needs_owner in one line.
async fn expect(w: &World, t: &str, stage: &str, detail_has: &str, needs_owner: bool) {
    let (s, d, n) = stage_of(w, t).await;
    assert_eq!(s, stage, "stage of {t} (detail: {d:?})");
    assert!(
        d.contains(detail_has),
        "detail of {t}: {d:?} does not contain {detail_has:?}"
    );
    assert_eq!(n, needs_owner, "needs_owner of {t}");
}

// ---- rows 1-3: terminal states and the inbox --------------------------------

#[tokio::test]
async fn row_1_canceled() {
    let w = world().await;
    let t = task(&w, "to cancel").await;
    set_state(&w, &t, TaskState::Canceled).await;
    expect(&w, &t, "canceled", "", false).await;

    // 2.2: an open question on a canceled task keeps needs_owner, so the
    // Waiting band shows a question that should be withdrawn; the stage
    // stays canceled (row 1 before row 7).
    let q = task(&w, "canceled with question").await;
    w.svc
        .ask_owner(&w.lead, &q, &question("go on?"))
        .await
        .unwrap();
    set_state(&w, &q, TaskState::Canceled).await;
    expect(&w, &q, "canceled", "", true).await;
}

#[tokio::test]
async fn row_2_done() {
    let w = world().await;
    let t = task(&w, "to finish").await;
    w.svc.claim_task(&w.lead, &t, None, None).await.unwrap();
    w.svc
        .complete_task(&w.lead, &t, "did it", None, None)
        .await
        .unwrap();
    expect(&w, &t, "done", "", false).await;

    // The needs-owner label on a closed task does not set needs_owner.
    let l = task_with(&w, "closed, labelled", TaskState::Ready, &["needs-owner"]).await;
    set_state(&w, &l, TaskState::Done).await;
    expect(&w, &l, "done", "", false).await;
}

#[tokio::test]
async fn row_3_inbox() {
    let w = world().await;
    let t = w
        .svc
        .create_task(
            &w.papers,
            NewTask {
                project: "WEB".into(),
                title: "a flag".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .reference;
    w.clock.advance(5 * MIN);
    expect(&w, &t, "inbox", "proposed by alice/papers 5 min ago", false).await;
}

// ---- rows 4-5: a lead reviewing in its own session --------------------------

#[tokio::test]
async fn row_4_merge_held_by_a_lead() {
    let w = world().await;
    let t = accepted_task(&w, "accepted, lead merging", 1).await;
    w.svc.claim_task(&w.lead, &t, None, None).await.unwrap();
    w.clock.advance(2 * MIN);
    // In progress from review under a lease that is no job's, gate open.
    let (s, d, n) = stage_of(&w, &t).await;
    assert_eq!(s, "merge");
    assert!(d.contains("accepted 2 min ago"), "{d:?}");
    assert!(
        d.contains(&format!("branch task/{} unmerged", job(1))),
        "{d:?}"
    );
    assert!(!n);
}

#[tokio::test]
async fn row_5_review_held_by_a_lead() {
    let w = world().await;
    let t = task(&w, "under review by the lead").await;
    run_job(&w, &t, 1, AttemptOutcome::Succeeded).await;
    // No review yet: the gate is shut, so the lead's claim reads as review.
    w.svc.claim_task(&w.lead, &t, None, None).await.unwrap();
    expect(&w, &t, "review", "held by alice/claude-code", false).await;
}

// ---- row 6: work in hand ----------------------------------------------------

#[tokio::test]
async fn row_6_development_under_a_job() {
    let w = world().await;
    let t = task(&w, "being worked").await;
    claim_job(&w, &t, 1).await;
    expect(
        &w,
        &t,
        "development",
        "alice/pi-local holds the lease, expires in 30 min",
        false,
    )
    .await;
}

#[tokio::test]
async fn row_6_research_under_a_lease() {
    let w = world().await;
    let t = task_with(&w, "reading a paper", TaskState::Ready, &["research-read"]).await;
    claim_job(&w, &t, 1).await;
    expect(&w, &t, "research", "reading under alice/pi-local", false).await;
}

#[tokio::test]
async fn a_resumed_experiment_is_development_not_measuring() {
    // Section 5: work in hand wins over parked. claim_task leaves a blocked
    // task blocked, so the live lease alone puts it in row 6.
    let w = world().await;
    let t = task_with(&w, "resumed experiment", TaskState::Ready, &["experiment"]).await;
    claim_job(&w, &t, 1).await;
    release_job(
        &w,
        &t,
        1,
        TaskState::Blocked,
        &format!("parked\nautobahn-park: systemslab {EXP_A}\n"),
    )
    .await;
    expect(&w, &t, "measuring", "waiting on experiment", false).await;
    claim_job(&w, &t, 2).await;
    let d = w.svc.get_task(&w.alice, &t).await.unwrap();
    assert_eq!(d.task.state, "blocked");
    expect(&w, &t, "development", "holds the lease", false).await;
}

// ---- row 7: needs-you -------------------------------------------------------

#[tokio::test]
async fn row_7_blocked_on_a_person() {
    let w = world().await;
    let t = task(&w, "waiting on a person").await;
    patch(
        &w,
        &t,
        TaskPatch {
            state: Some(TaskState::Blocked),
            blocked_on: Some("person".into()),
            ..Default::default()
        },
    )
    .await;
    w.clock.advance(10 * MIN);
    expect(&w, &t, "needs-you", "blocked on a person for 10 min", false).await;
}

#[tokio::test]
async fn row_7_blocked_with_the_wait_unset() {
    let w = world().await;
    let t = task(&w, "blocked, wait unset").await;
    set_state(&w, &t, TaskState::Blocked).await;
    expect(&w, &t, "needs-you", "blocked on a person", false).await;
}

#[tokio::test]
async fn a_needs_owner_label_without_a_question_keeps_the_stage() {
    // The lead converts such a task (AB-3986); needs_owner carries it.
    let w = world().await;
    let t = task_with(&w, "owner decides", TaskState::Ready, &["needs-owner"]).await;
    expect(&w, &t, "ready", "ready for", true).await;
}

// ---- rows 8-9: the rest of blocked ------------------------------------------

#[tokio::test]
async fn row_8_measuring() {
    let w = world().await;
    let t = task_with(&w, "parked experiment", TaskState::Ready, &["experiment"]).await;
    claim_job(&w, &t, 1).await;
    release_job(
        &w,
        &t,
        1,
        TaskState::Blocked,
        &format!("parked\nautobahn-park: systemslab {EXP_A}\nautobahn-park: systemslab {EXP_B}\n"),
    )
    .await;
    // The parked release set blocked_on external; park lines put it in
    // measuring, not blocked (row 8 before row 9 reads them first).
    expect(
        &w,
        &t,
        "measuring",
        &format!("waiting on experiment {EXP_A} +1 more"),
        false,
    )
    .await;
}

#[tokio::test]
async fn parked_experiment_marked_person_is_needs_you() {
    // Section 5 / 2.2: the explicit person marker outranks the park lines.
    let w = world().await;
    let t = task_with(
        &w,
        "parked, person must act",
        TaskState::Ready,
        &["experiment"],
    )
    .await;
    claim_job(&w, &t, 1).await;
    release_job(
        &w,
        &t,
        1,
        TaskState::Blocked,
        &format!("parked\nautobahn-park: systemslab {EXP_A}\n"),
    )
    .await;
    patch(
        &w,
        &t,
        TaskPatch {
            blocked_on: Some("person".into()),
            ..Default::default()
        },
    )
    .await;
    expect(&w, &t, "needs-you", "blocked on a person", false).await;
}

#[tokio::test]
async fn parked_experiment_with_the_wait_cleared_stays_measuring() {
    // 2.2: row 7's "not parked" keeps a parked experiment whose blocked_on
    // was never set (or was cleared) in measuring.
    let w = world().await;
    let t = task_with(
        &w,
        "parked, wait cleared",
        TaskState::Ready,
        &["experiment"],
    )
    .await;
    claim_job(&w, &t, 1).await;
    release_job(
        &w,
        &t,
        1,
        TaskState::Blocked,
        &format!("parked\nautobahn-park: systemslab {EXP_A}\n"),
    )
    .await;
    patch(
        &w,
        &t,
        TaskPatch {
            blocked_on: Some("".into()),
            ..Default::default()
        },
    )
    .await;
    expect(
        &w,
        &t,
        "measuring",
        &format!("waiting on experiment {EXP_A}"),
        false,
    )
    .await;
}

#[tokio::test]
async fn row_9_blocked_on_external() {
    let w = world().await;
    let t = task(&w, "waiting on a backfill").await;
    patch(
        &w,
        &t,
        TaskPatch {
            state: Some(TaskState::Blocked),
            blocked_on: Some("external".into()),
            ..Default::default()
        },
    )
    .await;
    w.clock.advance(3 * MIN);
    expect(&w, &t, "blocked", "blocked on external for 3 min", false).await;
}

// ---- rows 10-11: review, split by the merge gate ----------------------------

#[tokio::test]
async fn row_10_merge() {
    let w = world().await;
    let t = accepted_task(&w, "accepted, unmerged", 1).await;
    w.clock.advance(7 * MIN);
    let (s, d, n) = stage_of(&w, &t).await;
    assert_eq!(s, "merge");
    assert!(d.contains("accepted 7 min ago"), "{d:?}");
    assert!(
        d.contains(&format!("branch task/{} unmerged", job(1))),
        "{d:?}"
    );
    assert!(!n);
}

#[tokio::test]
async fn row_11_review() {
    let w = world().await;
    // No attempt at all.
    let bare = task(&w, "review, nothing recorded").await;
    set_state(&w, &bare, TaskState::Review).await;
    expect(&w, &bare, "review", "in review, no attempt recorded", false).await;

    // An unreviewed attempt.
    let t = task(&w, "awaiting review").await;
    run_job(&w, &t, 1, AttemptOutcome::Succeeded).await;
    w.clock.advance(2 * MIN);
    expect(
        &w,
        &t,
        "review",
        "attempt by pi awaits review (2 min ago)",
        false,
    )
    .await;
}

// ---- rows 12-14: research, ready, backlog -----------------------------------

#[tokio::test]
async fn row_12_research_labels() {
    let w = world().await;
    for label in RESEARCH_LABELS {
        let t = task_with(&w, &format!("{label} task"), TaskState::Ready, &[label]).await;
        expect(&w, &t, "research", "queued", false).await;
    }
    let t = task_with(&w, "design in backlog", TaskState::Backlog, &["design"]).await;
    expect(&w, &t, "research", "", false).await;
}

#[tokio::test]
async fn row_13_ready() {
    let w = world().await;
    let t = task(&w, "ready").await;
    w.clock.advance(4 * MIN);
    expect(&w, &t, "ready", "ready for 4 min", false).await;
}

#[tokio::test]
async fn row_14_backlog() {
    let w = world().await;
    let t = task_with(&w, "an idea", TaskState::Backlog, &[]).await;
    let (s, d, n) = stage_of(&w, &t).await;
    assert_eq!((s.as_str(), d.as_str(), n), ("backlog", "", false));
}

// ---- 2.2: leases that lapse -------------------------------------------------

#[tokio::test]
async fn an_expired_lease_reads_development_until_swept() {
    let w = world().await;
    let t = task(&w, "worker died").await;
    claim_job(&w, &t, 1).await;
    w.clock.advance(31 * MIN);
    expect(
        &w,
        &t,
        "development",
        "lease of alice/pi-local expired 1 min ago",
        false,
    )
    .await;
    w.svc.sweep_expired_leases().await.unwrap();
    expect(&w, &t, "ready", "ready for", false).await;
}

#[tokio::test]
async fn a_swept_lease_from_review_reads_review() {
    let w = world().await;
    let t = task(&w, "reviewer died").await;
    run_job(&w, &t, 1, AttemptOutcome::Succeeded).await;
    w.svc.claim_task(&w.lead, &t, None, None).await.unwrap();
    w.clock.advance(31 * MIN);
    w.svc.sweep_expired_leases().await.unwrap();
    expect(&w, &t, "review", "attempt by pi awaits review", false).await;
}

// ---- 2.2: rejection and failure ---------------------------------------------

#[tokio::test]
async fn a_rejected_attempt_reads_review_then_ready() {
    let w = world().await;
    let t = task(&w, "rejected").await;
    let a = run_job(&w, &t, 1, AttemptOutcome::Succeeded).await;
    w.svc
        .review_attempt(&w.lead, &t, &a, &review(Verdict::Reject))
        .await
        .unwrap();
    w.clock.advance(2 * MIN);
    // Left in review.
    expect(
        &w,
        &t,
        "review",
        "rejected 2 min ago, awaiting rework",
        false,
    )
    .await;
    // Sent back to ready.
    set_state(&w, &t, TaskState::Ready).await;
    expect(&w, &t, "ready", "rework after rejection", false).await;
}

#[tokio::test]
async fn a_failed_newest_attempt_in_ready() {
    let w = world().await;
    let t = task(&w, "failed attempt").await;
    claim_job(&w, &t, 1).await;
    w.svc
        .record_attempt(&w.pi, &attempt(&t, &job(1), AttemptOutcome::Failed))
        .await
        .unwrap();
    release_job(&w, &t, 1, TaskState::Ready, "## Done\nnothing").await;
    w.clock.advance(5 * MIN);
    expect(&w, &t, "ready", "newest attempt failed 5 min ago", false).await;
}

// ---- 2.2 and section 5: groups ----------------------------------------------

async fn create_group(w: &World, t: &str, n: u32, workers: &[&str]) {
    w.svc
        .create_group(
            &w.lead,
            &NewGroup {
                task: t.into(),
                group: gid(n),
                repo: REPO.into(),
                base_commit: BASE.into(),
                handoff_id: None,
                prompt_sha256: "a".repeat(64),
                task_text_sha256: "b".repeat(64),
                workers: workers.iter().map(|w| w.to_string()).collect(),
            },
        )
        .await
        .unwrap();
}

/// Run slot `slot` of group `n` on `t` as job `n * 10 + slot`: claim, upload
/// the attempt, release to review. Returns the attempt id.
async fn run_slot(w: &World, t: &str, n: u32, slot: i64) -> String {
    let j = job(n * 10 + slot as u32);
    w.svc
        .claim_task_in(
            &w.pi,
            t,
            None,
            Some(&agent(&j)),
            Some(&GroupClaim {
                group: gid(n),
                slot,
            }),
        )
        .await
        .unwrap();
    let a = w
        .svc
        .record_attempt(&w.pi, &attempt(t, &j, AttemptOutcome::Succeeded))
        .await
        .unwrap();
    w.svc
        .release_task_job(
            &w.pi,
            t,
            Some(TaskState::Review),
            None,
            Some(&handoff(&j, "## Done\nwork")),
            false,
            Some(&j),
            None,
        )
        .await
        .unwrap();
    a.id
}

#[tokio::test]
async fn a_group_between_slots_is_development() {
    let w = world().await;
    let t = task(&w, "group running").await;
    create_group(&w, &t, 1, &["pi", "pi"]).await;
    run_slot(&w, &t, 1, 0).await;
    // One slot ended, the next planned: the open group alone is work in
    // hand, whatever the task state says.
    expect(&w, &t, "development", "1 of 2 done", false).await;
}

#[tokio::test]
async fn a_canceled_slot_is_not_in_the_slot_total() {
    let w = world().await;
    let t = task(&w, "group with a canceled slot").await;
    create_group(&w, &t, 1, &["pi", "pi", "pi"]).await;
    run_slot(&w, &t, 1, 0).await;
    let j = job(11);
    w.svc
        .claim_task_in(
            &w.pi,
            &t,
            None,
            Some(&agent(&j)),
            Some(&GroupClaim {
                group: gid(1),
                slot: 1,
            }),
        )
        .await
        .unwrap();
    w.svc
        .release_task_job(
            &w.pi,
            &t,
            Some(TaskState::Review),
            None,
            None,
            false,
            Some(&j),
            Some(JobOutcome::Canceled),
        )
        .await
        .unwrap();
    expect(&w, &t, "development", "1 of 2 done", false).await;
}

#[tokio::test]
async fn an_abandoned_group_without_a_selection_is_review() {
    let w = world().await;
    let t = task(&w, "group abandoned").await;
    create_group(&w, &t, 1, &["pi", "pi"]).await;
    run_slot(&w, &t, 1, 0).await;
    w.svc
        .abandon_group(&w.lead, &gid(1), "enough")
        .await
        .unwrap();
    expect(
        &w,
        &t,
        "review",
        "group abandoned, no attempt chosen",
        false,
    )
    .await;
}

#[tokio::test]
async fn a_finished_group_without_a_selection_is_review() {
    let w = world().await;
    let t = task(&w, "group undecided").await;
    create_group(&w, &t, 1, &["pi"]).await;
    let a = run_slot(&w, &t, 1, 0).await;
    w.svc
        .review_attempt(&w.lead, &t, &a, &review(Verdict::Accept))
        .await
        .unwrap();
    // Accepted, but no selection: the gate stays shut.
    expect(&w, &t, "review", "group finished, no attempt chosen", false).await;
}

#[tokio::test]
async fn a_selection_opens_the_gate() {
    let w = world().await;
    let t = task(&w, "group decided").await;
    create_group(&w, &t, 1, &["pi"]).await;
    let a = run_slot(&w, &t, 1, 0).await;
    w.svc
        .review_attempt(&w.lead, &t, &a, &review(Verdict::Accept))
        .await
        .unwrap();
    w.svc
        .select_attempt(
            &w.lead,
            &NewSelection {
                group: gid(1),
                chosen: Some(a),
                ranking: None,
                reason: "only attempt".into(),
                agent: "claude-code".into(),
                model: "claude".into(),
            },
        )
        .await
        .unwrap();
    expect(
        &w,
        &t,
        "merge",
        "attempt of slot 0 chosen from group",
        false,
    )
    .await;
}

// ---- 2.2 and section 5: open questions --------------------------------------

#[tokio::test]
async fn a_question_on_a_running_task_keeps_its_stage() {
    let w = world().await;
    let t = task(&w, "running with a question").await;
    claim_job(&w, &t, 1).await;
    w.svc
        .ask_owner(&w.lead, &t, &question("which way?"))
        .await
        .unwrap();
    // Work in hand wins (row 6 before 7); needs_owner carries the question.
    // ask_owner adds the needs-owner label, which must not move the stage
    // either.
    expect(&w, &t, "development", "holds the lease", true).await;
}

#[tokio::test]
async fn a_question_on_an_accepted_task_in_review_wins_over_merge() {
    let w = world().await;
    let t = accepted_task(&w, "accepted with a question", 1).await;
    w.svc
        .ask_owner(&w.lead, &t, &question("merge as is?"))
        .await
        .unwrap();
    w.clock.advance(MIN);
    expect(
        &w,
        &t,
        "needs-you",
        "question #q1 open 1 min: merge as is?",
        true,
    )
    .await;
}

#[tokio::test]
async fn a_question_detail_is_one_line() {
    let w = world().await;
    let t = task(&w, "multi-line question").await;
    w.svc
        .ask_owner(&w.lead, &t, &question("first line\n\nsecond  line"))
        .await
        .unwrap();
    expect(&w, &t, "needs-you", "first line second line", true).await;
}

#[tokio::test]
async fn a_question_on_a_blocked_task() {
    let w = world().await;
    let t = task(&w, "blocked with a question").await;
    w.svc
        .ask_owner(&w.lead, &t, &question("still wanted?"))
        .await
        .unwrap();
    patch(
        &w,
        &t,
        TaskPatch {
            state: Some(TaskState::Blocked),
            blocked_on: Some("external".into()),
            ..Default::default()
        },
    )
    .await;
    expect(&w, &t, "needs-you", "question #q1", true).await;
}

// ---- section 5: the state machine outranks stale park lines -----------------

#[tokio::test]
async fn park_lines_in_review_do_not_read_measuring() {
    let w = world().await;
    let t = task_with(
        &w,
        "experiment in review",
        TaskState::Ready,
        &["experiment"],
    )
    .await;
    claim_job(&w, &t, 1).await;
    // The newest handoff carries park lines, but the task is in review: row
    // 8 requires blocked.
    release_job(
        &w,
        &t,
        1,
        TaskState::Review,
        &format!("done\nautobahn-park: systemslab {EXP_A}\n"),
    )
    .await;
    expect(&w, &t, "review", "", false).await;
}

// ---- section 5: the gate reads the newest attempt ---------------------------

#[tokio::test]
async fn a_newer_unreviewed_attempt_shuts_the_gate() {
    let w = world().await;
    let t = accepted_task(&w, "rework arrived", 1).await;
    run_job(&w, &t, 2, AttemptOutcome::Succeeded).await;
    expect(&w, &t, "review", "attempt by pi awaits review", false).await;
}

#[tokio::test]
async fn a_failed_newest_attempt_shuts_the_gate() {
    let w = world().await;
    let t = accepted_task(&w, "rework failed", 1).await;
    claim_job(&w, &t, 2).await;
    w.svc
        .record_attempt(&w.pi, &attempt(&t, &job(2), AttemptOutcome::Failed))
        .await
        .unwrap();
    release_job(&w, &t, 2, TaskState::Review, "## Done\nfailed").await;
    let (s, _, _) = stage_of(&w, &t).await;
    assert_eq!(s, "review");
}

// ---- the gate and the newest job claim --------------------------------------

#[tokio::test]
async fn a_job_claim_without_its_attempt_yet_shuts_the_gate() {
    let w = world().await;
    let t = accepted_task(&w, "rework in flight", 1).await;
    // A rework job claims and ends (release with a handoff), but its attempt
    // is not uploaded yet: the gate must not show the old accept as merge.
    claim_job(&w, &t, 2).await;
    // While it runs, a job's lease on a task claimed from review is rework
    // (row 6), not a reviewer's session (rows 4-5).
    expect(&w, &t, "development", "holds the lease", false).await;
    release_job(&w, &t, 2, TaskState::Review, "## Done\nrework").await;
    expect(
        &w,
        &t,
        "review",
        "a newer job's attempt is not yet recorded",
        false,
    )
    .await;
    // The attempt arrives: back to the normal gate reads.
    w.svc
        .record_attempt(&w.pi, &attempt(&t, &job(2), AttemptOutcome::Succeeded))
        .await
        .unwrap();
    expect(&w, &t, "review", "attempt by pi awaits review", false).await;
}

#[tokio::test]
async fn a_canceled_queued_job_does_not_shut_the_gate() {
    let w = world().await;
    let t = accepted_task(&w, "accepted, dispatch canceled", 1).await;
    expect(&w, &t, "merge", "accepted", false).await;
    // A new dispatch claims, then is canceled before its worker ran: the
    // release carries job_outcome and no handoff. The accepted task must
    // read merge again, not review-until-another-attempt.
    claim_job(&w, &t, 2).await;
    w.svc
        .release_task_job(
            &w.pi,
            &t,
            Some(TaskState::Review),
            None,
            None,
            false,
            Some(&job(2)),
            Some(JobOutcome::Canceled),
        )
        .await
        .unwrap();
    expect(&w, &t, "merge", "accepted", false).await;
}

#[tokio::test]
async fn a_forced_release_of_a_running_job_keeps_the_gate_shut() {
    let w = world().await;
    let t = accepted_task(&w, "rework force-released", 1).await;
    claim_job(&w, &t, 2).await;
    // A person takes the lease away from a running rework job without a
    // handoff: the job may still upload its attempt, so this is not a job
    // that never ran.
    w.svc
        .release_task(&w.alice, &t, Some(TaskState::Review), None, None, true)
        .await
        .unwrap();
    expect(
        &w,
        &t,
        "review",
        "a newer job's attempt is not yet recorded",
        false,
    )
    .await;
}

#[tokio::test]
async fn a_job_claim_recorded_as_a_renewal_shuts_the_gate() {
    let w = world().await;
    let t = accepted_task(&w, "rework over a plain lease", 1).await;
    // The worker actor holds a plain lease, then claims again with a job
    // id: claim_task records lease_renewed, which is still the job's claim.
    w.svc.claim_task(&w.pi, &t, None, None).await.unwrap();
    claim_job(&w, &t, 2).await;
    // An ordinary renewal of the job's own lease changes nothing.
    claim_job(&w, &t, 2).await;
    release_job(&w, &t, 2, TaskState::Review, "## Done\nrework").await;
    expect(
        &w,
        &t,
        "review",
        "a newer job's attempt is not yet recorded",
        false,
    )
    .await;
}

#[tokio::test]
async fn another_session_claim_ends_the_job_stretch() {
    let w = world().await;
    let t = accepted_task(&w, "rework lapsed, lead took over", 1).await;
    claim_job(&w, &t, 2).await;
    // The job's lease lapses unswept and a lead claims over it; the lead's
    // own release without a handoff says nothing about the job.
    w.clock.advance(31 * MIN);
    w.svc.claim_task(&w.lead, &t, None, None).await.unwrap();
    w.svc
        .release_task(&w.lead, &t, Some(TaskState::Review), None, None, false)
        .await
        .unwrap();
    expect(
        &w,
        &t,
        "review",
        "a newer job's attempt is not yet recorded",
        false,
    )
    .await;
}

#[tokio::test]
async fn only_the_first_lease_ending_event_counts() {
    let w = world().await;
    // Ended by a release with a handoff.
    let t = accepted_task(&w, "rework released, then forced", 1).await;
    claim_job(&w, &t, 2).await;
    release_job(&w, &t, 2, TaskState::Review, "## Done\nrework").await;
    // A later release with no lease and no handoff is not the job's.
    w.svc
        .release_task(&w.alice, &t, Some(TaskState::Review), None, None, true)
        .await
        .unwrap();
    expect(&w, &t, "review", "not yet recorded", false).await;

    // Ended by the sweeper: the job died without recording an attempt, and
    // the task stays in review until another attempt arrives.
    let e = accepted_task(&w, "rework expired", 3).await;
    claim_job(&w, &e, 4).await;
    w.clock.advance(31 * MIN);
    w.svc.sweep_expired_leases().await.unwrap();
    w.svc
        .release_task(&w.alice, &e, Some(TaskState::Review), None, None, true)
        .await
        .unwrap();
    expect(&w, &e, "review", "not yet recorded", false).await;
}

/// A rework job's stretch on an accepted task, then an edit by alice, then
/// a release with no lease and no handoff (not forced over anyone, so it
/// would open the gate if the stretch were still open).
#[tokio::test]
async fn a_state_change_by_update_task_ends_the_job_stretch() {
    let w = world().await;
    let t = accepted_task(&w, "rework, state changed by hand", 1).await;
    claim_job(&w, &t, 2).await;
    // The state change clears the job's lease and ends its stretch: the job
    // may still upload its attempt, so the gate stays shut.
    set_state(&w, &t, TaskState::Review).await;
    w.svc
        .release_task(&w.alice, &t, Some(TaskState::Review), None, None, true)
        .await
        .unwrap();
    expect(&w, &t, "review", "not yet recorded", false).await;
}

#[tokio::test]
async fn an_edit_without_a_state_change_does_not_end_the_job_stretch() {
    let w = world().await;
    let t = accepted_task(&w, "rework, title edited", 1).await;
    claim_job(&w, &t, 2).await;
    patch(
        &w,
        &t,
        TaskPatch {
            title: Some("rework, title edited again".into()),
            force: true,
            ..Default::default()
        },
    )
    .await;
    // The job is then canceled before its worker ran (no handoff): that
    // release is the first lease-ending event, so the claim records no
    // attempt and the accepted task reads merge again.
    w.svc
        .release_task_job(
            &w.pi,
            &t,
            Some(TaskState::Review),
            None,
            None,
            false,
            Some(&job(2)),
            Some(JobOutcome::Canceled),
        )
        .await
        .unwrap();
    expect(&w, &t, "merge", "accepted", false).await;
}

#[tokio::test]
async fn a_needs_owner_label_on_an_accepted_task_keeps_merge() {
    // The label alone does not make a task needs-you (AB-3986): an accepted
    // task in review with it is merge, flagged by needs_owner.
    let w = world().await;
    let t = accepted_task(&w, "accepted, labelled", 1).await;
    patch(
        &w,
        &t,
        TaskPatch {
            labels: Some(vec!["needs-owner".into()]),
            ..Default::default()
        },
    )
    .await;
    expect(&w, &t, "merge", "unmerged", true).await;
}

#[tokio::test]
async fn an_accepted_failed_attempt_does_not_open_the_gate() {
    let w = world().await;
    let t = task(&w, "failed but accepted").await;
    let a = run_job(&w, &t, 1, AttemptOutcome::Failed).await;
    w.svc
        .review_attempt(&w.lead, &t, &a, &review(Verdict::Accept))
        .await
        .unwrap();
    let (s, _, _) = stage_of(&w, &t).await;
    assert_eq!(s, "review");
}

// ---- the three reads --------------------------------------------------------

#[tokio::test]
async fn search_tasks_and_project_brief_carry_the_fields() {
    let w = world().await;
    let t = accepted_task(&w, "accepted", 1).await;
    let ready = task(&w, "just ready").await;

    let found = w
        .svc
        .search_tasks(
            &w.alice,
            &TaskFilter {
                project: Some("WEB".into()),
                open_only: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let by_ref = |r: &str| found.iter().find(|x| x.reference == r).unwrap().clone();
    let merged = by_ref(&t);
    assert_eq!(merged.stage.as_deref(), Some("merge"));
    assert!(merged.stage_detail.as_deref().unwrap().contains("accepted"));
    assert_eq!(merged.needs_owner, Some(false));
    assert_eq!(by_ref(&ready).stage.as_deref(), Some("ready"));

    // The brief task keeps stage and needs_owner, without the detail.
    let brief = autobahn_server::brief::TaskBrief::from(merged);
    assert_eq!(brief.stage.as_deref(), Some("merge"));
    assert_eq!(brief.needs_owner, Some(false));

    // project_brief returns stage and needs_owner only, for size.
    let b = w.svc.project_brief(&w.alice, "WEB").await.unwrap();
    let bt = b.open_tasks.iter().find(|x| x.reference == t).unwrap();
    assert_eq!(bt.stage.as_deref(), Some("merge"));
    assert_eq!(bt.needs_owner, Some(false));
    assert_eq!(bt.stage_detail, None);

    // A paged search fills the fields too.
    let (page, _) = w
        .svc
        .search_tasks_page(
            &w.alice,
            &TaskFilter {
                project: Some("WEB".into()),
                open_only: true,
                ..Default::default()
            },
            "",
        )
        .await
        .unwrap();
    assert!(
        page.iter()
            .all(|x| x.stage.is_some() && x.needs_owner.is_some())
    );
}
