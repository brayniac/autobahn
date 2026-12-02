//! End to end: real HTTP server, real MCP client, bearer-token auth.

use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, CallToolResult, ClientConfig};
use rmcp::service::RunningService;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use serde_json::{Value, json};

use autobahn_server::api;
use autobahn_server::service::Service;

async fn serve() -> (Service, String) {
    let svc = Service::open("sqlite::memory:").await.unwrap();
    let app = api::router(
        svc.clone(),
        api::Config {
            allowed_hosts: vec![],
            metrics_exclude_projects: vec![],
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (svc, format!("http://{addr}"))
}

async fn connect(base: &str, token: &str) -> RunningService<rmcp::RoleClient, ClientConfig> {
    let cfg =
        StreamableHttpClientTransportConfig::with_uri(format!("{base}/mcp")).auth_header(token);
    ClientConfig::default()
        .serve(StreamableHttpClientTransport::from_config(cfg))
        .await
        .unwrap()
}

async fn call(
    c: &RunningService<rmcp::RoleClient, ClientConfig>,
    tool: &'static str,
    args: Value,
) -> CallToolResult {
    let params = CallToolRequestParams::new(tool).with_arguments(args.as_object().unwrap().clone());
    c.call_tool(params).await.unwrap()
}

fn text(r: &CallToolResult) -> String {
    serde_json::to_string(&r.content).unwrap()
}

#[tokio::test]
async fn mcp_requires_a_token() {
    let (_svc, base) = serve().await;
    let http = reqwest::Client::new();
    let r = http
        .post(format!("{base}/mcp"))
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    let r = http
        .post(format!("{base}/mcp"))
        .header("authorization", "Bearer ab_nope")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    let r = http.get(format!("{base}/healthz")).send().await.unwrap();
    assert_eq!(r.status(), 200);
}

#[tokio::test]
async fn agents_coordinate_through_leases() {
    let (svc, base) = serve().await;
    svc.create_user("alice", "Alice", false).await.unwrap();
    svc.create_user("bob", "Bob", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.add_member("acme", "bob").await.unwrap();
    let (_, alice_tok) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    let (_, bob_tok) = svc
        .create_token("bob", Some("claude-code"), "")
        .await
        .unwrap();

    let alice = connect(&base, &alice_tok).await;
    let bob = connect(&base, &bob_tok).await;

    let info = alice.peer_info().unwrap();
    // The instructions send an agent working in a git repository to the
    // client's pickup and checkpoint, and keep a headless worker off the
    // lease.
    let instructions = info.instructions.as_deref().unwrap_or("");
    for rule in [
        "Do not call claim_task, write_handoff or release_task yourself",
        "Do not call claim_task, write_handoff, release_task or complete_task",
        "call complete_task with a summary",
        "pick that task up before starting, with the client's pickup",
    ] {
        assert!(
            instructions.contains(rule),
            "missing {rule:?}: {instructions}"
        );
    }
    assert_eq!(info.server_info.as_ref().unwrap().name, "autobahn");
    let tools: Vec<String> = alice
        .list_all_tools()
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.name.to_string())
        .collect();
    let all = alice.list_all_tools().await.unwrap();
    for (tool, client_tool) in [
        ("claim_task", "pickup"),
        ("write_handoff", "checkpoint"),
        ("release_task", "checkpoint with release"),
    ] {
        let desc = all
            .iter()
            .find(|t| t.name == tool)
            .and_then(|t| t.description.as_deref())
            .unwrap_or("");
        assert!(
            desc.contains(&format!("autobahn-client's {client_tool}")),
            "{tool}: {desc}"
        );
    }
    for t in [
        "project_brief",
        "claim_task",
        "write_handoff",
        "list_handoffs",
        "write_doc",
        "search_knowledge",
    ] {
        assert!(tools.contains(&t.to_string()), "missing {t}: {tools:?}");
    }

    let who = call(&alice, "whoami", json!({})).await;
    assert_eq!(
        who.structured_content.as_ref().unwrap()["actor"]["display"],
        "alice/claude-code"
    );

    call(
        &alice,
        "create_project",
        json!({ "customer": "acme", "key": "WEB", "name": "Website" }),
    )
    .await;
    let t = call(
        &alice,
        "create_task",
        json!({ "project": "WEB", "title": "Add login", "state": "ready" }),
    )
    .await;
    assert_eq!(t.structured_content.as_ref().unwrap()["ref"], "WEB-1");

    let claimed = call(&alice, "claim_task", json!({ "task": "WEB-1" })).await;
    assert_ne!(claimed.is_error, Some(true), "{}", text(&claimed));

    // Bob's agent is refused, and the refusal says why.
    let refused = call(&bob, "claim_task", json!({ "task": "WEB-1" })).await;
    assert_eq!(refused.is_error, Some(true));
    assert!(
        text(&refused).contains("leased by alice/claude-code"),
        "{}",
        text(&refused)
    );

    call(
        &alice,
        "complete_task",
        json!({ "task": "WEB-1", "summary": "Shipped in PR 4" }),
    )
    .await;
    let brief = call(&bob, "project_brief", json!({ "project": "WEB" })).await;
    let b = brief.structured_content.unwrap();
    assert_eq!(b["counts"]["done"], 1);
    assert_eq!(b["recent_events"][0]["kind"], "task_completed");
    assert_eq!(b["recent_events"][0]["actor"], "alice/claude-code");

    // Handoff between agents of different users: alice's agent releases
    // with a handoff, bob's agent gets it back from claim_task.
    call(
        &alice,
        "create_task",
        json!({ "project": "WEB", "title": "Add logout", "state": "ready" }),
    )
    .await;
    let c = call(
        &alice,
        "claim_task",
        json!({ "task": "WEB-2", "agent": { "agent": "claude-code", "model": "claude-opus-5-5" } }),
    )
    .await;
    assert_eq!(
        c.structured_content.as_ref().unwrap()["latest_handoff"],
        Value::Null
    );
    let rel = call(
        &alice,
        "release_task",
        json!({
            "task": "WEB-2",
            "handoff": {
                "body": "## Left to do\nwire the button",
                "code": { "repo": "git@github.com:acme/web.git", "branch": "logout", "commit": "0123abcd" },
                "agent": { "agent": "claude-code", "model": "claude-opus-5-5", "session_id": "s-9" }
            }
        }),
    )
    .await;
    assert_ne!(rel.is_error, Some(true), "{}", text(&rel));
    let c = call(
        &bob,
        "claim_task",
        json!({ "task": "WEB-2", "agent": { "agent": "codex" } }),
    )
    .await;
    let h = &c.structured_content.as_ref().unwrap()["latest_handoff"];
    assert_eq!(h["body"], "## Left to do\nwire the button");
    assert_eq!(h["author"], "alice/claude-code");
    assert_eq!(h["code"]["commit"], "0123abcd");
    assert_eq!(h["agent"]["session_id"], "s-9");

    // A checkpoint through write_handoff, with the fields flattened.
    let cp = call(
        &bob,
        "write_handoff",
        json!({ "task": "WEB-2", "body": "## Done\nbutton wired" }),
    )
    .await;
    assert_ne!(cp.is_error, Some(true), "{}", text(&cp));
    let l = call(&bob, "list_handoffs", json!({ "task": "WEB-2" })).await;
    let items = &l.structured_content.as_ref().unwrap()["items"];
    assert_eq!(items[0]["body"], "## Done\nbutton wired");
    assert_eq!(items[1]["author"], "alice/claude-code");

    // Bad input comes back as a tool error, not a protocol error.
    let bad = call(
        &bob,
        "write_doc",
        json!({ "project": "WEB", "path": "../x", "title": "t", "body": "b" }),
    )
    .await;
    assert_eq!(bad.is_error, Some(true));
}

/// /metrics is outside the authentication layer: no token, or a
/// non-admin token, gets the text.
#[tokio::test]
async fn metrics_is_public() {
    let (svc, base) = serve().await;
    svc.create_user("bob", "Bob", false).await.unwrap();
    let (_, user) = svc.create_token("bob", None, "").await.unwrap();
    let http = reqwest::Client::new();
    let url = format!("{base}/metrics");
    let anon = http.get(&url).send().await.unwrap();
    assert_eq!(anon.status(), 200);
    assert!(
        anon.text()
            .await
            .unwrap()
            .contains("# TYPE autobahn_attempts_total counter")
    );
    let with_user = http.get(&url).bearer_auth(user).send().await.unwrap();
    assert_eq!(with_user.status(), 200);
    // The rest of the API still needs a token.
    let me = http.get(format!("{base}/api/me")).send().await.unwrap();
    assert_eq!(me.status(), 401);
}

/// After `project-rename`, every MCP tool and JSON API route that takes a
/// project key or a task ref accepts the former key, in any case, and answers
/// with the current one.
#[tokio::test]
async fn former_keys_resolve_over_mcp_and_the_api() {
    let (svc, base) = serve().await;
    svc.create_user("alice", "Alice", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    let (_, tok) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    let alice = connect(&base, &tok).await;
    for (tool, args) in [
        (
            "create_project",
            json!({ "customer": "acme", "key": "WEB", "name": "Web", "summary": "" }),
        ),
        (
            "create_task",
            json!({ "project": "WEB", "title": "t", "body": "", "acceptance": "", "state": "ready" }),
        ),
    ] {
        let r = call(&alice, tool, args).await;
        assert_ne!(r.is_error, Some(true), "{tool}: {}", text(&r));
    }
    svc.rename_project("WEB", "SITE", false).await.unwrap();

    let scope = json!({ "project": "web" });
    for (tool, args) in [
        ("project_brief", json!({ "project": "web" })),
        (
            "update_project",
            json!({ "project": "web", "summary": "renamed" }),
        ),
        ("search_tasks", json!({ "project": "web" })),
        ("get_task", json!({ "task": "web-1" })),
        ("update_task", json!({ "task": "WEB-1", "priority": 1 })),
        (
            "create_task",
            json!({ "project": "web", "title": "u", "body": "", "acceptance": "" }),
        ),
        ("claim_task", json!({ "task": "WEB-1" })),
        ("log_progress", json!({ "task": "web-1", "note": "n" })),
        (
            "write_handoff",
            json!({ "task": "WEB-1", "body": "## Goal\nx" }),
        ),
        (
            "write_doc",
            json!({ "project": "web", "path": "notes", "title": "Notes", "body": "notes", "message": "" }),
        ),
        ("list_docs", scope.clone()),
        ("read_doc", json!({ "project": "web", "path": "notes" })),
        (
            "search_knowledge",
            json!({ "query": "notes", "project": "web" }),
        ),
        ("recent_activity", json!({ "project": "web" })),
        (
            "release_task",
            json!({ "task": "WEB-1", "handoff": { "body": "## Goal\ny" } }),
        ),
        (
            "complete_task",
            json!({ "task": "web-2", "summary": "done" }),
        ),
    ] {
        let r = call(&alice, tool, args).await;
        let t = text(&r);
        assert_ne!(r.is_error, Some(true), "{tool}: {t}");
        assert!(t.contains("SITE"), "{tool}: {t}");
        assert!(!t.contains("WEB-"), "{tool}: {t}");
    }
    for (tool, args) in [
        ("list_handoffs", json!({ "task": "web-1" })),
        ("list_attempts", json!({ "task": "WEB-1" })),
    ] {
        let r = call(&alice, tool, args).await;
        assert_ne!(r.is_error, Some(true), "{tool}: {}", text(&r));
    }

    let http = reqwest::Client::new();
    for path in [
        "/api/projects/web",
        "/api/tasks?project=web&all=true",
        "/api/tasks/web-1",
        "/api/tasks/WEB-1/handoffs",
        "/api/docs?project=web",
        "/api/docs/read?project=web&path=notes",
        "/api/search?q=notes&project=web",
        "/api/activity?project=web",
    ] {
        let r = http
            .get(format!("{base}{path}"))
            .bearer_auth(&tok)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "{path}");
        let body = r.text().await.unwrap();
        assert!(body.contains("SITE"), "{path}: {body}");
    }
}

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;
