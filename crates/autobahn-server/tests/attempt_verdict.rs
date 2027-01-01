//! AB-5332: the task's current handoff carries the newest review of the
//! attempt it belongs to (`Handoff.review`), and `search_knowledge` handoff
//! and review hits carry that attempt's verdict.

use autobahn_server::model::{
    Actor, AgentInfo, AttemptOutcome, ClaimCheck, CodeRef, DocHit, KnowledgeSource, NewAttempt,
    NewHandoff, NewReview, TaskState, Verdict,
};
use autobahn_server::service::{DocScope, NewTask, Service};

struct World {
    svc: Service,
    /// Trusted member of `acme`: the lead.
    alice: Actor,
    /// Worker actor under `acme`.
    worker: Actor,
    /// Reviewer.
    bob: Actor,
}

async fn world() -> World {
    let svc = Service::open("sqlite::memory:").await.unwrap();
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
/// the review is still there, with `own` false, and the hits still say
/// reject.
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
    assert_eq!(hits[0].verdict, Some(Verdict::Reject));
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
