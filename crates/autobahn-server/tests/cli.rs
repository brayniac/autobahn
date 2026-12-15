//! The token commands through the real binary, against a database file.

use std::process::{Command, Output};

fn run(db: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_autobahn-server"))
        .arg("--db")
        .arg(db)
        .args(args)
        .output()
        .unwrap()
}

fn stdout(o: &Output) -> String {
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout.clone()).unwrap()
}

#[test]
fn token_list_never_prints_a_token_and_revoke_takes_three_forms() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("autobahn.db");
    stdout(&run(&db, &["user-add", "brian", "--name", "Brian"]));
    // The user's own token, without a label.
    let own = stdout(&run(&db, &["token-create", "brian"]));
    let mut tokens = Vec::new();
    for (agent, label) in [("claude-code", "laptop"), ("pi", "desk"), ("codex", "desk")] {
        let t = stdout(&run(
            &db,
            &["token-create", "brian", "--agent", agent, "--label", label],
        ));
        tokens.push(t.trim().to_string());
    }

    let list = stdout(&run(&db, &["token-list"]));
    assert!(!list.contains(own.trim()), "token printed: {list}");
    assert!(list.contains("\tbrian\thuman\t-\t"), "{list}");
    for t in &tokens {
        assert!(!list.contains(t.as_str()), "token printed: {list}");
    }
    let lines: Vec<&str> = list.lines().collect();
    assert_eq!(
        lines[0],
        "id\tuser\tagent\tlabel\tcreated\tlast_used\trevoked"
    );
    assert_eq!(lines.len(), 5, "{list}");
    assert!(
        lines.iter().any(|l| l.contains("\tbrian\tpi\tdesk\t")),
        "{list}"
    );

    // The token itself, as scripts/connect-agent sends it.
    assert_eq!(
        stdout(&run(&db, &["token-revoke", &tokens[0]])).trim(),
        "revoked"
    );
    // An ambiguous label fails and changes nothing.
    let amb = run(&db, &["token-revoke", "--label", "desk"]);
    assert!(!amb.status.success());
    assert!(String::from_utf8_lossy(&amb.stderr).contains("revoke one with --id"));
    assert_eq!(stdout(&run(&db, &["token-list"])).lines().count(), 4);
    // By id, taken from the listing.
    let id = stdout(&run(&db, &["token-list"]))
        .lines()
        .find(|l| l.contains("\tpi\t"))
        .and_then(|l| l.split('\t').next())
        .unwrap()
        .to_string();
    stdout(&run(&db, &["token-revoke", "--id", &id]));
    // Now the label is unique.
    stdout(&run(&db, &["token-revoke", "--label", "desk"]));
    assert_eq!(stdout(&run(&db, &["token-list"])).lines().count(), 2);
    let all = stdout(&run(&db, &["token-list", "--all"]));
    assert_eq!(all.lines().count(), 5, "{all}");

    // Exactly one of the three forms is required.
    assert!(!run(&db, &["token-revoke"]).status.success());
    assert!(
        !run(&db, &["token-revoke", "--id", "x", "--label", "y"])
            .status
            .success()
    );
}

#[tokio::test]
async fn project_rename_through_the_binary() {
    use autobahn_server::service::{NewTask, Service};
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("autobahn.db");
    {
        let svc = Service::open(&format!("sqlite://{}", db.display()))
            .await
            .unwrap();
        let admin = svc.create_user("root", "Root", true).await.unwrap();
        svc.create_customer(None, "acme", "Acme").await.unwrap();
        svc.create_project(&admin, "acme", "AB", "A", "", None)
            .await
            .unwrap();
        let t = svc
            .create_task(
                &admin,
                NewTask {
                    project: "AB".into(),
                    title: "t".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        svc.claim_task(&admin, &t.reference, None, None)
            .await
            .unwrap();
        svc.pool().close().await;
    }
    let refused = run(&db, &["project-rename", "AB", "AUTOBAHN"]);
    assert!(!refused.status.success());
    let err = String::from_utf8_lossy(&refused.stderr);
    assert!(err.contains("AB-1") && err.contains("--force"), "{err}");

    let out = stdout(&run(&db, &["project-rename", "ab", "autobahn", "--force"]));
    assert!(out.contains("renamed project AB to AUTOBAHN"), "{out}");
    assert!(out.contains("former keys, still resolving: AB"), "{out}");
    assert!(out.contains("forced past live leases on: AB-1"), "{out}");
}

#[tokio::test]
async fn project_merge_through_the_binary() {
    use autobahn_server::service::{NewTask, Service};
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("autobahn.db");
    let url = format!("sqlite://{}", db.display());
    {
        let svc = Service::open(&url).await.unwrap();
        let admin = svc.create_user("root", "Root", true).await.unwrap();
        svc.create_customer(None, "acme", "Acme").await.unwrap();
        for (key, repo) in [("OLD", Some("https://example.com/old.git")), ("AB", None)] {
            svc.create_project(&admin, "acme", key, key, "", repo)
                .await
                .unwrap();
            for _ in 0..2 {
                let new = NewTask {
                    project: key.into(),
                    title: "t".into(),
                    ..Default::default()
                };
                svc.create_task(&admin, new).await.unwrap();
            }
        }
        svc.pool().close().await;
    }
    let dry = stdout(&run(&db, &["project-merge", "old", "ab", "--dry-run"]));
    assert!(dry.starts_with("dry run, nothing written"), "{dry}");
    for line in [
        "refs: OLD-1..OLD-2 are AB-3..AB-4",
        "  tasks: 2",
        "  task_ref_aliases: 2",
        "note: OLD's repository is https://example.com/old.git and AB's is not set",
    ] {
        assert!(dry.contains(line), "{line}: {dry}");
    }
    let out = stdout(&run(&db, &["project-merge", "old", "ab"]));
    assert!(out.starts_with("merged project OLD into AB"), "{out}");
    let again = run(&db, &["project-merge", "old", "ab"]);
    assert!(!again.status.success());
    let err = String::from_utf8_lossy(&again.stderr);
    assert!(err.contains("already merged into AB"), "{err}");
}

#[tokio::test]
async fn token_create_held_and_actor_intake_through_the_binary() {
    use autobahn_server::service::Service;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("autobahn.db");
    stdout(&run(&db, &["user-add", "brian", "--name", "Brian"]));
    let held = run(
        &db,
        &["token-create", "brian", "--agent", "finder", "--held"],
    );
    stdout(&held);
    assert!(
        String::from_utf8_lossy(&held.stderr).contains("brian/finder (held"),
        "{}",
        String::from_utf8_lossy(&held.stderr)
    );
    // Without --held a new actor is trusted.
    let plain = run(&db, &["token-create", "brian", "--agent", "codex"]);
    assert!(String::from_utf8_lossy(&plain.stderr).contains("brian/codex (trusted"));
    // --held on an existing trusted actor is refused.
    let refused = run(
        &db,
        &["token-create", "brian", "--agent", "codex", "--held"],
    );
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("actor-intake"));

    assert_eq!(
        stdout(&run(
            &db,
            &["actor-intake", "brian", "--agent", "finder", "trusted"]
        ))
        .trim(),
        "brian/finder is trusted"
    );
    assert_eq!(
        stdout(&run(&db, &["actor-intake", "brian", "held"])).trim(),
        "brian is held"
    );
    assert!(
        !run(&db, &["actor-intake", "brian", "maybe"])
            .status
            .success()
    );
    assert!(
        !run(&db, &["actor-intake", "brian", "--agent", "nobody", "held"])
            .status
            .success()
    );

    let svc = Service::open(&format!("sqlite://{}", db.display()))
        .await
        .unwrap();
    let (human, _) = svc.create_token("brian", None, "").await.unwrap();
    assert!(human.is_held());
}

#[tokio::test]
async fn token_create_worker_and_actor_accept_through_the_binary() {
    use autobahn_server::service::Service;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("autobahn.db");
    stdout(&run(&db, &["user-add", "brian", "--name", "Brian"]));
    let worker = run(
        &db,
        &[
            "token-create",
            "brian",
            "--agent",
            "claude-worker",
            "--worker",
        ],
    );
    stdout(&worker);
    let err = String::from_utf8_lossy(&worker.stderr);
    assert!(
        err.contains("brian/claude-worker (trusted, cannot accept tasks"),
        "{err}"
    );
    // Without --worker a new actor can accept.
    let plain = run(&db, &["token-create", "brian", "--agent", "codex"]);
    let err = String::from_utf8_lossy(&plain.stderr);
    assert!(
        err.contains("brian/codex (trusted, can accept tasks"),
        "{err}"
    );
    // --worker on an existing actor that can accept is refused.
    let refused = run(
        &db,
        &["token-create", "brian", "--agent", "codex", "--worker"],
    );
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("actor-accept"));

    assert_eq!(
        stdout(&run(
            &db,
            &["actor-accept", "brian", "--agent", "codex", "deny"]
        ))
        .trim(),
        "brian/codex cannot accept tasks"
    );
    assert_eq!(
        stdout(&run(
            &db,
            &["actor-accept", "brian", "--agent", "claude-worker", "allow"]
        ))
        .trim(),
        "brian/claude-worker can accept tasks"
    );
    assert!(
        !run(&db, &["actor-accept", "brian", "maybe"])
            .status
            .success()
    );

    let svc = Service::open(&format!("sqlite://{}", db.display()))
        .await
        .unwrap();
    let (codex, _) = svc.create_token("brian", Some("codex"), "").await.unwrap();
    assert!(!codex.can_accept);
}

#[tokio::test]
async fn token_create_no_claim_and_actor_claim_through_the_binary() {
    use autobahn_server::service::Service;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("autobahn.db");
    stdout(&run(&db, &["user-add", "brian", "--name", "Brian"]));
    let scout = run(
        &db,
        &[
            "token-create",
            "brian",
            "--agent",
            "scout",
            "--held",
            "--no-claim",
        ],
    );
    stdout(&scout);
    let err = String::from_utf8_lossy(&scout.stderr);
    assert!(
        err.contains("brian/scout (held, can accept tasks, cannot claim tasks"),
        "{err}"
    );
    let plain = run(&db, &["token-create", "brian", "--agent", "codex"]);
    let err = String::from_utf8_lossy(&plain.stderr);
    assert!(err.contains("can claim tasks, shown once"), "{err}");
    let refused = run(
        &db,
        &["token-create", "brian", "--agent", "codex", "--no-claim"],
    );
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("actor-claim"));

    assert_eq!(
        stdout(&run(
            &db,
            &["actor-claim", "brian", "--agent", "codex", "deny"]
        ))
        .trim(),
        "brian/codex cannot claim tasks"
    );
    assert_eq!(
        stdout(&run(
            &db,
            &["actor-claim", "brian", "--agent", "scout", "allow"]
        ))
        .trim(),
        "brian/scout can claim tasks"
    );
    assert!(
        !run(&db, &["actor-claim", "brian", "maybe"])
            .status
            .success()
    );

    let svc = Service::open(&format!("sqlite://{}", db.display()))
        .await
        .unwrap();
    let (codex, _) = svc.create_token("brian", Some("codex"), "").await.unwrap();
    assert!(!codex.can_claim);
    let (scout, _) = svc.create_token("brian", Some("scout"), "").await.unwrap();
    assert!(scout.can_claim);
}

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;

/// actor-flags sets and clears an actor's files_flags setting (research
/// flags, AB-545); an unknown actor or value is refused.
#[test]
fn actor_flags_through_the_binary() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("autobahn.db");
    stdout(&run(&db, &["user-add", "brian", "--name", "Brian"]));
    stdout(&run(
        &db,
        &[
            "token-create",
            "brian",
            "--agent",
            "papers",
            "--held",
            "--no-claim",
        ],
    ));
    assert_eq!(
        stdout(&run(
            &db,
            &["actor-flags", "brian", "--agent", "papers", "on"]
        ))
        .trim(),
        "brian/papers files research flags"
    );
    assert_eq!(
        stdout(&run(
            &db,
            &["actor-flags", "brian", "--agent", "papers", "off"]
        ))
        .trim(),
        "brian/papers does not file research flags"
    );
    let missing = run(&db, &["actor-flags", "brian", "--agent", "nobody", "on"]);
    assert!(!missing.status.success());
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("nobody"),
        "{}",
        String::from_utf8_lossy(&missing.stderr)
    );
    assert!(
        !run(&db, &["actor-flags", "brian", "maybe"])
            .status
            .success()
    );
}

#[tokio::test]
async fn attempt_backfill_usage_through_the_binary() {
    use autobahn_server::model::{AgentInfo, AttemptOutcome, NewAttempt, TaskState};
    use autobahn_server::service::{NewTask, Service};
    use std::io::Write;
    use std::process::Stdio;

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("autobahn.db");
    let url = format!("sqlite://{}", db.display());
    let job_empty = "6b0dd479-1-0-aaaaaaaa";
    let job_existing = "6b0dd479-1-0-bbbbbbbb";
    let job_missing = "6b0dd479-1-0-cccccccc";
    let (a_empty, a_existing) = {
        let svc = Service::open(&url).await.unwrap();
        let admin = svc.create_user("root", "Root", true).await.unwrap();
        let (worker, _) = svc
            .create_token("root", Some("antigravity"), "")
            .await
            .unwrap();
        svc.create_customer(None, "acme", "Acme").await.unwrap();
        svc.create_project(&admin, "acme", "WEB", "Web", "", None)
            .await
            .unwrap();
        let t = svc
            .create_task(
                &admin,
                NewTask {
                    project: "WEB".into(),
                    title: "t".into(),
                    state: Some(TaskState::Ready),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        svc.claim_task(&worker, &t.reference, None, None)
            .await
            .unwrap();
        let mk = |job_id: &str, usage: Option<autobahn_types::usage::Usage>| NewAttempt {
            task: t.reference.clone(),
            agent: AgentInfo {
                agent: "antigravity".into(),
                model: Some("gemini-synth".into()),
                ..Default::default()
            },
            worker: Some("agy".into()),
            outcome: AttemptOutcome::Succeeded,
            error: None,
            base_commit: "93d4dfc".into(),
            code: None,
            handoff_id: None,
            duration_ms: Some(1000),
            prompt: "p".into(),
            prompt_sources: vec![],
            prompt_template: None,
            prompt_template_version: None,
            trajectory: None,
            trajectory_format: None,
            diff: None,
            usage,
            job_id: Some(job_id.into()),
            served_models: None,
            sibling_refs: None,
            default_branch_commit: None,
            idempotency_key: None,
        };
        let a1 = svc
            .record_attempt(&worker, &mk(job_empty, None))
            .await
            .unwrap()
            .id;
        let a2 = svc
            .record_attempt(
                &worker,
                &mk(
                    job_existing,
                    Some(autobahn_types::usage::Usage {
                        input_tokens: Some(7),
                        ..Default::default()
                    }),
                ),
            )
            .await
            .unwrap()
            .id;
        svc.pool().close().await;
        (a1, a2)
    };

    let jsonl_path = dir.path().join("usage.jsonl");
    let jsonl = format!(
        "{{\"job\":\"{job_empty}\",\"model\":\"gemini-synth\",\"conversation_id\":\"c1\",\"duration_seconds\":5.0,\"usage\":{{\"input_tokens\":400,\"output_tokens\":100,\"cache_read_tokens\":800,\"total_tokens\":500}}}}\n\
         {{\"job\":\"{job_existing}\",\"usage\":{{\"input_tokens\":999}}}}\n\
         {{\"job\":\"{job_missing}\",\"usage\":{{\"input_tokens\":12}}}}\n"
    );
    std::fs::write(&jsonl_path, &jsonl).unwrap();

    // Dry run via --jsonl FILE.
    let dry = stdout(&run(
        &db,
        &[
            "attempt-backfill-usage",
            "--jsonl",
            jsonl_path.to_str().unwrap(),
            "--dry-run",
        ],
    ));
    assert!(dry.contains("dry run, nothing written"), "{dry}");
    assert!(
        dry.contains(&format!("would fill {job_empty} (attempt {a_empty})")),
        "{dry}"
    );
    assert!(
        dry.contains(&format!(
            "skip {job_existing} (attempt {a_existing}): already has usage"
        )),
        "{dry}"
    );
    assert!(
        dry.contains(&format!("skip {job_missing}: no attempt found")),
        "{dry}"
    );

    // Real run via `--jsonl -` (stdin).
    let mut child = Command::new(env!("CARGO_BIN_EXE_autobahn-server"))
        .arg("--db")
        .arg(&db)
        .args(["attempt-backfill-usage", "--jsonl", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(jsonl.as_bytes())
        .unwrap();
    let out = stdout(&child.wait_with_output().unwrap());
    assert!(
        out.contains(&format!("filled {job_empty} (attempt {a_empty})")),
        "{out}"
    );
    assert!(
        out.contains("summary: 1 filled, 1 already had usage, 1 had no attempt"),
        "{out}"
    );

    // Repeated run fills nothing.
    let rep = stdout(&run(
        &db,
        &[
            "attempt-backfill-usage",
            "--jsonl",
            jsonl_path.to_str().unwrap(),
        ],
    ));
    assert!(
        rep.contains("summary: 0 filled, 2 already had usage, 1 had no attempt"),
        "{rep}"
    );

    // Requires one of --jobs-dir or --jsonl.
    assert!(!run(&db, &["attempt-backfill-usage"]).status.success());
}
