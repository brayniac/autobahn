use std::collections::BTreeMap;

use autobahn_server::dataset::{self, Options};
use autobahn_server::error::Error;
use autobahn_server::model::{
    Actor, AgentInfo, AttemptOutcome, ClaimCheck, NewAttempt, NewHandoff, NewReview, TaskState,
    TextSource, Verdict,
};
use autobahn_server::service::{NewTask, Service, TaskPatch};
use serde_json::Value;

struct World {
    svc: Service,
    /// A person; creates the tasks.
    alice: Actor,
    /// The worker's actor (alice's pi agent).
    worker: Actor,
    /// alice's interactive agent, the reviewer.
    reviewer: Actor,
    /// Member of another customer only.
    carol: Actor,
}

async fn world() -> World {
    world_at("sqlite::memory:").await
}

async fn world_at(url: &str) -> World {
    let svc = Service::open(url).await.unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    let (worker, _) = svc.create_token("alice", Some("pi"), "").await.unwrap();
    let (reviewer, _) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    let carol = svc.create_user("carol", "Carol", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.create_customer(None, "globex", "Globex").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.add_member("globex", "carol").await.unwrap();
    svc.create_project(&alice, "acme", "WEB", "Website", "", None)
        .await
        .unwrap();
    World {
        svc,
        alice,
        worker,
        reviewer,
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

/// A minimal pi session: system, user, one assistant turn.
fn session(answer: &str) -> String {
    [
        r#"{"type":"session","version":3,"id":"s"}"#.to_string(),
        r#"{"type":"message","id":"1","parentId":null,"message":{"role":"system","content":"You are pi."}}"#.to_string(),
        r#"{"type":"message","id":"2","parentId":"1","message":{"role":"user","content":[{"type":"text","text":"Do the task."}]}}"#.to_string(),
        format!(
            r#"{{"type":"message","id":"3","parentId":"2","message":{{"role":"assistant","content":[{{"type":"text","text":"{answer}"}}]}}}}"#
        ),
    ]
    .join("\n")
}

/// Claim, write a handoff and release as the worker, then record an
/// attempt pointing at that handoff.
async fn attempt(w: &World, reference: &str, prompt: &str, answer: &str, handoff: &str) -> String {
    attempt_with(w, reference, prompt, answer, handoff, |_| {}).await
}

/// `attempt`, with `edit` applied to the attempt before it is recorded.
async fn attempt_with(
    w: &World,
    reference: &str,
    prompt: &str,
    answer: &str,
    handoff: &str,
    edit: impl FnOnce(&mut NewAttempt),
) -> String {
    w.svc
        .claim_task(&w.worker, reference, None, None)
        .await
        .unwrap();
    let h = w
        .svc
        .write_handoff(
            &w.worker,
            reference,
            &NewHandoff {
                body: handoff.into(),
                code: None,
                agent: None,
            },
        )
        .await
        .unwrap();
    w.svc
        .release_task(&w.worker, reference, None, None, None, false)
        .await
        .unwrap();
    let mut a = NewAttempt {
        job_id: None,
        served_models: None,
        agent_session_id: None,
        task: reference.into(),
        agent: AgentInfo {
            agent: "pi".into(),
            model: Some("Qwen3.5-9B".into()),
            ..Default::default()
        },
        worker: Some("pi-local".into()),
        outcome: AttemptOutcome::Succeeded,
        error: None,
        base_commit: "93d4dfc".into(),
        code: None,
        handoff_id: Some(h.id),
        duration_ms: Some(1000),
        prompt: prompt.into(),
        prompt_sources: vec![TextSource {
            author: "alice".into(),
            model: None,
        }],
        trajectory: Some(session(answer)),
        trajectory_format: Some(dataset::PI_SESSION.into()),
        diff: Some("+def f(): pass".into()),
        prompt_template: None,
        prompt_template_version: None,
        usage: None,
        sibling_refs: None,
        default_branch_commit: None,
        delivered_memories: vec![],
        memory_arm: None,
        memory_fetch_status: None,
        idempotency_key: None,
    };
    edit(&mut a);
    w.svc.record_attempt(&w.worker, &a).await.unwrap().id
}

fn reviewer_agent() -> Option<AgentInfo> {
    Some(AgentInfo {
        agent: "claude-code".into(),
        model: Some("claude-opus-5-5".into()),
        ..Default::default()
    })
}

fn accept() -> NewReview {
    NewReview {
        usage_window: None,
        usage_omitted: None,
        verdict: Verdict::Accept,
        findings: vec![],
        claims: vec![ClaimCheck {
            claim: "Added f".into(),
            supported: true,
            evidence: Some("text_utils.py:1".into()),
        }],
        corrected_handoff: None,
        corrected_by: None,
        agent: reviewer_agent(),
        prompt_template: None,
        prompt_template_version: None,
        usage: None,
    }
}

fn reject(finding: &str) -> NewReview {
    NewReview {
        usage_window: None,
        usage_omitted: None,
        verdict: Verdict::Reject,
        findings: vec![finding.into()],
        claims: vec![],
        corrected_handoff: None,
        corrected_by: None,
        agent: reviewer_agent(),
        prompt_template: None,
        prompt_template_version: None,
        usage: None,
    }
}

fn lines(dir: &std::path::Path, name: &str) -> Vec<Value> {
    std::fs::read_to_string(dir.join(name))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

async fn export(w: &World, exclude: &[&str]) -> (tempfile::TempDir, dataset::Counts) {
    export_with(w, exclude, true).await
}

async fn export_with(
    w: &World,
    exclude: &[&str],
    check_prompts: bool,
) -> (tempfile::TempDir, dataset::Counts) {
    let dir = tempfile::tempdir().unwrap();
    let opts = Options {
        exclude_models: exclude.iter().map(|s| s.to_string()).collect(),
        check_prompts,
        map_labels: BTreeMap::new(),
    };
    let counts = dataset::export(&w.svc, dir.path(), &opts).await.unwrap();
    (dir, counts)
}

#[tokio::test]
async fn content_is_kept_only_while_the_customer_is_opted_in() {
    let w = world().await;
    let t = task(&w, "One").await;
    let before = attempt(&w, &t, "p1", "a", "## Done\n- f").await;
    w.svc.set_training_opt_in("acme", true).await.unwrap();
    let after = attempt(&w, &t, "p2", "b", "## Done\n- f").await;

    let list = w.svc.list_attempts(&w.reviewer, &t).await.unwrap();
    let stored = |id: &str| list.iter().find(|a| a.id == id).unwrap().content_stored;
    assert!(!stored(&before));
    assert!(stored(&after));

    for id in [&before, &after] {
        w.svc
            .review_attempt(&w.reviewer, &t, id, &accept())
            .await
            .unwrap();
    }
    // Only the attempt stored while opted in is exported.
    let (dir, c) = export(&w, &[]).await;
    assert_eq!(c.attempts, 1);
    let sft = lines(dir.path(), "sft.jsonl");
    assert_eq!(sft.len(), 1);
    assert_eq!(sft[0]["id"], after.as_str());
    assert_eq!(sft[0]["messages"][2]["content"], "b");
    assert_eq!(sft[0]["labeled_by"], "claude-opus-5-5");

    // Opting out excludes the customer from exports.
    w.svc.set_training_opt_in("acme", false).await.unwrap();
    let (_, c) = export(&w, &[]).await;
    assert_eq!(c.attempts, 0);
}

#[tokio::test]
async fn review_rules() {
    let w = world().await;
    let t = task(&w, "One").await;
    let err = w
        .svc
        .review_attempt(&w.reviewer, &t, "no-such-attempt", &accept())
        .await
        .unwrap_err();
    assert!(matches!(err, Error::NotFound(_)), "{err}");

    let a = attempt(&w, &t, "p", "a", "## Done\n- f").await;
    // No reviewing your own attempt.
    let err = w
        .svc
        .review_attempt(&w.worker, &t, &a, &accept())
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Forbidden(_)), "{err}");
    // A reject must say why.
    let mut r = reject("x");
    r.findings.clear();
    let err = w
        .svc
        .review_attempt(&w.reviewer, &t, &a, &r)
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Invalid(_)), "{err}");
    // Someone outside the customer cannot see the task.
    assert!(
        w.svc
            .review_attempt(&w.carol, &t, &a, &accept())
            .await
            .is_err()
    );
    // An attempt of another task is not found.
    let other = task(&w, "Two").await;
    let err = w
        .svc
        .review_attempt(&w.reviewer, &other, &a, &accept())
        .await
        .unwrap_err();
    assert!(matches!(err, Error::NotFound(_)), "{err}");

    // Reviews accumulate.
    let b = attempt(&w, &t, "p", "b", "## Done\n- f").await;
    let r = w
        .svc
        .review_attempt(&w.reviewer, &t, &b, &reject("crashes on empty input"))
        .await
        .unwrap();
    assert_eq!(r.attempt, b);
    assert_eq!(r.reviewer, "alice/claude-code");
    let list = w.svc.list_attempts(&w.reviewer, &t).await.unwrap();
    assert_eq!(list[0].id, b);
    assert_eq!(list[0].reviews.len(), 1);
    assert_eq!(list[0].reviews[0].findings, ["crashes on empty input"]);
    assert!(list[1].reviews.is_empty());
}

#[tokio::test]
async fn export_builds_pairs_and_honours_exclusions() {
    let w = world().await;
    w.svc.set_training_opt_in("acme", true).await.unwrap();
    let t = task(&w, "One").await;

    // Two attempts at the same prompt: one rejected, one accepted.
    let bad = attempt(&w, &t, "same prompt", "wrong", "## Done\n- f").await;
    w.svc
        .review_attempt(&w.reviewer, &t, &bad, &reject("wrong answer"))
        .await
        .unwrap();
    let good = attempt(&w, &t, "same prompt", "right", "## Done\n- f").await;
    w.svc
        .review_attempt(&w.reviewer, &t, &good, &accept())
        .await
        .unwrap();

    // Accepted code, but a false claim in the handoff, corrected by a
    // local teacher model.
    let t2 = task(&w, "Two").await;
    let liar = attempt(
        &w,
        &t2,
        "other prompt",
        "ok",
        "## Done\n- f\n- wrote the tests",
    )
    .await;
    let mut r = accept();
    r.claims.push(ClaimCheck {
        claim: "wrote the tests".into(),
        supported: false,
        evidence: Some("test file is unchanged".into()),
    });
    r.corrected_handoff = Some("## Done\n- f".into());
    r.corrected_by = Some(AgentInfo {
        agent: "pi".into(),
        model: Some("Qwen3.5-122B".into()),
        ..Default::default()
    });
    w.svc
        .review_attempt(&w.reviewer, &t2, &liar, &r)
        .await
        .unwrap();

    let (dir, c) = export(&w, &[]).await;
    assert_eq!(c.attempts, 3);
    // SFT: only the clean accept. The liar's code was accepted, but its
    // handoff has an unsupported claim.
    let sft = lines(dir.path(), "sft.jsonl");
    assert_eq!(sft.len(), 1);
    assert_eq!(sft[0]["id"], good.as_str());

    let pairs = lines(dir.path(), "dpo_attempts.jsonl");
    assert_eq!(pairs.len(), 1);
    assert_eq!(pairs[0]["chosen_attempt"], good.as_str());
    assert_eq!(pairs[0]["rejected_attempt"], bad.as_str());
    assert_eq!(pairs[0]["prompt"][1]["content"], "Do the task.");
    assert_eq!(pairs[0]["chosen"][0]["content"], "right");
    assert_eq!(pairs[0]["rejected"][0]["content"], "wrong");

    let h = lines(dir.path(), "dpo_handoff.jsonl");
    assert_eq!(h.len(), 1);
    assert_eq!(h[0]["chosen"][0]["content"], "## Done\n- f");
    assert_eq!(
        h[0]["rejected"][0]["content"],
        "## Done\n- f\n- wrote the tests"
    );
    assert_eq!(h[0]["corrected_by"], "Qwen3.5-122B");
    let prompt = h[0]["prompt"][0]["content"].as_str().unwrap();
    assert!(prompt.starts_with("other prompt") && prompt.contains("+def f(): pass"));

    let claims = lines(dir.path(), "claims.jsonl");
    assert_eq!(claims.len(), 3);
    assert!(
        claims
            .iter()
            .any(|c| c["claim"] == "wrote the tests" && c["supported"] == false)
    );

    // Excluding the reviewer's model drops the claim labels (its evidence
    // text is in them) but not the teacher-corrected handoff or the
    // worker's own trajectories.
    let (_, c) = export(&w, &["claude-*"]).await;
    assert_eq!(
        (c.sft, c.dpo_attempts, c.dpo_handoff, c.claims),
        (1, 1, 1, 0)
    );
    // Excluding the teacher drops the corrected handoff.
    let (_, c) = export(&w, &["qwen3.5-122b"]).await;
    assert_eq!(
        (c.sft, c.dpo_attempts, c.dpo_handoff, c.claims),
        (1, 1, 0, 3)
    );
    // Excluding the worker's model drops everything it wrote.
    let (dir, c) = export(&w, &["Qwen3.5-9*"]).await;
    assert_eq!(
        (c.sft, c.dpo_attempts, c.dpo_handoff, c.claims),
        (0, 0, 0, 0)
    );
    let manifest: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("manifest.json")).unwrap())
            .unwrap();
    assert_eq!(manifest["exclude_models"][0], "Qwen3.5-9*");
}

/// Memory delivery (docs/memory.md Section 6) records one prompt source per
/// distinct author and model, so the limit is 64 (AB-1080), not 16.
#[tokio::test]
async fn prompt_sources_are_limited_to_64() {
    let w = world().await;
    let t = task(&w, "One").await;
    w.svc.claim_task(&w.worker, &t, None, None).await.unwrap();
    let sources = |n: usize| -> Vec<TextSource> {
        (0..n)
            .map(|i| TextSource {
                author: format!("alice/agent{i}"),
                model: Some(format!("m{i}")),
            })
            .collect()
    };
    let mut a = NewAttempt {
        job_id: None,
        served_models: None,
        agent_session_id: None,
        task: t.clone(),
        agent: AgentInfo {
            agent: "pi".into(),
            ..Default::default()
        },
        worker: None,
        outcome: AttemptOutcome::Failed,
        error: Some("timed out".into()),
        base_commit: "93d4dfc".into(),
        code: None,
        handoff_id: None,
        duration_ms: None,
        prompt: "p".into(),
        prompt_sources: sources(65),
        trajectory: None,
        trajectory_format: None,
        diff: None,
        prompt_template: None,
        prompt_template_version: None,
        usage: None,
        sibling_refs: None,
        default_branch_commit: None,
        delivered_memories: vec![],
        memory_arm: None,
        memory_fetch_status: None,
        idempotency_key: None,
    };
    let err = w.svc.record_attempt(&w.worker, &a).await.unwrap_err();
    assert!(
        matches!(&err, Error::Invalid(m) if m.contains("at most 64 prompt_sources")),
        "{err:?}"
    );
    a.prompt_sources = sources(64);
    w.svc.record_attempt(&w.worker, &a).await.unwrap();
}

#[tokio::test]
async fn attempt_validation() {
    let w = world().await;
    let t = task(&w, "One").await;
    w.svc.claim_task(&w.worker, &t, None, None).await.unwrap();
    let mut a = NewAttempt {
        job_id: None,
        served_models: None,
        agent_session_id: None,
        task: t.clone(),
        agent: AgentInfo {
            agent: "pi".into(),
            ..Default::default()
        },
        worker: None,
        outcome: AttemptOutcome::Failed,
        error: Some("timed out".into()),
        base_commit: "not-a-sha".into(),
        code: None,
        handoff_id: None,
        duration_ms: None,
        prompt: "p".into(),
        prompt_sources: vec![],
        trajectory: None,
        trajectory_format: None,
        diff: None,
        prompt_template: None,
        prompt_template_version: None,
        usage: None,
        sibling_refs: None,
        default_branch_commit: None,
        delivered_memories: vec![],
        memory_arm: None,
        memory_fetch_status: None,
        idempotency_key: None,
    };
    assert!(matches!(
        w.svc.record_attempt(&w.worker, &a).await.unwrap_err(),
        Error::Invalid(_)
    ));
    a.base_commit = "93d4dfc".into();
    a.handoff_id = Some("no-such-handoff".into());
    assert!(matches!(
        w.svc.record_attempt(&w.worker, &a).await.unwrap_err(),
        Error::Invalid(_)
    ));
    a.handoff_id = None;
    let rec = w.svc.record_attempt(&w.worker, &a).await.unwrap();
    assert_eq!(rec.outcome, AttemptOutcome::Failed);
    assert_eq!(rec.recorded_by, "alice/pi");
    assert!(w.svc.record_attempt(&w.carol, &a).await.is_err());
}

/// With any exclusion set, text by an agent whose model was not recorded
/// is left out.
#[tokio::test]
async fn unknown_models_count_as_excluded() {
    let w = world().await;
    w.svc.set_training_opt_in("acme", true).await.unwrap();
    let t = task(&w, "One").await;
    let a = attempt_with(&w, &t, "p", "a", "## Done\n- f", |a| a.agent.model = None).await;
    w.svc
        .review_attempt(&w.reviewer, &t, &a, &accept())
        .await
        .unwrap();
    assert_eq!(export(&w, &[]).await.1.sft, 1);
    let (_, c) = export(&w, &["claude-*"]).await;
    assert_eq!(c.sft, 0);
    assert_eq!(c.skipped["sft: worker model excluded"], 1);
}

/// A prompt carrying an excluded model's text (a task body or handoff it
/// wrote) drops the record, unless prompts are not checked. A person's
/// text never does.
#[tokio::test]
async fn prompt_sources_are_checked() {
    let w = world().await;
    w.svc.set_training_opt_in("acme", true).await.unwrap();
    let t = task(&w, "One").await;
    let a = attempt_with(&w, &t, "p", "a", "## Done\n- f", |a| {
        a.prompt_sources.push(TextSource {
            author: "alice/claude-code".into(),
            model: Some("claude-opus-5-5".into()),
        })
    })
    .await;
    w.svc
        .review_attempt(&w.reviewer, &t, &a, &accept())
        .await
        .unwrap();
    let t2 = task(&w, "Two").await;
    // Only a person's text in the prompt.
    let b = attempt(&w, &t2, "p2", "b", "## Done\n- f").await;
    w.svc
        .review_attempt(&w.reviewer, &t2, &b, &accept())
        .await
        .unwrap();

    let (_, c) = export(&w, &["claude-*"]).await;
    assert_eq!(c.sft, 1);
    assert_eq!(c.skipped["sft: prompt has excluded text"], 1);
    let (_, c) = export_with(&w, &["claude-*"], false).await;
    assert_eq!(c.sft, 2);
}

/// A model named on an assistant turn counts, not only the configured one.
#[tokio::test]
async fn models_on_assistant_turns_are_checked() {
    let w = world().await;
    w.svc.set_training_opt_in("acme", true).await.unwrap();
    let t = task(&w, "One").await;
    let a = attempt_with(&w, &t, "p", "a", "## Done\n- f", |a| {
        a.trajectory = Some(a.trajectory.take().unwrap().replace(
            r#""role":"assistant","#,
            r#""role":"assistant","model":"claude-opus-5-5","#,
        ))
    })
    .await;
    w.svc
        .review_attempt(&w.reviewer, &t, &a, &accept())
        .await
        .unwrap();
    assert_eq!(export(&w, &["gpt-*"]).await.1.sft, 1);
    assert_eq!(export(&w, &["claude-*"]).await.1.sft, 0);
}

/// Content over the size limits is dropped with a note; the attempt is
/// still recorded.
#[tokio::test]
async fn oversized_content_is_dropped_not_rejected() {
    let w = world().await;
    w.svc.set_training_opt_in("acme", true).await.unwrap();
    let t = task(&w, "One").await;
    let big = "x".repeat(autobahn_server::service::MAX_DIFF_BYTES + 1);
    attempt_with(&w, &t, "p", "a", "## Done\n- f", |a| a.diff = Some(big)).await;
    let a = &w.svc.list_attempts(&w.reviewer, &t).await.unwrap()[0];
    assert!(a.content_stored);
    assert_eq!(a.content_notes.len(), 1);
    assert!(
        a.content_notes[0].starts_with("diff dropped"),
        "{:?}",
        a.content_notes
    );
    let stored = w.svc.training_attempts().await.unwrap();
    assert!(stored[0].diff.is_none() && stored[0].trajectory.is_some());

    // Without its prompt, the rest of the content cannot be exported.
    let t2 = task(&w, "Two").await;
    let big = "x".repeat(autobahn_server::service::MAX_PROMPT_BYTES + 1);
    attempt_with(&w, &t2, "p", "a", "## Done\n- f", |a| a.prompt = big).await;
    let a = &w.svc.list_attempts(&w.reviewer, &t2).await.unwrap()[0];
    assert!(!a.content_stored);
    assert_eq!(a.content_notes.len(), 2, "{:?}", a.content_notes);
}

/// The agent's conversation id is stored with the attempt for every project
/// (an id, not content), and one that is not a plausible id is dropped
/// without refusing the attempt (AB-1394).
#[tokio::test]
async fn agent_session_id_is_stored_and_implausible_ones_dropped() {
    let w = world().await;
    let t = task(&w, "One").await;
    attempt_with(&w, &t, "p", "a", "## Done\n- f", |a| {
        a.agent_session_id = Some("3f2a-conv_1".into());
    })
    .await;
    let list = w.svc.list_attempts(&w.reviewer, &t).await.unwrap();
    assert_eq!(list[0].agent_session_id.as_deref(), Some("3f2a-conv_1"));
    assert!(!list[0].content_stored);

    let t2 = task(&w, "Two").await;
    attempt_with(&w, &t2, "p", "a", "## Done\n- f", |a| {
        a.agent_session_id = Some("not an id\n{\"transcript\":1}".into());
    })
    .await;
    let list = w.svc.list_attempts(&w.reviewer, &t2).await.unwrap();
    assert_eq!(list[0].agent_session_id, None);
}

/// SFT needs the handoff's claims checked; a review needs a model.
#[tokio::test]
async fn sft_needs_checked_claims_and_reviews_need_a_model() {
    let w = world().await;
    w.svc.set_training_opt_in("acme", true).await.unwrap();
    let t = task(&w, "One").await;
    let a = attempt(&w, &t, "p", "a", "## Done\n- f").await;
    let mut r = accept();
    r.agent = None;
    let err = w
        .svc
        .review_attempt(&w.reviewer, &t, &a, &r)
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Invalid(_)), "{err}");
    let mut r = accept();
    r.claims.clear();
    w.svc.review_attempt(&w.reviewer, &t, &a, &r).await.unwrap();
    let (_, c) = export(&w, &[]).await;
    assert_eq!(c.sft, 0);
    assert_eq!(c.skipped["sft: handoff claims not checked"], 1);
}

/// An accepted attempt whose handoff makes a claim the review found
/// unsupported is left out of SFT and counted under the reason, as are the
/// other reviewed attempts that are not SFT examples (a reject, a failed
/// attempt), so the manifest accounts for every attempt.
#[tokio::test]
async fn every_attempt_left_out_of_sft_is_counted() {
    let w = world().await;
    w.svc.set_training_opt_in("acme", true).await.unwrap();
    let t = task(&w, "One").await;

    // Accepted, but the handoff claims a test that was never written.
    let liar = attempt(&w, &t, "p", "a", "## Done\n- f\n- wrote the tests").await;
    let mut r = accept();
    r.claims.push(ClaimCheck {
        claim: "wrote the tests".into(),
        supported: false,
        evidence: Some("the test file is unchanged".into()),
    });
    w.svc
        .review_attempt(&w.reviewer, &t, &liar, &r)
        .await
        .unwrap();

    // Rejected, with an unsupported claim too: it is counted as rejected only.
    let rejected = attempt(&w, &t, "p2", "b", "## Done\n- f").await;
    let mut r = reject("wrong answer");
    r.claims.push(ClaimCheck {
        claim: "f".into(),
        supported: false,
        evidence: None,
    });
    w.svc
        .review_attempt(&w.reviewer, &t, &rejected, &r)
        .await
        .unwrap();

    // Accepted, but the run failed.
    let failed = attempt_with(&w, &t, "p3", "c", "## Done\n- f", |a| {
        a.outcome = AttemptOutcome::Failed;
        a.error = Some("timed out".into());
    })
    .await;
    w.svc
        .review_attempt(&w.reviewer, &t, &failed, &accept())
        .await
        .unwrap();

    let (dir, c) = export(&w, &[]).await;
    assert_eq!(c.attempts, 3);
    assert_eq!(c.sft, 0);
    assert!(lines(dir.path(), "sft.jsonl").is_empty());
    // Every attempt is accounted for under one reason.
    assert_eq!(c.skipped["sft: a handoff claim is unsupported"], 1);
    assert_eq!(c.skipped["sft: rejected"], 1);
    assert_eq!(c.skipped["sft: the attempt did not succeed"], 1);
    // Each attempt is written or counted under exactly one `sft:` key.
    let sft_skips: usize = c
        .skipped
        .iter()
        .filter(|(k, _)| k.starts_with("sft: "))
        .map(|(_, n)| n)
        .sum();
    assert_eq!(c.sft + sft_skips, c.attempts);
}

/// A Claude Code stream-json trajectory is exported as chat messages, with
/// the attempt's prompt as the user message and the excluded-model check
/// applied to the models on its assistant turns.
#[tokio::test]
async fn claude_stream_trajectories_are_exported() {
    let w = world().await;
    w.svc.set_training_opt_in("acme", true).await.unwrap();
    let t = task(&w, "One").await;
    let stream = [
        r#"{"type":"system","subtype":"init","cwd":"/workspace","tools":["Bash","Edit"]}"#,
        r#"{"type":"assistant","message":{"id":"m1","model":"claude-sonnet-5-5","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}}]},"parent_tool_use_id":null}"#,
        r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"a.py\n"}]},"parent_tool_use_id":null}"#,
        r#"{"type":"assistant","message":{"id":"m2","model":"claude-sonnet-5-5","content":[{"type":"text","text":"Added f."}]},"parent_tool_use_id":null}"#,
        r#"{"type":"result","subtype":"success","is_error":false,"result":"Added f."}"#,
    ]
    .join("\n");
    let a = attempt_with(
        &w,
        &t,
        "Do the task.",
        "unused",
        "## Done\n- Added f",
        |a| {
            // A configured model other than the one on the turns, so the
            // exclusion below is decided by the turns.
            a.agent = AgentInfo {
                agent: "claude-code".into(),
                model: Some("other".into()),
                ..Default::default()
            };
            a.worker = Some("claude".into());
            a.trajectory = Some(stream);
            a.trajectory_format = Some(dataset::CLAUDE_STREAM.into());
        },
    )
    .await;
    w.svc
        .review_attempt(&w.reviewer, &t, &a, &accept())
        .await
        .unwrap();
    let (dir, c) = export(&w, &[]).await;
    assert_eq!(c.sft, 1, "{:?}", c.skipped);
    let rec = &lines(dir.path(), "sft.jsonl")[0];
    let roles: Vec<&str> = rec["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["user", "assistant", "tool", "assistant"]);
    assert_eq!(rec["messages"][0]["content"], "Do the task.");
    assert_eq!(rec["messages"][2]["name"], "Bash");
    assert_eq!(rec["tools"][1]["function"]["name"], "Edit");

    let (_, c) = export(&w, &["claude-sonnet-*"]).await;
    assert_eq!(c.sft, 0);
}

/// Only an actor that claimed the task records attempts at it, with its
/// own handoff. The task's editors are added to the prompt's sources from
/// the tracker's records, whatever the client sent.
#[tokio::test]
async fn recording_rules_and_task_editors() {
    let w = world().await;
    w.svc.set_training_opt_in("acme", true).await.unwrap();
    let t = task(&w, "One").await;
    // An agent rewrites the body before the run.
    w.svc
        .update_task(
            &w.reviewer,
            &t,
            TaskPatch {
                body: Some("rewritten by an agent".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let a = attempt(&w, &t, "p", "a", "## Done\n- f").await;
    let stored = w.svc.training_attempts().await.unwrap();
    let authors: Vec<&str> = stored[0]
        .prompt_sources
        .iter()
        .map(|s| s.author.as_str())
        .collect();
    assert_eq!(authors, ["alice", "alice/claude-code"]);
    w.svc
        .review_attempt(&w.reviewer, &t, &a, &accept())
        .await
        .unwrap();
    assert_eq!(export(&w, &[]).await.1.sft, 1);
    let (_, c) = export(&w, &["gpt-*"]).await;
    assert_eq!(c.skipped["sft: prompt has excluded text"], 1);

    // The reviewer never claimed the task.
    let mut n = new_attempt(&t);
    let err = w.svc.record_attempt(&w.reviewer, &n).await.unwrap_err();
    assert!(matches!(err, Error::Forbidden(_)), "{err}");
    // A handoff someone else wrote.
    w.svc.claim_task(&w.reviewer, &t, None, None).await.unwrap();
    let theirs = w.svc.list_handoffs(&w.reviewer, &t, 1).await.unwrap()[0]
        .id
        .clone();
    n.handoff_id = Some(theirs);
    let err = w.svc.record_attempt(&w.reviewer, &n).await.unwrap_err();
    assert!(matches!(err, Error::Invalid(_)), "{err}");
}

/// A failed attempt with no content, for testing what record_attempt refuses.
fn new_attempt(task: &str) -> NewAttempt {
    NewAttempt {
        job_id: None,
        served_models: None,
        agent_session_id: None,
        task: task.into(),
        agent: AgentInfo {
            agent: "claude-code".into(),
            ..Default::default()
        },
        worker: None,
        outcome: AttemptOutcome::Failed,
        error: None,
        base_commit: "93d4dfc".into(),
        code: None,
        handoff_id: None,
        duration_ms: None,
        prompt: "p".into(),
        prompt_sources: vec![],
        trajectory: None,
        trajectory_format: None,
        diff: None,
        prompt_template: None,
        prompt_template_version: None,
        usage: None,
        sibling_refs: None,
        default_branch_commit: None,
        delivered_memories: vec![],
        memory_arm: None,
        memory_fetch_status: None,
        idempotency_key: None,
    }
}

/// A preference pair is written only for attempts that answered the same
/// input: one task, one base commit, one prompt, and conversations that
/// start with the same system prompt and tools.
#[tokio::test]
async fn pairs_need_the_same_input() {
    let w = world().await;
    w.svc.set_training_opt_in("acme", true).await.unwrap();
    let pair = |edit: fn(&mut NewAttempt)| {
        let w = &w;
        async move {
            let t = task(w, "T").await;
            let good = attempt(w, &t, "same", "right", "## Done\n- f").await;
            let bad = attempt_with(w, &t, "same", "wrong", "## Done\n- f", edit).await;
            w.svc
                .review_attempt(&w.reviewer, &t, &good, &accept())
                .await
                .unwrap();
            w.svc
                .review_attempt(&w.reviewer, &t, &bad, &reject("wrong answer"))
                .await
                .unwrap();
        }
    };
    // The control: identical input.
    pair(|_| {}).await;
    let (_, c) = export(&w, &[]).await;
    assert_eq!(c.dpo_attempts, 1, "{:?}", c.skipped);

    // Started from another commit.
    pair(|a| a.base_commit = "aaaaaaa".into()).await;
    // Another system prompt.
    pair(|a| {
        a.trajectory = Some(
            a.trajectory
                .take()
                .unwrap()
                .replace("You are pi.", "You are pi, again."),
        )
    })
    .await;
    // Other tools.
    pair(|a| {
        a.trajectory = Some(a.trajectory.take().unwrap().replace(
            r#""content":"You are pi."}"#,
            r#""content":"You are pi.","toolsAdded":[{"name":"bash"}]}"#,
        ))
    })
    .await;
    let (_, c) = export(&w, &[]).await;
    assert_eq!(c.dpo_attempts, 1, "{:?}", c.skipped);
    assert_eq!(
        c.skipped["dpo_attempts: same prompt, different system prompt or tools"],
        2
    );
}

/// An attempt's newest review decides its label, including the same
/// reviewer's later review. Older reviews stay in `list_attempts`.
#[tokio::test]
async fn the_newest_review_decides_the_label() {
    let w = world().await;
    w.svc.set_training_opt_in("acme", true).await.unwrap();
    let t = task(&w, "One").await;
    let accepted_then_rejected = attempt(&w, &t, "p", "a", "## Done\n- f").await;
    let rejected_then_accepted = attempt(&w, &t, "p", "b", "## Done\n- f").await;

    let mut second = reject("crashes on empty input");
    second.claims = vec![ClaimCheck {
        claim: "Second review's claim".into(),
        supported: false,
        evidence: Some("text_utils.py:2".into()),
    }];
    let review = |a: &str, r: NewReview| {
        let (w, t, a) = (&w, &t, a.to_string());
        async move { w.svc.review_attempt(&w.reviewer, t, &a, &r).await.unwrap() }
    };
    review(&accepted_then_rejected, accept()).await;
    review(&accepted_then_rejected, second).await;
    review(&rejected_then_accepted, reject("first look")).await;
    review(&rejected_then_accepted, accept()).await;

    let (dir, c) = export(&w, &[]).await;
    // Only the attempt whose newest review accepts is an SFT example.
    assert_eq!(c.sft, 1);
    let sft = lines(dir.path(), "sft.jsonl");
    assert_eq!(sft.len(), 1);
    assert_eq!(sft[0]["id"], rejected_then_accepted.as_str());
    // Claims come from each attempt's newest review only.
    let mut claims: Vec<(String, String)> = lines(dir.path(), "claims.jsonl")
        .iter()
        .map(|c| {
            (
                c["attempt"].as_str().unwrap().to_string(),
                c["claim"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    claims.sort();
    let mut want = vec![
        (
            accepted_then_rejected.clone(),
            "Second review's claim".to_string(),
        ),
        (rejected_then_accepted.clone(), "Added f".to_string()),
    ];
    want.sort();
    assert_eq!(claims, want);

    // History is kept.
    let list = w.svc.list_attempts(&w.reviewer, &t).await.unwrap();
    for a in &list {
        assert_eq!(a.reviews.len(), 2);
    }
    let first = list
        .iter()
        .find(|a| a.id == accepted_then_rejected)
        .unwrap();
    assert_eq!(first.reviews[0].verdict, Verdict::Accept);
    assert_eq!(first.reviews[1].findings, ["crashes on empty input"]);
}

#[tokio::test]
async fn a_repeated_idempotency_key_returns_the_stored_attempt() {
    let w = world().await;
    let t = task(&w, "One").await;
    w.svc.claim_task(&w.worker, &t, None, None).await.unwrap();
    let mut a = new_attempt(&t);
    a.idempotency_key = Some("k1".into());
    let first = w.svc.record_attempt(&w.worker, &a).await.unwrap();
    let again = w.svc.record_attempt(&w.worker, &a).await.unwrap();
    assert_eq!(first.id, again.id);
    // A different key, and no key, each record a new attempt.
    a.idempotency_key = Some("k2".into());
    let other = w.svc.record_attempt(&w.worker, &a).await.unwrap();
    assert_ne!(first.id, other.id);
    a.idempotency_key = None;
    w.svc.record_attempt(&w.worker, &a).await.unwrap();
    w.svc.record_attempt(&w.worker, &a).await.unwrap();
    assert_eq!(w.svc.list_attempts(&w.worker, &t).await.unwrap().len(), 4);
}

#[tokio::test]
async fn a_key_used_for_another_task_is_a_conflict() {
    let w = world().await;
    let (t1, t2) = (task(&w, "One").await, task(&w, "Two").await);
    w.svc.claim_task(&w.worker, &t1, None, None).await.unwrap();
    w.svc.claim_task(&w.worker, &t2, None, None).await.unwrap();
    let mut a = new_attempt(&t1);
    a.idempotency_key = Some("k".into());
    w.svc.record_attempt(&w.worker, &a).await.unwrap();
    let mut b = new_attempt(&t2);
    b.idempotency_key = Some("k".into());
    let err = w.svc.record_attempt(&w.worker, &b).await.unwrap_err();
    assert!(matches!(err, Error::Conflict(_)), "{err}");
    assert!(
        w.svc
            .list_attempts(&w.worker, &t2)
            .await
            .unwrap()
            .is_empty()
    );
}

type UsageRow = (
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<f64>,
);

async fn usage_of(w: &World, id: &str) -> UsageRow {
    sqlx::query_as(
        "SELECT input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, turns, \
         api_ms, cost_usd FROM attempts WHERE id = ?",
    )
    .bind(id)
    .fetch_one(w.svc.pool())
    .await
    .unwrap()
}

const CLAUDE_USAGE_STREAM: &str = concat!(
    "{\"type\":\"system\",\"subtype\":\"init\"}\n",
    "{\"type\":\"assistant\",\"message\":{\"id\":\"m1\",\"content\":[{\"type\":\"text\",\"text\":\"ok\"}]}}\n",
    "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"duration_ms\":447000,",
    "\"duration_api_ms\":48600,\"num_turns\":15,\"total_cost_usd\":0.32,\"usage\":{",
    "\"input_tokens\":120,\"cache_creation_input_tokens\":4500,",
    "\"cache_read_input_tokens\":668000,\"output_tokens\":9100}}"
);

fn pi_usage_session() -> String {
    [
        r#"{"type":"session","version":3,"id":"s"}"#,
        r#"{"type":"message","id":"1","parentId":null,"message":{"role":"user","content":"go"}}"#,
        r#"{"type":"message","id":"2","parentId":"1","message":{"role":"assistant","content":[{"type":"text","text":"a"}],"usage":{"input":100,"output":10,"cacheRead":1000,"cacheWrite":50,"reasoning":3,"totalTokens":1160,"cost":{"total":0.01}}}}"#,
        r#"{"type":"message","id":"3","parentId":"2","message":{"role":"assistant","content":[{"type":"text","text":"b"}],"usage":{"input":200,"output":20,"cacheRead":2000,"cacheWrite":0,"reasoning":0,"totalTokens":2220,"cost":{"total":0.02}}}}"#,
    ]
    .join("\n")
}

/// Usage is read from each format at ingest, and stays NULL for a missing
/// or malformed trajectory, without failing the ingest. Usage is kept even
/// for a customer that is not opted in, whose trajectory is not stored.
#[tokio::test]
async fn usage_is_extracted_at_ingest() {
    let w = world().await;
    let t = task(&w, "One").await;
    let claude = attempt_with(&w, &t, "p1", "x", "## Done\n- a", |a| {
        a.trajectory = Some(CLAUDE_USAGE_STREAM.into());
        a.trajectory_format = Some(dataset::CLAUDE_STREAM.into());
    })
    .await;
    assert_eq!(
        usage_of(&w, &claude).await,
        (
            Some(120),
            Some(9100),
            Some(668000),
            Some(4500),
            Some(15),
            Some(48600),
            Some(0.32)
        )
    );
    let pi = attempt_with(&w, &t, "p2", "x", "## Done\n- b", |a| {
        a.trajectory = Some(pi_usage_session());
    })
    .await;
    let (i, o, cr, cw, turns, api, cost) = usage_of(&w, &pi).await;
    assert_eq!(
        (i, o, cr, cw, turns, api),
        (Some(300), Some(30), Some(3000), Some(50), Some(2), None)
    );
    assert!((cost.unwrap() - 0.03).abs() < 1e-9);

    let none = attempt_with(&w, &t, "p3", "x", "## Done\n- c", |a| {
        a.trajectory = None;
        a.trajectory_format = None;
    })
    .await;
    assert_eq!(
        usage_of(&w, &none).await,
        (None, None, None, None, None, None, None)
    );
    let bad = attempt_with(&w, &t, "p4", "x", "## Done\n- d", |a| {
        a.trajectory = Some("{not json\n\u{0}garbage".into());
    })
    .await;
    assert_eq!(
        usage_of(&w, &bad).await,
        (None, None, None, None, None, None, None)
    );
}

/// The backfill fills attempts that have a stored trajectory and no usage.
#[tokio::test]
async fn backfill_fills_missing_usage() {
    let w = world().await;
    w.svc.set_training_opt_in("acme", true).await.unwrap();
    let t = task(&w, "One").await;
    let id = attempt_with(&w, &t, "p1", "x", "## Done\n- a", |a| {
        a.trajectory = Some(pi_usage_session());
    })
    .await;
    sqlx::query("UPDATE attempts SET input_tokens = NULL, output_tokens = NULL, cache_read_tokens = NULL, cache_write_tokens = NULL, turns = NULL, cost_usd = NULL")
        .execute(w.svc.pool())
        .await
        .unwrap();
    assert_eq!(usage_of(&w, &id).await.0, None);
    assert_eq!(w.svc.backfill_usage().await.unwrap(), (1, 1));
    assert_eq!(usage_of(&w, &id).await.0, Some(300));
    assert_eq!(w.svc.backfill_usage().await.unwrap(), (0, 0));
}

/// /metrics text for a seeded database.
#[tokio::test]
async fn metrics_series_for_a_seeded_database() {
    let w = world().await;
    let t = task(&w, "One").await;
    let ok = attempt_with(&w, &t, "p1", "x", "## Done\n- a\n- b", |a| {
        a.trajectory = Some(CLAUDE_USAGE_STREAM.into());
        a.trajectory_format = Some(dataset::CLAUDE_STREAM.into());
        a.duration_ms = Some(2000);
    })
    .await;
    let failed = attempt_with(&w, &t, "p2", "x", "## Done\n- c", |a| {
        a.outcome = AttemptOutcome::Failed;
        a.error = Some("boom".into());
        a.trajectory = None;
        a.duration_ms = Some(500);
    })
    .await;
    let _ = failed;
    let mut r = accept();
    r.claims = vec![
        ClaimCheck {
            claim: "a".into(),
            supported: true,
            evidence: None,
        },
        ClaimCheck {
            claim: "b".into(),
            supported: false,
            evidence: None,
        },
    ];
    w.svc
        .review_attempt(&w.reviewer, &t, &ok, &r)
        .await
        .unwrap();

    let m = autobahn_server::metrics::render(&w.svc, &[]).await.unwrap();
    let l = r#"model="Qwen3.5-9B",agent="pi",project="WEB""#;
    for expect in [
        format!(r#"autobahn_attempts_total{{{l},outcome="succeeded"}} 1"#),
        format!(r#"autobahn_attempts_total{{{l},outcome="failed"}} 1"#),
        format!(r#"autobahn_reviews_total{{{l},verdict="accept"}} 1"#),
        format!(r#"autobahn_claims_checked_total{{{l}}} 2"#),
        format!(r#"autobahn_claims_unsupported_total{{{l}}} 1"#),
        format!(r#"autobahn_attempts_with_usage_total{{{l}}} 1"#),
        format!(r#"autobahn_tokens_total{{{l},kind="input"}} 120"#),
        format!(r#"autobahn_tokens_total{{{l},kind="output"}} 9100"#),
        format!(r#"autobahn_tokens_total{{{l},kind="cache_read"}} 668000"#),
        format!(r#"autobahn_tokens_total{{{l},kind="cache_write"}} 4500"#),
        format!(r#"autobahn_turns_total{{{l}}} 15"#),
        format!(r#"autobahn_attempt_wall_seconds_total{{{l}}} 2.5"#),
        format!(r#"autobahn_attempt_api_seconds_total{{{l}}} 48.6"#),
        format!(r#"autobahn_attempt_cost_usd_total{{{l}}} 0.32"#),
        "# TYPE autobahn_tokens_total counter".to_string(),
    ] {
        assert!(m.contains(&expect), "missing {expect}\n{m}");
    }
}

/// Usage is read from a trajectory that is too big to store.
#[tokio::test]
async fn oversize_trajectory_is_not_stored_but_has_usage() {
    let w = world().await;
    w.svc.set_training_opt_in("acme", true).await.unwrap();
    let t = task(&w, "One").await;
    let pad = "x".repeat(autobahn_server::service::MAX_TRAJECTORY_BYTES + 1);
    let big = format!("{{\"type\":\"system\",\"pad\":\"{pad}\"}}\n{CLAUDE_USAGE_STREAM}");
    let id = attempt_with(&w, &t, "p1", "x", "## Done\n- a", |a| {
        a.trajectory = Some(big);
        a.trajectory_format = Some(dataset::CLAUDE_STREAM.into());
    })
    .await;
    let stored: Option<String> = sqlx::query_scalar("SELECT trajectory FROM attempts WHERE id = ?")
        .bind(&id)
        .fetch_one(w.svc.pool())
        .await
        .unwrap();
    assert_eq!(stored, None);
    assert_eq!(usage_of(&w, &id).await.0, Some(120));
}

/// A request with no trajectory may carry client-read usage; it is stored,
/// bounded. With a trajectory, the server's own extraction wins.
#[tokio::test]
async fn client_usage_is_stored_only_without_a_trajectory() {
    use autobahn_types::usage::{MAX_COUNT, Usage};
    let w = world().await;
    let t = task(&w, "One").await;
    let sent = Usage {
        input_tokens: Some(7),
        output_tokens: Some(-5),
        turns: Some(MAX_COUNT + 1),
        cost_usd: Some(1.5),
        ..Default::default()
    };
    let s = sent.clone();
    let none = attempt_with(&w, &t, "p1", "x", "## Done\n- a", |a| {
        a.trajectory = None;
        a.usage = Some(s);
    })
    .await;
    assert_eq!(
        usage_of(&w, &none).await,
        (Some(7), None, None, None, None, None, Some(1.5))
    );
    let s = sent.clone();
    let with = attempt_with(&w, &t, "p2", "y", "## Done\n- b", |a| {
        a.trajectory = Some(CLAUDE_USAGE_STREAM.into());
        a.trajectory_format = Some(dataset::CLAUDE_STREAM.into());
        a.usage = Some(s);
    })
    .await;
    assert_eq!(usage_of(&w, &with).await.0, Some(120));
    assert_ne!(usage_of(&w, &with).await.6, Some(1.5));
}

/// Label values are escaped in the exposition text.
#[tokio::test]
async fn metrics_escape_label_values() {
    let w = world().await;
    let t = task(&w, "One").await;
    attempt_with(&w, &t, "p1", "x", "## Done\n- a", |a| {
        a.agent.model = Some("a\"b\\c\nd".into());
    })
    .await;
    let m = autobahn_server::metrics::render(&w.svc, &[]).await.unwrap();
    assert!(m.contains(r#"model="a\"b\\c\nd""#), "{m}");
    assert!(!m.contains("c\nd"), "raw newline in a label\n{m}");
}

/// Stored data cannot make render() fail or print a non-finite number.
#[tokio::test]
async fn metrics_survive_extreme_values() {
    let w = world().await;
    let t = task(&w, "One").await;
    let huge = "{\"type\":\"result\",\"num_turns\":1e30,\"total_cost_usd\":1.5e308,\"usage\":{\"output_tokens\":9223372036854775807,\"input_tokens\":3}}";
    for p in ["p1", "p2"] {
        attempt_with(&w, &t, p, "x", "## Done\n- a", |a| {
            a.trajectory = Some(huge.into());
            a.trajectory_format = Some(dataset::CLAUDE_STREAM.into());
        })
        .await;
    }
    let m = autobahn_server::metrics::render(&w.svc, &[]).await.unwrap();
    assert!(m.contains(r#"kind="input"} 6"#), "{m}");
    assert!(m.contains(r#"kind="output"} 0"#), "{m}");
    assert!(!m.contains("inf") && !m.contains("NaN"), "{m}");

    // Values written to the table directly, not through extraction.
    sqlx::query(
        "UPDATE attempts SET output_tokens = 9223372036854775807, turns = 9223372036854775807",
    )
    .execute(w.svc.pool())
    .await
    .unwrap();
    let m = autobahn_server::metrics::render(&w.svc, &[]).await.unwrap();
    // 2 attempts at i64::MAX output tokens, summed as floats.
    assert!(m.contains(r#"kind="output"} 18446744073709552000"#), "{m}");
}

/// An excluded project contributes to no series.
#[tokio::test]
async fn metrics_exclude_projects() {
    let w = world().await;
    w.svc
        .create_project(&w.alice, "acme", "SECRET", "Secret", "", None)
        .await
        .unwrap();
    let open = task(&w, "One").await;
    let secret = w
        .svc
        .create_task(
            &w.alice,
            NewTask {
                project: "SECRET".into(),
                title: "Hidden".into(),
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .reference;
    let mut ids = vec![];
    for t in [&open, &secret] {
        let id = attempt_with(&w, t, "p", "x", "## Done\n- a", |a| {
            a.trajectory = Some(CLAUDE_USAGE_STREAM.into());
            a.trajectory_format = Some(dataset::CLAUDE_STREAM.into());
        })
        .await;
        let mut r = accept();
        r.claims = vec![ClaimCheck {
            claim: "a".into(),
            supported: false,
            evidence: None,
        }];
        w.svc.review_attempt(&w.reviewer, t, &id, &r).await.unwrap();
        ids.push(id);
    }

    let all = autobahn_server::metrics::render(&w.svc, &[]).await.unwrap();
    assert!(all.contains(r#"project="SECRET""#), "{all}");

    let m = autobahn_server::metrics::render(&w.svc, &["SECRET".to_string()])
        .await
        .unwrap();
    assert!(!m.contains("SECRET"), "{m}");
    // Every count is that of the one remaining project's one attempt.
    let l = r#"model="Qwen3.5-9B",agent="pi",project="WEB""#;
    for expect in [
        format!(r#"autobahn_attempts_total{{{l},outcome="succeeded"}} 1"#),
        format!(r#"autobahn_reviews_total{{{l},verdict="accept"}} 1"#),
        format!(r#"autobahn_claims_checked_total{{{l}}} 1"#),
        format!(r#"autobahn_attempts_with_usage_total{{{l}}} 1"#),
        format!(r#"autobahn_tokens_total{{{l},kind="output"}} 9100"#),
    ] {
        assert!(m.contains(&expect), "missing {expect}\n{m}");
    }
    assert_eq!(m.matches("autobahn_attempts_total{").count(), 1, "{m}");
    assert_eq!(
        m.lines().filter(|l| l.contains("project=")).count(),
        all.lines()
            .filter(|l| l.contains("project=\"WEB\""))
            .count(),
        "{m}"
    );

    // After a rename, excluding the former key still hides the project, and
    // excluding the new key does too.
    w.svc
        .rename_project("SECRET", "HIDDEN", false)
        .await
        .unwrap();
    for key in ["SECRET", "HIDDEN"] {
        let after = autobahn_server::metrics::render(&w.svc, &[key.to_string()])
            .await
            .unwrap();
        assert_eq!(after, m, "excluding {key}");
    }
}

const WORKER_V: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const REVIEW_V: &str = "2222222222222222222222222222222222222222222222222222222222222222";
const OTHER_V: &str = "3333333333333333333333333333333333333333333333333333333333333333";

/// An attempt's and a review's template name and version are stored, listed
/// and exported with the records that use them. Rows without them read back
/// as None and export as null.
#[tokio::test]
async fn prompt_template_fields_are_stored_and_exported() {
    let w = world().await;
    w.svc.set_training_opt_in("acme", true).await.unwrap();
    let t = task(&w, "t").await;
    let with = attempt_with(&w, &t, "p1", "a", "## Done\n- f", |a| {
        a.prompt_template = Some("autobahn-dispatch".into());
        a.prompt_template_version = Some(WORKER_V.into());
    })
    .await;
    let t2 = task(&w, "t2").await;
    let without = attempt(&w, &t2, "p2", "a", "## Done\n- f").await;
    let mut r = accept();
    r.prompt_template = Some("cs-review".into());
    r.prompt_template_version = Some(REVIEW_V.into());
    let rv = w
        .svc
        .review_attempt(&w.reviewer, &t, &with, &r)
        .await
        .unwrap();
    assert_eq!(rv.prompt_template.as_deref(), Some("cs-review"));
    assert_eq!(rv.prompt_template_version.as_deref(), Some(REVIEW_V));
    w.svc
        .review_attempt(&w.reviewer, &t2, &without, &accept())
        .await
        .unwrap();

    let a = &w.svc.list_attempts(&w.alice, &t).await.unwrap()[0];
    assert_eq!(a.prompt_template.as_deref(), Some("autobahn-dispatch"));
    assert_eq!(a.prompt_template_version.as_deref(), Some(WORKER_V));
    assert_eq!(a.reviews[0].prompt_template.as_deref(), Some("cs-review"));
    let b = &w.svc.list_attempts(&w.alice, &t2).await.unwrap()[0];
    assert_eq!(b.prompt_template, None);
    assert_eq!(b.prompt_template_version, None);
    assert_eq!(b.reviews[0].prompt_template, None);

    let (dir, _) = export(&w, &[]).await;
    let sft = lines(dir.path(), "sft.jsonl");
    assert_eq!(sft.len(), 2);
    let find = |id: &str| sft.iter().find(|r| r["id"] == id).unwrap();
    assert_eq!(find(&with)["prompt_template"]["name"], "autobahn-dispatch");
    assert_eq!(find(&with)["prompt_template"]["version"], WORKER_V);
    assert_eq!(find(&with)["labeler_prompt_template"]["name"], "cs-review");
    assert_eq!(find(&with)["labeler_prompt_template"]["version"], REVIEW_V);
    assert!(find(&without)["prompt_template"]["version"].is_null());
    assert!(find(&without)["labeler_prompt_template"]["name"].is_null());
    let claims = lines(dir.path(), "claims.jsonl");
    let c = claims
        .iter()
        .find(|r| r["attempt"] == with.as_str())
        .unwrap();
    assert_eq!(c["labeler_prompt_template"]["version"], REVIEW_V);
    assert_eq!(c["prompt_template"]["version"], WORKER_V);
}

/// Setting the model changes what `list_attempts` and the training export
/// return and writes exactly one event with the old and new model, the
/// reason and the actor.
#[tokio::test]
async fn set_attempt_model_changes_the_model_and_records_an_event() {
    let w = world().await;
    w.svc.set_training_opt_in("acme", true).await.unwrap();
    let t = task(&w, "One").await;
    let a = attempt(&w, &t, "p", "a", "## Done\n- f").await;
    let other = attempt(&w, &t, "p2", "b", "## Done\n- f").await;
    for id in [&a, &other] {
        w.svc
            .review_attempt(&w.reviewer, &t, id, &accept())
            .await
            .unwrap();
    }
    let model_of = |list: &[autobahn_server::model::Attempt], id: &str| {
        list.iter()
            .find(|x| x.id == id)
            .unwrap()
            .agent
            .model
            .clone()
    };
    let list = w.svc.list_attempts(&w.reviewer, &t).await.unwrap();
    assert_eq!(model_of(&list, &a).as_deref(), Some("Qwen3.5-9B"));

    w.svc
        .set_attempt_model(&a, "inkling-2-mini", "stale config", "root")
        .await
        .unwrap();

    let list = w.svc.list_attempts(&w.reviewer, &t).await.unwrap();
    assert_eq!(model_of(&list, &a).as_deref(), Some("inkling-2-mini"));
    assert_eq!(model_of(&list, &other).as_deref(), Some("Qwen3.5-9B"));
    let (dir, _) = export(&w, &[]).await;
    let sft = lines(dir.path(), "sft.jsonl");
    let get = |id: &str| sft.iter().find(|r| r["id"] == id).unwrap()["model"].clone();
    assert_eq!(get(&a), "inkling-2-mini");
    assert_eq!(get(&other), "Qwen3.5-9B");

    let rows: Vec<(String,)> =
        sqlx::query_as("SELECT data FROM events WHERE kind = 'model_changed'")
            .fetch_all(w.svc.pool())
            .await
            .unwrap();
    assert_eq!(rows.len(), 1);
    let data: Value = serde_json::from_str(&rows[0].0).unwrap();
    assert_eq!(
        data,
        serde_json::json!({
            "attempt": a,
            "from": "Qwen3.5-9B",
            "to": "inkling-2-mini",
            "reason": "stale config",
            "by": "root",
        })
    );
}

/// An unknown attempt id is refused and nothing is written.
#[tokio::test]
async fn set_attempt_model_refuses_unknown_attempt() {
    let w = world().await;
    let t = task(&w, "One").await;
    let a = attempt(&w, &t, "p", "a", "## Done\n- f").await;
    let err = w
        .svc
        .set_attempt_model("no-such-attempt", "x", "r", "root")
        .await
        .unwrap_err();
    assert!(matches!(err, Error::NotFound(_)), "{err}");
    let list = w.svc.list_attempts(&w.reviewer, &t).await.unwrap();
    assert_eq!(
        list.iter()
            .find(|x| x.id == a)
            .unwrap()
            .agent
            .model
            .as_deref(),
        Some("Qwen3.5-9B")
    );
    let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM events WHERE kind = 'model_changed'")
        .fetch_one(w.svc.pool())
        .await
        .unwrap();
    assert_eq!(n, 0);
}

/// An empty or untrimmed model, an empty reason and an over-long field are
/// refused and change nothing.
#[tokio::test]
async fn set_attempt_model_validates_its_arguments() {
    let w = world().await;
    let t = task(&w, "One").await;
    let a = attempt(&w, &t, "p", "a", "## Done\n- f").await;
    let long = "x".repeat(300);
    for (model, reason) in [
        ("", "r"),
        ("  ", "r"),
        ("m ", "r"),
        (" m", "r"),
        ("m", ""),
        ("m", "  "),
        (long.as_str(), "r"),
        ("m", long.as_str()),
    ] {
        let err = w
            .svc
            .set_attempt_model(&a, model, reason, "root")
            .await
            .unwrap_err();
        assert!(
            matches!(err, Error::Invalid(_)),
            "{model:?} {reason:?}: {err}"
        );
    }
    let list = w.svc.list_attempts(&w.reviewer, &t).await.unwrap();
    assert_eq!(
        list.iter()
            .find(|x| x.id == a)
            .unwrap()
            .agent
            .model
            .as_deref(),
        Some("Qwen3.5-9B")
    );
    let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM events WHERE kind = 'model_changed'")
        .fetch_one(w.svc.pool())
        .await
        .unwrap();
    assert_eq!(n, 0);
}

/// Pair exports carry the worker template of each side and the labeler
/// template of each side's newest review.
#[tokio::test]
async fn dpo_pairs_export_template_fields() {
    let w = world().await;
    w.svc.set_training_opt_in("acme", true).await.unwrap();
    let t = task(&w, "One").await;
    let bad = attempt_with(&w, &t, "same prompt", "wrong", "## Done\n- f", |a| {
        a.prompt_template = Some("rejected-tpl".into());
        a.prompt_template_version = Some(OTHER_V.into());
    })
    .await;
    let mut r = reject("wrong answer");
    r.prompt_template = Some("bad-labeler".into());
    r.prompt_template_version = Some(OTHER_V.into());
    w.svc
        .review_attempt(&w.reviewer, &t, &bad, &r)
        .await
        .unwrap();
    let good = attempt_with(&w, &t, "same prompt", "right", "## Done\n- f", |a| {
        a.prompt_template = Some("chosen-tpl".into());
        a.prompt_template_version = Some(WORKER_V.into());
    })
    .await;
    let mut r = accept();
    r.prompt_template = Some("good-labeler".into());
    r.prompt_template_version = Some(REVIEW_V.into());
    w.svc
        .review_attempt(&w.reviewer, &t, &good, &r)
        .await
        .unwrap();
    let (dir, _) = export(&w, &[]).await;
    let pairs = lines(dir.path(), "dpo_attempts.jsonl");
    assert_eq!(pairs.len(), 1);
    let p = &pairs[0];
    assert_eq!(p["chosen_prompt_template"]["name"], "chosen-tpl");
    assert_eq!(p["chosen_prompt_template"]["version"], WORKER_V);
    assert_eq!(p["rejected_prompt_template"]["name"], "rejected-tpl");
    assert_eq!(p["rejected_prompt_template"]["version"], OTHER_V);
    assert_eq!(p["labeler_prompt_templates"][0]["name"], "good-labeler");
    assert_eq!(p["labeler_prompt_templates"][0]["version"], REVIEW_V);
    assert_eq!(p["labeler_prompt_templates"][1]["name"], "bad-labeler");
    assert_eq!(p["labeler_prompt_templates"][1]["version"], OTHER_V);
}

/// Names and versions are length-limited, empty or whitespace-padded names are refused, and a
/// version must be a lowercase hex sha256, on attempts and on reviews.
#[tokio::test]
async fn prompt_template_fields_are_validated() {
    let w = world().await;
    let t = task(&w, "One").await;
    w.svc.claim_task(&w.worker, &t, None, None).await.unwrap();
    let bad_values: [(&str, Option<String>, Option<String>, &str); 13] = [
        ("long version", None, Some("a".repeat(257)), "longer than"),
        ("long name", Some("n".repeat(257)), None, "longer than"),
        ("empty name", Some("".into()), None, "must not be empty"),
        ("blank name", Some("   ".into()), None, "must not be empty"),
        (
            "padded name",
            Some(" x".into()),
            None,
            "leading or trailing",
        ),
        (
            "trailing space",
            Some("x ".into()),
            None,
            "leading or trailing",
        ),
        ("empty version", None, Some("".into()), "64 lowercase hex"),
        ("label", None, Some("v1".into()), "64 lowercase hex"),
        ("upper", None, Some("A".repeat(64)), "64 lowercase hex"),
        ("short", None, Some("a".repeat(63)), "64 lowercase hex"),
        ("long", None, Some("a".repeat(65)), "64 lowercase hex"),
        ("not hex", None, Some("g".repeat(64)), "64 lowercase hex"),
        (
            "empty input",
            None,
            Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".into()),
            "empty input",
        ),
    ];
    let good = attempt(&w, &t, "p", "a", "## Done\n- f").await;
    for (what, name, version, msg) in bad_values {
        let mut a = new_attempt(&t);
        a.prompt_template = name.clone();
        a.prompt_template_version = version.clone();
        let e = w.svc.record_attempt(&w.worker, &a).await.unwrap_err();
        assert!(e.to_string().contains(msg), "attempt {what}: {e}");
        let mut r = accept();
        r.prompt_template = name;
        r.prompt_template_version = version;
        let e = w
            .svc
            .review_attempt(&w.reviewer, &t, &good, &r)
            .await
            .unwrap_err();
        assert!(e.to_string().contains(msg), "review {what}: {e}");
    }
}

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;

/// Record, review and export one attempt on `t`; returns whether its content
/// was stored and how many attempts the export holds.
async fn stored_and_exported(w: &World, t: &str, tag: &str) -> (bool, usize) {
    let id = attempt(w, t, tag, "a", "## Done\n- f").await;
    w.svc
        .review_attempt(&w.reviewer, t, &id, &accept())
        .await
        .unwrap();
    let list = w.svc.list_attempts(&w.reviewer, t).await.unwrap();
    let stored = list.iter().find(|a| a.id == id).unwrap().content_stored;
    let (_dir, c) = export(w, &[]).await;
    (stored, c.attempts)
}

#[tokio::test]
async fn project_in_overrides_customer_out() {
    let w = world().await;
    let t = task(&w, "One").await;
    let p = w.svc.set_project_training("WEB", Some(true)).await.unwrap();
    assert!(p.training);
    assert_eq!(p.training_source, "project");
    assert_eq!(stored_and_exported(&w, &t, "p1").await, (true, 1));
}

#[tokio::test]
async fn project_out_overrides_customer_in() {
    let w = world().await;
    let t = task(&w, "One").await;
    w.svc.set_training_opt_in("acme", true).await.unwrap();
    let p = w
        .svc
        .set_project_training("WEB", Some(false))
        .await
        .unwrap();
    assert!(!p.training);
    assert_eq!(p.training_source, "project");
    assert_eq!(stored_and_exported(&w, &t, "p1").await, (false, 0));
}

/// Content stored while the project was opted in leaves the export once the
/// project opts out, though its customer is still in.
#[tokio::test]
async fn project_out_excludes_content_stored_while_in() {
    let w = world().await;
    let t = task(&w, "One").await;
    w.svc.set_training_opt_in("acme", true).await.unwrap();
    assert_eq!(stored_and_exported(&w, &t, "p1").await, (true, 1));
    w.svc
        .set_project_training("WEB", Some(false))
        .await
        .unwrap();
    let (_dir, c) = export(&w, &[]).await;
    assert_eq!(c.attempts, 0);
}

#[tokio::test]
async fn project_inherit_follows_the_customer() {
    let w = world().await;
    let t = task(&w, "One").await;
    let p = w.svc.get_project(&w.alice, "WEB").await.unwrap();
    assert!(!p.training);
    assert_eq!(p.training_source, "customer");
    w.svc
        .set_project_training("WEB", Some(false))
        .await
        .unwrap();
    w.svc.set_training_opt_in("acme", true).await.unwrap();
    let p = w.svc.set_project_training("WEB", None).await.unwrap();
    assert!(p.training);
    assert_eq!(p.training_source, "customer");
    assert_eq!(stored_and_exported(&w, &t, "p1").await, (true, 1));
    w.svc.set_training_opt_in("acme", false).await.unwrap();
    let p = w.svc.get_project(&w.alice, "WEB").await.unwrap();
    assert!(!p.training);
}

#[tokio::test]
async fn project_setting_is_per_project_and_survives_a_rename() {
    let w = world().await;
    w.svc
        .create_project(&w.alice, "acme", "API", "Api", "", None)
        .await
        .unwrap();
    w.svc.set_project_training("WEB", Some(true)).await.unwrap();
    w.svc.rename_project("WEB", "SITE", false).await.unwrap();
    // The setting stayed with the project.
    let p = w.svc.get_project(&w.alice, "SITE").await.unwrap();
    assert!(p.training);
    assert_eq!(p.training_source, "project");
    // The former key resolves to the same project.
    let p = w
        .svc
        .set_project_training("web", Some(false))
        .await
        .unwrap();
    assert_eq!(p.key, "SITE");
    assert!(!p.training);
    let p = w.svc.get_project(&w.alice, "SITE").await.unwrap();
    assert!(!p.training);
    let api = w.svc.get_project(&w.alice, "API").await.unwrap();
    assert!(!api.training);
    assert_eq!(api.training_source, "customer");
    assert!(matches!(
        w.svc.set_project_training("NOPE", None).await,
        Err(Error::NotFound(_))
    ));
}

#[tokio::test]
async fn changing_a_project_setting_records_an_event() {
    let w = world().await;
    w.svc.set_project_training("WEB", Some(true)).await.unwrap();
    w.svc.set_project_training("WEB", None).await.unwrap();
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT e.kind, e.data FROM events e JOIN projects p ON p.id = e.project_id \
         WHERE p.key = 'WEB' AND e.kind = 'training_changed' ORDER BY e.id",
    )
    .fetch_all(w.svc.pool())
    .await
    .unwrap();
    let data: Vec<Value> = rows
        .iter()
        .map(|r| serde_json::from_str(&r.1).unwrap())
        .collect();
    assert_eq!(data.len(), 2);
    assert_eq!(data[0], serde_json::json!({ "from": null, "to": true }));
    assert_eq!(data[1], serde_json::json!({ "from": true, "to": null }));
}

/// The storage class of an attempt's trajectory and diff: "text" as 0.1.25
/// and earlier wrote them, "blob" once compressed (AB-184).
async fn stored_types(w: &World, id: &str) -> (String, String) {
    sqlx::query_as("SELECT typeof(trajectory), typeof(diff) FROM attempts WHERE id = ?")
        .bind(id)
        .fetch_one(w.svc.pool())
        .await
        .unwrap()
}

/// The first four stored bytes of an attempt's trajectory and diff, in hex.
async fn stored_magic(w: &World, id: &str) -> (String, String) {
    sqlx::query_as(
        "SELECT hex(substr(trajectory, 1, 4)), hex(substr(diff, 1, 4)) FROM attempts WHERE id = ?",
    )
    .bind(id)
    .fetch_one(w.svc.pool())
    .await
    .unwrap()
}

/// The zstd frame magic, as `hex()` prints it.
const ZSTD_MAGIC: &str = "28B52FFD";

/// What `training_attempts` returns for an attempt's trajectory and diff.
async fn read_back(w: &World, id: &str) -> (Option<String>, Option<String>) {
    let all = w.svc.training_attempts().await.unwrap();
    let a = all.into_iter().find(|a| a.id == id).unwrap();
    (a.trajectory, a.diff)
}

/// A trajectory and diff written as TEXT (before AB-184) and ones written
/// compressed (after it) read back byte-identical through
/// `training_attempts` and the export, in a database holding both forms
/// and again after `compress_attempt_content` rewrites the TEXT row.
#[tokio::test]
async fn text_and_compressed_content_read_back_identical() {
    let w = world().await;
    w.svc.set_training_opt_in("acme", true).await.unwrap();
    let t = task(&w, "One").await;
    // Non-ASCII, a trailing newline and a quote, so a byte lost or changed
    // anywhere shows.
    let (old_answer, old_diff) = ("old ✓ \\\"answer\\\"", "+def f():\n+    return 'héllo'\n");
    let (new_answer, new_diff) = ("new — answer", "-x\n+ÿ y\n\n");
    let old = attempt_with(&w, &t, "p1", old_answer, "## Done\n- a", |a| {
        a.diff = Some(old_diff.into());
    })
    .await;
    let new = attempt_with(&w, &t, "p2", new_answer, "## Done\n- b", |a| {
        a.diff = Some(new_diff.into());
    })
    .await;
    // Store `old` as 0.1.25 did: a String bound to the TEXT column.
    sqlx::query("UPDATE attempts SET trajectory = ?, diff = ? WHERE id = ?")
        .bind(session(old_answer))
        .bind(old_diff)
        .bind(&old)
        .execute(w.svc.pool())
        .await
        .unwrap();
    assert_eq!(stored_types(&w, &old).await, ("text".into(), "text".into()));
    assert_eq!(stored_types(&w, &new).await, ("blob".into(), "blob".into()));
    let zstd = (ZSTD_MAGIC.to_string(), ZSTD_MAGIC.to_string());
    assert_eq!(stored_magic(&w, &new).await, zstd);
    for id in [&old, &new] {
        w.svc
            .review_attempt(&w.reviewer, &t, id, &accept())
            .await
            .unwrap();
    }
    let expect_old = (Some(session(old_answer)), Some(old_diff.to_string()));
    let expect_new = (Some(session(new_answer)), Some(new_diff.to_string()));

    // Mixed: one TEXT row, one compressed row.
    assert_eq!(read_back(&w, &old).await, expect_old);
    assert_eq!(read_back(&w, &new).await, expect_new);
    let (mixed_dir, _) = export(&w, &[]).await;
    let claims = lines(mixed_dir.path(), "claims.jsonl");
    let diff_of = |id: &str| {
        claims.iter().find(|c| c["attempt"] == id).unwrap()["diff"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(diff_of(&old), old_diff);
    assert_eq!(diff_of(&new), new_diff);
    let sft = lines(mixed_dir.path(), "sft.jsonl");
    let answer_of = |id: &str| {
        sft.iter().find(|c| c["id"] == id).unwrap()["messages"][2]["content"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(answer_of(&old), old_answer.replace("\\\"", "\""));
    assert_eq!(answer_of(&new), new_answer);

    // Compressing rewrites only the TEXT row, and nothing a reader sees.
    let stats = w.svc.compress_attempt_content().await.unwrap();
    assert_eq!(stats.rows, 1);
    assert_eq!(
        stats.bytes_before,
        (session(old_answer).len() + old_diff.len()) as u64
    );
    assert_eq!(stored_types(&w, &old).await, ("blob".into(), "blob".into()));
    assert_eq!(stored_magic(&w, &old).await, zstd);
    assert_eq!(read_back(&w, &old).await, expect_old);
    assert_eq!(read_back(&w, &new).await, expect_new);
    let (compressed_dir, _) = export(&w, &[]).await;
    for f in [
        "sft.jsonl",
        "claims.jsonl",
        "dpo_handoff.jsonl",
        "dpo_attempts.jsonl",
    ] {
        assert_eq!(
            std::fs::read(mixed_dir.path().join(f)).unwrap(),
            std::fs::read(compressed_dir.path().join(f)).unwrap(),
            "{f} differs after compression"
        );
    }
    // A second run finds nothing left to do.
    assert_eq!(w.svc.compress_attempt_content().await.unwrap().rows, 0);
}

/// The usage backfill reads a TEXT trajectory and a compressed one alike.
#[tokio::test]
async fn backfill_reads_text_and_compressed_trajectories() {
    let w = world().await;
    w.svc.set_training_opt_in("acme", true).await.unwrap();
    let t = task(&w, "One").await;
    let mut ids = Vec::new();
    for p in ["p1", "p2"] {
        ids.push(
            attempt_with(&w, &t, p, "x", "## Done\n- a", |a| {
                a.trajectory = Some(pi_usage_session());
            })
            .await,
        );
    }
    sqlx::query("UPDATE attempts SET trajectory = ? WHERE id = ?")
        .bind(pi_usage_session())
        .bind(&ids[0])
        .execute(w.svc.pool())
        .await
        .unwrap();
    assert_eq!(stored_types(&w, &ids[0]).await.0, "text");
    assert_eq!(stored_types(&w, &ids[1]).await.0, "blob");
    sqlx::query("UPDATE attempts SET input_tokens = NULL, output_tokens = NULL, cache_read_tokens = NULL, cache_write_tokens = NULL, turns = NULL, cost_usd = NULL")
        .execute(w.svc.pool())
        .await
        .unwrap();
    sqlx::query("DELETE FROM attempt_turns")
        .execute(w.svc.pool())
        .await
        .unwrap();
    assert_eq!(w.svc.backfill_usage().await.unwrap(), (2, 2));
    for id in &ids {
        assert_eq!(usage_of(&w, id).await.0, Some(300));
        let u = w.svc.attempt_usage(&w.alice, id, true).await.unwrap();
        assert_eq!(u.turns.unwrap().len(), 2);
    }
}

/// A pi session whose assistant turn was served by `served`, as pi writes
/// it: the API's model string, with no provider prefix.
fn served_session(answer: &str, served: &str) -> String {
    session(answer).replace(
        r#""role":"assistant","#,
        &format!(r#""role":"assistant","responseModel":"{served}","#),
    )
}

async fn stored_job_and_served(w: &World, id: &str) -> (Option<String>, Option<String>) {
    sqlx::query_as("SELECT job_id, served_models FROM attempts WHERE id = ?")
        .bind(id)
        .fetch_one(w.svc.pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn an_attempt_from_an_older_client_stores_null_and_is_not_flagged() {
    let w = world().await;
    w.svc.set_training_opt_in("acme", true).await.unwrap();
    let t = task(&w, "One").await;
    // What an older client sends: JSON with neither field.
    let older = |a: &mut NewAttempt| {
        let json = serde_json::to_value(&*a).unwrap();
        let o = json.as_object().unwrap();
        assert!(!o.contains_key("job_id") && !o.contains_key("served_models"));
        *a = serde_json::from_value(json).unwrap();
    };
    let bad = attempt_with(&w, &t, "p", "wrong", "## Done\n- f", older).await;
    let good = attempt_with(&w, &t, "p", "right", "## Done\n- f", older).await;
    w.svc
        .review_attempt(&w.reviewer, &t, &bad, &reject("wrong answer"))
        .await
        .unwrap();
    w.svc
        .review_attempt(&w.reviewer, &t, &good, &accept())
        .await
        .unwrap();
    assert_eq!(stored_job_and_served(&w, &good).await, (None, None));

    let (dir, c) = export(&w, &[]).await;
    assert_eq!(c.model_mismatch, 0);
    let sft = lines(dir.path(), "sft.jsonl");
    assert_eq!(sft[0].get("served_models"), Some(&Value::Null));
    assert_eq!(sft[0]["model_mismatch"], false);
    let pair = &lines(dir.path(), "dpo_attempts.jsonl")[0];
    for side in ["chosen", "rejected"] {
        assert_eq!(
            pair.get(format!("{side}_served_models")),
            Some(&Value::Null)
        );
        assert_eq!(pair[format!("{side}_model_mismatch")], false);
    }
}

#[tokio::test]
async fn too_many_or_too_long_served_models_are_cut_not_refused() {
    let w = world().await;
    let t = task(&w, "One").await;
    let many: Vec<String> = (10..27).map(|i| format!("m{i}")).collect();
    let id = attempt_with(&w, &t, "p", "a", "## Done\n- f", |a| {
        a.served_models = Some(many.clone());
    })
    .await;
    let list = w.svc.list_attempts(&w.reviewer, &t).await.unwrap();
    let stored = |id: &str| {
        list.iter()
            .find(|a| a.id == id)
            .and_then(|a| a.served_models.clone())
    };
    assert_eq!(stored(&id), Some(many[..16].to_vec()));

    let id = attempt_with(&w, &t, "p", "b", "## Done\n- f", |a| {
        a.served_models = Some(vec!["x".repeat(300)]);
    })
    .await;
    let list = w.svc.list_attempts(&w.reviewer, &t).await.unwrap();
    let a = list.iter().find(|a| a.id == id).unwrap();
    assert_eq!(a.served_models, Some(vec!["x".repeat(256)]));
}

#[tokio::test]
async fn a_served_model_is_covered_by_the_exclusions() {
    let w = world().await;
    w.svc.set_training_opt_in("acme", true).await.unwrap();
    // Named by the column alone, and by the trajectory alone (an attempt an
    // older client recorded).
    let t = task(&w, "One").await;
    let by_column = attempt_with(&w, &t, "p1", "a", "## Done\n- f", |a| {
        a.served_models = Some(vec!["claude-haiku".into()]);
    })
    .await;
    let t2 = task(&w, "Two").await;
    let by_trajectory = attempt_with(&w, &t2, "p2", "b", "## Done\n- f", |a| {
        a.trajectory = Some(served_session("b", "claude-haiku"));
    })
    .await;
    for (t, id) in [(&t, &by_column), (&t2, &by_trajectory)] {
        w.svc
            .review_attempt(&w.reviewer, t, id, &accept())
            .await
            .unwrap();
    }
    let (_, c) = export(&w, &[]).await;
    assert_eq!(c.sft, 2);
    let (_, c) = export(&w, &["claude-haiku"]).await;
    assert_eq!(c.sft, 0, "{:?}", c.skipped);
    assert_eq!(c.skipped["sft: worker model excluded"], 2);
}

/// Through the binary, so the test covers how `training-export` finds the
/// mapping: the file named by AUTOBAHN_LABEL_MAP, and --map-label over it.
#[tokio::test]
async fn export_labels_follow_the_configured_mapping() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("db.sqlite");
    let w = world_at(&format!("sqlite://{}", db.display())).await;
    w.svc.set_training_opt_in("acme", true).await.unwrap();
    let t = task(&w, "One").await;
    let id = attempt_with(&w, &t, "p", "a", "## Done\n- f", |a| {
        a.agent.model = Some("local-mac/qwen3.8-27b".into());
    })
    .await;
    w.svc
        .review_attempt(&w.reviewer, &t, &id, &accept())
        .await
        .unwrap();

    let map = tmp.path().join("label-map");
    let out = tmp.path().join("out");
    let label = |flags: &[&str]| {
        let o = std::process::Command::new(env!("CARGO_BIN_EXE_autobahn-server"))
            .env("AUTOBAHN_LABEL_MAP", &map)
            .arg("--db")
            .arg(&db)
            .arg("training-export")
            .arg(&out)
            .args(flags)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        lines(&out, "sft.jsonl")[0]["model"].clone()
    };
    std::fs::write(
        &map,
        "# renames\n\nlocal-mac/qwen3.8-27b=gateway/qwen3.8-27b-q8_0\n",
    )
    .unwrap();
    assert_eq!(label(&[]), "gateway/qwen3.8-27b-q8_0");
    std::fs::write(&map, "local-mac/qwen3.8-27b = gateway/renamed-again\n").unwrap();
    assert_eq!(label(&[]), "gateway/renamed-again");
    assert_eq!(
        label(&["--map-label", "local-mac/qwen3.8-27b=from-flag"]),
        "from-flag"
    );
}

/// Server-side defense-in-depth: even if a caller submits a trajectory with
/// `antigravity-stream-json` on a training-opted-in project, usage is
/// extracted and neither trajectory content nor format is stored or exported.
#[tokio::test]
async fn antigravity_trajectory_is_never_stored_or_exported_even_when_sent() {
    let w = world().await;
    w.svc.set_training_opt_in("acme", true).await.unwrap();
    let t = task(&w, "Agy").await;
    let agy_log = concat!(
        r#"{"event":"init","conversation_id":"conv-srv-1","init":{"model":"gemini-synth"}}"#,
        "\n",
        r#"{"event":"step_update","step_update":{"usage":{"input_tokens":75,"output_tokens":25,"thinking_tokens":8,"cache_read_tokens":300,"total_tokens":100}}}"#,
        "\n",
        r#"{"event":"result","result":{"status":"completed","duration_seconds":4.2,"num_turns":1,"usage":{"input_tokens":75,"output_tokens":25,"thinking_tokens":8,"cache_read_tokens":300,"total_tokens":100}}}"#,
        "\n",
    );
    let id = attempt_with(&w, &t, "p", "a", "## Done\n- f", |a| {
        a.agent.agent = "antigravity".into();
        a.agent.model = Some("gemini-synth".into());
        a.trajectory = Some(agy_log.into());
        a.trajectory_format = Some(autobahn_types::ANTIGRAVITY_STREAM.into());
    })
    .await;
    let au = w.svc.attempt_usage(&w.alice, &id, false).await.unwrap();
    let u = au.usage.expect("usage extracted");
    assert_eq!(u.input_tokens, Some(75));
    assert_eq!(u.output_tokens, Some(25));
    assert_eq!(u.cache_read_tokens, Some(300));
    assert_eq!(u.turns, Some(1));
    assert_eq!(u.cost_usd, None);

    let stored = w.svc.training_attempts().await.unwrap();
    let row = stored.iter().find(|a| a.id == id).unwrap();
    assert_eq!(row.trajectory, None);
    assert_eq!(row.trajectory_format, None);

    w.svc
        .review_attempt(&w.reviewer, &t, &id, &accept())
        .await
        .unwrap();
    let (_, c) = export(&w, &[]).await;
    assert_eq!(c.sft, 0);
    assert_eq!(c.skipped["sft: no trajectory"], 1);
}

/// The agent's name alone, in any case, is enough for the server to drop a
/// trajectory, whatever format it is labelled with.
#[tokio::test]
async fn antigravity_agent_with_another_format_stores_no_trajectory() {
    let w = world().await;
    w.svc.set_training_opt_in("acme", true).await.unwrap();
    let t = task(&w, "Agy by name").await;
    let id = attempt_with(&w, &t, "p", "a", "## Done\n- f", |a| {
        a.agent.agent = "Antigravity".into();
        assert!(a.trajectory.is_some() && a.trajectory_format.is_some());
    })
    .await;
    let stored = w.svc.training_attempts().await.unwrap();
    let row = stored.iter().find(|a| a.id == id).unwrap();
    assert_eq!(row.trajectory, None);
    assert_eq!(row.trajectory_format, None);
}

#[tokio::test]
async fn backfill_attempt_usage_dry_run_no_overwrite_repeat_and_missing() {
    use autobahn_server::service::{BackfillStatus, parse_backfill_jsonl, read_backfill_jobs_dir};

    let w = world().await;
    let t = task(&w, "Backfill").await;
    let job_empty = "6b0dd479-1-0-00000001";
    let job_already = "6b0dd479-1-0-00000002";
    let job_from_dir = "6b0dd479-1-0-00000003";
    let job_missing = "6b0dd479-1-0-00000004";

    let a_empty = attempt_with(&w, &t, "p1", "a", "## Done\n- f", |a| {
        a.job_id = Some(job_empty.into());
        a.trajectory = None;
        a.trajectory_format = None;
        a.usage = None;
    })
    .await;
    let a_already = attempt_with(&w, &t, "p2", "b", "## Done\n- f", |a| {
        a.job_id = Some(job_already.into());
        a.trajectory = None;
        a.trajectory_format = None;
        a.usage = Some(autobahn_types::usage::Usage {
            input_tokens: Some(11),
            output_tokens: Some(22),
            ..Default::default()
        });
    })
    .await;
    let a_from_dir = attempt_with(&w, &t, "p3", "c", "## Done\n- f", |a| {
        a.job_id = Some(job_from_dir.into());
        a.trajectory = None;
        a.trajectory_format = None;
        a.usage = None;
    })
    .await;

    let jsonl = format!(
        "{}\n{}\n{}\n",
        serde_json::json!({
            "job": job_empty,
            "model": "gemini-synth",
            "conversation_id": "conv-bf-1",
            "duration_seconds": 12.5,
            "usage": {
                "input_tokens": 1000,
                "output_tokens": 250,
                "thinking_tokens": 80,
                "cache_read_tokens": 4000,
                "total_tokens": 1250
            }
        }),
        serde_json::json!({
            "job": job_already,
            "model": "gemini-synth",
            "conversation_id": "conv-bf-2",
            "duration_seconds": 8.0,
            "usage": {
                "input_tokens": 9999,
                "output_tokens": 8888,
                "cache_read_tokens": 7777,
                "total_tokens": 18887
            }
        }),
        serde_json::json!({
            "job": job_missing,
            "model": "gemini-synth",
            "conversation_id": "conv-bf-4",
            "duration_seconds": 3.0,
            "usage": {
                "input_tokens": 50,
                "output_tokens": 10,
                "total_tokens": 60
            }
        }),
    );
    let entries = parse_backfill_jsonl(std::io::Cursor::new(jsonl.as_bytes())).unwrap();

    // 1. Dry run reports every case and writes nothing.
    let dry = w
        .svc
        .backfill_attempt_usage(&entries, true, "lead")
        .await
        .unwrap();
    assert!(dry.dry_run);
    assert_eq!(dry.filled, 1);
    assert_eq!(dry.already_has_usage, 1);
    assert_eq!(dry.no_attempt, 1);
    assert_eq!(dry.ambiguous, 0);
    assert_eq!(
        dry.items[0].status,
        BackfillStatus::Filled {
            attempt_id: a_empty.clone()
        }
    );
    assert_eq!(
        dry.items[1].status,
        BackfillStatus::AlreadyHasUsage {
            attempt_id: a_already.clone()
        }
    );
    assert_eq!(dry.items[2].status, BackfillStatus::NoAttempt);
    assert_eq!(
        w.svc
            .attempt_usage(&w.alice, &a_empty, false)
            .await
            .unwrap()
            .usage,
        None,
        "dry run must not write"
    );
    let events_after_dry: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM events WHERE kind = 'usage_backfilled'")
            .fetch_one(w.svc.pool())
            .await
            .unwrap();
    assert_eq!(events_after_dry, 0);

    // 2. Real run fills empty, refuses to overwrite existing, skips missing.
    let real = w
        .svc
        .backfill_attempt_usage(&entries, false, "lead")
        .await
        .unwrap();
    assert!(!real.dry_run);
    assert_eq!(real.filled, 1);
    assert_eq!(real.already_has_usage, 1);
    assert_eq!(real.no_attempt, 1);

    let filled_u = w
        .svc
        .attempt_usage(&w.alice, &a_empty, false)
        .await
        .unwrap()
        .usage
        .expect("empty attempt filled");
    assert_eq!(filled_u.input_tokens, Some(1000));
    assert_eq!(filled_u.output_tokens, Some(250));
    assert_eq!(filled_u.cache_read_tokens, Some(4000));
    assert_eq!(filled_u.cache_write_tokens, None);
    assert_eq!(filled_u.api_ms, None);
    assert_eq!(filled_u.cost_usd, None);

    // Existing usage must be untouched.
    let kept_u = w
        .svc
        .attempt_usage(&w.alice, &a_already, false)
        .await
        .unwrap()
        .usage
        .expect("existing usage preserved");
    assert_eq!(kept_u.input_tokens, Some(11));
    assert_eq!(kept_u.output_tokens, Some(22));
    assert_eq!(kept_u.cache_read_tokens, None);

    let events_after_real: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM events WHERE kind = 'usage_backfilled'")
            .fetch_one(w.svc.pool())
            .await
            .unwrap();
    assert_eq!(events_after_real, 1);

    // 3. Repeated run is safe and writes nothing more.
    let repeat = w
        .svc
        .backfill_attempt_usage(&entries, false, "lead")
        .await
        .unwrap();
    assert_eq!(repeat.filled, 0);
    assert_eq!(repeat.already_has_usage, 2);
    assert_eq!(repeat.no_attempt, 1);
    let events_after_repeat: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM events WHERE kind = 'usage_backfilled'")
            .fetch_one(w.svc.pool())
            .await
            .unwrap();
    assert_eq!(events_after_repeat, 1);

    // 4. Reading from a jobs directory (`worker.log`), ignoring non-agy logs.
    let jdir = tempfile::tempdir().unwrap();
    let agy_job_dir = jdir.path().join(job_from_dir);
    std::fs::create_dir_all(&agy_job_dir).unwrap();
    std::fs::write(
        agy_job_dir.join("worker.log"),
        concat!(
            "root agent idle; startup\n",
            r#"{"event":"init","conversation_id":"conv-dir-3","init":{"model":"gemini-synth"}}"#,
            "\n",
            r#"{"event":"step_update","step_update":{"usage":{"input_tokens":300,"output_tokens":40,"thinking_tokens":10,"cache_read_tokens":900,"total_tokens":340}}}"#,
            "\n",
            r#"{"event":"step_update","step_update":{"usage":{"input_tokens":200,"output_tokens":60,"thinking_tokens":15,"cache_read_tokens":1100,"total_tokens":260}}}"#,
            "\n",
            r#"{"event":"result","result":{"status":"completed","duration_seconds":7.4,"num_turns":1,"usage":{"input_tokens":500,"output_tokens":100,"thinking_tokens":25,"cache_read_tokens":2000,"total_tokens":600}}}"#,
            "\n",
        ),
    )
    .unwrap();
    let other_job_dir = jdir.path().join("6b0dd479-1-0-99999999");
    std::fs::create_dir_all(&other_job_dir).unwrap();
    std::fs::write(other_job_dir.join("worker.log"), "plain stderr only\n").unwrap();

    let dir_entries = read_backfill_jobs_dir(jdir.path()).unwrap();
    let dir_rep = w
        .svc
        .backfill_attempt_usage(&dir_entries, false, "lead")
        .await
        .unwrap();
    assert_eq!(dir_rep.filled, 1);
    assert_eq!(dir_rep.no_usage, 1);
    let u3 = w
        .svc
        .attempt_usage(&w.alice, &a_from_dir, false)
        .await
        .unwrap()
        .usage
        .expect("worker.log attempt filled");
    assert_eq!(u3.input_tokens, Some(500));
    assert_eq!(u3.output_tokens, Some(100));
    assert_eq!(u3.cache_read_tokens, Some(2000));
    assert_eq!(u3.turns, Some(2));
    assert_eq!(u3.cost_usd, None);

    // 5. Duplicate job ids in input are refused before writing anything.
    let dup = format!(
        "{{\"job\":\"{job_missing}\",\"usage\":{{\"input_tokens\":1}}}}\n\
         {{\"job\":\"{job_missing}\",\"usage\":{{\"input_tokens\":2}}}}\n"
    );
    let dup_entries = parse_backfill_jsonl(std::io::Cursor::new(dup.as_bytes())).unwrap();
    assert!(
        w.svc
            .backfill_attempt_usage(&dup_entries, false, "lead")
            .await
            .is_err()
    );
}

/// Covers backfill warnings (missing `turns`, model mismatch) and skipping a
/// whole record with an invalid count so it can be corrected and rerun.
#[tokio::test]
async fn backfill_validation_warnings_and_model_mismatch() {
    use autobahn_server::service::{BackfillStatus, parse_backfill_jsonl};
    use autobahn_types::usage::MAX_COUNT;

    let w = world().await;
    let t = task(&w, "Backfill validation").await;
    let job_invalid = "6b0dd479-2-0-00000001";
    let job_warn = "6b0dd479-2-0-00000002";

    let a_invalid = attempt_with(&w, &t, "p1", "a", "## Done\n- f", |a| {
        a.job_id = Some(job_invalid.into());
        a.agent.model = Some("gemini-a".into());
        a.trajectory = None;
        a.trajectory_format = None;
        a.usage = None;
    })
    .await;
    let a_warn = attempt_with(&w, &t, "p2", "b", "## Done\n- f", |a| {
        a.job_id = Some(job_warn.into());
        a.agent.model = Some("gemini-recorded".into());
        a.trajectory = None;
        a.trajectory_format = None;
        a.usage = None;
    })
    .await;

    // 1. Negative count and over-limit count: whole record is skipped (nothing
    //    written), so the operator can correct and rerun.
    let bad_jsonl = format!(
        "{}\n",
        serde_json::json!({
            "job": job_invalid,
            "model": "gemini-a",
            "turns": 2,
            "usage": {
                "input_tokens": MAX_COUNT + 1,
                "output_tokens": -5,
                "cache_read_tokens": 100
            }
        })
    );
    let bad_entries = parse_backfill_jsonl(std::io::Cursor::new(bad_jsonl.as_bytes())).unwrap();
    let bad_rep = w
        .svc
        .backfill_attempt_usage(&bad_entries, false, "lead")
        .await
        .unwrap();
    assert_eq!(bad_rep.invalid_usage, 1);
    assert_eq!(bad_rep.filled, 0);
    match &bad_rep.items[0].status {
        BackfillStatus::InvalidUsage { reasons } => {
            assert!(
                reasons
                    .iter()
                    .any(|r| r.contains("input_tokens") && r.contains("over the limit")),
                "{reasons:?}"
            );
            assert!(
                reasons
                    .iter()
                    .any(|r| r.contains("output_tokens") && r.contains("negative")),
                "{reasons:?}"
            );
        }
        other => panic!("expected InvalidUsage, got {other:?}"),
    }
    assert_eq!(
        w.svc
            .attempt_usage(&w.alice, &a_invalid, false)
            .await
            .unwrap()
            .usage,
        None,
        "invalid record must be skipped whole, not partially written"
    );

    // Correcting the record and rerunning fills it cleanly with no warnings.
    let fixed_jsonl = format!(
        "{}\n",
        serde_json::json!({
            "job": job_invalid,
            "model": "gemini-a",
            "turns": 2,
            "usage": {
                "input_tokens": 500,
                "output_tokens": 50,
                "cache_read_tokens": 100
            }
        })
    );
    let fixed_entries = parse_backfill_jsonl(std::io::Cursor::new(fixed_jsonl.as_bytes())).unwrap();
    let fixed_rep = w
        .svc
        .backfill_attempt_usage(&fixed_entries, false, "lead")
        .await
        .unwrap();
    assert_eq!(fixed_rep.filled, 1);
    assert!(
        fixed_rep.items[0].warnings.is_empty(),
        "{:?}",
        fixed_rep.items[0].warnings
    );
    let u = w
        .svc
        .attempt_usage(&w.alice, &a_invalid, false)
        .await
        .unwrap()
        .usage
        .unwrap();
    assert_eq!(
        (u.input_tokens, u.output_tokens, u.turns),
        (Some(500), Some(50), Some(2))
    );

    // 2. Missing `turns` and model mismatch both produce warnings.
    let warn_jsonl = format!(
        "{}\n",
        serde_json::json!({
            "job": job_warn,
            "model": "gemini-other",
            "usage": { "input_tokens": 300, "output_tokens": 20 }
        })
    );
    let warn_entries = parse_backfill_jsonl(std::io::Cursor::new(warn_jsonl.as_bytes())).unwrap();
    let warn_rep = w
        .svc
        .backfill_attempt_usage(&warn_entries, false, "lead")
        .await
        .unwrap();
    assert_eq!(warn_rep.filled, 1);
    assert_eq!(
        warn_rep.items[0].status,
        BackfillStatus::Filled {
            attempt_id: a_warn.clone()
        }
    );
    let ws = &warn_rep.items[0].warnings;
    assert!(ws.iter().any(|s| s.contains("no turns")), "{ws:?}");
    assert!(
        ws.iter()
            .any(|s| s.contains("gemini-other") && s.contains("gemini-recorded")),
        "{ws:?}"
    );
}

/// Covers the `handoffs.session_id` fallback, its `attempts.job_id IS NULL`
/// guard, ambiguous matches, and `has_usage` for every non-`input_tokens`
/// column.
#[tokio::test]
async fn backfill_session_fallback_job_id_guard_ambiguous_and_all_usage_columns() {
    use autobahn_server::service::{BackfillEntry, BackfillStatus};
    use autobahn_types::usage::Usage;

    let w = world().await;
    let t = task(&w, "Backfill edge cases").await;

    let sample_usage = || {
        Some(Usage {
            input_tokens: Some(42),
            turns: Some(1),
            ..Default::default()
        })
    };

    // 1. Legacy attempt with job_id IS NULL matches via handoffs.session_id.
    let job_legacy = "6b0dd479-3-0-legacy01";
    w.svc.claim_task(&w.worker, &t, None, None).await.unwrap();
    let h_legacy = w
        .svc
        .write_handoff(
            &w.worker,
            &t,
            &NewHandoff {
                body: "## Done\nlegacy".into(),
                code: None,
                agent: Some(AgentInfo {
                    agent: "antigravity".into(),
                    model: Some("gemini-synth".into()),
                    session_id: Some(job_legacy.into()),
                    ..Default::default()
                }),
            },
        )
        .await
        .unwrap();
    w.svc
        .release_task(&w.worker, &t, None, None, None, false)
        .await
        .unwrap();
    let a_legacy = attempt_with(&w, &t, "p-legacy", "a", "## Done\n- f", |a| {
        a.job_id = None;
        a.handoff_id = Some(h_legacy.id.clone());
        a.trajectory = None;
        a.trajectory_format = None;
        a.usage = None;
    })
    .await;

    // 2. Attempt with non-null job_id must NOT match via handoffs.session_id.
    let job_blocked_by_null_guard = "6b0dd479-3-0-guarded1";
    w.svc.claim_task(&w.worker, &t, None, None).await.unwrap();
    let h_guarded = w
        .svc
        .write_handoff(
            &w.worker,
            &t,
            &NewHandoff {
                body: "## Done\nguarded".into(),
                code: None,
                agent: Some(AgentInfo {
                    agent: "antigravity".into(),
                    model: Some("gemini-synth".into()),
                    session_id: Some(job_blocked_by_null_guard.into()),
                    ..Default::default()
                }),
            },
        )
        .await
        .unwrap();
    w.svc
        .release_task(&w.worker, &t, None, None, None, false)
        .await
        .unwrap();
    let a_guarded = attempt_with(&w, &t, "p-guard", "a", "## Done\n- f", |a| {
        a.job_id = Some("6b0dd479-3-0-realjob1".into());
        a.handoff_id = Some(h_guarded.id.clone());
        a.trajectory = None;
        a.trajectory_format = None;
        a.usage = None;
    })
    .await;

    // 3. Ambiguous match: two attempts sharing the same job_id; neither is filled.
    let job_ambig = "6b0dd479-3-0-ambig001";
    let a_amb1 = attempt_with(&w, &t, "p-amb1", "a", "## Done\n- f", |a| {
        a.job_id = Some(job_ambig.into());
        a.trajectory = None;
        a.trajectory_format = None;
        a.usage = None;
    })
    .await;
    let a_amb2 = attempt_with(&w, &t, "p-amb2", "b", "## Done\n- f", |a| {
        a.job_id = Some(job_ambig.into());
        a.trajectory = None;
        a.trajectory_format = None;
        a.usage = None;
    })
    .await;

    // 4. `has_usage` with only a single non-`input_tokens` column set.
    let single_field_cases: [(&str, Usage); 6] = [
        (
            "6b0dd479-3-0-onlyout1",
            Usage {
                output_tokens: Some(5),
                ..Default::default()
            },
        ),
        (
            "6b0dd479-3-0-onlycr01",
            Usage {
                cache_read_tokens: Some(5),
                ..Default::default()
            },
        ),
        (
            "6b0dd479-3-0-onlycw01",
            Usage {
                cache_write_tokens: Some(5),
                ..Default::default()
            },
        ),
        (
            "6b0dd479-3-0-onlytrn1",
            Usage {
                turns: Some(1),
                ..Default::default()
            },
        ),
        (
            "6b0dd479-3-0-onlyapi1",
            Usage {
                api_ms: Some(100),
                ..Default::default()
            },
        ),
        (
            "6b0dd479-3-0-onlyusd1",
            Usage {
                cost_usd: Some(0.25),
                ..Default::default()
            },
        ),
    ];
    let mut single_ids = Vec::new();
    for (jid, u) in &single_field_cases {
        let aid = attempt_with(&w, &t, jid, "a", "## Done\n- f", |a| {
            a.job_id = Some((*jid).into());
            a.trajectory = None;
            a.trajectory_format = None;
            a.usage = Some(u.clone());
        })
        .await;
        single_ids.push(((*jid).to_string(), aid));
    }

    let mut entries = vec![
        BackfillEntry {
            job_id: job_legacy.into(),
            usage: sample_usage(),
            model: None,
            conversation_id: None,
            duration_seconds: None,
        },
        BackfillEntry {
            job_id: job_blocked_by_null_guard.into(),
            usage: sample_usage(),
            model: None,
            conversation_id: None,
            duration_seconds: None,
        },
        BackfillEntry {
            job_id: job_ambig.into(),
            usage: sample_usage(),
            model: None,
            conversation_id: None,
            duration_seconds: None,
        },
    ];
    for (jid, _) in &single_ids {
        entries.push(BackfillEntry {
            job_id: jid.clone(),
            usage: sample_usage(),
            model: None,
            conversation_id: None,
            duration_seconds: None,
        });
    }

    // Dry run must catch every single-field `has_usage`, ambiguous match, and
    // `job_id IS NULL` guard before any SQL UPDATE runs.
    let dry = w
        .svc
        .backfill_attempt_usage(&entries, true, "lead")
        .await
        .unwrap();
    assert_eq!(dry.filled, 1);
    assert_eq!(dry.no_attempt, 1);
    assert_eq!(dry.ambiguous, 1);
    assert_eq!(dry.already_has_usage, 6);
    for (idx, (_, aid)) in single_ids.iter().enumerate() {
        assert_eq!(
            dry.items[3 + idx].status,
            BackfillStatus::AlreadyHasUsage {
                attempt_id: aid.clone()
            },
            "dry run case {idx} ({aid}) must report AlreadyHasUsage"
        );
    }

    let rep = w
        .svc
        .backfill_attempt_usage(&entries, false, "lead")
        .await
        .unwrap();
    assert_eq!(rep.filled, 1);
    assert_eq!(rep.no_attempt, 1);
    assert_eq!(rep.ambiguous, 1);
    assert_eq!(rep.already_has_usage, 6);

    assert_eq!(
        rep.items[0].status,
        BackfillStatus::Filled {
            attempt_id: a_legacy.clone()
        }
    );
    assert_eq!(
        w.svc
            .attempt_usage(&w.alice, &a_legacy, false)
            .await
            .unwrap()
            .usage
            .unwrap()
            .input_tokens,
        Some(42)
    );

    assert_eq!(rep.items[1].status, BackfillStatus::NoAttempt);
    assert_eq!(
        w.svc
            .attempt_usage(&w.alice, &a_guarded, false)
            .await
            .unwrap()
            .usage,
        None
    );

    assert_eq!(
        rep.items[2].status,
        BackfillStatus::Ambiguous {
            attempt_ids: vec![a_amb1.clone(), a_amb2.clone()]
        }
    );
    for aid in [&a_amb1, &a_amb2] {
        assert_eq!(
            w.svc
                .attempt_usage(&w.alice, aid, false)
                .await
                .unwrap()
                .usage,
            None
        );
    }

    for (idx, (_, aid)) in single_ids.iter().enumerate() {
        assert_eq!(
            rep.items[3 + idx].status,
            BackfillStatus::AlreadyHasUsage {
                attempt_id: aid.clone()
            },
            "case {idx} ({aid}) must refuse to overwrite"
        );
        // Original input_tokens was None and must remain None.
        assert_eq!(
            w.svc
                .attempt_usage(&w.alice, aid, false)
                .await
                .unwrap()
                .usage
                .unwrap()
                .input_tokens,
            None
        );
    }
}
