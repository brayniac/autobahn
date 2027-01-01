//! AB-5332: the task's current handoff carries the newest review of the
//! attempt it belongs to (`Handoff.review`), and `search_knowledge` handoff
//! and review hits carry that attempt's verdict.

use autobahn_server::clock::Clock;
use autobahn_server::model::{
    Actor, AgentInfo, AttemptOutcome, ClaimCheck, CodeRef, DocHit, HandoffReview, KnowledgeSource,
    NewAttempt, NewHandoff, NewReview, TaskState, Verdict,
};
use autobahn_server::service::roles::Role;
use autobahn_server::service::{DocScope, GroupClaim, NewGroup, NewSelection, NewTask, Service};
use autobahn_types::{REVIEW_CUT_MARK, REVIEW_MAX_ITEM_CHARS, REVIEW_MAX_ITEMS};

const START: i64 = 1_800_000_000_000;

struct World {
    svc: Service,
    clock: Clock,
    /// Trusted member of `acme`: the lead.
    alice: Actor,
    /// Worker actor under `acme`.
    worker: Actor,
    /// Reviewer.
    bob: Actor,
}

async fn world() -> World {
    let clock = Clock::manual(START);
    let svc = Service::open_with_clock("sqlite::memory:", clock.clone())
        .await
        .unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    let (worker, _) = svc
        .create_token("alice", Some("worker-bot"), "worker")
        .await
        .unwrap();
    let bob = svc.create_user("bob", "Bob", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.add_member("acme", "bob").await.unwrap();
    svc.create_project(&alice, "acme", "WEB", "Website", "", None)
        .await
        .unwrap();
    World {
        svc,
        clock,
        alice,
        worker,
        bob,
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

fn code(commit: &str) -> Option<CodeRef> {
    Some(CodeRef {
        repo: "https://example.invalid/repo.git".into(),
        branch: Some("task/web-1".into()),
        commit: commit.into(),
    })
}

fn attempt(task: &str, handoff_id: &str) -> NewAttempt {
    NewAttempt {
        task: task.into(),
        agent: AgentInfo {
            agent: "worker-bot".into(),
            model: Some("model-w".into()),
            session_id: None,
            machine: None,
        },
        worker: Some("w1".into()),
        outcome: AttemptOutcome::Succeeded,
        error: None,
        base_commit: "1111111".into(),
        code: code("2222222"),
        handoff_id: Some(handoff_id.into()),
        duration_ms: Some(1_000),
        prompt: "implement the change".into(),
        prompt_sources: vec![],
        prompt_template: None,
        prompt_template_version: None,
        trajectory: None,
        trajectory_format: None,
        diff: None,
        delivered_memories: vec![],
        memory_arm: None,
        memory_fetch_status: None,
        idempotency_key: None,
        usage: None,
        job_id: None,
        served_models: None,
        agent_session_id: None,
        default_branch_commit: None,
        sibling_refs: None,
    }
}

fn review(verdict: Verdict, findings: &[&str]) -> NewReview {
    NewReview {
        agent: Some(AgentInfo {
            agent: "reviewer-bot".into(),
            model: Some("model-r".into()),
            session_id: None,
            machine: None,
        }),
        verdict,
        findings: findings.iter().map(|f| f.to_string()).collect(),
        claims: vec![ClaimCheck {
            claim: "Left to do: nothing".into(),
            supported: false,
            evidence: Some("the test is missing".into()),
        }],
        corrected_handoff: None,
        corrected_by: None,
        prompt_template: None,
        prompt_template_version: None,
        usage: None,
        usage_window: None,
        usage_omitted: None,
    }
}

/// The worker claims `t`, writes a handoff with `body` on commit 2222222,
/// releases it to review and records an attempt tied to that handoff.
/// Returns the attempt id.
async fn worker_attempt(w: &World, t: &str, body: &str) -> String {
    w.svc.claim_task(&w.worker, t, None, None).await.unwrap();
    let h = w
        .svc
        .write_handoff(
            &w.worker,
            t,
            &NewHandoff {
                body: body.into(),
                code: code("2222222"),
                agent: None,
            },
        )
        .await
        .unwrap();
    w.svc
        .release_task(&w.worker, t, Some(TaskState::Review), None, None, false)
        .await
        .unwrap();
    w.clock.advance(1_000);
    w.svc
        .record_attempt(&w.worker, &attempt(t, &h.id))
        .await
        .unwrap()
        .id
}

async fn search(w: &World, q: &str, source: KnowledgeSource) -> Vec<DocHit> {
    let scope = DocScope {
        project: Some("WEB".into()),
        customer: None,
    };
    w.svc
        .search_knowledge_sources(&w.alice, q, &scope, &[source], 10)
        .await
        .unwrap()
}

/// A rejected attempt whose own handoff is the latest: claim_task and
/// get_task return the review on the handoff with `own` set, and the
/// handoff and review hits say reject. After the lead's send-back handoff,
/// the review is still there, with `own` false. The lead's text is not the
/// attempt's, so its hit has no verdict; the review's hit still says reject.
#[tokio::test]
async fn a_rejected_attempt_is_labelled_on_the_handoff_and_on_hits() {
    let w = world().await;
    let t = task(&w, "Retry backoff").await;
    let a = worker_attempt(&w, &t, "## Left to do\nNothing; ownhandoffmarker.\n").await;
    w.svc
        .review_attempt(
            &w.bob,
            &t,
            &a,
            &review(
                Verdict::Reject,
                &["The rejectfindingmarker test is missing."],
            ),
        )
        .await
        .unwrap();

    let d = w.svc.get_task(&w.alice, &t).await.unwrap();
    let r = d.latest_handoff.unwrap().review.expect("a review");
    assert_eq!(r.verdict, Verdict::Reject);
    assert_eq!(r.attempt, a);
    assert!(r.own);
    assert_eq!(r.attempt_commit.as_deref(), Some("2222222"));
    assert_eq!(r.reviewer, "bob");
    assert_eq!(r.reviewer_model.as_deref(), Some("model-r"));
    assert_eq!(r.findings, vec!["The rejectfindingmarker test is missing."]);
    assert_eq!(r.claims.len(), 1);

    let hits = search(&w, "ownhandoffmarker", KnowledgeSource::Handoff).await;
    assert_eq!(hits.len(), 1, "{hits:?}");
    assert_eq!(hits[0].verdict, Some(Verdict::Reject));
    let hits = search(&w, "rejectfindingmarker", KnowledgeSource::Review).await;
    assert_eq!(hits.len(), 1, "{hits:?}");
    assert_eq!(hits[0].verdict, Some(Verdict::Reject));
    let json = serde_json::to_value(&hits[0]).unwrap();
    assert_eq!(json["verdict"], "reject");

    // The lead sends it back with a handoff of its own, on a commit made on
    // top of the rejected one.
    w.svc.claim_task(&w.alice, &t, None, None).await.unwrap();
    w.svc
        .release_task(
            &w.alice,
            &t,
            Some(TaskState::Ready),
            None,
            Some(&NewHandoff {
                body: "## Left to do\nFix the review's findings; sendbackmarker.\n".into(),
                code: code("3333333"),
                agent: None,
            }),
            false,
        )
        .await
        .unwrap();
    let (_, h) = w
        .svc
        .claim_task_with_handoff(&w.worker, &t, None, None)
        .await
        .unwrap();
    let h = h.unwrap();
    assert!(h.body.contains("sendbackmarker"));
    let r = h.review.expect("the send-back handoff inherits the review");
    assert_eq!(r.verdict, Verdict::Reject);
    assert_eq!(r.attempt, a);
    assert!(!r.own);
    assert_eq!(r.attempt_commit.as_deref(), Some("2222222"));

    let hits = search(&w, "sendbackmarker", KnowledgeSource::Handoff).await;
    assert_eq!(hits.len(), 1, "{hits:?}");
    assert_eq!(hits[0].verdict, None, "a lead's own later handoff");
    let hits = search(&w, "rejectfindingmarker", KnowledgeSource::Review).await;
    assert_eq!(hits[0].verdict, Some(Verdict::Reject), "{hits:?}");
}

/// An accepted attempt's handoff carries the accept, and the hits say
/// accept. A later review of the same attempt decides: a review hit of the
/// earlier reject then says accept too.
#[tokio::test]
async fn the_newest_review_of_the_attempt_decides_the_verdict() {
    let w = world().await;
    let t = task(&w, "Cache eviction").await;
    let a = worker_attempt(&w, &t, "## Done\nacceptedhandoffmarker.\n").await;
    w.svc
        .review_attempt(
            &w.bob,
            &t,
            &a,
            &review(Verdict::Reject, &["firstreviewmarker is wrong."]),
        )
        .await
        .unwrap();
    let hits = search(&w, "firstreviewmarker", KnowledgeSource::Review).await;
    assert_eq!(hits[0].verdict, Some(Verdict::Reject), "{hits:?}");
    w.svc
        .review_attempt(&w.bob, &t, &a, &review(Verdict::Accept, &[]))
        .await
        .unwrap();

    let d = w.svc.get_task(&w.alice, &t).await.unwrap();
    let r = d.latest_handoff.unwrap().review.expect("a review");
    assert_eq!(r.verdict, Verdict::Accept);
    let hits = search(&w, "acceptedhandoffmarker", KnowledgeSource::Handoff).await;
    assert_eq!(hits[0].verdict, Some(Verdict::Accept), "{hits:?}");
    let hits = search(&w, "firstreviewmarker", KnowledgeSource::Review).await;
    assert_eq!(hits[0].verdict, Some(Verdict::Accept), "{hits:?}");
}

/// No verdict where there is no review: a handoff with no attempt, and one
/// whose attempt is not reviewed. The JSON of such a hit and handoff has no
/// `verdict` or `review` key, as from a server before AB-5332.
#[tokio::test]
async fn no_review_no_verdict() {
    let w = world().await;
    let t = task(&w, "Plain").await;
    w.svc.claim_task(&w.worker, &t, None, None).await.unwrap();
    w.svc
        .write_handoff(
            &w.worker,
            &t,
            &NewHandoff {
                body: "## Done\nnoattemptmarker.\n".into(),
                code: None,
                agent: None,
            },
        )
        .await
        .unwrap();
    let d = w.svc.get_task(&w.alice, &t).await.unwrap();
    let h = d.latest_handoff.unwrap();
    assert_eq!(h.review, None);
    assert!(serde_json::to_value(&h).unwrap().get("review").is_none());
    let hits = search(&w, "noattemptmarker", KnowledgeSource::Handoff).await;
    assert_eq!(hits.len(), 1, "{hits:?}");
    assert_eq!(hits[0].verdict, None);
    assert!(
        serde_json::to_value(&hits[0])
            .unwrap()
            .get("verdict")
            .is_none()
    );
    w.svc
        .release_task(&w.worker, &t, Some(TaskState::Ready), None, None, false)
        .await
        .unwrap();

    let t = task(&w, "Unreviewed").await;
    worker_attempt(&w, &t, "## Done\nunreviewedmarker.\n").await;
    let d = w.svc.get_task(&w.alice, &t).await.unwrap();
    assert_eq!(d.latest_handoff.unwrap().review, None);
    let hits = search(&w, "unreviewedmarker", KnowledgeSource::Handoff).await;
    assert_eq!(hits.len(), 1, "{hits:?}");
    assert_eq!(hits[0].verdict, None);
}

/// The review on the task's current handoff.
async fn current(w: &World, t: &str) -> Option<HandoffReview> {
    let d = w.svc.get_task(&w.alice, t).await.unwrap();
    d.latest_handoff.unwrap().review.map(|r| *r)
}

/// The attempt, verdict and `own` of [`current`].
async fn label(w: &World, t: &str) -> Option<(String, Verdict, bool)> {
    current(w, t).await.map(|r| (r.attempt, r.verdict, r.own))
}

async fn judge(w: &World, by: &Actor, t: &str, attempt: &str, verdict: Verdict) {
    w.clock.advance(1_000);
    w.svc
        .review_attempt(by, t, attempt, &review(verdict, &["judgemarker finding."]))
        .await
        .unwrap();
}

/// A task with a worker's attempt that the trusted reviewer rejected.
async fn rejected(w: &World, title: &str) -> (String, String) {
    let t = task(w, title).await;
    let a = worker_attempt(w, &t, "## Done\nfirsttrymarker.\n").await;
    judge(w, &w.bob, &t, &a, Verdict::Reject).await;
    (t, a)
}

/// The lead takes the task and sends it back with a handoff on `commit`.
async fn send_back(w: &World, t: &str, commit: &str) {
    w.clock.advance(1_000);
    w.svc.claim_task(&w.alice, t, None, None).await.unwrap();
    let h = NewHandoff {
        body: "## Left to do\nleadmarker.\n".into(),
        code: code(commit),
        agent: None,
    };
    w.svc
        .release_task(&w.alice, t, Some(TaskState::Ready), None, Some(&h), false)
        .await
        .unwrap();
}

fn job(n: u32) -> String {
    format!("19a2b3c4-100-{n}-0a1b2c3d")
}

fn job_agent(session: &str) -> AgentInfo {
    AgentInfo {
        agent: "worker-bot".into(),
        model: Some("model-w".into()),
        session_id: Some(session.into()),
        machine: None,
    }
}

/// The worker's claim and release for the session `session`, as a job's
/// supervisor makes them, with a handoff that carries the session.
async fn run_session(w: &World, t: &str, session: &str, state: TaskState, body: &str) {
    w.clock.advance(1_000);
    let agent = job_agent(session);
    w.svc
        .claim_task(&w.worker, t, None, Some(&agent))
        .await
        .unwrap();
    let h = NewHandoff {
        body: body.into(),
        code: code("4444444"),
        agent: Some(agent),
    };
    w.svc
        .release_task(&w.worker, t, Some(state), None, Some(&h), false)
        .await
        .unwrap();
    w.clock.advance(1_000);
}

/// Job `n`'s attempt, tied to its handoff by the job's session alone.
async fn record_job(w: &World, by: &Actor, t: &str, n: u32, outcome: AttemptOutcome) -> String {
    let mut a = attempt(t, "");
    a.handoff_id = None;
    a.job_id = Some(job(n));
    a.outcome = outcome;
    a.code = code("4444444");
    w.svc.record_attempt(by, &a).await.unwrap().id
}

/// AB-5332: only a review by a trusted actor that can accept decides the
/// current handoff's review and a hit's verdict, and another actor's newer
/// review does not hide it. A role's settings decide for a role actor.
#[tokio::test]
async fn only_a_trusted_actors_review_counts() {
    let w = world().await;
    let held = w.svc.create_user("carol", "Carol", false).await.unwrap();
    w.svc.add_member("acme", "carol").await.unwrap();
    w.svc.set_actor_intake("carol", None, "held").await.unwrap();
    let no_accept = w.svc.create_user("dave", "Dave", false).await.unwrap();
    w.svc.add_member("acme", "dave").await.unwrap();
    w.svc
        .set_actor_can_accept("dave", None, false)
        .await
        .unwrap();
    for (i, other) in [&held, &no_accept].into_iter().enumerate() {
        for (trusted, later) in [
            (Verdict::Accept, Verdict::Reject),
            (Verdict::Reject, Verdict::Accept),
        ] {
            let title = format!("Trust {i} {trusted:?}");
            let t = task(&w, &title).await;
            let marker = format!("trustmarker{i}{trusted:?}");
            let a = worker_attempt(&w, &t, &format!("## Done\n{marker}.\n")).await;
            // Alone it is as no review.
            judge(&w, other, &t, &a, later).await;
            assert_eq!(label(&w, &t).await, None, "{title}");
            let hits = search(&w, &marker, KnowledgeSource::Handoff).await;
            assert_eq!(hits[0].verdict, None, "{title}");
            let of_task = |hits: Vec<DocHit>| {
                let hit = hits.into_iter().find(|h| h.task.as_ref() == Some(&t));
                hit.expect("a hit of the task").verdict
            };
            let hits = search(&w, "judgemarker", KnowledgeSource::Review).await;
            assert_eq!(of_task(hits), None, "{title}");

            judge(&w, &w.bob, &t, &a, trusted).await;
            judge(&w, other, &t, &a, later).await;
            let r = current(&w, &t).await.expect("the trusted review");
            assert_eq!((r.verdict, r.reviewer.as_str()), (trusted, "bob"));
            let hits = search(&w, &marker, KnowledgeSource::Handoff).await;
            assert_eq!(hits[0].verdict, Some(trusted), "{title}");
            let hits = search(&w, "judgemarker", KnowledgeSource::Review).await;
            assert_eq!(of_task(hits), Some(trusted), "{title}");
        }
    }

    // A lead's role is trusted and can accept; a reviewer's is neither, and
    // it may not record a review at all.
    let (t, a) = rejected(&w, "Roles").await;
    let (lead, _) = w
        .svc
        .create_role_token("alice", Some("lead"), "lead", Role::Lead)
        .await
        .unwrap();
    judge(&w, &lead, &t, &a, Verdict::Accept).await;
    assert_eq!(
        label(&w, &t).await,
        Some((a.clone(), Verdict::Accept, true))
    );
    // The settings are read as they are now: with the reviewer role, the
    // same actor's review no longer counts.
    w.svc
        .set_actor_role("alice", Some("lead"), Some(Role::Reviewer))
        .await
        .unwrap();
    assert_eq!(label(&w, &t).await, Some((a, Verdict::Reject, true)));
}

/// AB-5332: a retry that failed, or parked its task on experiments, with no
/// review does not end the label: the reject before it still stands, with
/// `own` false. A retry that succeeded and waits for its review ends it.
#[tokio::test]
async fn a_failed_or_parked_retry_keeps_the_label() {
    const PARK: &str = "## Done\nautobahn-park: systemslab \
                        0191f0aa-0000-7000-8000-000000000001\n";
    let w = world().await;
    let (t, a) = rejected(&w, "Failed retry").await;
    let earlier = Some((a, Verdict::Reject, false));
    run_session(&w, &t, &job(1), TaskState::Ready, "## Done\nhalf.\n").await;
    record_job(&w, &w.worker, &t, 1, AttemptOutcome::Failed).await;
    assert_eq!(label(&w, &t).await, earlier);
    run_session(&w, &t, &job(2), TaskState::Blocked, PARK).await;
    record_job(&w, &w.worker, &t, 2, AttemptOutcome::Succeeded).await;
    assert_eq!(label(&w, &t).await, earlier, "past both");
    // Its text is not the rejected attempt's.
    let hits = search(&w, "systemslab", KnowledgeSource::Handoff).await;
    assert_eq!(hits[0].verdict, None, "{hits:?}");

    // Park lines in a handoff released to review did not park.
    w.svc
        .update_task(
            &w.alice,
            &t,
            autobahn_server::service::TaskPatch {
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    run_session(&w, &t, &job(3), TaskState::Review, PARK).await;
    let b = record_job(&w, &w.worker, &t, 3, AttemptOutcome::Succeeded).await;
    assert_eq!(label(&w, &t).await, None, "unreviewed work");
    send_back(&w, &t, "3333333").await;
    assert_eq!(label(&w, &t).await, None, "also through a later handoff");

    // The job's session ties its attempt to the handoff.
    let (t, _) = rejected(&w, "Session tie").await;
    run_session(&w, &t, &job(4), TaskState::Review, "## Done\nx.\n").await;
    let c = record_job(&w, &w.worker, &t, 4, AttemptOutcome::Succeeded).await;
    assert_ne!(b, c);
    judge(&w, &w.bob, &t, &c, Verdict::Reject).await;
    assert_eq!(label(&w, &t).await, Some((c, Verdict::Reject, true)));
}

/// AB-5332: a job's handoff is recorded before its attempt. Until the
/// attempt is there the handoff has no review, not the earlier attempt's.
/// A handoff of a session that is no job, and a checkpoint of a job whose
/// attempt names another handoff, are walked past.
#[tokio::test]
async fn a_jobs_handoff_waits_for_its_attempt() {
    let w = world().await;
    let (t, a) = rejected(&w, "Late attempt").await;
    let earlier = Some((a, Verdict::Reject, false));
    run_session(&w, &t, &job(1), TaskState::Ready, "## Done\nx.\n").await;
    assert_eq!(label(&w, &t).await, None, "no attempt yet");
    record_job(&w, &w.worker, &t, 1, AttemptOutcome::Failed).await;
    assert_eq!(label(&w, &t).await, earlier);

    let session = "6f0c2a52-7d0e-4b8e-9a53-0d6c1b8c9f10";
    run_session(&w, &t, session, TaskState::Ready, "## Done\nx.\n").await;
    assert_eq!(label(&w, &t).await, earlier, "not a job's session");

    // Job 2 writes a checkpoint, then its handoff, which its attempt names.
    w.clock.advance(1_000);
    let agent = job_agent(&job(2));
    w.svc
        .claim_task(&w.worker, &t, None, Some(&agent))
        .await
        .unwrap();
    let mut last = String::new();
    for body in ["## Done\ncheckpoint.\n", "## Done\nend.\n"] {
        w.clock.advance(1_000);
        let h = NewHandoff {
            body: body.into(),
            code: code("5555555"),
            agent: Some(agent.clone()),
        };
        last = w.svc.write_handoff(&w.worker, &t, &h).await.unwrap().id;
    }
    let mut failed = attempt(&t, &last);
    failed.job_id = Some(job(2));
    failed.outcome = AttemptOutcome::Failed;
    w.svc.record_attempt(&w.worker, &failed).await.unwrap();
    assert_eq!(label(&w, &t).await, earlier, "past the checkpoint");
}

/// AB-5332: of several attempts tied to one handoff the newest counts, and
/// a job's session ties only an attempt of the handoff's own actor.
#[tokio::test]
async fn the_newest_attempt_of_the_handoffs_actor_is_the_handoffs() {
    let w = world().await;
    let t = task(&w, "Two attempts").await;
    run_session(&w, &t, &job(1), TaskState::Ready, "## Done\nx.\n").await;
    let older = record_job(&w, &w.worker, &t, 1, AttemptOutcome::Succeeded).await;
    w.clock.advance(1_000);
    let newer = record_job(&w, &w.worker, &t, 1, AttemptOutcome::Succeeded).await;
    judge(&w, &w.bob, &t, &newer, Verdict::Accept).await;
    judge(&w, &w.bob, &t, &older, Verdict::Reject).await;
    let want = Some((newer, Verdict::Accept, true));
    assert_eq!(label(&w, &t).await, want);

    // Another actor's attempt under the same job id, newer than both.
    let (other, _) = w
        .svc
        .create_token("alice", Some("other-bot"), "worker")
        .await
        .unwrap();
    w.svc.claim_task(&other, &t, None, None).await.unwrap();
    w.svc
        .release_task(&other, &t, Some(TaskState::Ready), None, None, false)
        .await
        .unwrap();
    w.clock.advance(1_000);
    let foreign = record_job(&w, &other, &t, 1, AttemptOutcome::Succeeded).await;
    judge(&w, &w.bob, &t, &foreign, Verdict::Reject).await;
    assert_eq!(label(&w, &t).await, want);
}

/// AB-5332: the walk reads 64 handoffs, the current one included.
#[tokio::test]
async fn the_walk_is_bounded() {
    let w = world().await;
    let (t, a) = rejected(&w, "Long history").await;
    w.svc.claim_task(&w.alice, &t, None, None).await.unwrap();
    for n in 1..=64 {
        w.clock.advance(1_000);
        let h = NewHandoff {
            body: format!("## Done\ncheckpoint {n}.\n"),
            code: None,
            agent: None,
        };
        w.svc.write_handoff(&w.alice, &t, &h).await.unwrap();
        match n {
            63 => {
                let want = Some((a.clone(), Verdict::Reject, false));
                assert_eq!(label(&w, &t).await, want);
            }
            64 => assert_eq!(label(&w, &t).await, None),
            _ => {}
        }
    }
}

/// One finished group of one job on `t`, with base handoff `base`. Returns
/// the job's attempt, which the trusted reviewer gave `verdict`.
async fn group_run(
    w: &World,
    t: &str,
    n: u32,
    base: Option<String>,
    verdict: Verdict,
) -> (String, String) {
    w.clock.advance(1_000);
    let group = format!("g{}", job(n));
    w.svc
        .create_group(
            &w.alice,
            &NewGroup {
                task: t.into(),
                group: group.clone(),
                repo: "https://example.invalid/repo.git".into(),
                base_commit: "2222222".into(),
                handoff_id: base,
                prompt_sha256: "a".repeat(64),
                task_text_sha256: "b".repeat(64),
                workers: vec!["w1".into()],
            },
        )
        .await
        .unwrap();
    let agent = job_agent(&job(n));
    let slot = GroupClaim {
        group: group.clone(),
        slot: 0,
    };
    w.svc
        .claim_task_in(&w.worker, t, None, Some(&agent), Some(&slot))
        .await
        .unwrap();
    let h = NewHandoff {
        body: "## Done\nslotmarker.\n".into(),
        code: code("4444444"),
        agent: Some(agent),
    };
    w.svc
        .release_task_job(
            &w.worker,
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
    w.clock.advance(1_000);
    let a = record_job(w, &w.worker, t, n, AttemptOutcome::Succeeded).await;
    judge(w, &w.bob, t, &a, verdict).await;
    (group, a)
}

async fn select(w: &World, group: &str, chosen: Option<&str>) {
    w.clock.advance(1_000);
    let written = w
        .svc
        .select_attempt(
            &w.alice,
            &NewSelection {
                group: group.into(),
                chosen: chosen.map(Into::into),
                ranking: None,
                reason: "a reason".into(),
                agent: "claude-code".into(),
                model: "opus".into(),
            },
        )
        .await
        .unwrap();
    assert!(
        written.handoff_id.is_some(),
        "the selection wrote a handoff"
    );
}

/// AB-5332: a group job's handoff is never the task's current one, so the
/// walk does not stop at it: the reject of a slot nobody chose is not about
/// the code the task goes on from.
#[tokio::test]
async fn the_walk_skips_group_handoffs() {
    let w = world().await;
    let (t, a) = rejected(&w, "Group slot").await;
    let (_, slot) = group_run(&w, &t, 1, None, Verdict::Reject).await;
    send_back(&w, &t, "2222222").await;
    assert_ne!(a, slot);
    assert_eq!(label(&w, &t).await, Some((a, Verdict::Reject, false)));
}

/// AB-5332: the handoff a selection writes belongs to the chosen attempt.
/// When the selection is taken back by a later selection of none, the code
/// is the group's base again: with no base handoff there is no label, and
/// with one the label is the base handoff's, never the dropped attempt's.
#[tokio::test]
async fn a_selection_taken_back_drops_the_chosen_attempts_label() {
    let w = world().await;
    let t = task(&w, "No base handoff").await;
    let (g, chosen) = group_run(&w, &t, 1, None, Verdict::Accept).await;
    select(&w, &g, Some(&chosen)).await;
    judge(&w, &w.bob, &t, &chosen, Verdict::Reject).await;
    assert_eq!(label(&w, &t).await, Some((chosen, Verdict::Reject, true)));
    select(&w, &g, None).await;
    assert_eq!(label(&w, &t).await, None, "the base is from before it");
    send_back(&w, &t, "3333333").await;
    assert_eq!(label(&w, &t).await, None, "also through a later handoff");

    // The base handoff is the first attempt's own, then a lead's after it.
    for (n, own) in [(2, true), (3, false)] {
        let (t, first) = rejected(&w, &format!("Base handoff {n}")).await;
        if !own {
            send_back(&w, &t, "2222222").await;
        }
        let d = w.svc.get_task(&w.alice, &t).await.unwrap();
        let base = Some(d.latest_handoff.unwrap().id);
        let (g, chosen) = group_run(&w, &t, n, base, Verdict::Accept).await;
        select(&w, &g, Some(&chosen)).await;
        judge(&w, &w.bob, &t, &chosen, Verdict::Reject).await;
        select(&w, &g, None).await;
        assert_eq!(label(&w, &t).await, Some((first, Verdict::Reject, own)));
    }
}

/// AB-5332: the review a handoff carries is bounded: 20 findings and 20
/// unsupported claims, each text cut at 2,000 characters, the rest counted,
/// and no supported claim. `list_attempts` has all of it.
#[tokio::test]
async fn the_review_on_a_handoff_is_bounded() {
    let w = world().await;
    let t = task(&w, "Long review").await;
    let a = worker_attempt(&w, &t, "## Done\nx.\n").await;
    let claim = |claim: String, supported: bool, evidence: Option<String>| ClaimCheck {
        claim,
        supported,
        evidence,
    };
    let mut r = review(Verdict::Reject, &[]);
    r.findings = (0..REVIEW_MAX_ITEMS + 3)
        .map(|i| format!("finding {i}"))
        .collect();
    r.findings[0] = "é".repeat(REVIEW_MAX_ITEM_CHARS + 1);
    r.findings[1] = "é".repeat(REVIEW_MAX_ITEM_CHARS);
    r.claims = vec![claim("it builds".into(), true, None)];
    r.claims.extend((0..REVIEW_MAX_ITEMS + 2).map(|i| {
        let evidence = Some("e".repeat(REVIEW_MAX_ITEM_CHARS + 1));
        claim(format!("claim {i}"), false, evidence)
    }));
    w.svc.review_attempt(&w.bob, &t, &a, &r).await.unwrap();

    let got = current(&w, &t).await.unwrap();
    assert_eq!(got.findings.len(), REVIEW_MAX_ITEMS);
    assert_eq!(got.findings_omitted, 3);
    let cut = |c: &str| format!("{}{REVIEW_CUT_MARK}", c.repeat(REVIEW_MAX_ITEM_CHARS));
    assert_eq!(got.findings[0], cut("é"));
    assert_eq!(got.findings[1], r.findings[1]);
    assert_eq!(got.claims.len(), REVIEW_MAX_ITEMS);
    assert_eq!(got.claims_omitted, 2);
    assert!(got.claims.iter().all(|c| !c.supported));
    assert_eq!(got.claims[0].claim, "claim 0");
    assert_eq!(got.claims[0].evidence, Some(cut("e")));

    let all = w.svc.list_attempts(&w.alice, &t).await.unwrap();
    assert_eq!(all[0].reviews[0].findings, r.findings);
    assert_eq!(all[0].reviews[0].claims.len(), r.claims.len());
}
