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
            ui_exclude_projects: vec![],
            researcher_url: None,
            researcher_token: None,
            web_auth: None,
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

fn event_ids(v: &Value) -> Vec<(i64, String)> {
    v["events"]
        .as_array()
        .unwrap_or_else(|| panic!("no events: {v}"))
        .iter()
        .map(|e| {
            (
                e["id"].as_i64().unwrap(),
                e["project"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

/// The catch_up entry points parse their arguments: RFC 3339 `since`, a
/// comma-separated project list over HTTP, and `after_event`.
#[tokio::test]
async fn catch_up_arguments_reach_the_query() {
    let (svc, base) = serve().await;
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    for key in ["web", "api", "ops"] {
        svc.create_project(&alice, "acme", key, key, "", None)
            .await
            .unwrap();
    }
    let (_, tok) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();

    let http = reqwest::Client::new();
    let get = |q: &str| {
        http.get(format!("{base}/api/catchup?{q}"))
            .bearer_auth(&tok)
            .send()
    };
    let json = |r: reqwest::Response| async move { r.json::<Value>().await.unwrap() };

    let v = json(get("since=1970-01-01T00:00:00Z").await.unwrap()).await;
    assert_eq!(v["since_source"], "explicit");
    let all = event_ids(&v);
    assert_eq!(all.len(), 3, "{all:?}");
    let v = json(
        get("since=1970-01-01T00:00:00Z&projects=WEB,%20ops")
            .await
            .unwrap(),
    )
    .await;
    let projects: Vec<_> = event_ids(&v).into_iter().map(|(_, p)| p).collect();
    assert_eq!(projects, ["WEB", "OPS"]);
    let v = json(get("after_event=0&limit=1").await.unwrap()).await;
    assert_eq!(v["since_source"], "after_event");
    assert_eq!(v["truncated"], true);
    assert_eq!(event_ids(&v), all[..1]);

    let c = connect(&base, &tok).await;
    let r = call(
        &c,
        "catch_up",
        json!({ "since": "1970-01-01T00:00:00Z", "after_event": all[0].0 }),
    )
    .await;
    let v = r.structured_content.clone().expect("structured content");
    assert_eq!(event_ids(&v), all[1..], "{}", text(&r));
    let bad = c
        .call_tool(
            CallToolRequestParams::new("catch_up")
                .with_arguments(json!({ "since": "yesterday" }).as_object().unwrap().clone()),
        )
        .await;
    let refused = match bad {
        Err(_) => true,
        Ok(r) => r.is_error == Some(true),
    };
    assert!(refused, "an unparseable since is refused");
}

/// After `project-rename`, the MCP tools and JSON API GET routes below accept
/// the former key in either case and answer with the current one.
/// `review_attempt` and `POST /api/attempts` are not called here; they resolve
/// the ref through `resolve_task` like the rest.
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
            json!({ "project": "web", "path": "notes", "title": "Notes", "body": "## Details\nnotes body", "message": "" }),
        ),
        ("list_docs", scope.clone()),
        ("read_doc", json!({ "project": "web", "path": "notes" })),
        (
            "search_knowledge",
            json!({ "query": "notes", "project": "web" }),
        ),
        (
            "catch_up",
            json!({ "since": "1970-01-01T00:00:00Z", "projects": ["web"] }),
        ),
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
        if tool == "search_knowledge" {
            let hit = &r.structured_content.as_ref().unwrap()["items"][0];
            assert_eq!(hit["customer"], "acme");
            assert_eq!(hit["project"], "SITE");
            assert_eq!(hit["path"], "notes");
            assert_eq!(hit["title"], "Notes");
            assert_eq!(hit["section_heading"], "Details");
            assert_eq!(hit["section_text"], "notes body");
            assert_eq!(hit["section_truncated"], false);
            assert!(hit["snippet"].as_str().unwrap().contains("[notes]"));
        }
    }
    for (tool, args) in [
        ("list_handoffs", json!({ "task": "web-1" })),
        ("list_attempts", json!({ "task": "WEB-1" })),
        ("attention", json!({ "project": "web" })),
    ] {
        let r = call(&alice, tool, args).await;
        assert_ne!(r.is_error, Some(true), "{tool}: {}", text(&r));
    }
    // catch_up reports the rename itself.
    let r = call(
        &alice,
        "catch_up",
        json!({ "since": "1970-01-01T00:00:00Z", "projects": ["site"] }),
    )
    .await;
    assert!(text(&r).contains("project_renamed"), "{}", text(&r));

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
        "/api/catchup?since=1970-01-01T00:00:00Z&projects=web",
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
    // The attention list can be empty, so only check the former key resolves.
    let r = http
        .get(format!("{base}/api/attention?project=web"))
        .bearer_auth(&tok)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
}

/// After `project-merge`, a ref under the old key answers with the task's
/// new ref over MCP and the JSON API, and not with the destination's own task
/// of that number.
#[tokio::test]
async fn merged_refs_resolve_over_mcp_and_the_api() {
    let (svc, base) = serve().await;
    svc.create_user("alice", "Alice", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    let (actor, tok) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    let alice = connect(&base, &tok).await;
    for (key, titles) in [("NEW", &["n1", "n2"][..]), ("OLD", &["o1", "o2"][..])] {
        svc.create_project(&actor, "acme", key, key, "", None)
            .await
            .unwrap();
        for t in titles {
            let args = json!({ "project": key, "title": t, "body": "", "acceptance": "", "state": "ready" });
            let r = call(&alice, "create_task", args).await;
            assert_ne!(r.is_error, Some(true), "{}", text(&r));
        }
    }
    svc.merge_project("OLD", "NEW", &Default::default())
        .await
        .unwrap();

    for (tool, args) in [
        ("get_task", json!({ "task": "OLD-2", "detail": "full" })),
        ("claim_task", json!({ "task": "old-2" })),
        ("log_progress", json!({ "task": "OLD-2", "note": "n" })),
        ("update_task", json!({ "task": "OLD-2", "priority": 1 })),
        (
            "write_handoff",
            json!({ "task": "OLD-2", "body": "## Goal\nx" }),
        ),
        ("task_usage", json!({ "task": "OLD-2" })),
        ("search_tasks", json!({ "project": "OLD", "query": "o2" })),
        (
            "complete_task",
            json!({ "task": "OLD-2", "summary": "done" }),
        ),
    ] {
        let r = call(&alice, tool, args).await;
        let t = text(&r);
        assert_ne!(r.is_error, Some(true), "{tool}: {t}");
        assert!(t.contains("NEW-4"), "{tool}: {t}");
        assert!(!t.contains("OLD-2"), "{tool}: {t}");
    }
    let r = call(&alice, "get_task", json!({ "task": "OLD-3" })).await;
    assert_eq!(r.is_error, Some(true), "{}", text(&r));

    let http = reqwest::Client::new();
    let get = |path: &str| http.get(format!("{base}{path}")).bearer_auth(&tok).send();
    for (path, title) in [("/api/tasks/OLD-1", "o1"), ("/api/tasks/old-2", "o2")] {
        let r = get(path).await.unwrap();
        assert_eq!(r.status(), 200, "{path}");
        let v: serde_json::Value = r.json().await.unwrap();
        assert_eq!(v["task"]["title"], title, "{path}");
        let want = if title == "o1" { "NEW-3" } else { "NEW-4" };
        assert_eq!(v["task"]["ref"], want, "{path}");
    }
    let v: serde_json::Value = get("/api/tasks/OLD-2/usage")
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["task"], "NEW-4");
    assert_eq!(get("/api/tasks/OLD-3").await.unwrap().status(), 404);
}

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;

#[tokio::test]
async fn workstream_and_label_arguments_reach_the_service() {
    let (svc, base) = serve().await;
    svc.create_user("alice", "Alice", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    let (alice_actor, tok) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    svc.create_project(&alice_actor, "acme", "WEB", "Website", "", None)
        .await
        .unwrap();
    svc.create_project(&alice_actor, "acme", "APP", "App", "", None)
        .await
        .unwrap();
    let c = connect(&base, &tok).await;
    let ok = |r: &CallToolResult| {
        assert_ne!(r.is_error, Some(true), "{}", text(r));
        r.structured_content.clone().unwrap()
    };

    let ws = ok(&call(
        &c,
        "create_workstream",
        json!({ "project": "WEB", "slug": "launch", "name": "Launch", "goal": "Ship it.", "done_condition": "Live." }),
    )
    .await);
    assert_eq!(ws["slug"], "launch");
    assert_eq!(ws["done_condition"], "Live.");
    assert_eq!(ws["state"], "active");
    ok(&call(
        &c,
        "create_workstream",
        json!({ "project": "APP", "slug": "mobile", "name": "Mobile" }),
    )
    .await);

    let t = ok(&call(
        &c,
        "create_task",
        json!({ "project": "WEB", "title": "a", "workstream": "launch", "labels": ["bug"] }),
    )
    .await);
    assert_eq!(t["workstream"], "launch");
    assert_eq!(t["labels"], json!(["bug"]));
    ok(&call(&c, "create_task", json!({ "project": "WEB", "title": "b" })).await);

    let t = ok(&call(
        &c,
        "update_task",
        json!({ "task": "WEB-2", "workstream": "launch", "labels": ["perf", "docs"] }),
    )
    .await);
    assert_eq!(t["labels"], json!(["docs", "perf"]));

    let refused = call(
        &c,
        "update_task",
        json!({ "task": "WEB-2", "workstream": "mobile" }),
    )
    .await;
    assert_eq!(refused.is_error, Some(true));
    assert!(
        text(&refused).contains("belongs to project APP"),
        "{}",
        text(&refused)
    );

    let got = ok(&call(&c, "get_task", json!({ "task": "WEB-2" })).await);
    assert_eq!(got["task"]["workstream"], "launch");
    assert_eq!(got["task"]["labels"], json!(["docs", "perf"]));

    let found = ok(&call(
        &c,
        "search_tasks",
        json!({ "project": "WEB", "workstream": "launch", "label": "perf" }),
    )
    .await);
    let refs: Vec<&str> = found["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["ref"].as_str().unwrap())
        .collect();
    assert_eq!(refs, vec!["WEB-2"]);

    let upd = ok(&call(
        &c,
        "update_workstream",
        json!({ "project": "WEB", "workstream": "launch", "state": "paused", "done_condition": "" }),
    )
    .await);
    assert_eq!(upd["state"], "paused");
    assert_eq!(upd["done_condition"], Value::Null);

    let listed = ok(&call(&c, "list_workstreams", json!({ "project": "WEB" })).await);
    assert_eq!(listed["items"][0]["slug"], "launch");
    assert_eq!(listed["items"][0]["open_tasks"], 2);
    assert_eq!(listed["items"][0]["done_tasks"], 0);
    let none = ok(&call(
        &c,
        "list_workstreams",
        json!({ "project": "WEB", "state": "active" }),
    )
    .await);
    assert_eq!(none["items"], json!([]));

    let brief = ok(&call(&c, "project_brief", json!({ "project": "WEB" })).await);
    assert_eq!(brief["by_workstream"], json!([]));
    assert_eq!(
        brief["paused_workstreams"][0]["workstream"]["slug"],
        "launch"
    );
    let open: Vec<&str> = brief["open_tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["ref"].as_str().unwrap())
        .collect();
    assert_eq!(open.len(), 2);
    let mut grouped: Vec<&str> = brief["paused_workstreams"][0]["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r.as_str().unwrap())
        .collect();
    let mut open_sorted = open.clone();
    open_sorted.sort();
    grouped.sort();
    assert_eq!(grouped, open_sorted, "groups hold refs into open_tasks");
}

#[tokio::test]
async fn search_knowledge_sources_work_over_mcp_and_http_api() {
    let (svc, base) = serve().await;
    svc.create_user("alice", "Alice", false).await.unwrap();
    svc.create_user("bob", "Bob", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.add_member("acme", "bob").await.unwrap();
    let (alice_actor, tok) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    let (bob_actor, _) = svc.create_token("bob", Some("reviewer"), "").await.unwrap();
    svc.create_project(&alice_actor, "acme", "WEB", "Website", "", None)
        .await
        .unwrap();

    let c = connect(&base, &tok).await;
    // Write a doc, a task handoff, and a review finding all sharing `mcp_source_token`.
    let r = call(
        &c,
        "write_doc",
        json!({
            "project": "WEB",
            "path": "notes/src",
            "title": "Source Doc",
            "body": "## Info\nmcp_source_token in doc",
            "message": ""
        }),
    )
    .await;
    assert_ne!(r.is_error, Some(true), "{}", text(&r));

    let r = call(
        &c,
        "create_task",
        json!({ "project": "WEB", "title": "Handoff Task", "body": "", "acceptance": "", "state": "ready" }),
    )
    .await;
    assert_ne!(r.is_error, Some(true), "{}", text(&r));
    let r = call(&c, "claim_task", json!({ "task": "WEB-1" })).await;
    assert_ne!(r.is_error, Some(true), "{}", text(&r));
    let r = call(
        &c,
        "write_handoff",
        json!({ "task": "WEB-1", "body": "## Decisions\nmcp_source_token in handoff" }),
    )
    .await;
    assert_ne!(r.is_error, Some(true), "{}", text(&r));

    let r = call(
        &c,
        "create_task",
        json!({ "project": "WEB", "title": "Review Task", "body": "", "acceptance": "", "state": "ready" }),
    )
    .await;
    assert_ne!(r.is_error, Some(true), "{}", text(&r));
    let r = call(&c, "claim_task", json!({ "task": "WEB-2" })).await;
    assert_ne!(r.is_error, Some(true), "{}", text(&r));
    let attempt = svc
        .record_attempt(
            &alice_actor,
            &autobahn_server::model::NewAttempt {
                task: "WEB-2".into(),
                agent: autobahn_server::model::AgentInfo {
                    agent: "claude-code".into(),
                    model: Some("m".into()),
                    session_id: None,
                    machine: None,
                },
                worker: None,
                outcome: autobahn_server::model::AttemptOutcome::Succeeded,
                error: None,
                base_commit: "1111111".into(),
                code: None,
                handoff_id: None,
                duration_ms: None,
                prompt: "p".into(),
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
            },
        )
        .await
        .unwrap();
    svc.review_attempt(
        &bob_actor,
        "WEB-2",
        &attempt.id,
        &autobahn_server::model::NewReview {
            agent: Some(autobahn_server::model::AgentInfo {
                agent: "reviewer".into(),
                model: Some("m".into()),
                session_id: None,
                machine: None,
            }),
            verdict: autobahn_server::model::Verdict::Reject,
            findings: vec!["mcp_source_token in review".into()],
            claims: vec![],
            corrected_handoff: None,
            corrected_by: None,
            prompt_template: None,
            prompt_template_version: None,
            usage: None,
            usage_window: None,
            usage_omitted: None,
        },
    )
    .await
    .unwrap();

    // MCP default returns all 3 sources.
    let all = call(
        &c,
        "search_knowledge",
        json!({ "query": "mcp_source_token", "project": "WEB" }),
    )
    .await;
    assert_ne!(all.is_error, Some(true), "{}", text(&all));
    let items = all.structured_content.as_ref().unwrap()["items"]
        .as_array()
        .unwrap();
    assert_eq!(items.len(), 3, "{items:?}");

    // MCP with sources = ["doc"] returns only the doc hit.
    let docs_only = call(
        &c,
        "search_knowledge",
        json!({ "query": "mcp_source_token", "project": "WEB", "sources": ["doc"] }),
    )
    .await;
    assert_ne!(docs_only.is_error, Some(true), "{}", text(&docs_only));
    let doc_items = docs_only.structured_content.as_ref().unwrap()["items"]
        .as_array()
        .unwrap();
    assert_eq!(doc_items.len(), 1, "{doc_items:?}");
    assert_eq!(doc_items[0]["source"], "doc");
    assert_eq!(doc_items[0]["path"], "notes/src");

    // HTTP API `/api/search` supports `sources=handoff,review` and rejects unknown source with 400.
    let http = reqwest::Client::new();
    let resp = http
        .get(format!(
            "{base}/api/search?q=mcp_source_token&project=WEB&sources=handoff,review"
        ))
        .bearer_auth(&tok)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    let arr = body.as_array().unwrap();
    assert_eq!(arr.len(), 2, "{arr:?}");
    assert!(arr.iter().all(|h| h["source"] != "doc"));

    let bad = http
        .get(format!(
            "{base}/api/search?q=mcp_source_token&sources=bogus"
        ))
        .bearer_auth(&tok)
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 400);
}

/// The result of a call that must succeed.
async fn ok(
    c: &RunningService<rmcp::RoleClient, ClientConfig>,
    tool: &'static str,
    args: Value,
) -> Value {
    let r = call(c, tool, args).await;
    assert_ne!(r.is_error, Some(true), "{tool}: {}", text(&r));
    r.structured_content.unwrap()
}

/// alice's own login, her interactive agent and her worker, in the project
/// NW of the invented customer northwind.
async fn memory_clients(
    svc: &Service,
    base: &str,
) -> [RunningService<rmcp::RoleClient, ClientConfig>; 3] {
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    svc.create_customer(None, "northwind", "Northwind")
        .await
        .unwrap();
    svc.add_member("northwind", "alice").await.unwrap();
    svc.create_project(&alice, "northwind", "NW", "NW", "", None)
        .await
        .unwrap();
    let worker = autobahn_server::service::ActorSettings {
        can_accept: false,
        ..Default::default()
    };
    let (_, person) = svc.create_token("alice", None, "").await.unwrap();
    let (_, lead) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    let (_, worker) = svc
        .create_token_with("alice", Some("pi"), "", worker)
        .await
        .unwrap();
    [
        connect(base, &person).await,
        connect(base, &lead).await,
        connect(base, &worker).await,
    ]
}

#[tokio::test]
async fn no_memory_write_tool_returns_the_body() {
    let (svc, base) = serve().await;
    let [person, lead, worker] = memory_clients(&svc, &base).await;

    // By type: no field of either result is called body.
    for schema in [
        schemars::schema_for!(autobahn_server::model::MemoryAck),
        schemars::schema_for!(autobahn_server::model::MemoryReviewAck),
    ] {
        let schema = schema.as_value().to_string();
        assert!(schema.contains("\"updated_at\""), "{schema}");
        assert!(!schema.contains("\"body\""), "{schema}");
    }

    // By text, for every action and both outcomes of a write.
    let write = |description: &str, body: &str| {
        json!({
            "scope": "project", "project": "NW", "mem_type": "project",
            "description": description, "body": body,
            "source_kind": "conversation", "source_ref": "session:1",
        })
    };
    let quiet = |tool: &str, v: &Value| {
        let t = v.to_string();
        assert!(v.get("body").is_none(), "{tool}: {t}");
        assert!(!t.contains("bodytext"), "{tool}: {t}");
    };
    let active = ok(
        &lead,
        "write_memory",
        write("Staging runs on quokka", "bodytext one"),
    )
    .await;
    quiet("write_memory", &active);
    assert_eq!(active["status"], "active");
    assert_eq!(active["authority"], "agent");
    assert_eq!(active["description"], "Staging runs on quokka");
    let overlapping = ok(
        &lead,
        "write_memory",
        write(
            "Staging runs on quokka since the numbat migration",
            "bodytext of the second memory",
        ),
    )
    .await;
    quiet("write_memory", &overlapping);
    assert_eq!(
        overlapping["possible_conflicts"][0]["id"], active["id"],
        "{overlapping}"
    );
    let proposed = ok(
        &worker,
        "write_memory",
        write("Wombat needs a warm cache", "bodytext three"),
    )
    .await;
    quiet("write_memory", &proposed);
    assert_eq!(proposed["status"], "proposed");

    let id = &proposed["id"];
    let accept = json!({
        "id": id, "action": "accept", "updated_at": proposed["updated_at"],
        "body": "bodytext four",
    });
    let accepted = ok(&lead, "review_memory", accept).await;
    quiet("accept", &accepted);
    assert_eq!(accepted["status"], "active");
    for (action, reason, status) in [
        ("flag_stale", Some("The cache moved"), "active"),
        ("verify", None, "active"),
        ("retract", Some("No longer true"), "retracted"),
    ] {
        let args = json!({ "id": id, "action": action, "reason": reason });
        let r = ok(&lead, "review_memory", args).await;
        quiet(action, &r);
        assert_eq!(r["status"], status, "{action}");
        assert_eq!(r["needs_verification"], action == "flag_stale");
    }

    // An owner rule from the agent waits for the person.
    let mut rule = write("Deploys happen on Tuesdays", "bodytext five");
    rule["authority"] = json!("owner");
    let rule = ok(&lead, "write_memory", rule).await;
    assert_eq!(rule["status"], "proposed");
    let accept = json!({
        "id": rule["id"], "action": "accept", "updated_at": rule["updated_at"],
    });
    let refused = call(&lead, "review_memory", accept.clone()).await;
    assert_eq!(refused.is_error, Some(true), "{}", text(&refused));
    assert!(text(&refused).contains("human actor"), "{}", text(&refused));
    let accepted = ok(&person, "review_memory", accept).await;
    quiet("accept", &accepted);
    assert_eq!(accepted["status"], "active");

    // The text is there for get_memory.
    let m = ok(&lead, "get_memory", json!({ "id": id })).await;
    assert_eq!(m["body"], "bodytext four");
}

#[tokio::test]
async fn get_memory_over_mcp_takes_detail_and_include_chain() {
    let (svc, base) = serve().await;
    let [_, lead, _] = memory_clients(&svc, &base).await;
    let write = |description: &str, replaces: Option<&Value>| {
        json!({
            "scope": "customer", "customer": "northwind", "mem_type": "reference",
            "description": description, "body": "A body.",
            "source_kind": "conversation", "source_ref": "session:1",
            "supersedes_id": replaces,
        })
    };
    let old = ok(&lead, "write_memory", write("Old dashboard", None)).await;
    let new = ok(
        &lead,
        "write_memory",
        write("New dashboard", Some(&old["id"])),
    )
    .await;
    assert_eq!(new["supersedes_id"], old["id"]);

    let m = ok(&lead, "get_memory", json!({ "id": old["id"] })).await;
    assert_eq!(m["status"], "superseded");
    assert_eq!(m["current_id"], new["id"]);
    assert_eq!(m["replacement"]["description"], "New dashboard");
    assert_eq!(m["supersedes"], Value::Null);
    assert!(m.get("events_total").is_none(), "{m}");
    assert_eq!(m["source"]["kind"], "conversation");

    let args = json!({ "id": new["id"], "include_chain": false });
    let m = ok(&lead, "get_memory", args).await;
    for field in ["current_id", "supersedes", "replacement"] {
        assert!(m.get(field).is_none(), "{field}: {m}");
    }
    assert_eq!(
        m["supersedes_id"], old["id"],
        "the memory's own field stays"
    );

    // 2 events from the write, then 12.
    for _ in 0..12 {
        let args = json!({ "id": new["id"], "action": "verify" });
        ok(&lead, "review_memory", args).await;
    }
    let count = |m: &Value| m["events"].as_array().unwrap().len();
    let m = ok(&lead, "get_memory", json!({ "id": new["id"] })).await;
    assert_eq!(count(&m), 14);
    let last = m["events"][13]["id"].clone();
    let args = json!({ "id": new["id"], "detail": "brief" });
    let m = ok(&lead, "get_memory", args).await;
    assert_eq!((count(&m), &m["events_total"]), (10, &json!(14)));
    assert_eq!(m["events"][9]["id"], last, "the newest are kept");
    assert_eq!(m["body"], "A body.");
}

/// The new arguments reach the search, and a call without them gets the
/// fields it got before on every other source.
#[tokio::test]
async fn search_knowledge_takes_the_memory_arguments_over_mcp() {
    let (svc, base) = serve().await;
    let [_, lead, worker] = memory_clients(&svc, &base).await;
    let doc = json!({
        "project": "NW", "path": "notes", "title": "Notes", "body": "## A\nquokka",
    });
    ok(&lead, "write_doc", doc).await;
    for (client, description) in [(&lead, "Quokka is active"), (&worker, "A quokka waits")] {
        let args = json!({
            "scope": "project", "project": "NW", "mem_type": "project",
            "description": description, "body": "A body.",
            "source_kind": "conversation", "source_ref": "session:1",
            "allow_similar": true,
        });
        ok(client, "write_memory", args).await;
    }
    let search = async |args: Value| -> Vec<Value> {
        let v = ok(&lead, "search_knowledge", args).await;
        v["items"].as_array().unwrap().clone()
    };
    let titles = |items: &[Value]| -> Vec<String> {
        items
            .iter()
            .map(|h| h["title"].as_str().unwrap().to_string())
            .collect()
    };

    let items = search(json!({ "query": "quokka", "project": "NW" })).await;
    assert_eq!(titles(&items), ["Notes", "Quokka is active"]);
    let mut fields: Vec<&String> = items[0].as_object().unwrap().keys().collect();
    fields.sort();
    assert_eq!(
        fields,
        [
            "customer",
            "path",
            "project",
            "section_heading",
            "section_text",
            "section_truncated",
            "snippet",
            "source",
            "title"
        ]
    );

    let args = json!({
        "sources": ["memory"], "project": "NW", "status": ["active", "proposed"],
        "author": "alice/pi", "tainted": false, "scope": "project",
        "mem_type": "project", "detail": "full", "limit": 5,
    });
    let items = search(args).await;
    assert_eq!(titles(&items), ["A quokka waits"]);
    assert_eq!(items[0]["memory"]["status"], "proposed");
    assert_eq!(items[0]["memory"]["body"], "A body.");
    let items = search(json!({ "sources": ["memory"] })).await;
    assert_eq!(titles(&items), ["Quokka is active"]);
    assert!(items[0]["memory"].get("body").is_none(), "{items:?}");
    assert!(search(json!({ "stale_only": true })).await.is_empty());
    let items = search(json!({ "sources": ["memory"], "repo": "o/r" })).await;
    assert!(items.is_empty());

    for args in [
        json!({ "project": "NW" }),
        json!({ "query": "quokka", "sources": ["doc"], "tainted": true }),
    ] {
        let r = call(&lead, "search_knowledge", args).await;
        assert_eq!(r.is_error, Some(true), "{}", text(&r));
    }

    // HTTP `/api/search` accepts `sources=memory` and returns memory hits.
    let (_, http_tok) = svc.create_token("alice", Some("http"), "").await.unwrap();
    let resp = reqwest::Client::new()
        .get(format!(
            "{base}/api/search?q=quokka&project=NW&sources=memory"
        ))
        .bearer_auth(&http_tok)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    let arr = body.as_array().unwrap();
    assert_eq!(titles(arr), ["Quokka is active"]);
    assert_eq!(arr[0]["source"], "memory");
    assert_eq!(arr[0]["memory"]["status"], "active");
}

/// A worker that claimed its task with `suppress_memories` gets no text of
/// a memory from any tool that can return one.
#[tokio::test]
async fn no_tool_returns_a_memory_to_a_worker_that_hides_them() {
    let (svc, base) = serve().await;
    let [person, lead, worker] = memory_clients(&svc, &base).await;
    let write = |description: &str, body: &str| {
        json!({
            "scope": "project", "project": "NW", "mem_type": "project",
            "description": description, "body": body,
            "source_kind": "conversation", "source_ref": "session:1",
        })
    };
    let mut rule = write(
        "Quokka deploys need a ticket",
        "Quokka deploys need a ticket number in the title.",
    );
    rule["mem_type"] = json!("feedback");
    rule["authority"] = json!("owner");
    let rule = ok(&person, "write_memory", rule).await;
    assert_eq!(rule["status"], "active");
    let fact = write(
        "Quokka exporter port",
        "The quokka exporter listens on port 9187 of the staging host.",
    );
    let active = ok(&lead, "write_memory", fact.clone()).await;
    let waiting = write("Quokka cache", "The cache on the numbat is cold.");
    let waiting = ok(&worker, "write_memory", waiting).await;
    assert_eq!(waiting["status"], "proposed");

    let task = json!({ "project": "NW", "title": "Exporter", "state": "ready" });
    let task = ok(&lead, "create_task", task).await;
    let reference = task["ref"].clone();
    let near = write(
        "Exporter port of staging",
        "The exporter listens on port 9187 of the staging host.",
    );
    let calls = [
        ("whoami", json!({})),
        ("list_projects", json!({})),
        (
            "project_brief",
            json!({ "project": "NW", "detail": "full" }),
        ),
        ("project_brief", json!({ "project": "NW" })),
        ("attention", json!({})),
        (
            "catch_up",
            json!({ "projects": ["NW"], "since": "2020-01-01T00:00:00Z" }),
        ),
        ("get_task", json!({ "task": reference, "detail": "full" })),
        (
            "search_knowledge",
            json!({ "query": "quokka", "detail": "full" }),
        ),
        (
            "search_knowledge",
            json!({ "sources": ["memory"], "status": ["active", "proposed"], "detail": "full" }),
        ),
        ("get_memory", json!({ "id": rule["id"] })),
        ("get_memory", json!({ "id": active["id"] })),
        ("get_memory", json!({ "id": waiting["id"] })),
        (
            "review_memory",
            json!({ "id": active["id"], "action": "verify" }),
        ),
        ("write_memory", near),
    ];
    let quokkas = async |client: &RunningService<rmcp::RoleClient, ClientConfig>| {
        let mut named = vec![];
        for (tool, args) in &calls {
            let r = call(client, tool, args.clone()).await;
            let all = format!("{} {:?}", text(&r), r.structured_content);
            let refuses = ["get_memory", "review_memory", "write_memory"];
            assert!(r.is_error != Some(true) || refuses.contains(tool), "{all}");
            if all.to_lowercase().contains("quokka") {
                named.push(*tool);
            }
        }
        named
    };

    let claim = json!({ "task": reference, "suppress_memories": true });
    ok(&worker, "claim_task", claim).await;
    assert_eq!(quokkas(&worker).await, Vec::<&str>::new());

    // The same calls do return them to the lead, and to the worker once it
    // gives the task back, so the list above is able to fail.
    let seen = [
        "project_brief",
        "project_brief",
        "attention",
        "search_knowledge",
        "search_knowledge",
        "get_memory",
        "get_memory",
        "get_memory",
        "write_memory",
    ];
    let of_lead = quokkas(&lead).await;
    for tool in seen {
        assert!(of_lead.contains(&tool), "{tool}: {of_lead:?}");
    }
    ok(&worker, "release_task", json!({ "task": reference })).await;
    let after = quokkas(&worker).await;
    assert!(after.contains(&"search_knowledge"), "{after:?}");

    let brief = ok(&lead, "project_brief", json!({ "project": "NW" })).await;
    assert_eq!(brief["memories"][0]["id"], rule["id"], "{brief}");
    assert_eq!(brief["memories"][0]["authority"], "owner");
    assert!(brief["memories"][0].get("body").is_none(), "{brief}");
    let args = json!({ "project": "NW", "detail": "full" });
    let brief = ok(&lead, "project_brief", args).await;
    assert!(brief["memories"][0]["body"].is_string(), "{brief}");
    let items = ok(&lead, "attention", json!({ "project": "NW" })).await;
    let item = &items["items"][0];
    assert_eq!(item["kind"], "proposed_memory", "{items}");
    assert_eq!(item["memories"][0], waiting["id"]);
    assert!(item.get("task").is_none(), "{items}");
}

/// AB-5349: `register_client` takes `budget`, and ignores a field it does
/// not know, on the MCP tool and the REST route alike. That is what lets a
/// newer client register with a server older than its fields: this server
/// is older than `a_later_field`, as one before AB-5349 is older than
/// `budget`.
#[tokio::test]
async fn register_client_takes_a_budget_and_ignores_unknown_fields() {
    let (svc, base) = serve().await;
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    svc.create_user("bob", "Bob", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.add_member("acme", "bob").await.unwrap();
    svc.create_project(&alice, "acme", "WEB", "Web", "", None)
        .await
        .unwrap();
    let (_, tok) = svc
        .create_token("alice", Some("autobahn-client"), "")
        .await
        .unwrap();
    let (_, bob_tok) = svc
        .create_token("bob", Some("claude-code"), "")
        .await
        .unwrap();
    let budget = json!({
        "at": "2026-12-25T00:00:00Z",
        "subscriptions": [{
            "name": "team-max", "vendor": "claude", "automatic_share": 0.5,
            "pacing": "linear", "burn_window_hours": 12.0, "burn_share": 1.0,
            "state": "under", "phase": "paced", "used_percent": 10.0,
            "allowed_percent": 28.6, "workers": [], "leads": true,
            "lead_projects": ["WEB"], "a_later_field": {"x": 1},
        }],
        "a_later_field": true,
    });
    let c = connect(&base, &tok).await;
    let r = call(
        &c,
        "register_client",
        json!({
            "client": "c1", "display": "mac-studio", "version": "0.1.40",
            "lead_projects": ["WEB"], "budget": budget, "a_later_field": [1, 2],
        }),
    )
    .await;
    assert_ne!(r.is_error, Some(true), "{}", text(&r));
    let out = r.structured_content.unwrap();
    assert_eq!(out["budget"]["subscriptions"][0]["name"], "team-max");
    assert!(
        out["budget"]["subscriptions"][0]
            .get("a_later_field")
            .is_none()
    );

    // An older client's registration, with no budget, still registers.
    let r = call(
        &c,
        "register_client",
        json!({"client": "c2", "display": "linux-box", "version": "0.1.30",
               "lead_projects": ["WEB"]}),
    )
    .await;
    assert_ne!(r.is_error, Some(true), "{}", text(&r));
    assert!(r.structured_content.unwrap().get("budget").is_none());

    // list_clients: the owner reads the budget, bob (who shares WEB) not.
    // A list comes back as text content, not structured content.
    let body = |r: &CallToolResult| -> Value {
        let content = serde_json::to_value(&r.content).unwrap();
        serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap()
    };
    let r = call(&c, "list_clients", json!({"project": "WEB"})).await;
    let list = body(&r);
    let c1 = |v: &Value| {
        v["items"]
            .as_array()
            .or(v.as_array())
            .unwrap()
            .iter()
            .find(|x| x["id"] == "c1")
            .cloned()
            .unwrap()
    };
    assert_eq!(c1(&list)["budget"]["subscriptions"][0]["state"], "under");
    let bob = connect(&base, &bob_tok).await;
    let r = call(&bob, "list_clients", json!({"project": "WEB"})).await;
    let seen = c1(&body(&r));
    assert!(seen.get("budget").is_none(), "{seen}");

    // The REST route, the same.
    let resp = reqwest::Client::new()
        .put(format!("{base}/api/clients/c3"))
        .bearer_auth(&tok)
        .json(
            &json!({"display": "box", "version": "0.1.40", "budget": budget,
                      "another_later_field": "x"}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let v: Value = resp.json().await.unwrap();
    assert_eq!(v["budget"]["subscriptions"][0]["name"], "team-max");
}
