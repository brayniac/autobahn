//! Audit notice (`memory_activated` in `attention`) and `autobahn-admin`
//! memory commands (`memory-approve`, `memory-retract`,
//! `memory-retract-actor`, `memory-impact`) (AB-1085; docs/memory.md
//! Sections 3, 4 and 10 item 6). All test content is invented.

use std::process::{Command, Output};

use autobahn_server::clock::Clock;
use autobahn_server::model::{
    Actor, AgentInfo, AttemptOutcome, MemoryAuthority, MemoryScope, MemorySourceKind, MemoryType,
    NewAttempt, NewReview, TaskState, Verdict, ts,
};
use autobahn_server::service::{
    ActorSettings, AttentionItem, MemoryReview, MemoryReviewAction, MemoryRoute, NewMemory,
    NewTask, Service,
};
use autobahn_types::memory::DeliveredMemory;

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;

const START: i64 = 1_800_000_000_000;
const DAY: i64 = 86_400_000;
const SECOND: i64 = 1_000;

struct W {
    svc: Service,
    clock: Clock,
    alice: Actor,
    bob_admin: Actor,
    carol: Actor,
    lead: Actor,
    worker: Actor,
}

async fn world() -> W {
    let clock = Clock::manual(START);
    let svc = Service::open_with_clock("sqlite::memory:", clock.clone())
        .await
        .unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    let bob_admin = svc.create_user("bob", "Bob", true).await.unwrap();
    let carol = svc.create_user("carol", "Carol", false).await.unwrap();
    for slug in ["northwind", "contoso"] {
        svc.create_customer(None, slug, slug).await.unwrap();
        svc.add_member(slug, "alice").await.unwrap();
    }
    svc.add_member("contoso", "carol").await.unwrap();
    for (customer, key, repo) in [
        (
            "northwind",
            "NW",
            "git@github.com:northwind-corp/billing-api.git",
        ),
        ("northwind", "WEB", "https://github.com/northwind-corp/shop"),
        ("contoso", "CT", "https://github.com/contoso-labs/scheduler"),
    ] {
        svc.create_project(&alice, customer, key, key, "", Some(repo))
            .await
            .unwrap();
    }
    let (lead, _) = svc
        .create_token_with(
            "alice",
            Some("claude-code"),
            "",
            ActorSettings {
                held: false,
                can_accept: true,
                can_claim: true,
            },
        )
        .await
        .unwrap();
    let (worker, _) = svc
        .create_token_with(
            "alice",
            Some("pi-worker"),
            "",
            ActorSettings {
                held: false,
                can_accept: false,
                can_claim: true,
            },
        )
        .await
        .unwrap();
    W {
        svc,
        clock,
        alice,
        bob_admin,
        carol,
        lead,
        worker,
    }
}

fn mem(scope: MemoryScope, description: &str) -> NewMemory {
    NewMemory {
        scope,
        customer: None,
        project: None,
        repo: None,
        mem_type: MemoryType::Project,
        authority: None,
        description: description.into(),
        body: format!("Body for {description}."),
        source_kind: MemorySourceKind::Conversation,
        source_ref: "session:1".into(),
        task: None,
        expires_with_source_task: false,
        model: None,
        reverify_after_days: None,
        supersedes_id: None,
        confirm_supersede_owner: false,
        allow_similar: true,
        distinct_reason: Some("test fixture".into()),
        route: MemoryRoute::Api,
    }
}

fn in_project(key: &str, description: &str) -> NewMemory {
    NewMemory {
        project: Some(key.into()),
        ..mem(MemoryScope::Project, description)
    }
}

fn user_mem(description: &str) -> NewMemory {
    NewMemory {
        mem_type: MemoryType::Feedback,
        ..mem(MemoryScope::User, description)
    }
}

fn activated(items: &[AttentionItem]) -> Vec<&AttentionItem> {
    items
        .iter()
        .filter(|i| i.kind == "memory_activated")
        .collect()
}

#[tokio::test]
async fn activation_notice_covers_write_accept_import_both_routes_for_14_days_and_cannot_be_dismissed()
 {
    let w = world().await;

    // 1. Direct human write via api route.
    let direct_api = w
        .svc
        .write_memory(&w.alice, in_project("NW", "Direct owner rule via API"))
        .await
        .unwrap();
    assert_eq!(direct_api.status, "active");

    // 2. Proposed by lead (owner authority), accepted by human via autobahn-admin route.
    w.clock.advance(SECOND);
    let proposed = w
        .svc
        .write_memory(
            &w.lead,
            NewMemory {
                authority: Some(MemoryAuthority::Owner),
                ..in_project("NW", "Proposed owner rule accepted via admin")
            },
        )
        .await
        .unwrap();
    assert_eq!(proposed.status, "proposed");
    w.svc
        .review_memory(
            &w.alice,
            MemoryReview {
                updated_at: Some(ts::fmt(proposed.updated_at)),
                route: MemoryRoute::Admin,
                allow_similar: true,
                distinct_reason: Some("test fixture".into()),
                ..MemoryReview::new(&proposed.id, MemoryReviewAction::Accept)
            },
        )
        .await
        .unwrap();

    // 3. Import batch of 3 owner memories via direct human write (api) -> grouped into ONE item.
    w.clock.advance(SECOND);
    let mut batch_ids = Vec::new();
    for file in ["a.md", "b.md", "c.md"] {
        let m = w
            .svc
            .write_memory(
                &w.alice,
                NewMemory {
                    source_kind: MemorySourceKind::Import,
                    source_ref: format!("import:batch-42:{file}"),
                    ..in_project("NW", &format!("Imported rule {file}"))
                },
            )
            .await
            .unwrap();
        batch_ids.push(m.id);
    }

    // 4. Agent-authority project memory is NOT an owner or user memory -> no activation notice.
    let agent_obs = w
        .svc
        .write_memory(&w.lead, in_project("NW", "Agent observation"))
        .await
        .unwrap();
    assert_eq!(agent_obs.status, "active");

    let items = w.svc.attention(&w.alice, None).await.unwrap();
    let notices = activated(&items);
    assert_eq!(notices.len(), 3, "{notices:?}");

    let n_direct = notices
        .iter()
        .find(|i| i.memories == [direct_api.id.clone()])
        .unwrap();
    assert_eq!(n_direct.title, "Direct owner rule via API");
    assert_eq!(n_direct.project, "NW");
    assert!(n_direct.task.is_empty());
    assert!(n_direct.why.contains("via api"), "{}", n_direct.why);
    assert!(n_direct.why.contains("alice"), "{}", n_direct.why);

    let n_admin = notices
        .iter()
        .find(|i| i.memories == [proposed.id.clone()])
        .unwrap();
    assert_eq!(n_admin.title, "Proposed owner rule accepted via admin");
    assert!(
        n_admin.why.contains("via autobahn-admin"),
        "{}",
        n_admin.why
    );

    let n_batch = notices
        .iter()
        .find(|i| i.title.contains("batch-42"))
        .unwrap();
    assert_eq!(n_batch.memories, batch_ids);
    assert!(n_batch.title.contains("3 memories"), "{}", n_batch.title);
    assert!(n_batch.why.contains("batch-42"), "{}", n_batch.why);

    // Agent observation never appears in memory_activated.
    assert!(
        !notices.iter().any(|i| i.memories.contains(&agent_obs.id)),
        "{notices:?}"
    );

    // No tool or command dismisses the notice early: verify, flag_stale, and
    // retract leave all activation notices intact for the full 14 days.
    w.svc
        .review_memory(
            &w.alice,
            MemoryReview::new(&direct_api.id, MemoryReviewAction::Verify),
        )
        .await
        .unwrap();
    w.svc
        .review_memory(
            &w.alice,
            MemoryReview {
                reason: Some("checking".into()),
                ..MemoryReview::new(&direct_api.id, MemoryReviewAction::FlagStale)
            },
        )
        .await
        .unwrap();
    w.svc
        .review_memory(
            &w.alice,
            MemoryReview {
                reason: Some("retracted right away".into()),
                ..MemoryReview::new(&proposed.id, MemoryReviewAction::Retract)
            },
        )
        .await
        .unwrap();

    // Still present 1 second before 14 days expire.
    w.clock.advance(14 * DAY - 3 * SECOND);
    let before = w.svc.attention(&w.alice, None).await.unwrap();
    assert_eq!(activated(&before).len(), 3, "{before:?}");

    // Past 14 days, all three notices expire.
    w.clock.advance(10 * SECOND);
    let after = w.svc.attention(&w.alice, None).await.unwrap();
    assert!(activated(&after).is_empty(), "{after:?}");
}

#[tokio::test]
async fn user_scoped_activation_in_attention_is_visible_only_to_that_user() {
    let w = world().await;
    let m = w
        .svc
        .write_memory(&w.alice, user_mem("Personal preference secret-desc"))
        .await
        .unwrap();
    assert_eq!(m.status, "active");

    // Alice sees it in all-projects attention with its description.
    let alice_all = w.svc.attention(&w.alice, None).await.unwrap();
    let [notice] = activated(&alice_all)[..] else {
        panic!("expected 1 notice for alice: {alice_all:?}");
    };
    assert_eq!(notice.memories, [m.id]);
    assert_eq!(notice.title, "Personal preference secret-desc");
    assert!(notice.project.is_empty());

    // Project-scoped attention leaves out user-scoped activations.
    let alice_nw = w.svc.attention(&w.alice, Some("NW")).await.unwrap();
    assert!(activated(&alice_nw).is_empty(), "{alice_nw:?}");

    // Another user (Carol) and even an admin (Bob) do NOT see Alice's user-scoped activation.
    let carol_items = w.svc.attention(&w.carol, None).await.unwrap();
    assert!(activated(&carol_items).is_empty(), "{carol_items:?}");
    let bob_items = w.svc.attention(&w.bob_admin, None).await.unwrap();
    assert!(activated(&bob_items).is_empty(), "{bob_items:?}");
}

#[tokio::test]
async fn retract_memories_by_actor_retracts_active_and_proposed_and_preserves_superseded_chains() {
    let w = world().await;

    // Memory written BEFORE --since: must stay untouched.
    let before = w
        .svc
        .write_memory(&w.lead, in_project("NW", "old fact before cutoff"))
        .await
        .unwrap();
    w.clock.advance(10 * SECOND);
    let since_ms = w.clock.now();
    w.clock.advance(SECOND);

    // Active memory by lead after cutoff -> must be retracted.
    let active_after = w
        .svc
        .write_memory(&w.lead, in_project("NW", "bad active fact"))
        .await
        .unwrap();
    // Proposed memory by lead after cutoff -> must be retracted.
    let proposed_after = w
        .svc
        .write_memory(
            &w.lead,
            NewMemory {
                authority: Some(MemoryAuthority::Owner),
                ..in_project("NW", "bad proposed owner rule")
            },
        )
        .await
        .unwrap();
    assert_eq!(proposed_after.status, "proposed");

    // Superseded memory by lead after cutoff (replaced by Alice) -> must be
    // REPORTED without mutating its `superseded_by` chain link!
    let superseded_by_alice_target = w
        .svc
        .write_memory(&w.lead, in_project("NW", "superseded fact by lead"))
        .await
        .unwrap();
    let replacement = w
        .svc
        .write_memory(
            &w.alice,
            NewMemory {
                supersedes_id: Some(superseded_by_alice_target.id.clone()),
                ..in_project("NW", "clean replacement by alice")
            },
        )
        .await
        .unwrap();
    assert_eq!(replacement.status, "active");

    // Another actor's memory after cutoff -> must stay untouched.
    let by_worker = w
        .svc
        .write_memory(&w.worker, in_project("NW", "worker proposal"))
        .await
        .unwrap();

    // Agent cannot call retract_memories_by_actor.
    assert!(
        w.svc
            .retract_memories_by_actor(&w.lead, "alice", Some("claude-code"), since_ms, "oops")
            .await
            .is_err()
    );

    let report = w
        .svc
        .retract_memories_by_actor(
            &w.alice,
            "alice",
            Some("claude-code"),
            since_ms,
            "compromised session",
        )
        .await
        .unwrap();
    assert_eq!(report.target_actor, "alice/claude-code");
    let retracted_ids: Vec<&str> = report.retracted.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(
        retracted_ids,
        [active_after.id.as_str(), proposed_after.id.as_str()]
    );
    assert_eq!(report.superseded.len(), 1);
    assert_eq!(report.superseded[0].id, superseded_by_alice_target.id);
    assert_eq!(report.superseded[0].superseded_by, replacement.id);

    // Verify DB state directly.
    assert_eq!(
        w.svc
            .get_memory(&w.alice, &before.id)
            .await
            .unwrap()
            .memory
            .status,
        "active"
    );
    assert_eq!(
        w.svc
            .get_memory(&w.alice, &active_after.id)
            .await
            .unwrap()
            .memory
            .status,
        "retracted"
    );
    assert_eq!(
        w.svc
            .get_memory(&w.alice, &proposed_after.id)
            .await
            .unwrap()
            .memory
            .status,
        "retracted"
    );
    let sup = w
        .svc
        .get_memory(&w.alice, &superseded_by_alice_target.id)
        .await
        .unwrap();
    assert_eq!(sup.memory.status, "superseded");
    assert_eq!(
        sup.memory.superseded_by.as_deref(),
        Some(replacement.id.as_str())
    );
    assert_eq!(sup.current_id.as_deref(), Some(replacement.id.as_str()));
    // Replacement and other actor's proposal stay intact.
    assert_eq!(
        w.svc
            .get_memory(&w.alice, &replacement.id)
            .await
            .unwrap()
            .memory
            .status,
        "active"
    );
    assert_eq!(
        w.svc
            .get_memory(&w.alice, &by_worker.id)
            .await
            .unwrap()
            .memory
            .status,
        "proposed"
    );
}

#[tokio::test]
async fn memory_impact_reports_attempts_and_second_order_memories_across_all_statuses() {
    let w = world().await;
    w.svc.set_training_opt_in("northwind", true).await.unwrap();

    let bad = w
        .svc
        .write_memory(&w.lead, in_project("NW", "bad staging port"))
        .await
        .unwrap();
    let t1 = w
        .svc
        .create_task(
            &w.alice,
            NewTask {
                project: "NW".into(),
                title: "Task one".into(),
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let t2 = w
        .svc
        .create_task(
            &w.alice,
            NewTask {
                project: "NW".into(),
                title: "Task two".into(),
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // A memory written BEFORE the first affected attempt must NOT appear in second-order memories.
    let pre_attempt = w
        .svc
        .write_memory(
            &w.worker,
            NewMemory {
                source_kind: MemorySourceKind::Task,
                source_ref: t1.reference.clone(),
                ..in_project("NW", "written before attempt")
            },
        )
        .await
        .unwrap();

    w.clock.advance(60 * SECOND);
    w.svc
        .claim_task(&w.worker, &t1.reference, None, None)
        .await
        .unwrap();
    // Attempt 1 received `bad` (`delivered = 1`), took 10s, opted-in -> prompt IS NOT NULL.
    w.clock.advance(10 * SECOND);
    let a1 = w
        .svc
        .record_attempt(
            &w.worker,
            &NewAttempt {
                task: t1.reference.clone(),
                agent: AgentInfo {
                    agent: "pi-worker".into(),
                    model: Some("synth-model".into()),
                    ..Default::default()
                },
                worker: Some("pi-local".into()),
                outcome: AttemptOutcome::Succeeded,
                error: None,
                base_commit: "abc1234".into(),
                code: None,
                handoff_id: None,
                duration_ms: Some(10_000),
                prompt: "prompt text".into(),
                prompt_sources: vec![],
                prompt_template: None,
                prompt_template_version: None,
                trajectory: None,
                trajectory_format: None,
                diff: Some("diff".into()),
                usage: None,
                job_id: None,
                served_models: None,
                agent_session_id: None,
                sibling_refs: None,
                default_branch_commit: None,
                delivered_memories: vec![DeliveredMemory {
                    id: bad.id.clone(),
                    position: 0,
                    bytes: 120,
                    delivered: true,
                }],
                memory_arm: None,
                memory_fetch_status: None,
                idempotency_key: None,
            },
        )
        .await
        .unwrap();
    // Review a1 as rejected.
    let rev: NewReview = serde_json::from_value(serde_json::json!({
        "verdict": Verdict::Reject,
        "findings": ["used wrong port"],
        "agent": { "agent": "claude-code", "model": "synth-reviewer" },
    }))
    .unwrap();
    w.svc
        .review_attempt(&w.lead, &t1.reference, &a1.id, &rev)
        .await
        .unwrap();

    // Control-arm attempt on t2 had `delivered = 0` -> must NOT be counted as affected!
    let (worker2, _) = w
        .svc
        .create_token_with(
            "alice",
            Some("pi-control"),
            "",
            ActorSettings {
                held: false,
                can_accept: false,
                can_claim: true,
            },
        )
        .await
        .unwrap();
    w.svc
        .claim_task(&worker2, &t2.reference, None, None)
        .await
        .unwrap();
    let _control = w
        .svc
        .record_attempt(
            &worker2,
            &NewAttempt {
                task: t2.reference.clone(),
                agent: AgentInfo {
                    agent: "pi-control".into(),
                    model: Some("synth-control".into()),
                    ..Default::default()
                },
                worker: Some("pi-control".into()),
                outcome: AttemptOutcome::Succeeded,
                error: None,
                base_commit: "abc1234".into(),
                code: None,
                handoff_id: None,
                duration_ms: Some(5_000),
                prompt: "prompt".into(),
                prompt_sources: vec![],
                prompt_template: None,
                prompt_template_version: None,
                trajectory: None,
                trajectory_format: None,
                diff: None,
                usage: None,
                job_id: None,
                served_models: None,
                agent_session_id: None,
                sibling_refs: None,
                default_branch_commit: None,
                delivered_memories: vec![DeliveredMemory {
                    id: bad.id.clone(),
                    position: 0,
                    bytes: 120,
                    delivered: false,
                }],
                memory_arm: None,
                memory_fetch_status: None,
                idempotency_key: None,
            },
        )
        .await
        .unwrap();

    // Second-order memories after a1 started:
    // (a) written by another actor citing affected task t1,
    // (b) written by affected attempt's actor (`w.worker`) without citing t1.
    w.clock.advance(SECOND);
    let second_by_task = w
        .svc
        .write_memory(
            &w.lead,
            NewMemory {
                source_kind: MemorySourceKind::Task,
                source_ref: t1.reference.clone(),
                ..in_project("NW", "downstream from affected task")
            },
        )
        .await
        .unwrap();
    let second_by_actor = w
        .svc
        .write_memory(
            &w.worker,
            in_project("NW", "downstream from affected actor"),
        )
        .await
        .unwrap();
    // Unrelated memory by Alice on t2 -> must NOT appear.
    let unrelated = w
        .svc
        .write_memory(
            &w.alice,
            NewMemory {
                source_kind: MemorySourceKind::Task,
                source_ref: t2.reference.clone(),
                ..in_project("NW", "unrelated alice memory")
            },
        )
        .await
        .unwrap();

    // Check impact while `bad` is ACTIVE.
    let active_impact = w.svc.memory_impact(&bad.id).await.unwrap();
    assert_eq!(active_impact.status, "active");
    assert_eq!(active_impact.attempts.len(), 1);
    assert_eq!(active_impact.attempts[0].attempt_id, a1.id);
    assert_eq!(active_impact.attempts[0].task_ref, t1.reference);
    assert_eq!(
        active_impact.attempts[0].worker.as_deref(),
        Some("pi-local")
    );
    assert_eq!(
        active_impact.attempts[0].model.as_deref(),
        Some("synth-model")
    );
    assert_eq!(active_impact.attempts[0].verdict.as_deref(), Some("reject"));
    assert!(active_impact.attempts[0].training_eligible);
    let sec_ids: Vec<&str> = active_impact
        .second_order_memories
        .iter()
        .map(|m| m.id.as_str())
        .collect();
    assert_eq!(
        sec_ids,
        [second_by_task.id.as_str(), second_by_actor.id.as_str()]
    );
    assert!(!sec_ids.contains(&pre_attempt.id.as_str()));
    assert!(!sec_ids.contains(&unrelated.id.as_str()));

    // Supersede `bad` -> impact still works on SUPERSEDED status!
    let newer = w
        .svc
        .write_memory(
            &w.lead,
            NewMemory {
                supersedes_id: Some(bad.id.clone()),
                ..in_project("NW", "corrected port")
            },
        )
        .await
        .unwrap();
    let sup_impact = w.svc.memory_impact(&bad.id).await.unwrap();
    assert_eq!(sup_impact.status, "superseded");
    assert_eq!(sup_impact.superseded_by.as_deref(), Some(newer.id.as_str()));
    assert_eq!(sup_impact.attempts.len(), 1);

    // Retract `newer` -> impact still works on RETRACTED status!
    w.svc
        .review_memory(
            &w.lead,
            MemoryReview {
                reason: Some("also wrong".into()),
                ..MemoryReview::new(&newer.id, MemoryReviewAction::Retract)
            },
        )
        .await
        .unwrap();
    let ret_impact = w.svc.memory_impact(&newer.id).await.unwrap();
    assert_eq!(ret_impact.status, "retracted");
    assert_eq!(ret_impact.retracted_reason.as_deref(), Some("also wrong"));
}

fn run_bin(db: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_autobahn-server"))
        .arg("--db")
        .arg(db)
        .args(args)
        .output()
        .unwrap()
}

fn ok_stdout(o: &Output) -> String {
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout.clone()).unwrap()
}

#[tokio::test]
async fn autobahn_admin_memory_commands_through_the_binary() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("autobahn.db");
    let url = format!("sqlite://{}", db.display());
    let (prop_id, active_id, since_str) = {
        let svc = Service::open(&url).await.unwrap();
        let alice = svc.create_user("alice", "Alice", true).await.unwrap();
        let (lead, _) = svc
            .create_token("alice", Some("claude-code"), "")
            .await
            .unwrap();
        svc.create_customer(None, "northwind", "Northwind")
            .await
            .unwrap();
        svc.create_project(&alice, "northwind", "NW", "NW", "", None)
            .await
            .unwrap();
        let prop = svc
            .write_memory(
                &lead,
                NewMemory {
                    authority: Some(MemoryAuthority::Owner),
                    ..in_project("NW", "Owner rule proposed by lead")
                },
            )
            .await
            .unwrap();
        let active = svc
            .write_memory(&lead, in_project("NW", "Agent fact by lead"))
            .await
            .unwrap();
        let since_str = ts::fmt(active.updated_at - 60_000);
        svc.pool().close().await;
        (prop.id, active.id, since_str)
    };

    // 1. memory-approve through the binary records route = autobahn-admin.
    let out = ok_stdout(&run_bin(
        &db,
        &["memory-approve", &prop_id, "--user", "alice"],
    ));
    assert!(out.contains(&format!("approved {prop_id}")), "{out}");
    {
        let svc = Service::open(&url).await.unwrap();
        let alice = svc.human_actor("alice").await.unwrap();
        let detail = svc.get_memory(&alice, &prop_id).await.unwrap();
        assert_eq!(detail.memory.status, "active");
        let act = detail
            .events
            .iter()
            .find(|e| e.kind == "memory_activated")
            .unwrap();
        assert_eq!(act.data["route"], "autobahn-admin");
        svc.pool().close().await;
    }

    // 2. memory-impact through the binary (text and --json).
    let out = ok_stdout(&run_bin(&db, &["memory-impact", &prop_id]));
    assert!(
        out.contains(&prop_id) && out.contains("attempts (0):"),
        "{out}"
    );
    let json_out = ok_stdout(&run_bin(&db, &["memory-impact", &prop_id, "--json"]));
    let parsed: serde_json::Value = serde_json::from_str(&json_out).unwrap();
    assert_eq!(parsed["id"], prop_id);
    assert_eq!(parsed["status"], "active");

    // 3. memory-retract through the binary.
    let out = ok_stdout(&run_bin(
        &db,
        &[
            "memory-retract",
            &prop_id,
            "--reason",
            "no longer applies",
            "--user",
            "alice",
        ],
    ));
    assert!(out.contains(&format!("retracted {prop_id}")), "{out}");

    // 4. memory-retract-actor through the binary.
    let out = ok_stdout(&run_bin(
        &db,
        &[
            "memory-retract-actor",
            "alice",
            "--agent",
            "claude-code",
            "--since",
            &since_str,
            "--reason",
            "bulk cleanup",
            "--user",
            "alice",
        ],
    ));
    assert!(out.contains(&active_id), "{out}");
    assert!(out.contains("1 retracted, 0 superseded"), "{out}");
}
