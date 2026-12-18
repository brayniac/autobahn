//! Integration tests for AB-583: `search_knowledge` covering task handoffs
//! and review findings, `sources` filtering, per-task deduplication,
//! `corrected_handoff` replacement, visibility/proposed-task gating, project
//! rename derivation, and upgrade backfill from AB-582.

use std::borrow::Cow;

use autobahn_server::error::Error;
use autobahn_server::model::{
    Actor, AgentInfo, AttemptOutcome, ClaimCheck, CodeRef, DocHit, KnowledgeSource, NewAttempt,
    NewHandoff, NewReview, TaskState, Verdict,
};
use autobahn_server::service::{
    DocScope, GroupClaim, MergeOptions, NewGroup, NewSelection, NewTask, Service, TaskPatch,
};

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;

struct World {
    svc: Service,
    admin: Actor,
    /// Trusted member of `acme` (can accept).
    alice: Actor,
    /// Worker actor under `acme` (records attempts).
    worker: Actor,
    /// Trusted reviewer under `acme`.
    bob: Actor,
    /// Held actor under `acme` (creates/re-proposes proposed tasks).
    held: Actor,
    /// Member of `globex` only.
    carol: Actor,
    /// Worker under `globex`.
    carol_worker: Actor,
}

async fn world() -> World {
    let svc = Service::open("sqlite::memory:").await.unwrap();
    let admin = svc.create_user("root", "Root", true).await.unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    let (worker, _) = svc
        .create_token("alice", Some("worker-bot"), "worker")
        .await
        .unwrap();
    let bob = svc.create_user("bob", "Bob", false).await.unwrap();
    let (held, _) = svc
        .create_token("alice", Some("finder-bot"), "finder")
        .await
        .unwrap();
    svc.set_actor_intake("alice", Some("finder-bot"), "held")
        .await
        .unwrap();
    let held = svc.actor_by_id(&held.id).await.unwrap();
    let carol = svc.create_user("carol", "Carol", false).await.unwrap();
    let (carol_worker, _) = svc
        .create_token("carol", Some("worker-bot"), "worker")
        .await
        .unwrap();

    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.create_customer(None, "globex", "Globex").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.add_member("acme", "bob").await.unwrap();
    svc.add_member("globex", "carol").await.unwrap();

    svc.create_project(&alice, "acme", "WEB", "Website", "", None)
        .await
        .unwrap();
    svc.create_project(&carol, "globex", "OPS", "Operations", "", None)
        .await
        .unwrap();

    World {
        svc,
        admin,
        alice,
        worker,
        bob,
        held,
        carol,
        carol_worker,
    }
}

async fn create_ready_task(svc: &Service, actor: &Actor, project: &str, title: &str) -> String {
    svc.create_task(
        actor,
        NewTask {
            project: project.into(),
            title: title.into(),
            state: Some(TaskState::Ready),
            ..Default::default()
        },
    )
    .await
    .unwrap()
    .reference
}

fn reviewer_agent() -> Option<AgentInfo> {
    Some(AgentInfo {
        agent: "reviewer-bot".into(),
        model: Some("model-r".into()),
        session_id: None,
        machine: None,
    })
}

fn sample_attempt(
    task: &str,
    handoff_id: Option<String>,
    job_id: Option<String>,
    trajectory: Option<String>,
) -> NewAttempt {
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
        code: Some(CodeRef {
            repo: "https://example.invalid/repo.git".into(),
            branch: Some(format!("task/{}", task.to_ascii_lowercase())),
            commit: "2222222".into(),
        }),
        handoff_id,
        duration_ms: Some(1_000),
        prompt: "implement the change".into(),
        prompt_sources: vec![],
        prompt_template: None,
        prompt_template_version: None,
        trajectory,
        trajectory_format: Some("raw".into()),
        diff: None,
        delivered_memories: vec![],
        memory_arm: None,
        memory_fetch_status: None,
        idempotency_key: None,
        usage: None,
        job_id,
        served_models: None,
        agent_session_id: None,
        default_branch_commit: None,
        sibling_refs: None,
    }
}

fn sample_review(
    verdict: Verdict,
    findings: Vec<String>,
    claims: Vec<ClaimCheck>,
    corrected_handoff: Option<String>,
) -> NewReview {
    NewReview {
        agent: reviewer_agent(),
        verdict,
        findings,
        claims,
        corrected_handoff,
        corrected_by: None,
        prompt_template: None,
        prompt_template_version: None,
        usage: None,
        usage_window: None,
        usage_omitted: None,
    }
}

#[tokio::test]
async fn handoff_found_by_decisions_section_and_older_handoff_is_dropped() {
    let w = world().await;
    let t = create_ready_task(&w.svc, &w.alice, "WEB", "Cache Eviction Policy").await;
    w.svc.claim_task(&w.worker, &t, None, None).await.unwrap();

    let h1 = w
        .svc
        .write_handoff(
            &w.worker,
            &t,
            &NewHandoff {
                body: "\
## Goal
Choose an eviction policy for the edge cache.

## Decisions
We chose segmented_clock_eviction over strict LRU because lock contention dropped.

## Ruled out
Strict global mutex list.
"
                .into(),
                code: None,
                agent: None,
            },
        )
        .await
        .unwrap();

    let scope = DocScope {
        project: Some("WEB".into()),
        customer: None,
    };
    let hits = w
        .svc
        .search_knowledge(&w.alice, "segmented_clock_eviction", &scope, 10)
        .await
        .unwrap();
    assert_eq!(hits.len(), 1, "{hits:?}");
    let hit = &hits[0];
    assert_eq!(hit.source, KnowledgeSource::Handoff);
    assert_eq!(hit.customer, "acme");
    assert_eq!(hit.project.as_deref(), Some("WEB"));
    assert_eq!(hit.path, "");
    assert_eq!(hit.title, "Cache Eviction Policy");
    assert_eq!(hit.task.as_deref(), Some(t.as_str()));
    assert_eq!(hit.task_state.as_deref(), Some("in_progress"));
    assert_eq!(hit.author.as_deref(), Some(w.worker.display.as_str()));
    assert_eq!(hit.created_at.as_deref(), Some(h1.created_at.as_str()));
    assert_eq!(hit.section_heading.as_deref(), Some("Decisions"));
    assert!(hit.section_text.contains("segmented_clock_eviction"));
    assert!(hit.snippet.contains("[segmented_clock_eviction]"));

    // Task state in hit is live: releasing to review updates task_state.
    let h2 = w
        .svc
        .release_task(
            &w.worker,
            &t,
            Some(TaskState::Review),
            None,
            Some(&NewHandoff {
                body: "\
## Goal
Choose an eviction policy for the edge cache.

## Decisions
Switched to adaptive_tinylfu_filter after measuring trace replay hit rates.
"
                .into(),
                code: None,
                agent: None,
            }),
            false,
        )
        .await
        .unwrap();
    assert_eq!(h2.state, "review");

    // Text only in the older handoff is no longer found.
    let stale = w
        .svc
        .search_knowledge(&w.alice, "segmented_clock_eviction", &scope, 10)
        .await
        .unwrap();
    assert!(stale.is_empty(), "older handoff should be gone: {stale:?}");

    // Text in the newer handoff is found with updated state.
    let newer = w
        .svc
        .search_knowledge(&w.alice, "adaptive_tinylfu_filter", &scope, 10)
        .await
        .unwrap();
    assert_eq!(newer.len(), 1, "{newer:?}");
    assert_eq!(newer[0].source, KnowledgeSource::Handoff);
    assert_eq!(newer[0].task.as_deref(), Some(t.as_str()));
    assert_eq!(newer[0].task_state.as_deref(), Some("review"));
    assert_eq!(newer[0].section_heading.as_deref(), Some("Decisions"));
}

#[tokio::test]
async fn review_findings_indexed_claims_and_trajectories_excluded_and_corrected_handoff_replaces_original()
 {
    let w = world().await;
    // Opt `acme` into training so trajectory is actually stored on disk/db.
    w.svc.set_training_opt_in("acme", true).await.unwrap();
    let t = create_ready_task(&w.svc, &w.alice, "WEB", "Retry Backoff").await;
    w.svc.claim_task(&w.worker, &t, None, None).await.unwrap();
    let h = w
        .svc
        .write_handoff(
            &w.worker,
            &t,
            &NewHandoff {
                body: "## Done\nImplemented jittered backoff.\n\n## Decisions\nVerified zero_allocation_false_claim in benchmark.\n".into(),
                code: None,
                agent: None,
            },
        )
        .await
        .unwrap();
    w.svc
        .release_task(&w.worker, &t, Some(TaskState::Review), None, None, false)
        .await
        .unwrap();

    let attempt = w
        .svc
        .record_attempt(
            &w.worker,
            &sample_attempt(
                &t,
                Some(h.id.clone()),
                Some("job-retry-1".into()),
                Some("trajectory_only_secret_marker".into()),
            ),
        )
        .await
        .unwrap();

    let review = w
        .svc
        .review_attempt(
            &w.bob,
            &t,
            &attempt.id,
            &sample_review(
                Verdict::Reject,
                vec![
                    "Backoff multiplier overflows overflow_finding_marker on attempt 32.".into(),
                ],
                vec![ClaimCheck {
                    claim: "claim_only_marker_alpha".into(),
                    supported: false,
                    evidence: Some("evidence_only_marker_beta".into()),
                }],
                Some(
                    "## Done\nImplemented jittered backoff.\n\n## Decisions\nBenchmark allocates per retry (corrected_truth_marker).\n"
                        .into(),
                ),
            ),
        )
        .await
        .unwrap();

    let scope = DocScope {
        project: Some("WEB".into()),
        customer: None,
    };

    // Review finding is found and carries task, task_state, author and created_at.
    let finding_hits = w
        .svc
        .search_knowledge(&w.alice, "overflow_finding_marker", &scope, 10)
        .await
        .unwrap();
    assert_eq!(finding_hits.len(), 1, "{finding_hits:?}");
    let fh = &finding_hits[0];
    assert_eq!(fh.source, KnowledgeSource::Review);
    assert_eq!(fh.task.as_deref(), Some(t.as_str()));
    assert_eq!(fh.task_state.as_deref(), Some("review"));
    assert_eq!(fh.author.as_deref(), Some("bob"));
    assert_eq!(fh.created_at.as_deref(), Some(review.created_at.as_str()));
    assert_eq!(fh.title, "Retry Backoff");
    assert_eq!(fh.path, "");
    assert_eq!(fh.section_heading, None);
    assert!(fh.section_text.contains("overflow_finding_marker"));

    // Claims, evidence and trajectories are NOT indexed.
    for excluded in [
        "claim_only_marker_alpha",
        "evidence_only_marker_beta",
        "trajectory_only_secret_marker",
    ] {
        let res = w
            .svc
            .search_knowledge(&w.alice, excluded, &scope, 10)
            .await
            .unwrap();
        assert!(res.is_empty(), "{excluded} should not be indexed: {res:?}");
    }

    // False claim removed by corrected_handoff is no longer found; corrected text is found.
    let false_claim = w
        .svc
        .search_knowledge(&w.alice, "zero_allocation_false_claim", &scope, 10)
        .await
        .unwrap();
    assert!(
        false_claim.is_empty(),
        "removed false claim should not be found: {false_claim:?}"
    );
    let corrected_hits = w
        .svc
        .search_knowledge(&w.alice, "corrected_truth_marker", &scope, 10)
        .await
        .unwrap();
    assert_eq!(corrected_hits.len(), 1, "{corrected_hits:?}");
    assert_eq!(corrected_hits[0].source, KnowledgeSource::Handoff);
    assert_eq!(corrected_hits[0].task.as_deref(), Some(t.as_str()));
    assert_eq!(
        corrected_hits[0].section_heading.as_deref(),
        Some("Decisions")
    );
    assert_eq!(
        corrected_hits[0].author.as_deref(),
        Some(w.worker.display.as_str())
    );
    assert_eq!(
        corrected_hits[0].created_at.as_deref(),
        Some(h.created_at.as_str())
    );

    // A second review without corrected_handoff keeps the first review's corrected text.
    w.svc
        .review_attempt(
            &w.bob,
            &t,
            &attempt.id,
            &sample_review(
                Verdict::Reject,
                vec!["Second round found timeout_rounding_bug.".into()],
                vec![],
                None,
            ),
        )
        .await
        .unwrap();
    assert_eq!(
        w.svc
            .search_knowledge(&w.alice, "corrected_truth_marker", &scope, 10)
            .await
            .unwrap()
            .len(),
        1
    );

    // A newer handoff recorded after a review with corrected_handoff replaces the corrected text.
    w.svc.claim_task(&w.worker, &t, None, None).await.unwrap();
    w.svc
        .write_handoff(
            &w.worker,
            &t,
            &NewHandoff {
                body: "## Done\nFixed overflow with saturating_mul.\n\n## Decisions\nKept fresh_post_review_marker approach.\n".into(),
                code: None,
                agent: None,
            },
        )
        .await
        .unwrap();

    assert!(
        w.svc
            .search_knowledge(&w.alice, "corrected_truth_marker", &scope, 10)
            .await
            .unwrap()
            .is_empty(),
        "newer handoff should replace corrected_handoff text"
    );
    let fresh = w
        .svc
        .search_knowledge(&w.alice, "fresh_post_review_marker", &scope, 10)
        .await
        .unwrap();
    assert_eq!(fresh.len(), 1, "{fresh:?}");
    assert_eq!(fresh[0].source, KnowledgeSource::Handoff);
    assert_eq!(fresh[0].section_heading.as_deref(), Some("Decisions"));

    // Earlier review findings stay searchable even after a newer handoff.
    assert_eq!(
        w.svc
            .search_knowledge(&w.alice, "overflow_finding_marker", &scope, 10)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn attempt_to_handoff_tie_rule_job_id_fallback_and_untied_attempt() {
    let w = world().await;
    let scope = DocScope {
        project: Some("WEB".into()),
        customer: None,
    };

    // Case 1: attempt has handoff_id = None, but job_id matches latest handoff's session_id.
    let t1 = create_ready_task(&w.svc, &w.alice, "WEB", "Job Fallback Task").await;
    w.svc.claim_task(&w.worker, &t1, None, None).await.unwrap();
    w.svc
        .write_handoff(
            &w.worker,
            &t1,
            &NewHandoff {
                body: "## Decisions\nfallback_original_false_claim".into(),
                code: None,
                agent: Some(AgentInfo {
                    agent: "worker-bot".into(),
                    model: Some("model-w".into()),
                    session_id: Some("job-tie-fallback-1".into()),
                    machine: None,
                }),
            },
        )
        .await
        .unwrap();
    w.svc
        .release_task(&w.worker, &t1, Some(TaskState::Review), None, None, false)
        .await
        .unwrap();
    let a1 = w
        .svc
        .record_attempt(
            &w.worker,
            &sample_attempt(&t1, None, Some("job-tie-fallback-1".into()), None),
        )
        .await
        .unwrap();
    w.svc
        .review_attempt(
            &w.bob,
            &t1,
            &a1.id,
            &sample_review(
                Verdict::Accept,
                vec![],
                vec![],
                Some("## Decisions\nfallback_corrected_truth".into()),
            ),
        )
        .await
        .unwrap();
    assert!(
        w.svc
            .search_knowledge(&w.alice, "fallback_original_false_claim", &scope, 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        w.svc
            .search_knowledge(&w.alice, "fallback_corrected_truth", &scope, 10)
            .await
            .unwrap()
            .len(),
        1
    );

    // Case 2: attempt has neither handoff_id nor job_id -> cannot be tied, original stays indexed.
    let t2 = create_ready_task(&w.svc, &w.alice, "WEB", "Untied Attempt Task").await;
    w.svc.claim_task(&w.worker, &t2, None, None).await.unwrap();
    w.svc
        .write_handoff(
            &w.worker,
            &t2,
            &NewHandoff {
                body: "## Decisions\nuntied_original_kept".into(),
                code: None,
                agent: None,
            },
        )
        .await
        .unwrap();
    w.svc
        .release_task(&w.worker, &t2, Some(TaskState::Review), None, None, false)
        .await
        .unwrap();
    let a2 = w
        .svc
        .record_attempt(&w.worker, &sample_attempt(&t2, None, None, None))
        .await
        .unwrap();
    w.svc
        .review_attempt(
            &w.bob,
            &t2,
            &a2.id,
            &sample_review(
                Verdict::Accept,
                vec![],
                vec![],
                Some("## Decisions\nuntied_corrected_ignored".into()),
            ),
        )
        .await
        .unwrap();
    assert_eq!(
        w.svc
            .search_knowledge(&w.alice, "untied_original_kept", &scope, 10)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        w.svc
            .search_knowledge(&w.alice, "untied_corrected_ignored", &scope, 10)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn group_handoff_is_not_indexed_until_select_attempt_writes_task_handoff() {
    let w = world().await;
    let scope = DocScope {
        project: Some("WEB".into()),
        customer: None,
    };
    let t = create_ready_task(&w.svc, &w.alice, "WEB", "Group Task").await;
    w.svc.claim_task(&w.worker, &t, None, None).await.unwrap();
    let base_h = w
        .svc
        .write_handoff(
            &w.worker,
            &t,
            &NewHandoff {
                body: "## Decisions\nbase_handoff_before_group".into(),
                code: Some(CodeRef {
                    repo: "https://example.invalid/repo.git".into(),
                    branch: Some("task/web-1".into()),
                    commit: "1111111".into(),
                }),
                agent: None,
            },
        )
        .await
        .unwrap();
    w.svc
        .release_task(&w.worker, &t, Some(TaskState::Ready), None, None, false)
        .await
        .unwrap();

    let group_id = "g19a2b3c4-123-1-0a1b2c3d";
    // Start a 1-slot attempt group.
    w.svc
        .create_group(
            &w.alice,
            &NewGroup {
                group: group_id.into(),
                task: t.clone(),
                repo: "https://example.invalid/repo.git".into(),
                base_commit: "1111111".into(),
                handoff_id: Some(base_h.id.clone()),
                prompt_sha256: "a".repeat(64),
                task_text_sha256: "b".repeat(64),
                workers: vec!["w1".into()],
            },
        )
        .await
        .unwrap();
    let job_id = "19a2b3c4-123-2-0a1b2c3e";
    w.svc
        .claim_task_in(
            &w.worker,
            &t,
            None,
            Some(&AgentInfo {
                agent: "worker-bot".into(),
                model: Some("model-w".into()),
                session_id: Some(job_id.into()),
                machine: None,
            }),
            Some(&GroupClaim {
                group: group_id.into(),
                slot: 0,
            }),
        )
        .await
        .unwrap();
    let group_h = w
        .svc
        .write_handoff(
            &w.worker,
            &t,
            &NewHandoff {
                body: "## Decisions\ngroup_candidate_marker".into(),
                code: Some(CodeRef {
                    repo: "https://example.invalid/repo.git".into(),
                    branch: Some("task/web-1-g1".into()),
                    commit: "2222222".into(),
                }),
                agent: Some(AgentInfo {
                    agent: "worker-bot".into(),
                    model: Some("model-w".into()),
                    session_id: Some(job_id.into()),
                    machine: None,
                }),
            },
        )
        .await
        .unwrap();
    assert_eq!(group_h.group.as_deref(), Some(group_id));
    w.svc
        .release_task_job(
            &w.worker,
            &t,
            Some(TaskState::Review),
            None,
            None,
            false,
            Some(job_id),
            None,
        )
        .await
        .unwrap();

    // Base handoff stays indexed; group candidate handoff is not indexed yet.
    assert_eq!(
        w.svc
            .search_knowledge(&w.alice, "base_handoff_before_group", &scope, 10)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        w.svc
            .search_knowledge(&w.alice, "group_candidate_marker", &scope, 10)
            .await
            .unwrap()
            .is_empty()
    );

    // Record and accept the attempt, then select it.
    let attempt = w
        .svc
        .record_attempt(
            &w.worker,
            &sample_attempt(&t, Some(group_h.id.clone()), Some(job_id.into()), None),
        )
        .await
        .unwrap();
    w.svc
        .review_attempt(
            &w.bob,
            &t,
            &attempt.id,
            &sample_review(Verdict::Accept, vec![], vec![], None),
        )
        .await
        .unwrap();
    w.svc
        .select_attempt(
            &w.alice,
            &NewSelection {
                group: group_id.into(),
                chosen: Some(attempt.id.clone()),
                ranking: None,
                reason: "cleanest diff".into(),
                agent: "lead".into(),
                model: "model-l".into(),
            },
        )
        .await
        .unwrap();

    // Now the selection's non-group handoff replaced the base handoff in the index.
    assert!(
        w.svc
            .search_knowledge(&w.alice, "base_handoff_before_group", &scope, 10)
            .await
            .unwrap()
            .is_empty()
    );
    let selected_hits = w
        .svc
        .search_knowledge(&w.alice, "group_candidate_marker", &scope, 10)
        .await
        .unwrap();
    assert_eq!(selected_hits.len(), 1, "{selected_hits:?}");
    assert_eq!(selected_hits[0].source, KnowledgeSource::Handoff);
}

#[tokio::test]
async fn customer_isolation_and_proposed_task_visibility_before_limit() {
    let w = world().await;

    // Customer 1 (`acme`): high-scoring handoff and review with shared token.
    let acme_task = create_ready_task(&w.svc, &w.alice, "WEB", "Acme Secret Task").await;
    w.svc
        .claim_task(&w.worker, &acme_task, None, None)
        .await
        .unwrap();
    let ah = w
        .svc
        .write_handoff(
            &w.worker,
            &acme_task,
            &NewHandoff {
                body: "## Decisions\nacme_private_handoff shared_vis_token shared_vis_token shared_vis_token".into(),
                code: None,
                agent: None,
            },
        )
        .await
        .unwrap();
    w.svc
        .release_task(
            &w.worker,
            &acme_task,
            Some(TaskState::Review),
            None,
            None,
            false,
        )
        .await
        .unwrap();
    let aa = w
        .svc
        .record_attempt(
            &w.worker,
            &sample_attempt(&acme_task, Some(ah.id), None, None),
        )
        .await
        .unwrap();
    w.svc
        .review_attempt(
            &w.bob,
            &acme_task,
            &aa.id,
            &sample_review(
                Verdict::Reject,
                vec![
                    "acme_private_review shared_vis_token shared_vis_token shared_vis_token".into(),
                ],
                vec![],
                None,
            ),
        )
        .await
        .unwrap();

    // Customer 2 (`globex`): lower-scoring handoff and review with shared token.
    let ops_task = create_ready_task(&w.svc, &w.carol, "OPS", "Globex Ops Task").await;
    w.svc
        .claim_task(&w.carol_worker, &ops_task, None, None)
        .await
        .unwrap();
    let oh = w
        .svc
        .write_handoff(
            &w.carol_worker,
            &ops_task,
            &NewHandoff {
                body: "## Decisions\nLonger paragraph mentioning globex_public_handoff and one shared_vis_token among filler words.".into(),
                code: None,
                agent: None,
            },
        )
        .await
        .unwrap();
    w.svc
        .release_task(
            &w.carol_worker,
            &ops_task,
            Some(TaskState::Review),
            None,
            None,
            false,
        )
        .await
        .unwrap();
    let oa = w
        .svc
        .record_attempt(
            &w.carol_worker,
            &sample_attempt(&ops_task, Some(oh.id), None, None),
        )
        .await
        .unwrap();
    w.svc
        .review_attempt(
            &w.carol,
            &ops_task,
            &oa.id,
            &sample_review(
                Verdict::Reject,
                vec![
                    "Longer note mentioning globex_public_review and shared_vis_token once.".into(),
                ],
                vec![],
                None,
            ),
        )
        .await
        .unwrap();

    // Carol (globex only) searches with limit = 1: acme's higher-scoring rows must be filtered
    // in SQL before LIMIT, so carol still gets her own globex hit and never acme's.
    let carol_handoff = w
        .svc
        .search_knowledge_sources(
            &w.carol,
            "acme_private_handoff shared_vis_token",
            &DocScope::default(),
            &[KnowledgeSource::Handoff],
            1,
        )
        .await
        .unwrap();
    assert_eq!(carol_handoff.len(), 1, "{carol_handoff:?}");
    assert_eq!(carol_handoff[0].customer, "globex");
    assert_eq!(carol_handoff[0].task.as_deref(), Some(ops_task.as_str()));

    let carol_review = w
        .svc
        .search_knowledge_sources(
            &w.carol,
            "acme_private_review shared_vis_token",
            &DocScope::default(),
            &[KnowledgeSource::Review],
            1,
        )
        .await
        .unwrap();
    assert_eq!(carol_review.len(), 1, "{carol_review:?}");
    assert_eq!(carol_review[0].customer, "globex");
    assert_eq!(carol_review[0].task.as_deref(), Some(ops_task.as_str()));

    assert!(
        w.svc
            .search_knowledge(
                &w.carol,
                "acme_private_handoff acme_private_review",
                &DocScope::default(),
                10
            )
            .await
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        w.svc
            .search_knowledge(
                &w.carol,
                "shared_vis_token",
                &DocScope {
                    project: Some("WEB".into()),
                    customer: None,
                },
                10,
            )
            .await,
        Err(Error::NotFound(_))
    ));

    // Unaccepted proposed task: start with a worked task (handoff + review), move to ready,
    // then have a held actor edit it so it becomes proposed = 1.
    let prop_task = create_ready_task(&w.svc, &w.alice, "WEB", "Proposed Gate Task").await;
    w.svc
        .claim_task(&w.worker, &prop_task, None, None)
        .await
        .unwrap();
    let ph = w
        .svc
        .write_handoff(
            &w.worker,
            &prop_task,
            &NewHandoff {
                body: "## Decisions\nproposed_handoff_secret proposed_shared proposed_shared proposed_shared".into(),
                code: None,
                agent: None,
            },
        )
        .await
        .unwrap();
    w.svc
        .release_task(
            &w.worker,
            &prop_task,
            Some(TaskState::Ready),
            None,
            None,
            false,
        )
        .await
        .unwrap();
    let pa = w
        .svc
        .record_attempt(
            &w.worker,
            &sample_attempt(&prop_task, Some(ph.id), None, None),
        )
        .await
        .unwrap();
    w.svc
        .review_attempt(
            &w.bob,
            &prop_task,
            &pa.id,
            &sample_review(
                Verdict::Reject,
                vec![
                    "proposed_review_secret proposed_shared proposed_shared proposed_shared".into(),
                ],
                vec![],
                None,
            ),
        )
        .await
        .unwrap();

    // Another accepted task with a weaker match on `proposed_shared` to prove `proposed = 0`
    // is applied before LIMIT.
    let acc_task = create_ready_task(&w.svc, &w.alice, "WEB", "Accepted Companion Task").await;
    w.svc
        .claim_task(&w.worker, &acc_task, None, None)
        .await
        .unwrap();
    w.svc
        .write_handoff(
            &w.worker,
            &acc_task,
            &NewHandoff {
                body: "## Decisions\nLonger accepted note mentioning proposed_shared once among many filler tokens.".into(),
                code: None,
                agent: None,
            },
        )
        .await
        .unwrap();
    w.svc
        .release_task(
            &w.worker,
            &acc_task,
            Some(TaskState::Review),
            None,
            None,
            false,
        )
        .await
        .unwrap();

    // Held actor edits `prop_task`, re-proposing it.
    let reproposed = w
        .svc
        .update_task(
            &w.held,
            &prop_task,
            TaskPatch {
                body: Some("held actor rewrote the body".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(reproposed.proposed);

    let web_scope = DocScope {
        project: Some("WEB".into()),
        customer: None,
    };

    // Neither handoff nor review of the proposed task is returned, even to admin,
    // and limit = 1 still returns the accepted companion task.
    assert!(
        w.svc
            .search_knowledge(&w.admin, "proposed_handoff_secret", &web_scope, 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        w.svc
            .search_knowledge(&w.admin, "proposed_review_secret", &web_scope, 10)
            .await
            .unwrap()
            .is_empty()
    );
    let top1 = w
        .svc
        .search_knowledge(&w.alice, "proposed_shared", &web_scope, 1)
        .await
        .unwrap();
    assert_eq!(top1.len(), 1, "{top1:?}");
    assert_eq!(top1[0].task.as_deref(), Some(acc_task.as_str()));

    // Declining a proposed task leaves `proposed = 1`, so it stays hidden.
    let declined = w
        .svc
        .update_task(
            &w.alice,
            &prop_task,
            TaskPatch {
                state: Some(TaskState::Canceled),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(declined.proposed);
    assert!(
        w.svc
            .search_knowledge(&w.alice, "proposed_handoff_secret", &web_scope, 10)
            .await
            .unwrap()
            .is_empty()
    );

    // Accepting the task makes both its handoff and review findable immediately.
    let updated_at = autobahn_server::model::ts::fmt(declined.updated_at);
    w.svc
        .accept_task(
            &w.alice,
            &prop_task,
            &updated_at,
            Some(TaskState::Ready),
            None,
        )
        .await
        .unwrap();

    let found_h = w
        .svc
        .search_knowledge_sources(
            &w.alice,
            "proposed_handoff_secret",
            &web_scope,
            &[KnowledgeSource::Handoff],
            10,
        )
        .await
        .unwrap();
    assert_eq!(found_h.len(), 1, "{found_h:?}");
    assert_eq!(found_h[0].task.as_deref(), Some(prop_task.as_str()));
    assert_eq!(found_h[0].task_state.as_deref(), Some("ready"));

    let found_r = w
        .svc
        .search_knowledge_sources(
            &w.alice,
            "proposed_review_secret",
            &web_scope,
            &[KnowledgeSource::Review],
            10,
        )
        .await
        .unwrap();
    assert_eq!(found_r.len(), 1, "{found_r:?}");
    assert_eq!(found_r[0].task.as_deref(), Some(prop_task.as_str()));
}

#[tokio::test]
async fn project_and_customer_scopes_filter_handoffs_reviews_and_docs_and_sources_filter_works() {
    let w = world().await;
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

    // Write docs across WEB, API, acme root, and OPS.
    for (scope, path, title) in [
        (&web_scope, "notes/web", "Web Doc"),
        (&api_scope, "notes/api", "Api Doc"),
        (&acme_scope, "notes/acme-root", "Acme Root Doc"),
        (&ops_scope, "notes/ops", "Ops Doc"),
    ] {
        w.svc
            .write_doc(
                &w.alice,
                scope,
                path,
                title,
                "## Scope\nShared multi_scope_marker in doc.",
                "",
                None,
            )
            .await
            .unwrap();
    }

    // Create a handoff task and a separate review-only task in each of WEB, API, OPS.
    async fn seed_project_tasks(
        svc: &Service,
        creator: &Actor,
        worker: &Actor,
        reviewer: &Actor,
        project: &str,
    ) -> (String, String) {
        let th = create_ready_task(svc, creator, project, &format!("{project} Handoff Task")).await;
        svc.claim_task(worker, &th, None, None).await.unwrap();
        svc.write_handoff(
            worker,
            &th,
            &NewHandoff {
                body: "## Decisions\nShared multi_scope_marker in handoff.".into(),
                code: None,
                agent: None,
            },
        )
        .await
        .unwrap();
        svc.release_task(worker, &th, Some(TaskState::Review), None, None, false)
            .await
            .unwrap();

        let tr = create_ready_task(svc, creator, project, &format!("{project} Review Task")).await;
        svc.claim_task(worker, &tr, None, None).await.unwrap();
        svc.release_task(worker, &tr, Some(TaskState::Review), None, None, false)
            .await
            .unwrap();
        let a = svc
            .record_attempt(worker, &sample_attempt(&tr, None, None, None))
            .await
            .unwrap();
        svc.review_attempt(
            reviewer,
            &tr,
            &a.id,
            &sample_review(
                Verdict::Reject,
                vec!["Shared multi_scope_marker in review finding.".into()],
                vec![],
                None,
            ),
        )
        .await
        .unwrap();
        (th, tr)
    }

    let (web_h, web_r) = seed_project_tasks(&w.svc, &w.alice, &w.worker, &w.bob, "WEB").await;
    let (api_h, api_r) = seed_project_tasks(&w.svc, &w.alice, &w.worker, &w.bob, "API").await;
    let (ops_h, ops_r) =
        seed_project_tasks(&w.svc, &w.carol, &w.carol_worker, &w.carol, "OPS").await;

    let id_set = |hits: Vec<DocHit>| {
        let mut keys: Vec<(KnowledgeSource, String, Option<String>, String)> = hits
            .into_iter()
            .map(|h| {
                let id = match h.source {
                    KnowledgeSource::Doc | KnowledgeSource::Journal => h.path,
                    KnowledgeSource::Handoff | KnowledgeSource::Review => h.task.unwrap(),
                    KnowledgeSource::Memory => h.memory.unwrap().id,
                };
                (h.source, h.customer, h.project, id)
            })
            .collect();
        keys.sort_by(|a, b| {
            (a.0.as_str(), &a.1, &a.2, &a.3).cmp(&(b.0.as_str(), &b.1, &b.2, &b.3))
        });
        keys
    };

    // Project scope WEB returns only WEB doc, handoff and review.
    let web_hits = w
        .svc
        .search_knowledge(&w.alice, "multi_scope_marker", &web_scope, 20)
        .await
        .unwrap();
    assert_eq!(
        id_set(web_hits),
        vec![
            (
                KnowledgeSource::Doc,
                "acme".into(),
                Some("WEB".into()),
                "notes/web".into()
            ),
            (
                KnowledgeSource::Handoff,
                "acme".into(),
                Some("WEB".into()),
                web_h.clone()
            ),
            (
                KnowledgeSource::Review,
                "acme".into(),
                Some("WEB".into()),
                web_r.clone()
            ),
        ]
    );

    // Project scope API returns only API doc, handoff and review.
    let api_hits = w
        .svc
        .search_knowledge(&w.alice, "multi_scope_marker", &api_scope, 20)
        .await
        .unwrap();
    assert_eq!(
        id_set(api_hits),
        vec![
            (
                KnowledgeSource::Doc,
                "acme".into(),
                Some("API".into()),
                "notes/api".into()
            ),
            (
                KnowledgeSource::Handoff,
                "acme".into(),
                Some("API".into()),
                api_h.clone()
            ),
            (
                KnowledgeSource::Review,
                "acme".into(),
                Some("API".into()),
                api_r.clone()
            ),
        ]
    );

    // Customer scope acme returns acme root doc + WEB and API docs, handoffs, reviews (no OPS).
    let acme_hits = w
        .svc
        .search_knowledge(&w.alice, "multi_scope_marker", &acme_scope, 20)
        .await
        .unwrap();
    assert_eq!(
        id_set(acme_hits),
        vec![
            (
                KnowledgeSource::Doc,
                "acme".into(),
                None,
                "notes/acme-root".into()
            ),
            (
                KnowledgeSource::Doc,
                "acme".into(),
                Some("API".into()),
                "notes/api".into()
            ),
            (
                KnowledgeSource::Doc,
                "acme".into(),
                Some("WEB".into()),
                "notes/web".into()
            ),
            (
                KnowledgeSource::Handoff,
                "acme".into(),
                Some("API".into()),
                api_h.clone()
            ),
            (
                KnowledgeSource::Handoff,
                "acme".into(),
                Some("WEB".into()),
                web_h.clone()
            ),
            (
                KnowledgeSource::Review,
                "acme".into(),
                Some("API".into()),
                api_r.clone()
            ),
            (
                KnowledgeSource::Review,
                "acme".into(),
                Some("WEB".into()),
                web_r.clone()
            ),
        ]
    );

    // Customer scope globex returns only OPS doc, handoff and review.
    let globex_hits = w
        .svc
        .search_knowledge(&w.alice, "multi_scope_marker", &globex_scope, 20)
        .await
        .unwrap();
    assert_eq!(
        id_set(globex_hits),
        vec![
            (
                KnowledgeSource::Doc,
                "globex".into(),
                Some("OPS".into()),
                "notes/ops".into()
            ),
            (
                KnowledgeSource::Handoff,
                "globex".into(),
                Some("OPS".into()),
                ops_h.clone()
            ),
            (
                KnowledgeSource::Review,
                "globex".into(),
                Some("OPS".into()),
                ops_r.clone()
            ),
        ]
    );

    // sources = [Doc] returns docs only.
    let docs_only = w
        .svc
        .search_knowledge_sources(
            &w.alice,
            "multi_scope_marker",
            &DocScope::default(),
            &[KnowledgeSource::Doc],
            20,
        )
        .await
        .unwrap();
    assert_eq!(docs_only.len(), 4, "{docs_only:?}");
    assert!(docs_only.iter().all(|h| h.source == KnowledgeSource::Doc));

    // sources = [Handoff] returns handoffs only.
    let handoffs_only = w
        .svc
        .search_knowledge_sources(
            &w.alice,
            "multi_scope_marker",
            &web_scope,
            &[KnowledgeSource::Handoff],
            20,
        )
        .await
        .unwrap();
    assert_eq!(handoffs_only.len(), 1);
    assert_eq!(handoffs_only[0].source, KnowledgeSource::Handoff);
    assert_eq!(handoffs_only[0].task.as_deref(), Some(web_h.as_str()));

    // sources = [Review] returns reviews only.
    let reviews_only = w
        .svc
        .search_knowledge_sources(
            &w.alice,
            "multi_scope_marker",
            &web_scope,
            &[KnowledgeSource::Review],
            20,
        )
        .await
        .unwrap();
    assert_eq!(reviews_only.len(), 1);
    assert_eq!(reviews_only[0].source, KnowledgeSource::Review);
    assert_eq!(reviews_only[0].task.as_deref(), Some(web_r.as_str()));
}

#[tokio::test]
async fn deduplicates_per_task_across_handoff_and_reviews_and_limit_keeps_best() {
    let w = world().await;
    let scope = DocScope {
        project: Some("WEB".into()),
        customer: None,
    };

    // Task 1: matching handoff + 3 matching reviews (all mentioning `quorum_dedup`).
    let t1 = create_ready_task(&w.svc, &w.alice, "WEB", "Noisy Task").await;
    w.svc.claim_task(&w.worker, &t1, None, None).await.unwrap();
    let h1 = w
        .svc
        .write_handoff(
            &w.worker,
            &t1,
            &NewHandoff {
                body: "## Decisions\nLong background paragraph discussing quorum_dedup briefly among other design notes.".into(),
                code: None,
                agent: None,
            },
        )
        .await
        .unwrap();
    w.svc
        .release_task(&w.worker, &t1, Some(TaskState::Review), None, None, false)
        .await
        .unwrap();
    let a1 = w
        .svc
        .record_attempt(&w.worker, &sample_attempt(&t1, Some(h1.id), None, None))
        .await
        .unwrap();
    for i in 1..=3 {
        w.svc
            .review_attempt(
                &w.bob,
                &t1,
                &a1.id,
                &sample_review(
                    Verdict::Reject,
                    vec![
                        format!("Review {i} finding A mentioning quorum_dedup with filler words."),
                        format!(
                            "Review {i} finding B also mentioning quorum_dedup with filler words."
                        ),
                    ],
                    vec![],
                    None,
                ),
            )
            .await
            .unwrap();
    }

    // Task 2: concise high-scoring review match written later.
    let t2 = create_ready_task(&w.svc, &w.alice, "WEB", "Best Task").await;
    w.svc.claim_task(&w.worker, &t2, None, None).await.unwrap();
    w.svc
        .release_task(&w.worker, &t2, Some(TaskState::Review), None, None, false)
        .await
        .unwrap();
    let a2 = w
        .svc
        .record_attempt(&w.worker, &sample_attempt(&t2, None, None, None))
        .await
        .unwrap();
    w.svc
        .review_attempt(
            &w.bob,
            &t2,
            &a2.id,
            &sample_review(
                Verdict::Reject,
                vec!["quorum_dedup quorum_dedup quorum_dedup".into()],
                vec![],
                None,
            ),
        )
        .await
        .unwrap();

    // Doc with title match (highest weight 5.0).
    w.svc
        .write_doc(
            &w.alice,
            &scope,
            "arch/quorum",
            "quorum_dedup",
            "quorum_dedup",
            "",
            None,
        )
        .await
        .unwrap();

    // Uncapped search returns 3 hits total: 1 for doc, 1 for t1, 1 for t2.
    let all = w
        .svc
        .search_knowledge(&w.alice, "quorum_dedup", &scope, 10)
        .await
        .unwrap();
    assert_eq!(all.len(), 3, "{all:?}");
    let t1_hits: Vec<_> = all
        .iter()
        .filter(|h| h.task.as_deref() == Some(t1.as_str()))
        .collect();
    assert_eq!(t1_hits.len(), 1, "t1 must yield exactly one hit: {all:?}");

    // limit = 1 keeps the single best hit (the doc with title weight 5.0).
    let top1 = w
        .svc
        .search_knowledge(&w.alice, "quorum_dedup", &scope, 1)
        .await
        .unwrap();
    assert_eq!(top1.len(), 1, "{top1:?}");
    assert_eq!(top1[0].source, KnowledgeSource::Doc);
    assert_eq!(top1[0].path, "arch/quorum");

    // Among tasks only, limit = 1 keeps t2 (dense match) over t1 (noisy task with 7 rows).
    let top_task = w
        .svc
        .search_knowledge_sources(
            &w.alice,
            "quorum_dedup",
            &scope,
            &[KnowledgeSource::Handoff, KnowledgeSource::Review],
            1,
        )
        .await
        .unwrap();
    assert_eq!(top_task.len(), 1, "{top_task:?}");
    assert_eq!(top_task[0].task.as_deref(), Some(t2.as_str()));
}

#[tokio::test]
async fn upgrade_from_migration_0021_with_filled_docs_backfills_handoffs_and_reviews_once() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}?mode=rwc", dir.path().join("db").display());

    {
        let pool = sqlx::SqlitePool::connect(&url).await.unwrap();
        let mut m = sqlx::migrate!("./migrations");
        let before: Vec<_> = m
            .migrations
            .iter()
            .filter(|x| x.version <= 21)
            .cloned()
            .collect();
        assert_eq!(before.len(), 21);
        m.migrations = Cow::Owned(before);
        m.run(&pool).await.unwrap();

        sqlx::query(
            "INSERT INTO users (id, handle, display_name, is_admin, created_at) \
             VALUES ('u1', 'alice', 'Alice', 0, 1000), ('u2', 'bob', 'Bob', 0, 1000)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO actors (id, user_id, kind, name, created_at) \
             VALUES ('a1', 'u1', 'human', 'alice', 1000), ('a2', 'u2', 'human', 'bob', 1000)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO customers (id, slug, name, created_at) VALUES ('c1', 'acme', 'Acme', 1000)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO customer_members (customer_id, user_id) VALUES ('c1', 'u1'), ('c1', 'u2')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO projects (id, customer_id, key, name, created_at, updated_at) \
             VALUES ('p1', 'c1', 'WEB', 'Website', 1000, 1000)",
        )
        .execute(&pool)
        .await
        .unwrap();

        // Pre-existing doc ALREADY indexed in AB-582's 5-column doc_sections_fts.
        sqlx::query(
            "INSERT INTO docs (id, customer_id, project_id, path, title, current_version, created_at, updated_at) \
             VALUES ('d1', 'c1', 'p1', 'notes/pre', 'Pre Upgrade Doc', 1, 1000, 1000)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO doc_versions (doc_id, version, title, body, message, actor_id, created_at) \
             VALUES ('d1', 1, 'Pre Upgrade Doc', '## Intro\nexisting_ab582_doc_token', 'v1', 'a1', 1000)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO doc_sections_fts (doc_id, position, title, heading, body) \
             VALUES ('d1', 0, 'Pre Upgrade Doc', 'Intro', 'existing_ab582_doc_token')",
        )
        .execute(&pool)
        .await
        .unwrap();

        // Task 1: older handoff + newer handoff + attempt tied to newer handoff + review with
        // corrected_handoff and a finding.
        sqlx::query(
            "INSERT INTO tasks (id, project_id, number, title, body, acceptance, state, priority, created_by, proposed, created_at, updated_at) \
             VALUES ('t1', 'p1', 1, 'Legacy Task One', '', '', 'review', 2, 'a1', 0, 1000, 1000)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO handoffs (id, task_id, actor_id, body, created_at) \
             VALUES ('h1-old', 't1', 'a1', '## Decisions\nlegacy_older_handoff_token', 2000), \
                    ('h1-new', 't1', 'a1', '## Decisions\nlegacy_false_claim_token', 3000)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO attempts (id, task_id, actor_id, agent, outcome, base_commit, handoff_id, prompt_sha256, created_at) \
             VALUES ('att1', 't1', 'a1', 'worker', 'succeeded', '1111111', 'h1-new', 'deadbeef', 3100)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO reviews (id, attempt_id, actor_id, verdict, findings, claims, corrected_handoff, created_at) \
             VALUES ('rev1', 'att1', 'a2', 'reject', '[\"legacy_review_finding_token\"]', \
                     '[{\"claim\":\"legacy_claim_excluded\",\"supported\":false}]', \
                     '## Decisions\nlegacy_corrected_handoff_token', 3200)",
        )
        .execute(&pool)
        .await
        .unwrap();

        // Task 2: untied attempt with corrected_handoff -> original handoff stays indexed,
        // and an accept review with empty findings `[]`.
        sqlx::query(
            "INSERT INTO tasks (id, project_id, number, title, body, acceptance, state, priority, created_by, proposed, created_at, updated_at) \
             VALUES ('t2', 'p1', 2, 'Legacy Task Two', '', '', 'done', 2, 'a1', 0, 1000, 1000)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO handoffs (id, task_id, actor_id, body, created_at) \
             VALUES ('h2', 't2', 'a1', '## Decisions\nlegacy_untied_original_token', 4000)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO attempts (id, task_id, actor_id, agent, outcome, base_commit, prompt_sha256, created_at) \
             VALUES ('att2', 't2', 'a1', 'worker', 'succeeded', '1111111', 'deadbeef', 4100)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO reviews (id, attempt_id, actor_id, verdict, findings, claims, corrected_handoff, created_at) \
             VALUES ('rev2', 'att2', 'a2', 'accept', '[]', '[]', '## Decisions\nlegacy_untied_corrected_ignored', 4200)",
        )
        .execute(&pool)
        .await
        .unwrap();

        pool.close().await;
    }

    // First start migrates 0021 -> 0023, preserves the 1 doc row, backfills handoffs & reviews.
    let rows_after_first: i64 = {
        let svc = Service::open(&url).await.unwrap();
        let alice = svc.actor_by_id("a1").await.unwrap();

        // Pre-existing doc row preserved and searchable.
        let doc_hits = svc
            .search_knowledge(&alice, "existing_ab582_doc_token", &DocScope::default(), 10)
            .await
            .unwrap();
        assert_eq!(doc_hits.len(), 1, "{doc_hits:?}");
        assert_eq!(doc_hits[0].source, KnowledgeSource::Doc);
        assert_eq!(doc_hits[0].path, "notes/pre");

        // Task 1: older handoff and false claim absent; corrected_handoff and review finding found.
        assert!(
            svc.search_knowledge(
                &alice,
                "legacy_older_handoff_token",
                &DocScope::default(),
                10
            )
            .await
            .unwrap()
            .is_empty()
        );
        assert!(
            svc.search_knowledge(&alice, "legacy_false_claim_token", &DocScope::default(), 10)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            svc.search_knowledge(&alice, "legacy_claim_excluded", &DocScope::default(), 10)
                .await
                .unwrap()
                .is_empty()
        );
        let corr = svc
            .search_knowledge(
                &alice,
                "legacy_corrected_handoff_token",
                &DocScope::default(),
                10,
            )
            .await
            .unwrap();
        assert_eq!(corr.len(), 1, "{corr:?}");
        assert_eq!(corr[0].source, KnowledgeSource::Handoff);
        assert_eq!(corr[0].task.as_deref(), Some("WEB-1"));
        assert_eq!(corr[0].section_heading.as_deref(), Some("Decisions"));

        let rev = svc
            .search_knowledge(
                &alice,
                "legacy_review_finding_token",
                &DocScope::default(),
                10,
            )
            .await
            .unwrap();
        assert_eq!(rev.len(), 1, "{rev:?}");
        assert_eq!(rev[0].source, KnowledgeSource::Review);
        assert_eq!(rev[0].task.as_deref(), Some("WEB-1"));
        assert_eq!(rev[0].author.as_deref(), Some("bob"));

        // Task 2: untied attempt keeps original handoff.
        let orig = svc
            .search_knowledge(
                &alice,
                "legacy_untied_original_token",
                &DocScope::default(),
                10,
            )
            .await
            .unwrap();
        assert_eq!(orig.len(), 1, "{orig:?}");
        assert_eq!(orig[0].task.as_deref(), Some("WEB-2"));
        assert!(
            svc.search_knowledge(
                &alice,
                "legacy_untied_corrected_ignored",
                &DocScope::default(),
                10,
            )
            .await
            .unwrap()
            .is_empty()
        );

        // 1 doc row + 1 handoff row (t1) + 1 handoff row (t2) + 1 review row (rev1) = 4 rows.
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM doc_sections_fts")
            .fetch_one(svc.pool())
            .await
            .unwrap();
        assert_eq!(count, 4);
        svc.pool().close().await;
        count
    };

    // Second start adds no rows.
    let svc2 = Service::open(&url).await.unwrap();
    let rows_after_second: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM doc_sections_fts")
        .fetch_one(svc2.pool())
        .await
        .unwrap();
    assert_eq!(rows_after_second, rows_after_first);

    // Updating the migrated AB-582 doc replaces its migrated FTS row via `knowledge_fts_rowids`.
    let alice2 = svc2.actor_by_id("a1").await.unwrap();
    svc2.write_doc(
        &alice2,
        &DocScope {
            project: Some("WEB".into()),
            customer: None,
        },
        "notes/pre",
        "Pre Upgrade Doc",
        "## Intro\npost_upgrade_replaced_doc_token",
        "v2",
        Some(1),
    )
    .await
    .unwrap();
    assert!(
        svc2.search_knowledge(
            &alice2,
            "existing_ab582_doc_token",
            &DocScope::default(),
            10
        )
        .await
        .unwrap()
        .is_empty(),
        "migrated doc's old FTS row must be deleted when the doc is updated"
    );
    let updated_doc = svc2
        .search_knowledge(
            &alice2,
            "post_upgrade_replaced_doc_token",
            &DocScope::default(),
            10,
        )
        .await
        .unwrap();
    assert_eq!(updated_doc.len(), 1, "{updated_doc:?}");
    let rows_after_doc_update: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM doc_sections_fts")
        .fetch_one(svc2.pool())
        .await
        .unwrap();
    assert_eq!(rows_after_doc_update, rows_after_first);
}

#[tokio::test]
async fn startup_does_not_repeat_backfill_when_only_empty_findings_reviews_exist() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}?mode=rwc", dir.path().join("db").display());

    {
        let pool = sqlx::SqlitePool::connect(&url).await.unwrap();
        let mut m = sqlx::migrate!("./migrations");
        let before: Vec<_> = m
            .migrations
            .iter()
            .filter(|x| x.version <= 21)
            .cloned()
            .collect();
        m.migrations = Cow::Owned(before);
        m.run(&pool).await.unwrap();

        sqlx::query(
            "INSERT INTO users (id, handle, display_name, is_admin, created_at) \
             VALUES ('u1', 'alice', 'Alice', 0, 0), ('u2', 'bob', 'Bob', 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO actors (id, user_id, kind, name, created_at) \
             VALUES ('a1', 'u1', 'human', 'alice', 0), ('a2', 'u2', 'human', 'bob', 0)",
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
        sqlx::query(
            "INSERT INTO projects (id, customer_id, key, name, created_at, updated_at) \
             VALUES ('p1', 'c1', 'WEB', 'Website', 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO tasks (id, project_id, number, title, body, acceptance, state, priority, created_by, proposed, created_at, updated_at) \
             VALUES ('t1', 'p1', 1, 'T', '', '', 'done', 2, 'a1', 0, 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO attempts (id, task_id, actor_id, agent, outcome, base_commit, prompt_sha256, created_at) \
             VALUES ('att1', 't1', 'a1', 'worker', 'succeeded', '1111111', 'deadbeef', 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        // Whitespace-only finding produces 0 FTS rows; backfill should run once and record done.
        sqlx::query(
            "INSERT INTO reviews (id, attempt_id, actor_id, verdict, findings, claims, created_at) \
             VALUES ('rev1', 'att1', 'a2', 'accept', '[\"   \"]', '[]', 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;
    }

    let svc1 = Service::open(&url).await.unwrap();
    let fts_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM doc_sections_fts")
        .fetch_one(svc1.pool())
        .await
        .unwrap();
    assert_eq!(fts_count, 0);
    let done_at_1: i64 =
        sqlx::query_scalar("SELECT done_at FROM knowledge_backfill WHERE source = 'review'")
            .fetch_one(svc1.pool())
            .await
            .unwrap();
    svc1.pool().close().await;

    // Second start sees `knowledge_backfill` marked and does not rewrite or add rows.
    let svc2 = Service::open(&url).await.unwrap();
    let done_at_2: i64 =
        sqlx::query_scalar("SELECT done_at FROM knowledge_backfill WHERE source = 'review'")
            .fetch_one(svc2.pool())
            .await
            .unwrap();
    assert_eq!(done_at_2, done_at_1);
    let fts_count_2: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM doc_sections_fts")
        .fetch_one(svc2.pool())
        .await
        .unwrap();
    assert_eq!(fts_count_2, 0);
}

#[tokio::test]
async fn project_rename_updates_task_refs_and_project_keys_in_hits() {
    let w = world().await;
    let t = create_ready_task(&w.svc, &w.alice, "WEB", "Rename Proof").await;
    assert_eq!(t, "WEB-1");
    w.svc.claim_task(&w.worker, &t, None, None).await.unwrap();
    let h = w
        .svc
        .write_handoff(
            &w.worker,
            &t,
            &NewHandoff {
                body: "## Decisions\nrename_handoff_marker".into(),
                code: None,
                agent: None,
            },
        )
        .await
        .unwrap();
    w.svc
        .release_task(&w.worker, &t, Some(TaskState::Review), None, None, false)
        .await
        .unwrap();
    let a = w
        .svc
        .record_attempt(&w.worker, &sample_attempt(&t, Some(h.id), None, None))
        .await
        .unwrap();
    w.svc
        .review_attempt(
            &w.bob,
            &t,
            &a.id,
            &sample_review(
                Verdict::Reject,
                vec!["rename_review_marker".into()],
                vec![],
                None,
            ),
        )
        .await
        .unwrap();

    w.svc.rename_project("WEB", "SITE", false).await.unwrap();

    // Unscoped, new key, and former key alias all return `SITE` and `SITE-1`.
    for scope in [
        DocScope::default(),
        DocScope {
            project: Some("SITE".into()),
            customer: None,
        },
        DocScope {
            project: Some("WEB".into()),
            customer: None,
        },
    ] {
        let h_hits = w
            .svc
            .search_knowledge(&w.alice, "rename_handoff_marker", &scope, 10)
            .await
            .unwrap();
        assert_eq!(h_hits.len(), 1, "{scope:?}: {h_hits:?}");
        assert_eq!(h_hits[0].project.as_deref(), Some("SITE"));
        assert_eq!(h_hits[0].task.as_deref(), Some("SITE-1"));

        let r_hits = w
            .svc
            .search_knowledge(&w.alice, "rename_review_marker", &scope, 10)
            .await
            .unwrap();
        assert_eq!(r_hits.len(), 1, "{scope:?}: {r_hits:?}");
        assert_eq!(r_hits[0].project.as_deref(), Some("SITE"));
        assert_eq!(r_hits[0].task.as_deref(), Some("SITE-1"));
    }
}

#[tokio::test]
async fn doc_hit_json_and_schema_keep_doc_hits_clean_and_omit_inapplicable_fields() {
    let w = world().await;
    let scope = DocScope {
        project: Some("WEB".into()),
        customer: None,
    };
    w.svc
        .write_doc(
            &w.alice,
            &scope,
            "guides/json",
            "JSON Guide",
            "## Body\njson_doc_marker",
            "",
            None,
        )
        .await
        .unwrap();
    let t = create_ready_task(&w.svc, &w.alice, "WEB", "JSON Task").await;
    w.svc.claim_task(&w.worker, &t, None, None).await.unwrap();
    w.svc
        .write_handoff(
            &w.worker,
            &t,
            &NewHandoff {
                body: "## Decisions\njson_handoff_marker".into(),
                code: None,
                agent: None,
            },
        )
        .await
        .unwrap();

    let doc_hit = &w
        .svc
        .search_knowledge(&w.alice, "json_doc_marker", &scope, 10)
        .await
        .unwrap()[0];
    let doc_json = serde_json::to_value(doc_hit).unwrap();
    assert_eq!(doc_json["source"], "doc");
    assert_eq!(doc_json["path"], "guides/json");
    assert!(doc_json.get("task").is_none());
    assert!(doc_json.get("task_state").is_none());
    assert!(doc_json.get("author").is_none());
    assert!(doc_json.get("created_at").is_none());

    let handoff_hit = &w
        .svc
        .search_knowledge(&w.alice, "json_handoff_marker", &scope, 10)
        .await
        .unwrap()[0];
    let handoff_json = serde_json::to_value(handoff_hit).unwrap();
    assert_eq!(handoff_json["source"], "handoff");
    assert!(handoff_json.get("path").is_none());
    assert_eq!(handoff_json["task"], "WEB-1");
    assert_eq!(handoff_json["task_state"], "in_progress");
    assert_eq!(handoff_json["author"], w.worker.display);
    assert!(handoff_json["created_at"].is_string());

    // JSON schema does not require fields that are skipped for some sources.
    let schema = serde_json::to_value(schemars::schema_for!(DocHit)).unwrap();
    let required: Vec<&str> = schema["required"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(required.contains(&"source"), "{required:?}");
    for optional_field in ["path", "task", "task_state", "author", "created_at"] {
        assert!(
            !required.contains(&optional_field),
            "{optional_field} must not be required in DocHit schema: {required:?}"
        );
    }
}

#[tokio::test]
async fn query_plan_uses_single_fts_scan_in_outer_cross_join() {
    let w = world().await;
    let plan_rows: Vec<(i64, i64, i64, String)> = sqlx::query_as(
        "EXPLAIN QUERY PLAN \
         WITH ranked AS ( \
             SELECT doc_sections_fts.rowid AS rowid, \
                    doc_sections_fts.source AS source, \
                    doc_sections_fts.source_id AS source_id, \
                    doc_sections_fts.task_id AS task_id, \
                    bm25(doc_sections_fts, 0.0, 0.0, 0.0, 0.0, 5.0, 2.0, 1.0) AS score, \
                    CAST(doc_sections_fts.position AS INTEGER) AS position \
             FROM doc_sections_fts \
             LEFT JOIN docs d ON doc_sections_fts.source = 'doc' AND d.id = doc_sections_fts.source_id \
             LEFT JOIN tasks t ON doc_sections_fts.source IN ('handoff', 'review') AND t.id = doc_sections_fts.task_id \
             LEFT JOIN projects tp ON tp.id = t.project_id \
             WHERE doc_sections_fts MATCH '\"test\"*' \
               AND ((doc_sections_fts.source = 'doc' AND d.id IS NOT NULL) \
                 OR (doc_sections_fts.source IN ('handoff', 'review') AND t.id IS NOT NULL AND t.proposed = 0)) \
         ), deduped AS ( \
             SELECT rowid, source, source_id, task_id, score, \
                    ROW_NUMBER() OVER ( \
                        PARTITION BY CASE WHEN source = 'doc' THEN 'd:' || source_id ELSE 't:' || task_id END \
                        ORDER BY score ASC, CASE source WHEN 'doc' THEN 0 WHEN 'handoff' THEN 1 ELSE 2 END ASC, source_id ASC, position ASC \
                    ) AS rn \
             FROM ranked \
         ), chosen AS ( \
             SELECT dd.rowid AS rowid, dd.source AS source, \
                    COALESCE(dc.slug, tc.slug) AS customer, \
                    CASE WHEN dd.source = 'doc' THEN dp.key ELSE tp.key END AS project, \
                    COALESCE(d.path, '') AS path, \
                    COALESCE(d.title, t.title) AS title, \
                    CASE WHEN dd.source = 'doc' THEN NULL ELSE tp.key || '-' || t.number END AS task, \
                    CASE WHEN dd.source = 'doc' THEN NULL ELSE t.state END AS task_state, \
                    CASE dd.source WHEN 'handoff' THEN han.display WHEN 'review' THEN ran.display ELSE NULL END AS author, \
                    CASE dd.source WHEN 'handoff' THEN h.created_at WHEN 'review' THEN r.created_at ELSE NULL END AS created_at, \
                    dd.score AS score, dd.source_id AS sort_id \
             FROM deduped dd \
             LEFT JOIN docs d ON dd.source = 'doc' AND d.id = dd.source_id \
             LEFT JOIN customers dc ON dc.id = d.customer_id \
             LEFT JOIN projects dp ON dp.id = d.project_id \
             LEFT JOIN tasks t ON dd.source IN ('handoff', 'review') AND t.id = dd.task_id \
             LEFT JOIN projects tp ON tp.id = t.project_id \
             LEFT JOIN customers tc ON tc.id = tp.customer_id \
             LEFT JOIN handoffs h ON dd.source = 'handoff' AND h.id = dd.source_id \
             LEFT JOIN actor_names han ON han.id = h.actor_id \
             LEFT JOIN reviews r ON dd.source = 'review' AND r.id = dd.source_id \
             LEFT JOIN actor_names ran ON ran.id = r.actor_id \
             WHERE dd.rn = 1 \
             ORDER BY dd.score ASC, customer ASC, project ASC, path ASC, task ASC, dd.source ASC, dd.source_id ASC \
             LIMIT 10 \
         ) \
         SELECT ch.source, doc_sections_fts.heading, doc_sections_fts.body, \
                COALESCE(NULLIF(snippet(doc_sections_fts, 6, '[', ']', '…', 16), ''), \
                         snippet(doc_sections_fts, -1, '[', ']', '…', 16)) AS snippet \
         FROM doc_sections_fts \
         CROSS JOIN chosen ch \
         WHERE doc_sections_fts MATCH '\"test\"*' \
           AND ch.rowid = +doc_sections_fts.rowid \
         ORDER BY ch.score ASC",
    )
    .fetch_all(w.svc.pool())
    .await
    .unwrap();

    let details: Vec<&str> = plan_rows.iter().map(|r| r.3.as_str()).collect();
    let plan = details.join("\n");
    // `chosen` is materialized and the outer query scans `doc_sections_fts` first,
    // probing `chosen` via an automatic index on rowid (not re-running MATCH per chosen row).
    assert!(plan.contains("MATERIALIZE chosen"), "{plan}");
    let outer_fts_idx = details
        .iter()
        .rposition(|d| d.contains("SCAN doc_sections_fts VIRTUAL TABLE INDEX"))
        .expect(&plan);
    let outer_chosen_idx = details
        .iter()
        .rposition(|d| d.contains("ch") && d.contains("rowid=?"))
        .expect(&plan);
    assert!(
        outer_fts_idx < outer_chosen_idx,
        "outer query must scan doc_sections_fts once before probing chosen:\n{plan}"
    );
}

async fn setup_single_attempt_group(
    w: &World,
    task: &str,
    group_id: &str,
    job_id: &str,
    group_handoff_body: &str,
) -> String {
    w.svc.claim_task(&w.worker, task, None, None).await.unwrap();
    let base_h = w
        .svc
        .write_handoff(
            &w.worker,
            task,
            &NewHandoff {
                body: "## Decisions\nbase_before_selection".into(),
                code: Some(CodeRef {
                    repo: "https://example.invalid/repo.git".into(),
                    branch: Some("task/web-base".into()),
                    commit: "1111111".into(),
                }),
                agent: None,
            },
        )
        .await
        .unwrap();
    w.svc
        .release_task(&w.worker, task, Some(TaskState::Ready), None, None, false)
        .await
        .unwrap();
    w.svc
        .create_group(
            &w.alice,
            &NewGroup {
                group: group_id.into(),
                task: task.into(),
                repo: "https://example.invalid/repo.git".into(),
                base_commit: "1111111".into(),
                handoff_id: Some(base_h.id),
                prompt_sha256: "a".repeat(64),
                task_text_sha256: "b".repeat(64),
                workers: vec!["w1".into()],
            },
        )
        .await
        .unwrap();
    w.svc
        .claim_task_in(
            &w.worker,
            task,
            None,
            Some(&AgentInfo {
                agent: "worker-bot".into(),
                model: Some("model-w".into()),
                session_id: Some(job_id.into()),
                machine: None,
            }),
            Some(&GroupClaim {
                group: group_id.into(),
                slot: 0,
            }),
        )
        .await
        .unwrap();
    let group_h = w
        .svc
        .write_handoff(
            &w.worker,
            task,
            &NewHandoff {
                body: group_handoff_body.into(),
                code: Some(CodeRef {
                    repo: "https://example.invalid/repo.git".into(),
                    branch: Some("task/web-g1".into()),
                    commit: "2222222".into(),
                }),
                agent: Some(AgentInfo {
                    agent: "worker-bot".into(),
                    model: Some("model-w".into()),
                    session_id: Some(job_id.into()),
                    machine: None,
                }),
            },
        )
        .await
        .unwrap();
    w.svc
        .release_task_job(
            &w.worker,
            task,
            Some(TaskState::Review),
            None,
            None,
            false,
            Some(job_id),
            None,
        )
        .await
        .unwrap();
    w.svc
        .record_attempt(
            &w.worker,
            &sample_attempt(task, Some(group_h.id), Some(job_id.into()), None),
        )
        .await
        .unwrap()
        .id
}

#[tokio::test]
async fn select_attempt_indexes_corrected_handoff_when_review_precedes_selection() {
    let w = world().await;
    let scope = DocScope {
        project: Some("WEB".into()),
        customer: None,
    };
    let t = create_ready_task(&w.svc, &w.alice, "WEB", "Selection Pre-Review").await;
    let attempt_id = setup_single_attempt_group(
        &w,
        &t,
        "g19a2b3c4-200-1-0a1b2c3d",
        "19a2b3c4-200-2-0a1b2c3e",
        "## Decisions\nselection_pre_false_claim",
    )
    .await;

    // Review with corrected_handoff recorded BEFORE select_attempt.
    w.svc
        .review_attempt(
            &w.bob,
            &t,
            &attempt_id,
            &sample_review(
                Verdict::Accept,
                vec![],
                vec![],
                Some("## Decisions\nselection_pre_corrected_truth".into()),
            ),
        )
        .await
        .unwrap();

    // A group handoff is not the task's latest handoff, so correcting it
    // leaves the base handoff in the index until the attempt is selected.
    for (marker, hits) in [
        ("base_before_selection", 1),
        ("selection_pre_corrected_truth", 0),
    ] {
        assert_eq!(
            w.svc
                .search_knowledge(&w.alice, marker, &scope, 10)
                .await
                .unwrap()
                .len(),
            hits,
            "{marker}"
        );
    }

    w.svc
        .select_attempt(
            &w.alice,
            &NewSelection {
                group: "g19a2b3c4-200-1-0a1b2c3d".into(),
                chosen: Some(attempt_id),
                ranking: None,
                reason: "chosen with corrected handoff".into(),
                agent: "lead".into(),
                model: "model-l".into(),
            },
        )
        .await
        .unwrap();

    assert!(
        w.svc
            .search_knowledge(&w.alice, "selection_pre_false_claim", &scope, 10)
            .await
            .unwrap()
            .is_empty(),
        "false claim removed by corrected_handoff must not become searchable on select_attempt"
    );
    let hits = w
        .svc
        .search_knowledge(&w.alice, "selection_pre_corrected_truth", &scope, 10)
        .await
        .unwrap();
    assert_eq!(hits.len(), 1, "{hits:?}");
    assert_eq!(hits[0].source, KnowledgeSource::Handoff);
    assert_eq!(hits[0].task.as_deref(), Some(t.as_str()));
    assert_eq!(hits[0].section_heading.as_deref(), Some("Decisions"));
}

#[tokio::test]
async fn review_with_corrected_handoff_after_select_attempt_replaces_selection_handoff() {
    let w = world().await;
    let scope = DocScope {
        project: Some("WEB".into()),
        customer: None,
    };
    let t = create_ready_task(&w.svc, &w.alice, "WEB", "Selection Post-Review").await;
    let attempt_id = setup_single_attempt_group(
        &w,
        &t,
        "g19a2b3c4-201-1-0a1b2c3d",
        "19a2b3c4-201-2-0a1b2c3e",
        "## Decisions\nselection_post_false_claim",
    )
    .await;

    // Initial accept review has no corrected_handoff.
    w.svc
        .review_attempt(
            &w.bob,
            &t,
            &attempt_id,
            &sample_review(Verdict::Accept, vec![], vec![], None),
        )
        .await
        .unwrap();

    w.svc
        .select_attempt(
            &w.alice,
            &NewSelection {
                group: "g19a2b3c4-201-1-0a1b2c3d".into(),
                chosen: Some(attempt_id.clone()),
                ranking: None,
                reason: "chosen before correction".into(),
                agent: "lead".into(),
                model: "model-l".into(),
            },
        )
        .await
        .unwrap();

    assert_eq!(
        w.svc
            .search_knowledge(&w.alice, "selection_post_false_claim", &scope, 10)
            .await
            .unwrap()
            .len(),
        1
    );

    // Later review of the chosen attempt supplies a corrected_handoff.
    w.svc
        .review_attempt(
            &w.bob,
            &t,
            &attempt_id,
            &sample_review(
                Verdict::Accept,
                vec![],
                vec![],
                Some("## Decisions\nselection_post_corrected_truth".into()),
            ),
        )
        .await
        .unwrap();

    assert!(
        w.svc
            .search_knowledge(&w.alice, "selection_post_false_claim", &scope, 10)
            .await
            .unwrap()
            .is_empty(),
        "post-selection corrected_handoff must replace the selection handoff's indexed text"
    );
    let hits = w
        .svc
        .search_knowledge(&w.alice, "selection_post_corrected_truth", &scope, 10)
        .await
        .unwrap();
    assert_eq!(hits.len(), 1, "{hits:?}");
    assert_eq!(hits[0].source, KnowledgeSource::Handoff);
    assert_eq!(hits[0].task.as_deref(), Some(t.as_str()));
    assert_eq!(hits[0].section_heading.as_deref(), Some("Decisions"));
}

#[tokio::test]
async fn selecting_none_keeps_the_correction_of_the_base_handoff() {
    let w = world().await;
    let scope = DocScope {
        project: Some("WEB".into()),
        customer: None,
    };
    let group = "g19a2b3c4-400-1-0a1b2c3d";
    let t = create_ready_task(&w.svc, &w.alice, "WEB", "Selection None").await;
    let chosen = setup_single_attempt_group(
        &w,
        &t,
        group,
        "19a2b3c4-400-2-0a1b2c3e",
        "## Decisions\ngroup_attempt_text",
    )
    .await;
    let base = w.svc.get_task(&w.alice, &t).await.unwrap().latest_handoff;
    let base_attempt = w
        .svc
        .record_attempt(
            &w.worker,
            &sample_attempt(&t, Some(base.unwrap().id), None, None),
        )
        .await
        .unwrap();
    w.svc
        .review_attempt(
            &w.bob,
            &t,
            &base_attempt.id,
            &sample_review(
                Verdict::Accept,
                vec![],
                vec![],
                Some("## Decisions\nbase_corrected_truth".into()),
            ),
        )
        .await
        .unwrap();
    w.svc
        .review_attempt(
            &w.bob,
            &t,
            &chosen,
            &sample_review(Verdict::Accept, vec![], vec![], None),
        )
        .await
        .unwrap();
    for chosen in [Some(chosen), None] {
        w.svc
            .select_attempt(
                &w.alice,
                &NewSelection {
                    group: group.into(),
                    chosen,
                    ranking: None,
                    reason: "changed".into(),
                    agent: "lead".into(),
                    model: "model-l".into(),
                },
            )
            .await
            .unwrap();
    }

    // The task's handoff is now a copy of the uncorrected base handoff.
    let latest = w.svc.get_task(&w.alice, &t).await.unwrap().latest_handoff;
    assert!(latest.unwrap().body.contains("base_before_selection"));
    for (marker, hits) in [
        ("base_before_selection", 0),
        ("group_attempt_text", 0),
        ("base_corrected_truth", 1),
    ] {
        assert_eq!(
            w.svc
                .search_knowledge(&w.alice, marker, &scope, 10)
                .await
                .unwrap()
                .len(),
            hits,
            "{marker}"
        );
    }
}

#[tokio::test]
async fn late_review_of_an_older_attempt_keeps_the_newer_handoff() {
    let w = world().await;
    let t = create_ready_task(&w.svc, &w.alice, "WEB", "Late Review").await;
    w.svc.claim_task(&w.worker, &t, None, None).await.unwrap();
    let mut first = None;
    for body in ["## Done\nfirst_run_text", "## Done\nsecond_run_text"] {
        let h = w
            .svc
            .write_handoff(
                &w.worker,
                &t,
                &NewHandoff {
                    body: body.into(),
                    code: None,
                    agent: None,
                },
            )
            .await
            .unwrap();
        first.get_or_insert(h.id);
    }
    let attempt = w
        .svc
        .record_attempt(&w.worker, &sample_attempt(&t, first, None, None))
        .await
        .unwrap();
    w.svc
        .review_attempt(
            &w.bob,
            &t,
            &attempt.id,
            &sample_review(
                Verdict::Accept,
                vec![],
                vec![],
                Some("## Done\nfirst_run_corrected".into()),
            ),
        )
        .await
        .unwrap();
    for (marker, hits) in [("second_run_text", 1), ("first_run_corrected", 0)] {
        assert_eq!(
            w.svc
                .search_knowledge(&w.alice, marker, &DocScope::default(), 10)
                .await
                .unwrap()
                .len(),
            hits,
            "{marker}"
        );
    }
}

/// Every correction rule, applied by the startup fill to rows that an older
/// version wrote.
#[tokio::test]
async fn startup_backfill_applies_every_correction_rule() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}?mode=rwc", dir.path().join("db").display());
    let pool = sqlx::SqlitePool::connect(&url).await.unwrap();
    let mut m = sqlx::migrate!("./migrations");
    let before: Vec<_> = m
        .migrations
        .iter()
        .filter(|x| x.version <= 21)
        .cloned()
        .collect();
    m.migrations = Cow::Owned(before);
    m.run(&pool).await.unwrap();
    for sql in [
        "INSERT INTO users (id, handle, display_name, is_admin, created_at) VALUES ('u1', 'alice', 'Alice', 0, 1000)",
        "INSERT INTO actors (id, user_id, kind, name, created_at) VALUES ('a1', 'u1', 'human', 'alice', 1000), ('a2', 'u1', 'agent', 'other', 1000)",
        "INSERT INTO customers (id, slug, name, created_at) VALUES ('c1', 'acme', 'Acme', 1000)",
        "INSERT INTO customer_members (customer_id, user_id) VALUES ('c1', 'u1')",
        "INSERT INTO projects (id, customer_id, key, name, created_at, updated_at) VALUES ('p1', 'c1', 'WEB', 'Website', 1000, 1000)",
        "INSERT INTO tasks (id, project_id, number, title, body, acceptance, state, priority, created_by, proposed, created_at, updated_at) VALUES \
            ('t1', 'p1', 1, 'T', '', '', 'review', 2, 'a1', 0, 1000, 1000), \
            ('t2', 'p1', 2, 'T', '', '', 'review', 2, 'a1', 0, 1000, 1000), \
            ('t3', 'p1', 3, 'T', '', '', 'review', 2, 'a1', 0, 1000, 1000), \
            ('t4', 'p1', 4, 'T', '', '', 'review', 2, 'a1', 0, 1000, 1000), \
            ('t5', 'p1', 5, 'T', '', '', 'review', 2, 'a1', 0, 1000, 1000), \
            ('t6', 'p1', 6, 'T', '', '', 'review', 2, 'a1', 0, 1000, 1000)",
        // t1: two corrections. t2: tied by job, reviewed in the handoff's
        // millisecond. t3: the job belongs to another actor. t4: a newer
        // handoff of the same job. t5: a newer group handoff. t6: a selection
        // of none.
        "INSERT INTO handoffs (id, task_id, actor_id, body, session_id, created_at) VALUES \
            ('h1', 't1', 'a1', 'twice_original', NULL, 2000), \
            ('h2', 't2', 'a1', 'job_original', 'j2', 2000), \
            ('h3', 't3', 'a1', 'actor_original', 'j3', 2000), \
            ('h4a', 't4', 'a1', 'same_job_first', 'j4', 2000), \
            ('h4b', 't4', 'a1', 'same_job_second', 'j4', 4000), \
            ('h5', 't5', 'a1', 'ungrouped_text', NULL, 2000), \
            ('h6', 't6', 'a1', 'none_original', NULL, 2000), \
            ('h6n', 't6', 'a1', 'none_original', NULL, 5000)",
        "INSERT INTO attempt_groups (id, task_id, created_by, created_at, repo, base_commit, handoff_id, prompt_sha256, task_text_sha256, workers, state, updated_at) VALUES \
            ('g5', 't5', 'a1', 2500, 'https://example.invalid/r.git', '1111111', 'h5', 'aa', 'bb', '[\"w1\"]', 'finished', 2500), \
            ('g6', 't6', 'a1', 2500, 'https://example.invalid/r.git', '1111111', 'h6', 'aa', 'bb', '[\"w1\"]', 'finished', 2500)",
        "INSERT INTO handoffs (id, task_id, actor_id, body, group_id, created_at) VALUES ('h5g', 't5', 'a1', 'grouped_text', 'g5', 3000)",
        "INSERT INTO attempts (id, task_id, actor_id, agent, outcome, base_commit, handoff_id, job_id, prompt_sha256, created_at) VALUES \
            ('att1', 't1', 'a1', 'w', 'succeeded', '1111111', 'h1', NULL, 'aa', 2100), \
            ('att2', 't2', 'a1', 'w', 'succeeded', '1111111', NULL, 'j2', 'aa', 2100), \
            ('att3', 't3', 'a2', 'w', 'succeeded', '1111111', NULL, 'j3', 'aa', 2100), \
            ('att4', 't4', 'a1', 'w', 'succeeded', '1111111', NULL, 'j4', 'aa', 2100), \
            ('att6', 't6', 'a1', 'w', 'succeeded', '1111111', 'h6', NULL, 'aa', 2100)",
        "INSERT INTO reviews (id, attempt_id, actor_id, verdict, findings, claims, corrected_handoff, created_at) VALUES \
            ('r1a', 'att1', 'a1', 'accept', '[]', '[]', 'twice_older', 2200), \
            ('r1b', 'att1', 'a1', 'accept', '[]', '[]', 'twice_newer', 2300), \
            ('r2', 'att2', 'a1', 'accept', '[]', '[]', 'job_corrected', 2000), \
            ('r3', 'att3', 'a1', 'accept', '[]', '[]', 'actor_corrected', 2200), \
            ('r4', 'att4', 'a1', 'accept', '[]', '[]', 'same_job_corrected', 2200), \
            ('r6', 'att6', 'a1', 'accept', '[]', '[]', 'none_corrected', 2200)",
        "INSERT INTO group_selections (id, group_id, actor_id, chosen_attempt_id, ranking, reason, handoff_id, created_at) VALUES ('s6', 'g6', 'a1', NULL, '[]', 'none fits', 'h6n', 5000)",
    ] {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    pool.close().await;

    let svc = Service::open(&url).await.unwrap();
    let alice = svc.actor_by_id("a1").await.unwrap();
    for (marker, task) in [
        ("twice_newer", Some("WEB-1")),
        ("twice_older", None),
        ("twice_original", None),
        ("job_corrected", Some("WEB-2")),
        ("job_original", None),
        ("actor_original", Some("WEB-3")),
        ("actor_corrected", None),
        ("same_job_second", Some("WEB-4")),
        ("same_job_corrected", None),
        ("ungrouped_text", Some("WEB-5")),
        ("grouped_text", None),
        ("none_corrected", Some("WEB-6")),
        ("none_original", None),
    ] {
        // FTS5 splits a marker at `_` and matches it as a phrase.
        let hits = svc
            .search_knowledge(&alice, marker, &DocScope::default(), 10)
            .await
            .unwrap();
        let refs: Vec<_> = hits.iter().filter_map(|h| h.task.as_deref()).collect();
        assert_eq!(refs, Vec::from_iter(task), "{marker}");
    }
}

#[tokio::test]
async fn startup_backfill_uses_corrected_handoff_for_selection_and_matches_latest_handoff_order() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}?mode=rwc", dir.path().join("db").display());

    {
        let pool = sqlx::SqlitePool::connect(&url).await.unwrap();
        let mut m = sqlx::migrate!("./migrations");
        let before: Vec<_> = m
            .migrations
            .iter()
            .filter(|x| x.version <= 21)
            .cloned()
            .collect();
        m.migrations = Cow::Owned(before);
        m.run(&pool).await.unwrap();

        sqlx::query(
            "INSERT INTO users (id, handle, display_name, is_admin, created_at) \
             VALUES ('u1', 'alice', 'Alice', 0, 1000), ('u2', 'bob', 'Bob', 0, 1000)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO actors (id, user_id, kind, name, created_at) \
             VALUES ('a1', 'u1', 'human', 'alice', 1000), ('a2', 'u2', 'human', 'bob', 1000)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO customers (id, slug, name, created_at) VALUES ('c1', 'acme', 'Acme', 1000)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO customer_members (customer_id, user_id) VALUES ('c1', 'u1'), ('c1', 'u2')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO projects (id, customer_id, key, name, created_at, updated_at) \
             VALUES ('p1', 'c1', 'WEB', 'Website', 1000, 1000)",
        )
        .execute(&pool)
        .await
        .unwrap();

        // Task 1: selection handoff tied to chosen attempt via `group_selections`, where the
        // chosen attempt's review has a `corrected_handoff`.
        sqlx::query(
            "INSERT INTO tasks (id, project_id, number, title, body, acceptance, state, priority, created_by, proposed, created_at, updated_at) \
             VALUES ('t1', 'p1', 1, 'Backfill Selection', '', '', 'review', 2, 'a1', 0, 1000, 1000)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO attempt_groups (id, task_id, created_by, created_at, repo, base_commit, prompt_sha256, task_text_sha256, workers, state, updated_at) \
             VALUES ('g1', 't1', 'a1', 1500, 'https://example.invalid/repo.git', '1111111', 'aaaa', 'bbbb', '[\"w1\"]', 'finished', 1500)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO handoffs (id, task_id, actor_id, body, group_id, created_at) \
             VALUES ('h-group', 't1', 'a1', '## Decisions\nbackfill_sel_false_claim', 'g1', 2000), \
                    ('h-sel', 't1', 'a2', 'Attempt group g1: attempt att-g was selected. Reason: ok\n\n## Decisions\nbackfill_sel_false_claim', NULL, 2500)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO attempts (id, task_id, actor_id, agent, outcome, base_commit, handoff_id, prompt_sha256, group_id, created_at) \
             VALUES ('att-g', 't1', 'a1', 'worker', 'succeeded', '1111111', 'h-group', 'deadbeef', 'g1', 2100)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO reviews (id, attempt_id, actor_id, verdict, findings, claims, corrected_handoff, created_at) \
             VALUES ('rev-g', 'att-g', 'a2', 'accept', '[]', '[]', '## Decisions\nbackfill_sel_corrected_truth', 2200)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO group_selections (id, group_id, actor_id, chosen_attempt_id, ranking, reason, handoff_id, created_at) \
             VALUES ('sel-1', 'g1', 'a2', 'att-g', '[[\"att-g\"]]', 'ok', 'h-sel', 2500)",
        )
        .execute(&pool)
        .await
        .unwrap();

        // Task 2: two non-group handoffs with identical `created_at` where id order differs
        // from insertion (rowid) order. `get_task` orders by `created_at DESC, id DESC`, so
        // 'h-tie-b' is latest even though 'h-tie-a' has a higher rowid.
        sqlx::query(
            "INSERT INTO tasks (id, project_id, number, title, body, acceptance, state, priority, created_by, proposed, created_at, updated_at) \
             VALUES ('t2', 'p1', 2, 'Tie Order Task', '', '', 'review', 2, 'a1', 0, 1000, 1000)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO handoffs (id, task_id, actor_id, body, created_at) \
             VALUES ('h-tie-b', 't2', 'a1', '## Decisions\ntie_winner_by_id_desc', 5000), \
                    ('h-tie-a', 't2', 'a1', '## Decisions\ntie_loser_higher_rowid', 5000)",
        )
        .execute(&pool)
        .await
        .unwrap();

        pool.close().await;
    }

    let svc = Service::open(&url).await.unwrap();
    let alice = svc.actor_by_id("a1").await.unwrap();

    // Selection backfill indexed the corrected handoff, not the copied false claim.
    assert!(
        svc.search_knowledge(&alice, "backfill_sel_false_claim", &DocScope::default(), 10)
            .await
            .unwrap()
            .is_empty()
    );
    let sel_hits = svc
        .search_knowledge(
            &alice,
            "backfill_sel_corrected_truth",
            &DocScope::default(),
            10,
        )
        .await
        .unwrap();
    assert_eq!(sel_hits.len(), 1, "{sel_hits:?}");
    assert_eq!(sel_hits[0].source, KnowledgeSource::Handoff);
    assert_eq!(sel_hits[0].task.as_deref(), Some("WEB-1"));

    // Latest handoff tie-breaking matches `get_task` (`created_at DESC, id DESC`).
    let detail = svc.get_task(&alice, "WEB-2").await.unwrap();
    assert_eq!(
        detail.latest_handoff.as_ref().map(|h| h.id.as_str()),
        Some("h-tie-b")
    );
    let tie_winner = svc
        .search_knowledge(&alice, "tie_winner_by_id_desc", &DocScope::default(), 10)
        .await
        .unwrap();
    assert_eq!(tie_winner.len(), 1, "{tie_winner:?}");
    assert_eq!(tie_winner[0].task.as_deref(), Some("WEB-2"));
    assert!(
        svc.search_knowledge(&alice, "tie_loser_higher_rowid", &DocScope::default(), 10)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn project_merge_updates_doc_path_and_task_refs_without_reindex() {
    let w = world().await;
    w.svc
        .create_project(&w.alice, "acme", "DST", "Destination", "", None)
        .await
        .unwrap();
    // Create one task in DST first so merged WEB tasks are renumbered (WEB-1 -> DST-2, WEB-2 -> DST-3).
    let dst_existing = create_ready_task(&w.svc, &w.alice, "DST", "Existing Dest Task").await;
    assert_eq!(dst_existing, "DST-1");

    let web_scope = DocScope {
        project: Some("WEB".into()),
        customer: None,
    };
    w.svc
        .write_doc(
            &w.alice,
            &web_scope,
            "guides/deploy",
            "Deploy Guide",
            "## Merge\nmerge_doc_unique_token",
            "",
            None,
        )
        .await
        .unwrap();

    let t1 = create_ready_task(&w.svc, &w.alice, "WEB", "Merge Handoff Task").await;
    assert_eq!(t1, "WEB-1");
    w.svc.claim_task(&w.worker, &t1, None, None).await.unwrap();
    w.svc
        .write_handoff(
            &w.worker,
            &t1,
            &NewHandoff {
                body: "## Decisions\nmerge_handoff_unique_token".into(),
                code: None,
                agent: None,
            },
        )
        .await
        .unwrap();
    w.svc
        .release_task(&w.worker, &t1, Some(TaskState::Review), None, None, false)
        .await
        .unwrap();

    let t2 = create_ready_task(&w.svc, &w.alice, "WEB", "Merge Review Task").await;
    assert_eq!(t2, "WEB-2");
    w.svc.claim_task(&w.worker, &t2, None, None).await.unwrap();
    w.svc
        .release_task(&w.worker, &t2, Some(TaskState::Review), None, None, false)
        .await
        .unwrap();
    let att = w
        .svc
        .record_attempt(&w.worker, &sample_attempt(&t2, None, None, None))
        .await
        .unwrap();
    w.svc
        .review_attempt(
            &w.bob,
            &t2,
            &att.id,
            &sample_review(
                Verdict::Reject,
                vec!["merge_finding_unique_token".into()],
                vec![],
                None,
            ),
        )
        .await
        .unwrap();

    let report = w
        .svc
        .merge_project("WEB", "DST", &MergeOptions::default())
        .await
        .unwrap();
    assert_eq!(report.tasks, 2);
    assert_eq!(report.docs, 1);

    // Without any reindex, unscoped, destination key, and merged old key all return the new
    // project key, new doc path (`web/guides/deploy`), and renumbered task refs (`DST-2`, `DST-3`).
    for scope in [
        DocScope::default(),
        DocScope {
            project: Some("DST".into()),
            customer: None,
        },
        DocScope {
            project: Some("WEB".into()),
            customer: None,
        },
    ] {
        let d_hits = w
            .svc
            .search_knowledge(&w.alice, "merge_doc_unique_token", &scope, 10)
            .await
            .unwrap();
        assert_eq!(d_hits.len(), 1, "{scope:?}: {d_hits:?}");
        assert_eq!(d_hits[0].source, KnowledgeSource::Doc);
        assert_eq!(d_hits[0].project.as_deref(), Some("DST"));
        assert_eq!(d_hits[0].path, "web/guides/deploy");

        let h_hits = w
            .svc
            .search_knowledge(&w.alice, "merge_handoff_unique_token", &scope, 10)
            .await
            .unwrap();
        assert_eq!(h_hits.len(), 1, "{scope:?}: {h_hits:?}");
        assert_eq!(h_hits[0].source, KnowledgeSource::Handoff);
        assert_eq!(h_hits[0].project.as_deref(), Some("DST"));
        assert_eq!(h_hits[0].task.as_deref(), Some("DST-2"));

        let r_hits = w
            .svc
            .search_knowledge(&w.alice, "merge_finding_unique_token", &scope, 10)
            .await
            .unwrap();
        assert_eq!(r_hits.len(), 1, "{scope:?}: {r_hits:?}");
        assert_eq!(r_hits[0].source, KnowledgeSource::Review);
        assert_eq!(r_hits[0].project.as_deref(), Some("DST"));
        assert_eq!(r_hits[0].task.as_deref(), Some("DST-3"));
    }
}

#[tokio::test]
#[ignore = "a measurement; 2,000 tasks with 10-section handoffs"]
async fn write_handoff_bench_2000_tasks() {
    use std::time::Instant;

    let dir = tempfile::tempdir().unwrap();
    let url = format!(
        "sqlite://{}?mode=rwc",
        dir.path().join("bench-handoffs.db").display()
    );
    let mut body = String::new();
    for s in 0..10 {
        body.push_str(&format!(
            "## Section {s}\nDecision record for section {s}: verified lock ordering, query plan, \
             index selectivity, migration idempotency, and retry backoff across worker nodes \
             with synthetic payload tokens alpha beta gamma delta epsilon zeta eta theta.\n\n"
        ));
    }

    // Seed 2,000 tasks and their 10-section handoffs before opening Service so startup backfill
    // populates `doc_sections_fts` cleanly in one transaction.
    {
        let pool = sqlx::SqlitePool::connect(&url).await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let mut tx = pool.begin().await.unwrap();
        sqlx::query(
            "INSERT INTO users (id, handle, display_name, is_admin, created_at) \
             VALUES ('u1', 'alice', 'Alice', 0, 1000)",
        )
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO actors (id, user_id, kind, name, created_at) \
             VALUES ('a1', 'u1', 'human', 'alice', 1000)",
        )
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO customers (id, slug, name, created_at) VALUES ('c1', 'acme', 'Acme', 1000)",
        )
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query("INSERT INTO customer_members (customer_id, user_id) VALUES ('c1', 'u1')")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO projects (id, customer_id, key, name, next_number, created_at, updated_at) \
             VALUES ('p1', 'c1', 'WEB', 'Website', 2001, 1000, 1000)",
        )
        .execute(&mut *tx)
        .await
        .unwrap();
        for i in 1..=2_000i64 {
            let tid = format!("t-{i:04}");
            let hid = format!("h-{i:04}");
            sqlx::query(
                "INSERT INTO tasks (id, project_id, number, title, body, acceptance, state, priority, created_by, proposed, created_at, updated_at) \
                 VALUES (?, 'p1', ?, ?, '', '', 'ready', 2, 'a1', 0, 1000, 1000)",
            )
            .bind(&tid)
            .bind(i)
            .bind(format!("Task {i}"))
            .execute(&mut *tx)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO handoffs (id, task_id, actor_id, body, created_at) \
                 VALUES (?, ?, 'a1', ?, 2000)",
            )
            .bind(&hid)
            .bind(&tid)
            .bind(&body)
            .execute(&mut *tx)
            .await
            .unwrap();
        }
        tx.commit().await.unwrap();
        pool.close().await;
    }

    let open_start = Instant::now();
    let svc = Service::open(&url).await.unwrap();
    let open_s = open_start.elapsed().as_secs_f64();
    let fts_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM doc_sections_fts")
        .fetch_one(svc.pool())
        .await
        .unwrap();
    assert_eq!(fts_count, 20_000);
    eprintln!("backfilled 2,000 tasks ({fts_count} FTS rows) in {open_s:.3} s");

    let alice = svc.actor_by_id("a1").await.unwrap();
    svc.claim_task(&alice, "WEB-1000", None, None)
        .await
        .unwrap();

    // Warmup
    svc.write_handoff(
        &alice,
        "WEB-1000",
        &NewHandoff {
            body: body.clone(),
            code: None,
            agent: None,
        },
    )
    .await
    .unwrap();

    let runs = 11;
    let mut times_ms = Vec::with_capacity(runs);
    for i in 0..runs {
        let updated = format!("{body}\nIteration {i}.\n");
        let t0 = Instant::now();
        svc.write_handoff(
            &alice,
            "WEB-1000",
            &NewHandoff {
                body: updated,
                code: None,
                agent: None,
            },
        )
        .await
        .unwrap();
        let ms = t0.elapsed().as_secs_f64() * 1_000.0;
        eprintln!("run {i:2}: {ms:.2} ms");
        times_ms.push(ms);
    }
    times_ms.sort_by(|a, b| a.total_cmp(b));
    eprintln!(
        "write_handoff over 20,000 FTS rows ({runs} runs): median {:.2} ms (min {:.2} ms, max {:.2} ms)",
        times_ms[runs / 2],
        times_ms[0],
        times_ms[runs - 1]
    );
}
