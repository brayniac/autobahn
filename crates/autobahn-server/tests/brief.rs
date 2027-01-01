//! MCP tool results: write tools return identifiers and state, not what the
//! caller sent (AB-150), and read tools take `detail`.

use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, CallToolResult, ClientConfig};
use rmcp::service::RunningService;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use serde_json::{Value, json};

use autobahn_server::api;
use autobahn_server::model::{AgentInfo, AttemptOutcome, NewAttempt, TextSource};
use autobahn_server::service::Service;

type Client = RunningService<rmcp::RoleClient, ClientConfig>;

struct World {
    svc: Service,
    /// The worker's actor; also the task's lease holder.
    worker: Client,
    reviewer: Client,
    worker_actor: autobahn_server::model::Actor,
}

async fn world() -> World {
    let svc = Service::open("sqlite::memory:").await.unwrap();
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
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.create_project(&alice, "acme", "WEB", "Website", "", None)
        .await
        .unwrap();
    let (worker_actor, wt) = svc.create_token("alice", Some("pi"), "").await.unwrap();
    let (_, rt) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    World {
        svc,
        worker: connect(&base, &wt).await,
        reviewer: connect(&base, &rt).await,
        worker_actor,
    }
}

async fn connect(base: &str, token: &str) -> Client {
    let cfg =
        StreamableHttpClientTransportConfig::with_uri(format!("{base}/mcp")).auth_header(token);
    ClientConfig::default()
        .serve(StreamableHttpClientTransport::from_config(cfg))
        .await
        .unwrap()
}

async fn call(c: &Client, tool: &'static str, args: Value) -> CallToolResult {
    let params = CallToolRequestParams::new(tool).with_arguments(args.as_object().unwrap().clone());
    c.call_tool(params).await.unwrap()
}

/// The structured result, and its serialized text.
async fn run(c: &Client, tool: &'static str, args: Value) -> (Value, String) {
    let r = call(c, tool, args).await;
    assert_ne!(r.is_error, Some(true), "{tool}: {r:?}");
    let v = r.structured_content.expect("structured content");
    let text = v.to_string();
    (v, text)
}

const BODY: &str = "BODYMARK the task body that the caller wrote";
const ACCEPT: &str = "ACCEPTMARK the acceptance criteria";

#[tokio::test]
async fn write_tools_return_ids_and_state_not_what_was_sent() {
    let w = world().await;

    let (v, text) = run(
        &w.worker,
        "create_task",
        json!({
            "project": "WEB", "title": "Login", "body": BODY, "acceptance": ACCEPT,
            "state": "ready", "priority": 1, "labels": ["bug"],
        }),
    )
    .await;
    assert_eq!(v["ref"], "WEB-1");
    assert_eq!(v["state"], "ready");
    assert_eq!(v["priority"], 1);
    assert_eq!(v["labels"], json!(["bug"]));
    assert!(v["lease_holder"].is_null());
    assert!(
        v.get("body").is_none() && v.get("acceptance").is_none(),
        "{v}"
    );
    assert!(
        !text.contains("BODYMARK") && !text.contains("ACCEPTMARK"),
        "{text}"
    );

    let (v, text) = run(
        &w.worker,
        "update_task",
        json!({ "task": "WEB-1", "body": "BODYMARK2 changed", "priority": 3 }),
    )
    .await;
    assert_eq!(v["priority"], 3);
    assert_eq!(v["changed"], json!(["body", "priority"]));
    assert!(
        !text.contains("BODYMARK2") && !text.contains("ACCEPTMARK"),
        "{text}"
    );

    // The body is still stored: get_task returns it.
    let (v, _) = run(&w.worker, "get_task", json!({ "task": "WEB-1" })).await;
    assert_eq!(v["task"]["body"], "BODYMARK2 changed");

    run(&w.worker, "claim_task", json!({ "task": "WEB-1" })).await;
    let (v, text) = run(
        &w.worker,
        "write_handoff",
        json!({
            "task": "WEB-1", "body": "## Goal\nHANDOFFMARK login",
            "code": { "repo": "https://example.com/r.git", "branch": "b", "commit": "abc1234" },
        }),
    )
    .await;
    assert!(v["id"].is_string());
    assert_eq!(v["task"], "WEB-1");
    assert_eq!(v["code"]["commit"], "abc1234");
    assert!(v.get("body").is_none(), "{v}");
    assert!(!text.contains("HANDOFFMARK"), "{text}");
    let (l, _) = run(&w.worker, "list_handoffs", json!({ "task": "WEB-1" })).await;
    assert_eq!(l["items"][0]["id"], v["id"]);
    assert!(
        l["items"][0]["body"]
            .as_str()
            .unwrap()
            .contains("HANDOFFMARK")
    );

    let (v, text) = run(
        &w.worker,
        "complete_task",
        json!({ "task": "WEB-1", "summary": "SUMMARYMARK done", "state": "review" }),
    )
    .await;
    assert_eq!(v["ref"], "WEB-1");
    assert_eq!(v["state"], "review");
    assert!(v["lease_holder"].is_null());
    assert!(
        !text.contains("BODYMARK2") && !text.contains("SUMMARYMARK"),
        "{text}"
    );

    let (v, text) = run(
        &w.worker,
        "write_doc",
        json!({ "project": "WEB", "path": "n", "title": "N", "body": "DOCMARK text", "base_version": 0 }),
    )
    .await;
    assert_eq!(v["version"], 1);
    assert!(!text.contains("DOCMARK"), "{text}");
}

#[tokio::test]
async fn review_attempt_returns_the_verdict_and_counts() {
    let w = world().await;
    run(
        &w.worker,
        "create_task",
        json!({ "project": "WEB", "title": "T", "state": "ready" }),
    )
    .await;
    run(&w.worker, "claim_task", json!({ "task": "WEB-1" })).await;
    let attempt = w
        .svc
        .record_attempt(
            &w.worker_actor,
            &NewAttempt {
                job_id: None,
                served_models: None,
                agent_session_id: None,
                task: "WEB-1".into(),
                agent: AgentInfo {
                    agent: "pi".into(),
                    model: Some("m".into()),
                    ..Default::default()
                },
                worker: Some("pi-local".into()),
                outcome: AttemptOutcome::Succeeded,
                error: None,
                base_commit: "93d4dfc".into(),
                code: None,
                handoff_id: None,
                duration_ms: Some(1),
                prompt: "p".into(),
                prompt_sources: vec![TextSource {
                    author: "alice".into(),
                    model: None,
                }],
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
            },
        )
        .await
        .unwrap()
        .id;
    let (v, text) = run(
        &w.reviewer,
        "review_attempt",
        json!({
            "task": "WEB-1", "attempt": attempt, "verdict": "reject",
            "findings": ["FINDINGMARK one", "FINDINGMARK two"],
            "claims": [{ "claim": "CLAIMMARK it works", "supported": false, "evidence": "EVIDENCEMARK" }],
            "corrected_handoff": "CORRECTEDMARK handoff",
            "agent": { "agent": "claude-code", "model": "claude-opus-5-5" },
        }),
    )
    .await;
    assert!(v["id"].is_string());
    assert_eq!(v["attempt"], attempt);
    assert_eq!(v["verdict"], "reject");
    assert_eq!(v["findings"], 2);
    assert_eq!(v["claims"], 1);
    for mark in ["FINDINGMARK", "CLAIMMARK", "EVIDENCEMARK", "CORRECTEDMARK"] {
        assert!(!text.contains(mark), "{mark} echoed: {text}");
    }
    // list_attempts still returns what was recorded.
    let (l, _) = run(&w.reviewer, "list_attempts", json!({ "task": "WEB-1" })).await;
    assert!(l.to_string().contains("FINDINGMARK one"));
}

async fn long_task(w: &World) {
    let body = format!("START{}END", "x".repeat(400));
    run(
        &w.worker,
        "create_task",
        json!({
            "project": "WEB", "title": "Long", "body": body, "acceptance": ACCEPT,
            "state": "ready",
        }),
    )
    .await;
    run(
        &w.worker,
        "create_task",
        json!({ "project": "WEB", "title": "Short", "body": "short body", "state": "ready" }),
    )
    .await;
}

#[tokio::test]
async fn search_tasks_is_brief_by_default() {
    let w = world().await;
    long_task(&w).await;

    let (v, text) = run(&w.worker, "search_tasks", json!({ "project": "WEB" })).await;
    let items = v["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let long = items.iter().find(|t| t["title"] == "Long").unwrap();
    for k in ["ref", "title", "state", "priority", "assignee", "excerpt"] {
        assert!(long.get(k).is_some(), "missing {k}: {long}");
    }
    for k in ["body", "acceptance", "created_by", "created_at"] {
        assert!(long.get(k).is_none(), "{k} in a brief: {long}");
    }
    let excerpt = long["excerpt"].as_str().unwrap();
    assert!(excerpt.starts_with("START"));
    assert_eq!(
        excerpt.chars().count(),
        201,
        "200 characters and an ellipsis"
    );
    assert!(excerpt.ends_with('…'));
    assert!(
        !text.contains("ACCEPTMARK") && !text.contains("END"),
        "{text}"
    );
    let short = items.iter().find(|t| t["title"] == "Short").unwrap();
    assert_eq!(short["excerpt"], "short body");

    // full is the whole task, as before detail existed.
    let (v, _) = run(
        &w.worker,
        "search_tasks",
        json!({ "project": "WEB", "detail": "full" }),
    )
    .await;
    let long = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["title"] == "Long")
        .unwrap();
    assert!(long["body"].as_str().unwrap().ends_with("END"));
    assert_eq!(long["acceptance"], ACCEPT);
    assert!(long.get("excerpt").is_none());
}

#[tokio::test]
async fn project_brief_is_brief_by_default() {
    let w = world().await;
    long_task(&w).await;
    run(&w.worker, "claim_task", json!({ "task": "WEB-1" })).await;
    for i in 0..8 {
        run(
            &w.worker,
            "log_progress",
            json!({ "task": "WEB-1", "note": format!("n{i}") }),
        )
        .await;
    }

    let (v, text) = run(&w.worker, "project_brief", json!({ "project": "WEB" })).await;
    let t = &v["open_tasks"][0];
    assert!(t.get("excerpt").is_some() && t.get("body").is_none(), "{t}");
    assert!(!text.contains("ACCEPTMARK"), "{text}");
    assert_eq!(v["recent_events"].as_array().unwrap().len(), 5);
    assert!(v["counts"].is_object() && v["docs"].is_array());

    let (v, _) = run(
        &w.worker,
        "project_brief",
        json!({ "project": "WEB", "detail": "full" }),
    )
    .await;
    let t = &v["open_tasks"][0];
    assert!(
        t.get("body").is_some() && t.get("acceptance").is_some(),
        "{t}"
    );
    assert!(v["recent_events"].as_array().unwrap().len() > 5);
}

#[tokio::test]
async fn get_task_is_full_by_default_and_brief_on_request() {
    let w = world().await;
    long_task(&w).await;
    run(&w.worker, "claim_task", json!({ "task": "WEB-1" })).await;
    for i in 0..12 {
        run(
            &w.worker,
            "log_progress",
            json!({ "task": "WEB-1", "note": format!("note {i}") }),
        )
        .await;
    }
    run(
        &w.worker,
        "write_handoff",
        json!({ "task": "WEB-1", "body": "## Goal\nHANDOFFMARK" }),
    )
    .await;

    let (full, text) = run(&w.worker, "get_task", json!({ "task": "WEB-1" })).await;
    let all = full["history"].as_array().unwrap().len();
    assert!(all > 12, "{all}");
    assert!(full.get("history_total").is_none() && full.get("history_counts").is_none());
    assert!(text.contains("HANDOFFMARK"));
    assert!(full["task"]["body"].as_str().unwrap().ends_with("END"));
    let (explicit, _) = run(
        &w.worker,
        "get_task",
        json!({ "task": "WEB-1", "detail": "full" }),
    )
    .await;
    assert_eq!(explicit, full);

    let (brief, text) = run(
        &w.worker,
        "get_task",
        json!({ "task": "WEB-1", "detail": "brief" }),
    )
    .await;
    assert_eq!(brief["task"], full["task"], "the task fields are whole");
    assert_eq!(brief["history"].as_array().unwrap().len(), 10);
    assert_eq!(
        brief["history"],
        json!(full["history"].as_array().unwrap()[all - 10..]),
        "the newest events"
    );
    assert_eq!(brief["history_total"], all);
    let counts = brief["history_counts"].as_object().unwrap();
    assert_eq!(
        counts.values().map(|n| n.as_u64().unwrap()).sum::<u64>(),
        all as u64
    );
    let progress = full["history"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "progress")
        .count();
    assert!(progress >= 12);
    assert_eq!(counts["progress"], progress);
    assert_eq!(brief["latest_handoff"]["id"], full["latest_handoff"]["id"]);
    assert!(!text.contains("HANDOFFMARK"), "{text}");
    assert!(brief["latest_handoff"].get("body").is_none());
}

#[tokio::test]
async fn an_unknown_project_is_rejected() {
    // A guard that the helpers above do not hide tool errors.
    let w = world().await;
    let r = call(
        &w.worker,
        "create_task",
        json!({ "project": "NOPE", "title": "x" }),
    )
    .await;
    assert_eq!(r.is_error, Some(true));
}

/// Result sizes of one scripted dispatch, review and merge, old shape against
/// new. The old shape of a write tool is the row it returned before AB-150:
/// the task, handoff or review as stored. Run it with
/// `cargo test -p autobahn-server --test brief -- --ignored --nocapture`.
#[tokio::test]
#[ignore = "prints a table; run by hand"]
async fn measure_result_sizes() {
    let w = world().await;
    let para = |tag: &str, n: usize| format!("{tag} {}", "word ".repeat(n / 5));
    let mut rows: Vec<(&str, usize, usize)> = Vec::new();
    let size = |v: &Value| v.to_string().len();

    for i in 0..8 {
        run(
            &w.worker,
            "create_task",
            json!({ "project": "WEB", "title": format!("Task {i}"),
                "body": para("body", 3000), "acceptance": para("acceptance", 1500),
                "state": "ready" }),
        )
        .await;
    }
    let task_row = |v: Value| size(&v["task"]);
    let (v, _) = run(&w.worker, "get_task", json!({ "task": "WEB-1" })).await;
    let row = task_row(v);
    let (new, _) = run(
        &w.worker,
        "create_task",
        json!({ "project": "WEB", "title": "Task 9", "body": para("body", 3000),
            "acceptance": para("acceptance", 1500), "state": "ready" }),
    )
    .await;
    rows.push(("create_task", row, size(&new)));
    let (new, _) = run(
        &w.worker,
        "update_task",
        json!({ "task": "WEB-1", "body": para("body", 3000) }),
    )
    .await;
    rows.push(("update_task", row, size(&new)));

    run(&w.worker, "claim_task", json!({ "task": "WEB-1" })).await;
    for i in 0..6 {
        run(
            &w.worker,
            "log_progress",
            json!({ "task": "WEB-1", "note": format!("note {i} {}", "w ".repeat(40)) }),
        )
        .await;
    }
    let handoff = para("## Done\n", 4000);
    let (new, _) = run(
        &w.worker,
        "write_handoff",
        json!({ "task": "WEB-1", "body": handoff,
            "code": { "repo": "https://example.com/r.git", "branch": "task/web-1", "commit": "abc1234" } }),
    )
    .await;
    let (l, _) = run(&w.worker, "list_handoffs", json!({ "task": "WEB-1" })).await;
    rows.push(("write_handoff", size(&l["items"][0]), size(&new)));

    for (tool, brief) in [
        ("get_task", true),
        ("search_tasks", false),
        ("project_brief", false),
    ] {
        let args = |detail: &str| match tool {
            "get_task" => json!({ "task": "WEB-1", "detail": detail }),
            "search_tasks" => json!({ "project": "WEB", "detail": detail }),
            _ => json!({ "project": "WEB", "detail": detail }),
        };
        let (full, _) = run(&w.worker, tool, args("full")).await;
        let (default, _) = run(
            &w.worker,
            tool,
            match tool {
                "get_task" => json!({ "task": "WEB-1" }),
                _ => json!({ "project": "WEB" }),
            },
        )
        .await;
        rows.push((tool, size(&full), size(&default)));
        if brief {
            let (b, _) = run(&w.worker, tool, args("brief")).await;
            rows.push(("get_task (brief)", size(&full), size(&b)));
        }
    }

    let (done, _) = run(
        &w.worker,
        "complete_task",
        json!({ "task": "WEB-1", "summary": "done", "state": "review" }),
    )
    .await;
    let (v, _) = run(&w.worker, "get_task", json!({ "task": "WEB-1" })).await;
    rows.push(("complete_task", task_row(v), size(&done)));

    let attempt = w
        .svc
        .record_attempt(
            &w.worker_actor,
            &NewAttempt {
                job_id: None,
                served_models: None,
                agent_session_id: None,
                task: "WEB-1".into(),
                agent: AgentInfo {
                    agent: "pi".into(),
                    model: Some("m".into()),
                    ..Default::default()
                },
                worker: Some("pi-local".into()),
                outcome: AttemptOutcome::Succeeded,
                error: None,
                base_commit: "93d4dfc".into(),
                code: None,
                handoff_id: None,
                duration_ms: Some(1),
                prompt: "p".into(),
                prompt_sources: vec![TextSource {
                    author: "alice".into(),
                    model: None,
                }],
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
            },
        )
        .await
        .unwrap()
        .id;
    let claims: Vec<Value> = (0..8)
        .map(|i| {
            json!({ "claim": para(&format!("claim {i}"), 150), "supported": true,
            "evidence": para("evidence", 100) })
        })
        .collect();
    let (new, _) = run(
        &w.reviewer,
        "review_attempt",
        json!({ "task": "WEB-1", "attempt": attempt, "verdict": "accept",
            "findings": (0..5).map(|i| para(&format!("finding {i}"), 300)).collect::<Vec<_>>(),
            "claims": claims,
            "agent": { "agent": "claude-code", "model": "claude-opus-5-5" } }),
    )
    .await;
    let (l, _) = run(&w.reviewer, "list_attempts", json!({ "task": "WEB-1" })).await;
    rows.push((
        "review_attempt",
        size(&l["items"][0]["reviews"][0]),
        size(&new),
    ));

    println!("{:<20}{:>10}{:>10}", "tool", "before", "after");
    for (name, before, after) in &rows {
        println!("{name:<20}{before:>10}{after:>10}");
    }
}

#[tokio::test]
async fn search_tasks_pages_with_a_cursor_and_is_unchanged_without_one() {
    let w = world().await;
    for (title, priority) in [("low", 3), ("high", 1), ("mid", 2)] {
        run(
            &w.worker,
            "create_task",
            json!({ "project": "WEB", "title": title, "priority": priority }),
        )
        .await;
    }
    let titles = |v: &Value| -> Vec<String> {
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["title"].as_str().unwrap().to_string())
            .collect()
    };

    // Without a cursor: priority order, cut at the limit, and no new field.
    let (v, _) = run(
        &w.worker,
        "search_tasks",
        json!({ "project": "WEB", "limit": 2 }),
    )
    .await;
    assert_eq!(titles(&v), ["high", "mid"]);
    assert_eq!(v.as_object().unwrap().keys().collect::<Vec<_>>(), ["items"]);

    // With one: creation order, to an empty next_cursor.
    let (v, _) = run(
        &w.worker,
        "search_tasks",
        json!({ "project": "WEB", "limit": 2, "cursor": "" }),
    )
    .await;
    assert_eq!(titles(&v), ["low", "high"]);
    let next = v["next_cursor"].as_str().unwrap();
    assert!(!next.is_empty());
    let (v, _) = run(
        &w.worker,
        "search_tasks",
        json!({ "project": "WEB", "limit": 2, "cursor": next }),
    )
    .await;
    assert_eq!(titles(&v), ["mid"]);
    assert_eq!(v["next_cursor"], "");
}
