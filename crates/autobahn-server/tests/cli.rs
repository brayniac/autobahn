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
        "id\tuser\tagent\tlabel\tcreated\tlast_used\texpires\trevoked"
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
    use autobahn_server::service::{NewTask, NewWorkstream, Service};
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
        // OLD has `core`, which AB has too, so the merge renames it, and
        // `extra`, which only OLD has.
        for (project, slug) in [("OLD", "core"), ("AB", "core"), ("OLD", "extra")] {
            svc.create_workstream(
                &admin,
                NewWorkstream {
                    project: project.into(),
                    slug: slug.into(),
                    name: format!("{project} {slug}"),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        }
        svc.pool().close().await;
    }
    let dry = stdout(&run(&db, &["project-merge", "old", "ab", "--dry-run"]));
    assert!(dry.starts_with("dry run, nothing written"), "{dry}");
    for line in [
        "refs: OLD-1..OLD-2 are AB-3..AB-4",
        "  tasks: 2",
        "  task_ref_aliases: 2",
        "  workstream_slug_aliases: 2",
        "  project_key_aliases: 1",
        "note: OLD's repository is https://example.com/old.git and AB's is not set",
    ] {
        assert!(dry.contains(line), "{line}: {dry}");
    }
    let out = stdout(&run(&db, &["project-merge", "old", "ab"]));
    assert!(out.starts_with("merged project OLD into AB"), "{out}");
    assert!(out.contains("  workstream_slug_aliases: 2"), "{out}");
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
            agent_session_id: None,
            sibling_refs: None,
            default_branch_commit: None,
            delivered_memories: vec![],
            memory_arm: None,
            memory_fetch_status: None,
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
    // Record without `turns` prints a warning so the operator knows before writing.
    assert!(dry.contains("warning") && dry.contains("no turns"), "{dry}");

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

    // `--jobs-dir DIR --print-jsonl` opens NO database (works even when --db
    // points to a path inside a nonexistent directory), emits only job, model,
    // conversation_id, duration_seconds, turns and usage (zero transcript text),
    // and its output round-trips into `--jsonl -`.
    let jobs_dir = dir.path().join("jobs");
    let job_print = "6b0dd479-2-0-00000004";
    let agy_dir = jobs_dir.join(job_print);
    std::fs::create_dir_all(&agy_dir).unwrap();
    std::fs::write(
        agy_dir.join("worker.log"),
        concat!(
            r#"{"event":"init","conversation_id":"conv-print-1","init":{"model":"gemini-synth"}}"#,
            "\n",
            r#"{"event":"step_update","step_update":{"tool_info":{"output":"SECRET_PRINT_MARKER"},"usage":{"input_tokens":120,"output_tokens":30,"cache_read_tokens":500,"total_tokens":150}}}"#,
            "\n",
            r#"{"event":"step_update","step_update":{"usage":{"input_tokens":80,"output_tokens":20,"cache_read_tokens":400,"total_tokens":100}}}"#,
            "\n",
            r#"{"event":"result","result":{"status":"completed","response":"SECRET_PRINT_RESP","duration_seconds":14.5,"num_turns":1,"usage":{"input_tokens":200,"output_tokens":50,"cache_read_tokens":900,"total_tokens":250}}}"#,
            "\n",
        ),
    )
    .unwrap();
    let non_agy_dir = jobs_dir.join("6b0dd479-2-0-nonagy00");
    std::fs::create_dir_all(&non_agy_dir).unwrap();
    std::fs::write(non_agy_dir.join("worker.log"), "plain stderr log\n").unwrap();

    let missing_db = dir.path().join("no-such-dir").join("never-opened.db");
    let printed = stdout(&run(
        &missing_db,
        &[
            "attempt-backfill-usage",
            "--jobs-dir",
            jobs_dir.to_str().unwrap(),
            "--print-jsonl",
        ],
    ));
    assert!(
        !missing_db.exists(),
        "--print-jsonl must not open or create a database"
    );
    assert!(!printed.contains("SECRET_PRINT_MARKER"), "{printed}");
    assert!(!printed.contains("SECRET_PRINT_RESP"), "{printed}");
    assert!(!printed.contains("nonagy00"), "{printed}");
    let lines: Vec<&str> = printed.lines().collect();
    assert_eq!(lines.len(), 1, "{printed}");
    let parsed: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(parsed["job"], job_print);
    assert_eq!(parsed["model"], "gemini-synth");
    assert_eq!(parsed["conversation_id"], "conv-print-1");
    assert_eq!(parsed["duration_seconds"], 14.5);
    assert_eq!(parsed["turns"], 2);
    assert_eq!(parsed["usage"]["input_tokens"], 200);
    assert_eq!(parsed["usage"]["output_tokens"], 50);
    assert_eq!(parsed["usage"]["cache_read_tokens"], 900);

    // Pipe the printed JSONL into `--jsonl - --dry-run` (verifies round-trip).
    let mut pipe = Command::new(env!("CARGO_BIN_EXE_autobahn-server"))
        .arg("--db")
        .arg(&db)
        .args(["attempt-backfill-usage", "--jsonl", "-", "--dry-run"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    pipe.stdin
        .take()
        .unwrap()
        .write_all(printed.as_bytes())
        .unwrap();
    let pipe_out = stdout(&pipe.wait_with_output().unwrap());
    assert!(
        pipe_out.contains(&format!("skip {job_print}: no attempt found")),
        "{pipe_out}"
    );
    assert!(!pipe_out.contains("no turns"), "{pipe_out}");

    // Requires one of --jobs-dir or --jsonl.
    assert!(!run(&db, &["attempt-backfill-usage"]).status.success());
}

/// `propose-tasks` through the real binary (AB-546): `--dry-run`, `--project`
/// (including former-key alias), skipped live-leased reporting, idempotency,
/// and missing required `--label`.
#[tokio::test]
async fn propose_tasks_through_the_binary() {
    use autobahn_server::model::TaskState;
    use autobahn_server::service::{NewTask, Service};

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("autobahn.db");
    let url = format!("sqlite://{}", db.display());
    let (res_flag, res_leased, other_flag) = {
        let svc = Service::open(&url).await.unwrap();
        let admin = svc.create_user("root", "Root", true).await.unwrap();
        svc.create_customer(None, "acme", "Acme").await.unwrap();
        for key in ["RES", "OTHER"] {
            svc.create_project(&admin, "acme", key, key, "", None)
                .await
                .unwrap();
        }
        let (_, _) = svc.create_token("root", Some("papers"), "").await.unwrap();
        let (papers, _) = svc
            .set_actor_files_flags("root", Some("papers"), true)
            .await
            .unwrap();
        let mk = |project: &str, title: &str, state: TaskState| NewTask {
            project: project.into(),
            title: title.into(),
            state: Some(state),
            labels: vec!["research-flag".into()],
            ..Default::default()
        };
        let res_flag = svc
            .create_task(&papers, mk("RES", "Flag 1", TaskState::Ready))
            .await
            .unwrap();
        let res_leased = svc
            .create_task(&papers, mk("RES", "Leased flag", TaskState::Backlog))
            .await
            .unwrap();
        let _other_flag = svc
            .create_task(&papers, mk("OTHER", "Other flag", TaskState::Ready))
            .await
            .unwrap();
        // Give res_leased a live lease far in the future.
        let future_ms = svc.clock().now() + 3_600_000;
        sqlx::query("UPDATE tasks SET lease_actor_id = ?, lease_expires_at = ? WHERE id = ?")
            .bind(&admin.id)
            .bind(future_ms)
            .bind(&res_leased.id)
            .execute(svc.pool())
            .await
            .unwrap();
        // Rename OTHER -> NEXT so we also exercise alias resolution via --project.
        svc.rename_project("OTHER", "NEXT", false).await.unwrap();
        svc.pool().close().await;
        (
            res_flag.reference,
            res_leased.reference,
            "NEXT-1".to_string(),
        )
    };

    // Missing required --label is refused.
    assert!(!run(&db, &["propose-tasks"]).status.success());

    // --dry-run reports changes and skipped leased tasks without writing.
    let dry = stdout(&run(
        &db,
        &["propose-tasks", "--label", "research-flag", "--dry-run"],
    ));
    assert!(dry.starts_with("dry run, nothing written\n"), "{dry}");
    assert!(
        dry.contains(&format!("RES: would propose 1 task: {res_flag}")),
        "{dry}"
    );
    assert!(
        dry.contains(&format!("NEXT: would propose 1 task: {other_flag}")),
        "{dry}"
    );
    assert!(
        dry.contains("RES: skipped 1 leased task:")
            && dry.contains(&format!("  {res_leased} (leased by root until ")),
        "{dry}"
    );
    assert!(
        dry.contains("summary (label=research-flag): 2 would propose, 1 skipped (live lease)"),
        "{dry}"
    );

    // Real run scoped to --project OTHER (former key alias for NEXT).
    let only_next = stdout(&run(
        &db,
        &[
            "propose-tasks",
            "--label",
            "research-flag",
            "--project",
            "other",
        ],
    ));
    assert!(!only_next.contains("dry run"), "{only_next}");
    assert!(
        only_next.contains(&format!("NEXT: proposed 1 task: {other_flag}")),
        "{only_next}"
    );
    assert!(!only_next.contains(&res_flag), "{only_next}");
    assert!(
        only_next.contains("summary (label=research-flag): 1 proposed, 0 skipped (live lease)"),
        "{only_next}"
    );

    // Real run across all projects now proposes only RES-1 and skips RES-2.
    let all = stdout(&run(&db, &["propose-tasks", "--label", "research-flag"]));
    assert!(
        all.contains(&format!("RES: proposed 1 task: {res_flag}")),
        "{all}"
    );
    assert!(!all.contains(&other_flag), "{all}");
    assert!(
        all.contains("summary (label=research-flag): 1 proposed, 1 skipped (live lease)"),
        "{all}"
    );

    // Second run is idempotent (0 proposed, still reports the live-leased task).
    let again = stdout(&run(&db, &["propose-tasks", "--label", "research-flag"]));
    assert!(
        again.contains("summary (label=research-flag): 0 proposed, 1 skipped (live lease)"),
        "{again}"
    );
}

#[test]
fn roles_are_set_at_token_create_and_by_actor_role() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("autobahn.db");
    stdout(&run(&db, &["user-add", "brian", "--name", "Brian"]));
    let made = run(
        &db,
        &[
            "token-create",
            "brian",
            "--agent",
            "integrator",
            "--role",
            "integrator",
        ],
    );
    assert!(stdout(&made).starts_with("ab_"));
    let err = |o: &Output| String::from_utf8_lossy(&o.stderr).to_string();
    assert!(
        err(&made).contains("role integrator, held"),
        "{}",
        err(&made)
    );
    for (args, why) in [
        (
            vec!["token-create", "brian", "--agent", "x", "--role", "chef"],
            "unknown role",
        ),
        (
            vec![
                "token-create",
                "brian",
                "--agent",
                "x",
                "--role",
                "lead",
                "--held",
            ],
            "cannot be used with",
        ),
        (
            vec!["actor-intake", "brian", "--agent", "integrator", "trusted"],
            "actor-role",
        ),
        (
            vec!["actor-accept", "brian", "--agent", "integrator", "allow"],
            "actor-role",
        ),
        (
            vec!["actor-claim", "brian", "--agent", "integrator", "deny"],
            "actor-role",
        ),
        (
            vec!["actor-flags", "brian", "--agent", "integrator", "on"],
            "actor-role",
        ),
        (
            vec!["actor-role", "brian", "--agent", "nobody", "lead"],
            "not found",
        ),
    ] {
        let o = run(&db, &args);
        assert!(!o.status.success(), "{args:?}");
        assert!(err(&o).contains(why), "{args:?}: {}", err(&o));
    }
    stdout(&run(
        &db,
        &["token-create", "brian", "--agent", "claude-code"],
    ));
    for (agent, role, want) in [
        ("claude-code", "lead", "has the role lead (trusted, "),
        ("integrator", "none", "has no role (held, "),
    ] {
        let out = stdout(&run(&db, &["actor-role", "brian", "--agent", agent, role]));
        assert!(out.contains(want), "{out}");
    }
    stdout(&run(
        &db,
        &["actor-intake", "brian", "--agent", "integrator", "trusted"],
    ));
}

/// `token-create --answer` issues an answer token for the user's human
/// actor (AB-2529); it refuses `--agent` and the actor settings.
#[tokio::test]
async fn token_create_answer_issues_an_answer_token() {
    use autobahn_server::service::Service;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("autobahn.db");
    stdout(&run(&db, &["user-add", "brian", "--name", "Brian"]));
    let out = run(
        &db,
        &["token-create", "brian", "--answer", "--label", "phone"],
    );
    let token = stdout(&out).trim().to_string();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("answer token for brian"), "{err}");
    for extra in [["--agent", "pi"], ["--role", "lead"]] {
        let o = run(
            &db,
            &["token-create", "brian", "--answer", extra[0], extra[1]],
        );
        assert!(!o.status.success(), "{extra:?}");
    }
    let o = run(&db, &["token-create", "brian", "--answer", "--held"]);
    assert!(!o.status.success());
    let svc = Service::open(&format!("sqlite://{}", db.display()))
        .await
        .unwrap();
    let a = svc.authenticate(&token).await.unwrap();
    assert!(a.answer_only);
    assert_eq!(a.kind, "human");
    // The user's own full token is not an answer token.
    let (_, full) = svc.create_token("brian", None, "").await.unwrap();
    assert!(!svc.authenticate(&full).await.unwrap().answer_only);
}

/// Starts `serve` on a free port with `envs` set, reads its log until it
/// says it is serving, and returns the log. The server is killed after.
fn serve_log(db: &std::path::Path, envs: &[(&str, &str)]) -> String {
    use std::io::BufRead;
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_autobahn-server"));
    cmd.arg("--db")
        .arg(db)
        .args(["serve", "--listen", "127.0.0.1:0"])
        .env_remove("AUTOBAHN_SERVER_CONFIG")
        .env_remove("AUTOBAHN_CONFIG")
        .env("RUST_LOG", "info")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().unwrap();
    let reader = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut log = String::new();
    for line in reader.lines() {
        let line = line.unwrap();
        log.push_str(&line);
        log.push('\n');
        if line.contains("serving") {
            break;
        }
    }
    let _ = child.kill();
    let out = child.wait_with_output().unwrap();
    log.push_str(&String::from_utf8_lossy(&out.stderr));
    log
}

/// `AUTOBAHN_CONFIG` names the client's config file, and the client exports
/// it to sandboxed workers; `serve` must not read it as its own (AB-3948).
/// An empty `AUTOBAHN_SERVER_CONFIG` counts as unset.
#[test]
fn serve_ignores_the_clients_config_variable() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("a.db");
    let client = dir.path().join("client.toml");
    std::fs::write(
        &client,
        "server = \"https://autobahn.example.test\"\ntoken_file = \"/nonexistent\"\n",
    )
    .unwrap();
    let client = client.to_str().unwrap();
    for envs in [
        vec![("AUTOBAHN_CONFIG", client)],
        vec![("AUTOBAHN_CONFIG", client), ("AUTOBAHN_SERVER_CONFIG", "")],
    ] {
        let log = serve_log(&db, &envs);
        assert!(log.contains("web sign-in off"), "{envs:?}: {log}");
        assert!(log.contains("serving"), "{envs:?}: {log}");
    }
    // The server's own variable is read: the client file is not a server
    // config, so `serve` refuses to start.
    let log = serve_log(&db, &[("AUTOBAHN_SERVER_CONFIG", client)]);
    assert!(!log.contains("serving"), "{log}");
    assert!(log.contains("parsing"), "{log}");
}

/// With a config, `serve` warns about each `[[web.users]]` actor that names
/// no user with a human actor, and still starts (AB-3948).
#[test]
fn serve_warns_about_an_allowlisted_actor_that_names_no_user() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("a.db");
    let out = run(&db, &["user-add", "alice", "--name", "Alice"]);
    assert!(out.status.success(), "{out:?}");
    let secret = dir.path().join("secret");
    std::fs::write(&secret, "s\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let config = dir.path().join("server.toml");
    std::fs::write(
        &config,
        format!(
            r#"
public_origin = "https://autobahn.example.test"
[oidc]
issuer = "https://idp.example.test"
client_id = "client"
client_secret_file = {secret:?}
[[web.users]]
email = "owner@example.test"
actor = "alice"
[[web.users]]
email = "typo@example.test"
actor = "alcie"
"#
        ),
    )
    .unwrap();
    let log = serve_log(&db, &[("AUTOBAHN_SERVER_CONFIG", config.to_str().unwrap())]);
    assert!(log.contains("web sign-in enabled"), "{log}");
    assert!(log.contains("serving"), "{log}");
    let warnings: Vec<&str> = log
        .lines()
        .filter(|l| l.contains("names no user with a human actor"))
        .collect();
    assert_eq!(warnings.len(), 1, "{log}");
    assert!(warnings[0].contains("alcie"), "{log}");
}

/// Opens the database the binary uses, with the system clock it uses.
async fn open(db: &std::path::Path) -> autobahn_server::service::Service {
    autobahn_server::service::Service::open(&format!("sqlite://{}", db.display()))
        .await
        .unwrap()
}

fn token_id(db: &std::path::Path, label: &str) -> String {
    stdout(&run(db, &["token-list"]))
        .lines()
        .find(|l| l.split('\t').nth(3) == Some(label))
        .and_then(|l| l.split('\t').next())
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn token_revoke_when_idle_refuses_a_token_in_use_and_revokes_an_idle_one() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("autobahn.db");
    stdout(&run(&db, &["user-add", "brian", "--name", "Brian"]));
    let mut values = Vec::new();
    for label in ["old-lead", "fresh"] {
        let t = stdout(&run(
            &db,
            &[
                "token-create",
                "brian",
                "--agent",
                "claude-code",
                "--label",
                label,
            ],
        ));
        values.push(t.trim().to_string());
    }
    let (old, fresh) = (&values[0], &values[1]);
    let id = token_id(&db, "old-lead");
    {
        let svc = open(&db).await;
        svc.authenticate(old).await.unwrap();
        svc.pool().close().await;
    }
    let no_value = |o: &Output| {
        let all = format!(
            "{}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
        for v in &values {
            assert!(!all.contains(v.as_str()), "token printed: {all}");
        }
        all
    };

    // Used just now: not revoked, says when, exit status 3.
    let o = run(&db, &["token-revoke", "--id", &id, "--when-idle=30m"]);
    assert_eq!(o.status.code(), Some(3), "{}", no_value(&o));
    let out = no_value(&o);
    assert!(
        out.starts_with(&format!(
            "not revoked {id} (brian/claude-code, old-lead): last used "
        )),
        "{out}"
    );
    assert!(out.contains("less than 30m ago"), "{out}");
    assert!(out.contains("\tnone\t"), "{out}");
    assert_eq!(token_id(&db, "old-lead"), id);
    // By the token itself and by label, the same; bare --when-idle is 30m.
    let o = run(&db, &["token-revoke", old, "--when-idle"]);
    assert_eq!(o.status.code(), Some(3), "{}", no_value(&o));
    assert!(no_value(&o).contains("less than 30m ago"));
    let o = run(
        &db,
        &["token-revoke", "--label", "old-lead", "--when-idle=2h"],
    );
    assert_eq!(o.status.code(), Some(3), "{}", no_value(&o));
    // Never used and created just now counts as in use.
    let o = run(&db, &["token-revoke", fresh, "--when-idle=10m"]);
    assert_eq!(o.status.code(), Some(3), "{}", no_value(&o));
    assert!(no_value(&o).contains("never used; created "));
    // A threshold under 5 minutes, or no duration, is an error, status 1.
    let o = run(&db, &["token-revoke", "--id", &id, "--when-idle=1m"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(no_value(&o).contains("under 5 minutes"));
    assert!(
        !run(&db, &["token-revoke", "--id", &id, "--when-idle=soon"])
            .status
            .success()
    );

    // Idle for an hour is over the default and under 2h: the threshold given
    // decides. An expired token in use is refused with status 3 as well,
    // though the holder report leaves it out.
    let set = async |column: &str, ago: i64| {
        let svc = open(&db).await;
        let at = svc.clock().now() - ago;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE tokens SET {column} = ? WHERE id = ?"
        )))
        .bind(at)
        .bind(&id)
        .execute(svc.pool())
        .await
        .unwrap();
        svc.pool().close().await;
    };
    set("last_used_at", 3_600_000).await;
    let o = run(&db, &["token-revoke", "--id", &id, "--when-idle=2h"]);
    assert_eq!(o.status.code(), Some(3), "{}", no_value(&o));
    set("expires_at", 60_000).await;
    let o = run(&db, &["token-revoke", "--id", &id, "--when-idle=2h"]);
    assert_eq!(o.status.code(), Some(3), "{}", no_value(&o));
    let out = no_value(&o);
    assert!(out.starts_with(&format!("not revoked {id} ")), "{out}");
    assert!(!out.contains("not found"), "{out}");

    // Last used two hours ago: revoked, exit status 0.
    {
        let svc = open(&db).await;
        let two_hours_ago = svc.clock().now() - 2 * 3_600_000;
        sqlx::query("UPDATE tokens SET last_used_at = ? WHERE id = ?")
            .bind(two_hours_ago)
            .bind(&id)
            .execute(svc.pool())
            .await
            .unwrap();
        svc.pool().close().await;
    }
    let o = run(&db, &["token-revoke", "--id", &id, "--when-idle=1h30m"]);
    assert_eq!(o.status.code(), Some(0), "{}", no_value(&o));
    let out = no_value(&o);
    assert!(
        out.starts_with(&format!(
            "revoked {id} (brian/claude-code, old-lead): last used "
        )),
        "{out}"
    );
    assert!(out.contains("idle for more than 1h30m"), "{out}");
    {
        let svc = open(&db).await;
        assert!(svc.authenticate(old).await.is_err());
        svc.pool().close().await;
    }
    // Already revoked: an error, status 1.
    let o = run(&db, &["token-revoke", "--id", &id, "--when-idle"]);
    assert_eq!(o.status.code(), Some(1));
    no_value(&o);
}

#[tokio::test]
async fn token_list_holders_names_the_lead_sessions_and_jobs_on_a_token() {
    use autobahn_server::model::AgentInfo;
    use autobahn_server::service::NewTask;
    use autobahn_server::service::leads::NewLeadClaim;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("autobahn.db");
    let job = "6b37d893-3330907-33-1f0ee30b";
    let (lead, worker, attended) = {
        let svc = open(&db).await;
        let admin = svc.create_user("brian", "Brian", true).await.unwrap();
        svc.create_customer(None, "acme", "Acme").await.unwrap();
        svc.add_member("acme", "brian").await.unwrap();
        svc.create_project(&admin, "acme", "AB", "A", "", None)
            .await
            .unwrap();
        let (_, lead) = svc
            .create_token("brian", Some("claude-code"), "lead")
            .await
            .unwrap();
        let (_, worker) = svc
            .create_token("brian", Some("claude-worker"), "worker")
            .await
            .unwrap();
        let (_, attended) = svc
            .create_token("brian", Some("codex"), "attended")
            .await
            .unwrap();
        let (_, _idle) = svc.create_token("brian", Some("pi"), "idle").await.unwrap();
        let lead_actor = svc.authenticate(&lead).await.unwrap();
        svc.claim_lead(
            &lead_actor,
            "AB",
            &NewLeadClaim {
                session: "lead-one".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        svc.renew_lead(&lead_actor, "AB", None, "lead-one")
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
        let worker_actor = svc.authenticate(&worker).await.unwrap();
        let agent = AgentInfo {
            agent: "claude-code".into(),
            model: None,
            session_id: Some(job.into()),
            machine: None,
        };
        svc.claim_task(&worker_actor, &t.reference, None, Some(&agent))
            .await
            .unwrap();
        svc.authenticate(&attended).await.unwrap();
        svc.pool().close().await;
        (lead, worker, attended)
    };

    let out = stdout(&run(&db, &["token-list", "--holders"]));
    for v in [&lead, &worker, &attended] {
        assert!(!out.contains(v.as_str()), "token printed: {out}");
    }
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(
        lines[0],
        "id\tuser\tagent\tlabel\tlast_used\tidle\tholder\tsession\trenewed\tlease_expires"
    );
    assert_eq!(lines.len(), 5, "{out}");
    let line = |label: &str| {
        *lines
            .iter()
            .find(|l| l.split('\t').nth(3) == Some(label))
            .unwrap_or_else(|| panic!("no {label}: {out}"))
    };
    let f: Vec<&str> = line("lead").split('\t').collect();
    assert_eq!((f[6], f[7]), ("lead AB", "lead-one"), "{out}");
    let f: Vec<&str> = line("worker").split('\t').collect();
    assert_eq!((f[6], f[7]), ("job AB-1", job), "{out}");
    // Used with no lease: an attended session, shown as held by none.
    let f: Vec<&str> = line("attended").split('\t').collect();
    assert_eq!(f[6..], ["none", "-", "-", "-"], "{out}");
    assert_ne!(f[4], "-", "{out}");
    let f: Vec<&str> = line("idle").split('\t').collect();
    assert_eq!((f[4], f[6]), ("-", "none"), "{out}");

    // --id narrows it, and the in-use refusal names the holder.
    let lead_id = line("lead").split('\t').next().unwrap().to_string();
    let one = stdout(&run(&db, &["token-list", "--holders", "--id", &lead_id]));
    assert_eq!(one.lines().count(), 2, "{one}");
    let o = run(&db, &["token-revoke", "--label", "lead", "--when-idle"]);
    assert_eq!(o.status.code(), Some(3));
    let said = String::from_utf8_lossy(&o.stdout);
    assert!(said.contains("\tlead AB\tlead-one\t"), "{said}");
    assert!(!said.contains(lead.as_str()));

    // A lease that ended no longer holds the token.
    {
        let svc = open(&db).await;
        sqlx::query(
            "UPDATE tasks SET lease_actor_id = NULL, lease_expires_at = NULL, \
             lease_session_id = NULL",
        )
        .execute(svc.pool())
        .await
        .unwrap();
        svc.pool().close().await;
    }
    let out = stdout(&run(&db, &["token-list", "--holders"]));
    let f: Vec<String> = out
        .lines()
        .find(|l| l.split('\t').nth(3) == Some("worker"))
        .unwrap()
        .split('\t')
        .map(String::from)
        .collect();
    assert_eq!(f[6], "none", "{out}");
}
