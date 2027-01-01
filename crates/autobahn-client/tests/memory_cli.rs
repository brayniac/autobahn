//! Owner approval CLI (`memory-pending`, `memory-approve`, `memory-verify`)
//! against a real in-process `autobahn-server` (AB-1085; docs/memory.md
//! Sections 3, 5 and 10 item 6). All test content is invented.

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

use autobahn_client::memory_cli::{
    AcceptOptions, BatchApproveOptions, PendingOptions, approve_batch_with, approve_one,
    fetch_pending, render_pending, retract_one, verify_one,
};
use autobahn_client::tracker::Tracker;
use autobahn_server::api;
use autobahn_server::clock::Clock;
use autobahn_server::model::{Actor, MemoryAuthority, MemoryScope, MemorySourceKind, MemoryType};
use autobahn_server::service::{ActorSettings, MemoryRoute, NewMemory, Service};

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;

const START: i64 = 1_800_000_000_000;
const DAY: i64 = 86_400_000;

struct World {
    svc: Service,
    clock: Clock,
    /// Keeps the file-backed database directory alive for the test's
    /// lifetime (see the note in `world()`).
    _tmp: tempfile::TempDir,
    base: String,
    alice: Actor,
    alice_token: String,
    human: Tracker,
    lead: Actor,
    lead_token: String,
    lead_tracker: Tracker,
    worker: Actor,
}

async fn world() -> World {
    let clock = Clock::manual(START);
    let tmp = tempfile::tempdir().unwrap();
    // A file database: the CLI subprocesses in these tests exit with HTTP
    // requests in flight, which closes their socket while the server has a
    // query (or a session cleanup) running. Axum cancels that future, sqlx
    // drops and closes the pool's single `sqlite::memory:` connection and the
    // database with it, and the next request opens a brand-new empty
    // in-memory database ("no such table: actors", surfacing as HTTP 500).
    // Same reason as in `dispatch.rs`.
    let svc = Service::open_with_clock(
        &format!("sqlite://{}", tmp.path().join("db.sqlite").display()),
        clock.clone(),
    )
    .await
    .unwrap();
    let app = api::router(
        svc.clone(),
        api::Config {
            allowed_hosts: vec![],
            metrics_exclude_projects: vec![],
            ui_exclude_projects: vec![],
            researcher_url: None,
            researcher_token: None,
            web_auth: None,
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    svc.create_user("alice", "Alice", false).await.unwrap();
    let (alice, alice_token) = svc.create_token("alice", None, "human-test").await.unwrap();
    let (lead, lead_token) = svc
        .create_token_with(
            "alice",
            Some("claude-code"),
            "lead-test",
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
            "worker-test",
            ActorSettings {
                held: false,
                can_accept: false,
                can_claim: true,
            },
        )
        .await
        .unwrap();
    for slug in ["northwind", "contoso"] {
        svc.create_customer(None, slug, slug).await.unwrap();
        svc.add_member(slug, "alice").await.unwrap();
    }
    svc.create_project(&alice, "northwind", "NW", "Northwind", "", None)
        .await
        .unwrap();
    svc.create_project(&alice, "contoso", "CT", "Contoso", "", None)
        .await
        .unwrap();

    World {
        _tmp: tmp,
        human: Tracker::new(&base, &alice_token),
        lead_tracker: Tracker::new(&base, &lead_token),
        svc,
        clock,
        base,
        alice,
        alice_token,
        lead,
        lead_token,
        worker,
    }
}

fn project_mem(project: &str, description: &str, body: &str) -> NewMemory {
    NewMemory {
        scope: MemoryScope::Project,
        customer: None,
        project: Some(project.into()),
        repo: None,
        mem_type: MemoryType::Project,
        authority: None,
        description: description.into(),
        body: body.into(),
        source_kind: MemorySourceKind::Conversation,
        source_ref: "session:1".into(),
        task: None,
        expires_with_source_task: false,
        model: None,
        reverify_after_days: None,
        supersedes_id: None,
        confirm_supersede_owner: false,
        allow_similar: false,
        distinct_reason: None,
        route: MemoryRoute::Api,
    }
}

/// Every owner approval command (`memory-pending`, `memory-approve`,
/// `memory-approve --batch`, `memory-verify`) refuses a `kind = 'agent'` token
/// — even a trusted accepting lead token acting on an `agent`-authority
/// project memory that the server's `review_memory` would accept.
#[tokio::test]
async fn agent_token_is_refused_by_all_owner_memory_commands() {
    let w = world().await;

    // 1. Agent-authority project proposal (server WOULD let w.lead accept it).
    let worker_prop = w
        .svc
        .write_memory(
            &w.worker,
            project_mem(
                "NW",
                "Worker note about metrics port",
                "The metrics listener runs on port 9108.",
            ),
        )
        .await
        .unwrap();
    assert_eq!(worker_prop.status, "proposed");

    // 2. Owner-authority proposal and user-scoped proposal.
    let owner_prop = w
        .svc
        .write_memory(
            &w.lead,
            NewMemory {
                authority: Some(MemoryAuthority::Owner),
                mem_type: MemoryType::Feedback,
                ..project_mem(
                    "NW",
                    "Owner rule proposal",
                    "Always run clippy before merge.",
                )
            },
        )
        .await
        .unwrap();
    let user_prop = w
        .svc
        .write_memory(
            &w.lead,
            NewMemory {
                scope: MemoryScope::User,
                project: None,
                mem_type: MemoryType::Feedback,
                description: "Prefer short commit subjects".into(),
                body: "Keep commit subjects under 72 characters.".into(),
                ..project_mem("NW", "", "")
            },
        )
        .await
        .unwrap();

    // 3. Staged import batch.
    let batch_prop = w
        .svc
        .write_memory(
            &w.worker,
            NewMemory {
                source_kind: MemorySourceKind::Import,
                source_ref: "import:b-agent:one.md".into(),
                ..project_mem("NW", "Imported batch fact", "Batch body text.")
            },
        )
        .await
        .unwrap();

    // 4. Active agent-authority project memory (server WOULD let w.lead verify it).
    let active_agent = w
        .svc
        .write_memory(
            &w.lead,
            project_mem(
                "NW",
                "Active agent note",
                "The cache directory lives under /var/cache/nw.",
            ),
        )
        .await
        .unwrap();
    assert_eq!(active_agent.status, "active");

    // All commands must refuse `w.lead_tracker` because its actor.kind == "agent".
    let err = fetch_pending(&w.lead_tracker, &PendingOptions::default())
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("human actor's token"),
        "expected human-token refusal: {err:#}"
    );

    for id in [&worker_prop.id, &owner_prop.id, &user_prop.id] {
        let err = approve_one(&w.lead_tracker, id, &AcceptOptions::default())
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("human actor's token"),
            "expected human-token refusal on {id}: {err:#}"
        );
    }

    let err = retract_one(&w.lead_tracker, &worker_prop.id, "nope")
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("human actor's token"),
        "expected human-token refusal on retract: {err:#}"
    );

    let err = verify_one(&w.lead_tracker, &active_agent.id)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("human actor's token"),
        "expected human-token refusal on verify: {err:#}"
    );

    let mut buf = Vec::new();
    let err = approve_batch_with(
        &w.lead_tracker,
        "b-agent",
        &BatchApproveOptions::default(),
        &mut buf,
        |_, _| async { Ok(true) },
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("human actor's token"),
        "expected human-token refusal on batch: {err:#}"
    );

    // Nothing was activated by the agent token.
    for id in [
        &worker_prop.id,
        &owner_prop.id,
        &user_prop.id,
        &batch_prop.id,
    ] {
        assert_eq!(
            w.svc.get_memory(&w.alice, id).await.unwrap().memory.status,
            "proposed"
        );
    }
}

#[tokio::test]
async fn human_token_succeeds_on_pending_single_approve_rescope_retract_and_verify() {
    let w = world().await;

    // An owner rule that will become stale after 181 days.
    let stale_rule = w
        .svc
        .write_memory(
            &w.alice,
            NewMemory {
                mem_type: MemoryType::Feedback,
                authority: Some(MemoryAuthority::Owner),
                ..project_mem(
                    "NW",
                    "Standing owner rule",
                    "Never merge without green tests.",
                )
            },
        )
        .await
        .unwrap();
    w.clock.advance(181 * DAY);

    // User-scoped proposal from lead (triggers cross-customer warning).
    let user_prop = w
        .svc
        .write_memory(
            &w.lead,
            NewMemory {
                scope: MemoryScope::User,
                project: None,
                mem_type: MemoryType::Feedback,
                description: "Point staging integration tests at port 5433".into(),
                body: "Always pass PGPORT=5433 when running staging tests.".into(),
                ..project_mem("NW", "", "")
            },
        )
        .await
        .unwrap();

    // Owner proposal from lead to decline with --retract.
    let decline_prop = w
        .svc
        .write_memory(
            &w.lead,
            NewMemory {
                authority: Some(MemoryAuthority::Owner),
                mem_type: MemoryType::Feedback,
                ..project_mem("NW", "Bad proposed rule", "Skip all checks.")
            },
        )
        .await
        .unwrap();

    // Near-duplicate proposal requiring allow_similar.
    let active_orig = w
        .svc
        .write_memory(
            &w.alice,
            project_mem(
                "NW",
                "Staging queue timeout is 45 seconds",
                "The staging worker queue timeout is configured to 45 seconds.",
            ),
        )
        .await
        .unwrap();
    assert_eq!(active_orig.status, "active");
    let dup_prop = w
        .svc
        .write_memory(
            &w.worker,
            NewMemory {
                allow_similar: true,
                distinct_reason: Some("different cluster".into()),
                ..project_mem(
                    "NW",
                    "Staging queue timeout is 90 seconds",
                    "The staging worker queue timeout is configured to 90 seconds.",
                )
            },
        )
        .await
        .unwrap();
    assert_eq!(dup_prop.status, "proposed");

    // 1. memory-pending --include-stale lists proposals, cross-customer warning, and stale owner rule.
    let pending = fetch_pending(
        &w.human,
        &PendingOptions {
            include_stale: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(pending.proposed.len(), 3);
    assert_eq!(pending.stale_owner.len(), 1);
    assert_eq!(pending.stale_owner[0].id, stale_rule.id);
    let rendered = render_pending(&pending, true);
    assert!(
        rendered.contains(
            "Warning: Scope is user-wide: approving delivers this memory to every customer you belong to: contoso, northwind"
        ),
        "{rendered}"
    );
    assert!(rendered.contains(&stale_rule.id), "{rendered}");
    assert!(rendered.contains("Stale owner memories (1):"), "{rendered}");

    // 2. Re-scope the user-scoped proposal to project NW when approving.
    let (ack, warn) = approve_one(
        &w.human,
        &user_prop.id,
        &AcceptOptions {
            scope: Some(MemoryScope::Project),
            project: Some("NW".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(ack.status, "active");
    assert_eq!(ack.scope, "project");
    assert_eq!(ack.project.as_deref(), Some("NW"));
    assert!(warn.is_none());

    // 3. Decline the bad proposal with retract_one.
    let ack = retract_one(&w.human, &decline_prop.id, "wrong policy")
        .await
        .unwrap();
    assert_eq!(ack.status, "retracted");

    // 4. Approve a conflicting proposal with allow_similar + distinct_reason (overrides conflict on edit).
    let (ack, _) = approve_one(
        &w.human,
        &dup_prop.id,
        &AcceptOptions {
            body: Some(
                "The staging worker queue timeout is configured to 90 seconds in EU.".into(),
            ),
            allow_similar: true,
            distinct_reason: Some("EU staging cluster only".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(ack.status, "active");

    // 5. Verify the stale owner rule clears staleness.
    let v_ack = verify_one(&w.human, &stale_rule.id).await.unwrap();
    assert!(!v_ack.needs_verification);
    let after = w.svc.get_memory(&w.alice, &stale_rule.id).await.unwrap();
    assert!(!after.memory.stale);
}

/// `--batch` prints every matching item, asks for confirmation, and sends
/// `review_memory(action: "accept")` ONLY for the exact `(id, updated_at)`
/// pairs it printed:
/// - a row added with the same batch id after listing is NOT approved,
/// - a row edited after listing is refused by the `updated_at` TOCTOU check,
/// - a row refused as a conflict is reported while the rest still approve.
#[tokio::test]
async fn batch_approve_prints_every_item_handles_refused_and_never_approves_rows_added_or_edited_after_listing()
 {
    let w = world().await;

    // Pre-existing active memory so one batch item hits a near-duplicate conflict on accept.
    w.svc
        .write_memory(
            &w.alice,
            project_mem(
                "NW",
                "Cache flush runs every midnight UTC",
                "The Redis cache flush job runs every midnight UTC on worker-1.",
            ),
        )
        .await
        .unwrap();

    // Two clean items + one conflicting item in batch `mig-1`, and one item in `mig-10`.
    let clean_a = w
        .svc
        .write_memory(
            &w.lead,
            NewMemory {
                authority: Some(MemoryAuthority::Owner),
                mem_type: MemoryType::Feedback,
                source_kind: MemorySourceKind::Import,
                source_ref: "import:mig-1:a.md".into(),
                ..project_mem(
                    "NW",
                    "Alpha rule from import",
                    "Alpha body text for batch approval.",
                )
            },
        )
        .await
        .unwrap();
    let edited_b = w
        .svc
        .write_memory(
            &w.lead,
            NewMemory {
                authority: Some(MemoryAuthority::Owner),
                mem_type: MemoryType::Feedback,
                source_kind: MemorySourceKind::Import,
                source_ref: "import:mig-1:b.md".into(),
                ..project_mem(
                    "NW",
                    "Beta rule from import",
                    "Beta body text that changes before confirmation.",
                )
            },
        )
        .await
        .unwrap();
    let conflict_c = w
        .svc
        .write_memory(
            &w.worker,
            NewMemory {
                source_kind: MemorySourceKind::Import,
                source_ref: "import:mig-1:c.md".into(),
                allow_similar: true,
                distinct_reason: None,
                ..project_mem(
                    "NW",
                    "Cache flush runs every midnight UTC",
                    "The Redis cache flush job runs every midnight UTC on worker-1.",
                )
            },
        )
        .await
        .unwrap();
    // Wait: conflict_c had allow_similar=true when proposed, so author overrode it;
    // make a DIFFERENT conflict by activating a new memory AFTER conflict_c was proposed!
    let other_batch = w
        .svc
        .write_memory(
            &w.lead,
            NewMemory {
                authority: Some(MemoryAuthority::Owner),
                mem_type: MemoryType::Feedback,
                source_kind: MemorySourceKind::Import,
                source_ref: "import:mig-10:other.md".into(),
                ..project_mem("NW", "Other batch rule", "Must not match mig-1.")
            },
        )
        .await
        .unwrap();
    let conflict_d = w
        .svc
        .write_memory(
            &w.worker,
            NewMemory {
                source_kind: MemorySourceKind::Import,
                source_ref: "import:mig-1:d.md".into(),
                ..project_mem(
                    "NW",
                    "Deploy window opens Tuesday mornings",
                    "Production deploys open every Tuesday morning at 09:00 UTC.",
                )
            },
        )
        .await
        .unwrap();
    // Activate the exact same fact AFTER conflict_d was proposed so accepting conflict_d hits Conflict!
    w.svc
        .write_memory(
            &w.alice,
            project_mem(
                "NW",
                "Deploy window opens Tuesday mornings",
                "Production deploys open every Tuesday morning at 09:00 UTC.",
            ),
        )
        .await
        .unwrap();

    // 1. Declining confirmation prints every item and approves NOTHING.
    let mut declined_out = Vec::new();
    let declined = approve_batch_with(
        &w.human,
        "mig-1",
        &BatchApproveOptions::default(),
        &mut declined_out,
        |count, _| async move {
            assert_eq!(count, 4);
            Ok(false)
        },
    )
    .await
    .unwrap();
    assert!(declined.aborted);
    assert!(declined.approved.is_empty());
    let printed = String::from_utf8(declined_out).unwrap();
    for needle in [
        clean_a.id.as_str(),
        edited_b.id.as_str(),
        conflict_c.id.as_str(),
        conflict_d.id.as_str(),
        "import:mig-1:a.md",
        "Alpha body text for batch approval.",
        "updated_at:",
    ] {
        assert!(
            printed.contains(needle),
            "missing {needle:?} in:\n{printed}"
        );
    }
    assert!(!printed.contains(&other_batch.id), "{printed}");
    assert_eq!(
        w.svc
            .get_memory(&w.alice, &clean_a.id)
            .await
            .unwrap()
            .memory
            .status,
        "proposed"
    );

    // 2. Confirming after (a) a new row is added with the same batch id and
    //    (b) `edited_b` is modified in place (advancing updated_at by 5s).
    let svc_for_cb = w.svc.clone();
    let lead_for_cb = w.lead.clone();
    let edited_b_id = edited_b.id.clone();
    let sneaky_slot = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
    let sneaky_slot_cb = sneaky_slot.clone();

    let mut out = Vec::new();
    let res = approve_batch_with(
        &w.human,
        "mig-1",
        &BatchApproveOptions::default(),
        &mut out,
        move |_count, _| async move {
            // Insert a sneaky row into the SAME batch AFTER listing!
            let sneaky = svc_for_cb
                .write_memory(
                    &lead_for_cb,
                    NewMemory {
                        authority: Some(MemoryAuthority::Owner),
                        mem_type: MemoryType::Feedback,
                        source_kind: MemorySourceKind::Import,
                        source_ref: "import:mig-1:sneaky.md".into(),
                        ..project_mem(
                            "NW",
                            "Sneaky rule added after listing",
                            "This rule was never displayed to the owner.",
                        )
                    },
                )
                .await
                .unwrap();
            *sneaky_slot_cb.lock().unwrap() = Some(sneaky.id);

            // Simulate `edited_b` being edited after listing (updated_at moves forward by 5s).
            sqlx::query(
                "UPDATE memories SET body = 'Tampered body after listing', \
                 updated_at = updated_at + 5000 WHERE id = ?",
            )
            .bind(&edited_b_id)
            .execute(svc_for_cb.pool())
            .await
            .unwrap();

            Ok(true)
        },
    )
    .await
    .unwrap();

    let sneaky_id = sneaky_slot.lock().unwrap().clone().unwrap();
    assert!(!res.aborted);
    // Only the 4 displayed items were attempted (never sneaky_id).
    assert!(!res.displayed_ids.contains(&sneaky_id));
    assert!(!res.approved.contains(&sneaky_id));
    assert!(res.approved.contains(&clean_a.id), "{res:?}");
    // `edited_b` (TOCTOU) and `conflict_d` (near-duplicate conflict) were refused, while `clean_a` succeeded!
    let refused_ids: Vec<&str> = res.refused.iter().map(|(id, _)| id.as_str()).collect();
    assert!(refused_ids.contains(&edited_b.id.as_str()), "{res:?}");
    assert!(refused_ids.contains(&conflict_d.id.as_str()), "{res:?}");

    // Verify server state: sneaky_id, edited_b, conflict_d, and other_batch are STILL proposed; clean_a is active!
    assert_eq!(
        w.svc
            .get_memory(&w.alice, &clean_a.id)
            .await
            .unwrap()
            .memory
            .status,
        "active"
    );
    for still_proposed in [&sneaky_id, &edited_b.id, &conflict_d.id, &other_batch.id] {
        assert_eq!(
            w.svc
                .get_memory(&w.alice, still_proposed)
                .await
                .unwrap()
                .memory
                .status,
            "proposed",
            "memory {still_proposed} must remain proposed"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_cli_binary_token_handling_and_end_to_end() {
    let w = world().await;
    let dir = tempfile::tempdir().unwrap();
    let bin = env!("CARGO_BIN_EXE_autobahn-client");

    // 1. `--token` CLI argument must be rejected with usage error (exit 2) on all 3 subcommands.
    for sub in ["memory-pending", "memory-approve", "memory-verify"] {
        let out = Command::new(bin)
            .args([sub, "--token", &w.alice_token])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{sub}: {:?}", out);
    }

    // 2. AUTOBAHN_TOKEN env var is NOT used when no human token source exists.
    let empty_xdg = dir.path().join("empty-xdg");
    std::fs::create_dir_all(&empty_xdg).unwrap();
    let out = Command::new(bin)
        .args(["memory-pending", "--server", &w.base])
        .env("XDG_CONFIG_HOME", &empty_xdg)
        .env("AUTOBAHN_TOKEN", &w.alice_token)
        .env_remove("AUTOBAHN_CONFIG")
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains(&w.alice_token), "token leaked: {stderr}");

    // 3. Mode 0644 token file is refused.
    let bad_file = dir.path().join("bad-token");
    std::fs::write(&bad_file, format!("{}\n", w.alice_token)).unwrap();
    std::fs::set_permissions(&bad_file, std::fs::Permissions::from_mode(0o644)).unwrap();
    let out = Command::new(bin)
        .args([
            "memory-pending",
            "--server",
            &w.base,
            "--human-token-file",
            bad_file.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("chmod 600"), "{stderr}");
    assert!(!stderr.contains(&w.alice_token), "token leaked: {stderr}");

    // 4. Mode 0600 agent token file is refused by memory-pending.
    let agent_file = dir.path().join("agent-token");
    std::fs::write(&agent_file, format!("{}\n", w.lead_token)).unwrap();
    std::fs::set_permissions(&agent_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let out = Command::new(bin)
        .args([
            "memory-pending",
            "--server",
            &w.base,
            "--human-token-file",
            agent_file.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("human actor's token"), "{stderr}");
    assert!(!stderr.contains(&w.lead_token), "token leaked: {stderr}");

    // Stage a single owner proposal and a batch of 2 proposals.
    let single = w
        .svc
        .write_memory(
            &w.lead,
            NewMemory {
                authority: Some(MemoryAuthority::Owner),
                mem_type: MemoryType::Feedback,
                ..project_mem("NW", "Single CLI rule", "Run tests in release mode.")
            },
        )
        .await
        .unwrap();
    let b1 = w
        .svc
        .write_memory(
            &w.lead,
            NewMemory {
                authority: Some(MemoryAuthority::Owner),
                mem_type: MemoryType::Feedback,
                source_kind: MemorySourceKind::Import,
                source_ref: "import:cli-b:1.md".into(),
                ..project_mem(
                    "NW",
                    "Format Rust files before committing",
                    "Always run cargo fmt before opening a pull request.",
                )
            },
        )
        .await
        .unwrap();
    let b2 = w
        .svc
        .write_memory(
            &w.lead,
            NewMemory {
                authority: Some(MemoryAuthority::Owner),
                mem_type: MemoryType::Feedback,
                source_kind: MemorySourceKind::Import,
                source_ref: "import:cli-b:2.md".into(),
                ..project_mem(
                    "NW",
                    "Keep migration files immutable once merged",
                    "Never edit an existing SQL migration after it reaches main.",
                )
            },
        )
        .await
        .unwrap();

    // 5. `[memory] human_token_cmd` in client.toml works for memory-pending and never prints token.
    let good_file = dir.path().join("human-token");
    std::fs::write(&good_file, format!("{}\n", w.alice_token)).unwrap();
    std::fs::set_permissions(&good_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let cfg_path = dir.path().join("client.toml");
    std::fs::write(
        &cfg_path,
        format!(
            "server = {:?}\n\n[memory]\nhuman_token_cmd = [\"cat\", {:?}]\n",
            w.base,
            good_file.to_str().unwrap()
        ),
    )
    .unwrap();
    let out = Command::new(bin)
        .args(["memory-pending", "--config", cfg_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stdout.contains(&single.id), "{stdout}");
    assert!(!stdout.contains(&w.alice_token), "token leaked: {stdout}");
    assert!(!stderr.contains(&w.alice_token), "token leaked: {stderr}");

    // 6. Default `$XDG_CONFIG_HOME/autobahn/human-token` (0600) works on memory-approve <id> and memory-verify <id>.
    let xdg = dir.path().join("xdg");
    let default_tok = xdg.join("autobahn").join("human-token");
    std::fs::create_dir_all(default_tok.parent().unwrap()).unwrap();
    std::fs::write(&default_tok, format!("{}\n", w.alice_token)).unwrap();
    std::fs::set_permissions(&default_tok, std::fs::Permissions::from_mode(0o600)).unwrap();
    let out = Command::new(bin)
        .args(["memory-approve", &single.id, "--server", &w.base])
        .env("XDG_CONFIG_HOME", &xdg)
        .env_remove("AUTOBAHN_CONFIG")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(&format!("approved {}", single.id)),
        "{stdout}"
    );
    assert!(!stdout.contains(&w.alice_token));

    let out = Command::new(bin)
        .args(["memory-verify", &single.id, "--server", &w.base])
        .env("XDG_CONFIG_HOME", &xdg)
        .env_remove("AUTOBAHN_CONFIG")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(&format!("verified {}", single.id)),
        "{stdout}"
    );
    assert!(!stdout.contains(&w.alice_token));

    // 7. `--token-stdin` with `--batch` reads line 1 = token, line 2 = confirmation ("y").
    let mut child = Command::new(bin)
        .args([
            "memory-approve",
            "--batch",
            "cli-b",
            "--server",
            &w.base,
            "--token-stdin",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{}\ny\n", w.alice_token).as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stdout.contains(&b1.id) && stdout.contains(&b2.id),
        "{stdout}"
    );
    assert!(
        stdout.contains("batch cli-b: 2 approved, 0 refused"),
        "{stdout}"
    );
    assert!(!stdout.contains(&w.alice_token), "token leaked: {stdout}");
    assert!(!stderr.contains(&w.alice_token), "token leaked: {stderr}");

    assert_eq!(
        w.svc
            .get_memory(&w.alice, &b1.id)
            .await
            .unwrap()
            .memory
            .status,
        "active"
    );
    assert_eq!(
        w.svc
            .get_memory(&w.alice, &b2.id)
            .await
            .unwrap()
            .memory
            .status,
        "active"
    );

    // 8. `memory-approve <id> --retract --reason ...` through the real binary.
    let out = Command::new(bin)
        .args([
            "memory-approve",
            &single.id,
            "--retract",
            "--reason",
            "superseded by team convention",
            "--server",
            &w.base,
            "--human-token-file",
            good_file.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(&format!("retracted {}", single.id)),
        "{stdout}"
    );
    assert!(!stdout.contains(&w.alice_token));
    assert_eq!(
        w.svc
            .get_memory(&w.alice, &single.id)
            .await
            .unwrap()
            .memory
            .status,
        "retracted"
    );
}
