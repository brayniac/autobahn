//! The read-only web UI (AB-6) through the real router: each page renders
//! from the service layer, hidden projects stay hidden (including after a
//! rename), a disallowed Host is refused, raw HTML from a task body or a
//! handoff is escaped, and no page accepts a write.

use autobahn_server::api;
use autobahn_server::clock::Clock;
use autobahn_server::model::{
    AgentInfo, AttemptOutcome, NewAttempt, NewHandoff, NewReview, ProjectStatus, TaskState, Verdict,
};
use autobahn_server::service::{ActorSettings, DocScope, NewTask, Service};

const XSS_BODY: &str = "Steps:\n\n<script>alert('body')</script>\n\n\
    inline <img src=x onerror=alert(1)> and [click](javascript:alert(2))";

/// HTML put in user-written titles and names; each must render escaped.
/// askama escapes `<` as `&#60;` and `>` as `&#62;`.
const T_TASK: &str = "<u>t-task</u>";
const T_PROPOSED: &str = "<u>t-proposed</u>";
const T_WORKSTREAM: &str = "<u>t-ws</u>";
const T_DOC: &str = "<u>t-doc</u>";

/// The WEB project's summary: markdown that the About page must render as
/// markup, and raw HTML that must render escaped.
const WEB_SUMMARY: &str = "The **main** site.\n\n- one item\n- <script>alert('summary')</script>";
/// What `/p/WEB` must not show once the summary moved to `/p/WEB/about`.
const NOT_ON_THE_PROJECT_PAGE: [&str; 2] = ["The **main** site", "<strong>main</strong>"];

fn escaped(s: &str) -> String {
    s.replace('<', "&#60;").replace('>', "&#62;")
}

struct World {
    base: String,
    svc: Service,
    /// A valid bearer token (alice/pi).
    token: String,
}

async fn task(svc: &Service, who: &autobahn_server::model::Actor, t: NewTask) -> String {
    svc.create_task(who, t).await.unwrap().reference
}

/// Customer acme with WEB (visible) and SECRET (hidden), customer globex
/// with OPS, which alice cannot see but the UI's viewer can. Hosts:
/// `autobahn.internal` is allowed. Hidden: SECRET.
async fn world(ui_exclude: &[&str]) -> World {
    let svc = Service::open("sqlite::memory:").await.unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    let bob = svc.create_user("bob", "Bob", true).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.create_customer(None, "globex", "Globex").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.add_member("acme", "bob").await.unwrap();
    svc.create_project(&alice, "acme", "WEB", "Website", WEB_SUMMARY, None)
        .await
        .unwrap();
    svc.create_project(&alice, "acme", "SECRET", "Hush", "", None)
        .await
        .unwrap();
    svc.create_project(&bob, "globex", "OPS", "Operations", "", None)
        .await
        .unwrap();
    // `lead.enabled` defaults to true, which leaves `review` and
    // `open_questions` out of the attention feed (AB-3790). These fixtures
    // model projects a person runs.
    for (who, key) in [(&alice, "WEB"), (&alice, "SECRET"), (&bob, "OPS")] {
        svc.update_project(
            who,
            key,
            None,
            None,
            None,
            None,
            None,
            Some(&autobahn_server::service::clients::LeadSettingsUpdate {
                enabled: Some(false),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
    }
    let (finder, _) = svc
        .create_token_with(
            "alice",
            Some("finder"),
            "",
            ActorSettings {
                held: true,
                can_accept: false,
                can_claim: false,
            },
        )
        .await
        .unwrap();
    let (worker, token) = svc.create_token("alice", Some("pi"), "").await.unwrap();

    let web1 = task(
        &svc,
        &alice,
        NewTask {
            project: "WEB".into(),
            title: format!("Fix the login form {T_TASK}"),
            body: XSS_BODY.into(),
            acceptance: "Login **works**".into(),
            priority: Some(1),
            state: Some(TaskState::Ready),
            labels: vec!["bug".into()],
            ..Default::default()
        },
    )
    .await;
    assert_eq!(web1, "WEB-1");
    task(
        &svc,
        &finder,
        NewTask {
            project: "WEB".into(),
            title: format!("Read the caching paper {T_PROPOSED}"),
            body: "A paper on adaptive caching that applies to the site.".into(),
            ..Default::default()
        },
    )
    .await;
    task(
        &svc,
        &finder,
        NewTask {
            project: "SECRET".into(),
            title: "hidden-proposed-title".into(),
            body: "hidden-proposed-body".into(),
            ..Default::default()
        },
    )
    .await;
    task(
        &svc,
        &alice,
        NewTask {
            project: "SECRET".into(),
            title: "hidden-task-title".into(),
            state: Some(TaskState::Ready),
            ..Default::default()
        },
    )
    .await;
    task(
        &svc,
        &bob,
        NewTask {
            project: "OPS".into(),
            title: "Rotate the certificates".into(),
            state: Some(TaskState::Blocked),
            ..Default::default()
        },
    )
    .await;

    svc.create_workstream(
        &alice,
        autobahn_server::service::NewWorkstream {
            project: "WEB".into(),
            slug: "login".into(),
            name: format!("Login {T_WORKSTREAM}"),
            goal: "a working login".into(),
            done_condition: None,
            state: None,
        },
    )
    .await
    .unwrap();

    svc.claim_task(&worker, "WEB-1", None, None).await.unwrap();
    svc.write_handoff(
        &worker,
        "WEB-1",
        &NewHandoff {
            body: "# Goal\n\nFix it.\n\n## Done\n\n- added `validate()`\n\n<iframe src=\"https://evil.example\"></iframe>".into(),
            code: None,
            agent: None,
        },
    )
    .await
    .unwrap();
    let attempt = svc
        .record_attempt(
            &worker,
            &NewAttempt {
                job_id: None,
                served_models: None,
                agent_session_id: None,
                task: "WEB-1".into(),
                agent: AgentInfo {
                    agent: "pi".into(),
                    model: Some("m1".into()),
                    ..Default::default()
                },
                worker: Some("pi-local".into()),
                outcome: AttemptOutcome::Succeeded,
                error: None,
                base_commit: "93d4dfc".into(),
                code: None,
                handoff_id: None,
                duration_ms: Some(61_000),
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
            },
        )
        .await
        .unwrap();
    svc.review_attempt(
        &bob,
        "WEB-1",
        &attempt.id,
        &NewReview {
            usage_window: None,
            usage_omitted: None,
            verdict: Verdict::Reject,
            findings: vec!["the form still <b>fails</b> on empty input".into()],
            agent: Some(AgentInfo {
                agent: "claude-code".into(),
                model: Some("m2".into()),
                ..Default::default()
            }),
            ..serde_json::from_value(
                serde_json::json!({"verdict": "reject", "findings": ["wrong"]}),
            )
            .unwrap()
        },
    )
    .await
    .unwrap();

    let doc_title = format!("Deploying the site {T_DOC}");
    for (project, path, title, body) in [
        (
            "WEB",
            "runbooks/deploy",
            doc_title.as_str(),
            "Run `make deploy`.\n\n<script>alert('doc')</script>",
        ),
        ("SECRET", "plans", "hidden-doc-title", "hidden"),
    ] {
        svc.write_doc(
            &alice,
            &DocScope {
                customer: None,
                project: Some(project.into()),
            },
            path,
            title,
            body,
            "",
            None,
        )
        .await
        .unwrap();
    }

    let app = api::router(
        svc.clone(),
        api::Config {
            allowed_hosts: vec!["autobahn.internal".into()],
            metrics_exclude_projects: vec![],
            ui_exclude_projects: ui_exclude.iter().map(|s| s.to_string()).collect(),
            researcher_url: None,
            researcher_token: None,
            web_auth: None,
        },
    );
    let base = listen(app).await;
    World { base, svc, token }
}

/// Listen on a random port and return its address; the server task runs for
/// the rest of the test.
async fn listen(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

async fn get_with(base: &str, path: &str, host: Option<&str>) -> (u16, String) {
    let mut r = reqwest::Client::new().get(format!("{base}{path}"));
    if let Some(h) = host {
        r = r.header("host", h);
    }
    let resp = r.send().await.unwrap();
    let status = resp.status().as_u16();
    (status, resp.text().await.unwrap())
}

async fn page(w: &World, path: &str) -> String {
    let (status, body) = get_with(&w.base, path, None).await;
    assert_eq!(status, 200, "{path}: {body}");
    body
}

fn assert_no_hidden(path: &str, body: &str) {
    for s in [
        "SECRET",
        "hidden-task-title",
        "hidden-proposed",
        "hidden-doc-title",
    ] {
        assert!(!body.contains(s), "{path} shows {s}: {body}");
    }
}

const PAGES: [&str; 11] = [
    "/",
    "/inbox",
    "/inbox/token",
    "/leads",
    "/accounts",
    "/pipeline",
    "/activity",
    "/p/WEB",
    "/p/WEB/about",
    "/t/WEB-1",
    "/d/WEB/runbooks/deploy",
];

#[tokio::test]
async fn overview_lists_visible_projects_with_counts() {
    let w = world(&["SECRET"]).await;
    let body = page(&w, "/").await;
    for want in ["WEB", "Website", "OPS", "Operations", "globex"] {
        assert!(body.contains(want), "{want} missing: {body}");
    }
    assert_no_hidden("/", &body);
    // WEB: one in progress and one proposed task, which is in the inbox,
    // not the backlog. It is not a research flag.
    let row = overview_row(&body, "WEB");
    let counts: Vec<i64> = [
        "backlog",
        "ready",
        "in_progress",
        "review",
        "blocked",
        "proposed",
        "research_flags",
        "attention",
    ]
    .iter()
    .map(|f| row[f].as_i64().unwrap_or_else(|| panic!("{f}: {row}")))
    .collect();
    assert_eq!(counts, [0, 0, 1, 0, 0, 1, 0, 1], "{row}");
    // The heatmaps are drawn by the app's own bundle, not the vendored scripts.
    assert!(!body.contains("/static/"), "{body}");
    // The page is the Svelte shell, and `/overview.json` is its data.
    let json = json_and_shell(&w, "/", "/overview.json").await;
    assert_eq!(json, overview_data(&body));
}

#[tokio::test]
async fn project_page_shows_board_workstreams_activity_and_docs() {
    let w = world(&["SECRET"]).await;
    let body = page(&w, "/p/WEB?view=board").await;
    let data = page_data("/p/WEB?view=board", &body);
    assert_eq!(data["key"], "WEB");
    assert_eq!(data["name"], "Website");
    assert_eq!(data["customer"], "acme");
    assert_eq!(data["status"], "active");
    assert_eq!(column_count(&data, "In progress"), 1, "{data}");
    // The proposed WEB-2 is in the Inbox column, not the backlog.
    assert_eq!(column_count(&data, "Backlog"), 0, "{data}");
    assert_eq!(column_count(&data, "Inbox"), 1, "{data}");
    let titles: Vec<String> = data["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["title"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        titles,
        [
            "Inbox",
            "Backlog",
            "Ready",
            "In progress",
            "Review",
            "Blocked"
        ]
    );
    let wip = card_ref(&data, "WEB-1");
    assert_eq!(wip["reference"], "WEB-1");
    assert_eq!(wip["priority"], 1);
    assert!(wip["labels"].to_string().contains("bug"), "{wip}");
    assert_eq!(wip["who"], "assignee: alice/pi");
    assert_eq!(wip["proposed"], false);
    // The trusted creator of WEB-1 is not marked.
    assert!(wip["held_creator"].is_null(), "{wip}");
    let proposed = card_ref(&data, "WEB-2");
    assert_eq!(proposed["reference"], "WEB-2");
    assert_eq!(proposed["proposed"], true);
    assert_eq!(proposed["held_creator"], "alice/finder");
    let events = data["events"].as_array().unwrap();
    assert!(
        events.iter().any(|e| e["kind"] == "handoff_written"),
        "{data}"
    );
    let docs = data["docs"].as_array().unwrap();
    assert!(
        docs.iter().any(|d| d["path"] == "runbooks/deploy"
            && d["title"] == format!("Deploying the site {T_DOC}")),
        "{data}"
    );
    assert_no_hidden("/p/WEB", &body);
    // The page is the Svelte shell: no server-rendered board.
    assert!(!body.contains("class=\"board\""), "{body}");
}

#[tokio::test]
async fn project_page_links_to_the_about_page_only_when_there_is_a_summary() {
    let w = world(&["SECRET"]).await;
    let body = page(&w, "/p/WEB").await;
    let data = page_data("/p/WEB", &body);
    assert_eq!(data["has_summary"], true, "{data}");
    // The summary itself is on /p/WEB/about, not in the project page's data.
    for gone in NOT_ON_THE_PROJECT_PAGE {
        assert!(!body.contains(gone), "{gone} still on /p/WEB: {body}");
    }
    assert!(!data.to_string().contains("main"), "{data}");
    // SECRET has no summary, so no About link.
    let w = world(&[]).await;
    let data = project_data(&w, "/p/SECRET").await;
    assert_eq!(data["has_summary"], false, "{data}");
    assert_eq!(data["key"], "SECRET");
}

/// A page's JSON from its `.json` endpoint, and the same data from the
/// page's shell; they must be equal.
async fn json_and_shell(w: &World, page_path: &str, json_path: &str) -> serde_json::Value {
    let body = page(w, page_path).await;
    let resp = reqwest::get(format!("{}{json_path}", w.base))
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200, "{json_path}");
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "application/json"
    );
    let text = resp.text().await.unwrap();
    // `<`, `>` and `&` are escaped, so no string in it can start a tag.
    assert!(!text.contains('<') && !text.contains('>'), "{text}");
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value, page_data(page_path, &body));
    value
}

#[tokio::test]
async fn about_data_carries_the_summary_as_sanitised_html() {
    let w = world(&["SECRET"]).await;
    let data = json_and_shell(&w, "/p/WEB/about", "/p/WEB/about.json").await;
    assert_eq!(data["key"], "WEB");
    assert!(data["name"].as_str().unwrap().contains("Website"), "{data}");
    let html = data["summary_html"].as_str().unwrap();
    for want in [
        "<strong>main</strong>",          // **bold**
        "<li>one item</li>",              // a list
        "&lt;script&gt;alert('summary')", // raw HTML escaped
    ] {
        assert!(html.contains(want), "{want} missing: {html}");
    }
    assert!(!html.contains("<script"), "{html}");
}

/// The sanitiser runs on the server, before the HTML is put in the JSON:
/// `<script>`, an `on*=` attribute and a `javascript:` link do not survive
/// as markup in the shell, the `.json` endpoint or the rendered fields.
#[tokio::test]
async fn markdown_with_script_or_onerror_reaches_the_json_sanitised() {
    let w = world(&["SECRET"]).await;
    let alice = w.svc.authenticate(&w.token).await.unwrap();
    w.svc
        .write_doc(
            &alice,
            &DocScope {
                customer: None,
                project: Some("WEB".into()),
            },
            "xss",
            "xss",
            XSS_BODY,
            "test",
            None,
        )
        .await
        .unwrap();
    let about = json_and_shell(&w, "/p/WEB/about", "/p/WEB/about.json").await;
    let doc = json_and_shell(&w, "/d/WEB/xss", "/d.json/WEB/xss").await;
    for (what, html) in [
        ("about", about["summary_html"].as_str().unwrap()),
        ("doc", doc["html"].as_str().unwrap()),
    ] {
        assert!(!html.contains("<script"), "{what}: {html}");
        assert!(!html.contains("<img"), "{what}: {html}");
        assert!(!html.contains("javascript:"), "{what}: {html}");
    }
    let html = doc["html"].as_str().unwrap();
    assert!(html.contains("&lt;script&gt;alert("), "{html}");
    assert!(
        html.contains("&lt;img src=x onerror=alert(1)&gt;"),
        "{html}"
    );
    assert!(html.contains("href=\"#\""), "{html}");
}

#[tokio::test]
async fn about_data_of_a_project_without_a_summary_has_no_html() {
    let w = world(&[]).await;
    let data = json_and_shell(&w, "/p/SECRET/about", "/p/SECRET/about.json").await;
    assert!(data["summary_html"].is_null(), "{data}");
}

#[tokio::test]
async fn doc_data_carries_the_doc_and_its_rendered_body() {
    let w = world(&["SECRET"]).await;
    let data = json_and_shell(&w, "/d/WEB/runbooks/deploy", "/d.json/WEB/runbooks/deploy").await;
    assert_eq!(data["title"], format!("Deploying the site {T_DOC}"));
    assert_eq!(data["project"], "WEB");
    assert_eq!(data["path"], "runbooks/deploy");
    assert_eq!(data["version"], 1);
    for k in ["updated_by", "updated_at"] {
        assert!(!data[k].as_str().unwrap().is_empty(), "{k}: {data}");
    }
    let html = data["html"].as_str().unwrap();
    assert!(html.contains("<code>make deploy</code>"), "{html}");
    assert!(html.contains("&lt;script&gt;"), "{html}");
    assert!(!html.contains("<script"), "{html}");
}

#[tokio::test]
async fn doc_and_about_json_answer_404_for_missing_and_hidden() {
    let w = world(&["SECRET"]).await;
    for path in [
        "/d/WEB/no/such/doc",
        "/d.json/WEB/no/such/doc",
        "/d/SECRET/plans",
        "/d.json/SECRET/plans",
        "/d.json/secret/plans",
        "/d.json/NOPE/plans",
        "/p/SECRET/about.json",
        "/p/secret/about.json",
        "/p/NOPE/about.json",
    ] {
        let (status, body) = get_with(&w.base, path, None).await;
        assert_eq!(status, 404, "{path}: {body}");
        assert!(!body.contains("hidden-"), "{path}: {body}");
    }
}

#[tokio::test]
async fn doc_and_about_refuse_a_disallowed_host_and_writes() {
    let w = world(&["SECRET"]).await;
    for path in [
        "/p/WEB/about",
        "/p/WEB/about.json",
        "/d/WEB/runbooks/deploy",
        "/d.json/WEB/runbooks/deploy",
    ] {
        let (status, body) = get_with(&w.base, path, Some("evil.example")).await;
        assert_eq!(status, 403, "{path}");
        assert!(!body.contains("Deploying"), "{path}: {body}");
        let resp = reqwest::Client::new()
            .post(format!("{}{path}", w.base))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 405, "{path}");
    }
}

#[tokio::test]
async fn doc_and_about_json_carry_the_script_csp() {
    let w = world(&["SECRET"]).await;
    for path in [
        "/p/WEB/about.json",
        "/d.json/WEB/runbooks/deploy",
        "/p/WEB/about",
        "/d/WEB/runbooks/deploy",
    ] {
        let resp = reqwest::get(format!("{}{path}", w.base)).await.unwrap();
        assert_eq!(resp.status().as_u16(), 200, "{path}");
        assert_eq!(
            resp.headers().get("content-security-policy").unwrap(),
            WANT_CSP,
            "{path}"
        );
    }
}

/// The JSON a Svelte page's shell carries in its
/// `<script type="application/json" id="autobahn-data">` element.
fn page_data(path: &str, body: &str) -> serde_json::Value {
    let start = r#"<script type="application/json" id="autobahn-data">"#;
    let from = body
        .find(start)
        .unwrap_or_else(|| panic!("{path}: no data block: {body}"))
        + start.len();
    let len = body[from..].find("</script>").expect("data block closed");
    serde_json::from_str(&body[from..from + len]).unwrap()
}

#[tokio::test]
async fn inbox_lists_proposed_tasks_with_creator_and_excerpt() {
    let w = world(&["SECRET"]).await;
    let body = page(&w, "/inbox").await;
    let data = page_data("/inbox", &body);
    let items = data["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{data}");
    let i = &items[0];
    assert_eq!(i["reference"], "WEB-2");
    assert_eq!(i["project"], "WEB");
    assert_eq!(i["title"], format!("Read the caching paper {T_PROPOSED}"));
    assert_eq!(i["creator"], "alice/finder");
    assert!(
        i["excerpt"]
            .as_str()
            .unwrap()
            .starts_with("A paper on adaptive caching"),
        "{i}"
    );
    assert!(i["created"].as_str().unwrap().starts_with("20"), "{i}");
    assert!(!body.contains("WEB-1"), "{body}");
    assert_no_hidden("/inbox", &body);
    // The page is the Svelte shell: its script and stylesheet, no template.
    assert!(
        body.contains(r#"<script type="module" crossorigin src="/assets/"#),
        "{body}"
    );
    assert!(body.contains(r#"<div id="app"></div>"#), "{body}");
    assert!(!body.contains("<!--autobahn:data-->"), "{body}");
}

#[tokio::test]
async fn inbox_json_carries_the_page_data() {
    let w = world(&["SECRET"]).await;
    let body = page(&w, "/inbox").await;
    let resp = reqwest::get(format!("{}/inbox.json", w.base))
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "application/json"
    );
    let json = resp.text().await.unwrap();
    assert_no_hidden("/inbox.json", &json);
    assert!(!json.contains('<'), "{json}");
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(value, page_data("/inbox", &body));
}

#[tokio::test]
async fn inbox_json_refuses_a_disallowed_host_and_writes() {
    let w = world(&["SECRET"]).await;
    let (status, body) = get_with(&w.base, "/inbox.json", Some("evil.example")).await;
    assert_eq!(status, 403);
    assert!(!body.contains("WEB"), "{body}");
    let resp = reqwest::Client::new()
        .post(format!("{}/inbox.json", w.base))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 405);
}

/// The `/assets/` paths a shell links, in order.
fn asset_links(body: &str) -> Vec<String> {
    body.split(['"', '\''])
        .filter(|s| s.starts_with("/assets/"))
        .map(str::to_string)
        .collect()
}

#[tokio::test]
async fn the_app_assets_a_shell_links_are_embedded_and_cached_immutably() {
    let w = world(&["SECRET"]).await;
    let body = page(&w, "/inbox").await;
    let links = asset_links(&body);
    assert!(links.iter().any(|l| l.ends_with(".js")), "{body}");
    assert!(links.iter().any(|l| l.ends_with(".css")), "{body}");
    for link in &links {
        let resp = reqwest::get(format!("{}{link}", w.base)).await.unwrap();
        assert_eq!(resp.status().as_u16(), 200, "{link}");
        let h = resp.headers();
        let want = if link.ends_with(".js") {
            "text/javascript; charset=utf-8"
        } else {
            "text/css; charset=utf-8"
        };
        assert_eq!(h.get("content-type").unwrap(), want, "{link}");
        assert_eq!(
            h.get("cache-control").unwrap(),
            "public, max-age=31536000, immutable",
            "{link}"
        );
        assert_eq!(
            h.get("content-security-policy").unwrap(),
            WANT_CSP,
            "{link}"
        );
        assert!(!resp.bytes().await.unwrap().is_empty(), "{link}");
        let (status, _) = get_with(&w.base, link, Some("evil.example")).await;
        assert_eq!(status, 403, "{link}");
    }
    // An unknown asset and a shell by its file name are not served.
    for path in [
        "/assets/nope.js",
        "/assets/inbox.html",
        "/assets/../inbox.html",
        "/inbox.html",
    ] {
        let (status, _) = get_with(&w.base, path, None).await;
        assert!(status == 404 || status == 401, "{path}: {status}");
    }
    // reqwest normalises `..` away, so send traversal paths as raw bytes.
    for path in ["/assets/%2e%2e/inbox.html", "/assets/../inbox.html"] {
        let status = raw_get_status(&w.base, path).await;
        assert!(status == 404 || status == 401, "raw {path}: {status}");
    }
}

/// The status of `GET path` sent as-is over a TCP connection, with no
/// client-side path normalisation.
async fn raw_get_status(base: &str, path: &str) -> u16 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let addr = base.trim_start_matches("http://");
    let mut conn = tokio::net::TcpStream::connect(addr).await.unwrap();
    let req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    conn.write_all(req.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    conn.read_to_end(&mut out).await.unwrap();
    let text = String::from_utf8_lossy(&out);
    text.split_whitespace().nth(1).unwrap().parse().unwrap()
}

#[tokio::test]
async fn a_shell_has_no_inline_script() {
    let w = world(&["SECRET"]).await;
    let body = page(&w, "/inbox").await;
    for tag in body.split("<script").skip(1) {
        let tag = &tag[..tag.find('>').unwrap()];
        assert!(
            tag.contains("src=\"/assets/") || tag.contains(r#"type="application/json""#),
            "inline script: <script{tag}>"
        );
    }
}

#[tokio::test]
async fn task_page_renders_markdown_and_escapes_raw_html() {
    let w = world(&["SECRET"]).await;
    // A lead window while WEB-1 holds the project's only lease is
    // attributed to it and shown on its own row.
    let (lead, _) = w
        .svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    let now = chrono::Utc::now().timestamp_millis();
    w.svc
        .record_lead_usage(
            &lead,
            "WEB",
            &serde_json::from_value(serde_json::json!({
                "session_id": "lead-1",
                "windows": [{
                    "started_at": now,
                    "ended_at": now,
                    "model": "claude-opus-5-5",
                    "usage": { "input_tokens": 4321, "output_tokens": 1, "turns": 3, "cost_usd": 1.5 },
                }],
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    let body = page(&w, "/t/WEB-1").await;
    let lead_row = "<tr><th>Lead (attributed)</th><td>1</td><td>4321</td><td>1</td><td>0 / 0</td><td>3</td><td>1.50</td></tr>";
    assert!(body.contains(lead_row), "{lead_row} missing: {body}");
    let total_row = "<tr><th>Total</th><td>3</td><td>4321</td>";
    assert!(body.contains(total_row), "{total_row} missing: {body}");
    assert!(body.contains("Turns / model calls"), "{body}");
    for want in [
        "Fix the login form",
        "Login <strong>works</strong>",
        "<h1>Goal</h1>",
        "<code>validate()</code>",
        "&lt;script&gt;alert(",
        "&lt;img src=x onerror=alert(1)&gt;",
        "&lt;iframe",
        "pi-local",
        "pi (m1)",
        "succeeded",
        // 61_000 ms, humanized (layout rule L5, docs/web-ui-redesign.md).
        "1 min",
        "<strong>reject</strong> by bob",
        // askama escapes `<` as `&#60;`.
        "the form still &#60;b&#62;fails&#60;/b&#62;",
        "task_claimed",
    ] {
        assert!(body.contains(want), "{want} missing: {body}");
    }
    for bad in ["<script", "<img", "<iframe", "javascript:", "<b>fails"] {
        assert!(!body.contains(bad), "{bad} present: {body}");
    }
    // Every time on the page is an age in a <time> element whose datetime
    // holds the instant (rule L5), History included: no bare instant is
    // printed as a cell, a line or a heading.
    let history = &body[body.find("<h2>History</h2>").unwrap()..];
    assert!(
        history.contains("<tr><td><time datetime=\""),
        "History row without a <time>: {history}"
    );
    for bad in ["Z</td>", "Z</p>", "Z</h3>"] {
        assert!(!body.contains(bad), "bare instant {bad:?}: {body}");
    }
}

/// The task page's History reads each event as its summary
/// (`event_summary`, rule L6), with the JSON only inside a `<details>`.
#[tokio::test]
async fn task_history_shows_summaries_and_keeps_json_in_details() {
    let w = world(&["SECRET"]).await;
    let body = page(&w, "/t/WEB-1").await;
    let start = body.find("<h2>History</h2>").unwrap();
    let history = &body[start..start + body[start..].find("</section>").unwrap()];
    assert!(history.contains("claimed for "), "{history}");
    assert!(history.contains("handoff written"), "{history}");
    // Strip every <details>…</details>; what is left has no JSON.
    let mut rest = history.to_string();
    while let Some(i) = rest.find("<details") {
        let j = i + rest[i..].find("</details>").expect("closed details") + "</details>".len();
        rest.replace_range(i..j, "");
    }
    for bad in ['{', '['] {
        assert!(!rest.contains(bad), "JSON outside <details>: {rest}");
    }
    assert!(history.contains("<details"), "{history}");
}

/// A summary quotes text that a worker wrote, so History escapes it.
#[tokio::test]
async fn task_history_escapes_the_summary() {
    let w = world(&["SECRET"]).await;
    let worker = w.svc.authenticate(&w.token).await.unwrap();
    let note = "<script>alert('note')</script>";
    w.svc.log_progress(&worker, "WEB-1", note).await.unwrap();
    let body = page(&w, "/t/WEB-1").await;
    assert!(!body.contains("<script>alert('note')"), "{body}");
    // The summary's own cell, apart from the JSON in the <details>.
    let cell = "<span title=\"progress\">progress: &#60;script&#62;alert(";
    assert!(body.contains(cell), "{body}");
}

/// The task page's meta line and Usage line (W8 of docs/web-ui-redesign.md,
/// section 4.5 items 2-3), on a manual clock: the creation age of a task
/// made days ago, a live lease as "expires in", a lapsed one as "expired
/// ... ago", each in a `<time datetime>`, and the usage tables in a closed
/// `<details>` under a one-line summary.
#[tokio::test]
async fn task_page_meta_line_reads_ages_and_lease_expiry() {
    let clock = Clock::manual(BADGE_START);
    let svc = Service::open_with_clock("sqlite::memory:", clock.clone())
        .await
        .unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.create_project(&alice, "acme", "AGE", "Ages", "", None)
        .await
        .unwrap();
    svc.create_workstream(
        &alice,
        autobahn_server::service::NewWorkstream {
            project: "AGE".into(),
            slug: "obs".into(),
            name: "Observability".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let (worker, _) = svc.create_token("alice", Some("pi"), "").await.unwrap();
    task(
        &svc,
        &alice,
        NewTask {
            project: "AGE".into(),
            title: "aged".into(),
            state: Some(TaskState::Ready),
            workstream: Some("obs".into()),
            ..Default::default()
        },
    )
    .await;
    // Created three days ago; claimed now for 30 minutes.
    clock.advance(3 * DAY);
    svc.claim_task(&worker, "AGE-1", Some(30), None)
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
    let w = World {
        base: listen(app).await,
        svc,
        token: String::new(),
    };
    let meta = |body: &str| {
        let start = body.find("created by ").expect("meta line");
        body[start..start + body[start..].find("</p>").unwrap()].to_string()
    };
    let created = format!(
        "created by alice <time datetime=\"{BADGE_START_UTC}\" \
         title=\"{BADGE_START_UTC}\">3 d ago</time>"
    );
    let claimed_at = "2023-11-17T22:13:20Z";
    let lease_at = "2023-11-17T22:43:20Z";

    let body = page(&w, "/t/AGE-1").await;
    let line = meta(&body);
    assert!(line.contains(&created), "{line}");
    let updated = format!(
        "· updated <time datetime=\"{claimed_at}\" \
         title=\"{claimed_at}\">just now</time>"
    );
    assert!(line.contains(&updated), "{updated} missing: {line}");
    assert!(line.contains("· ws obs\n"), "{line}");
    assert!(line.contains("· assignee alice/pi\n"), "{line}");
    let live =
        format!(", expires <time datetime=\"{lease_at}\" title=\"{lease_at}\">in 30 min</time>");
    assert!(line.contains("· lease "), "{line}");
    assert!(line.contains(&live), "{live} missing: {line}");
    assert!(
        !body.contains("<th>Created by</th>"),
        "metadata table: {body}"
    );

    // Two hours on, the lease ended 90 minutes ago and the sweeper has not
    // run: the page says so in words.
    clock.advance(2 * HOUR);
    let line = meta(&page(&w, "/t/AGE-1").await);
    let lapsed =
        format!(", expired <time datetime=\"{lease_at}\" title=\"{lease_at}\">1 h ago</time>");
    assert!(line.contains(&lapsed), "{lapsed} missing: {line}");
    assert!(line.contains(&created), "{line}");

    // Usage: the one-line summary, then the tables in a closed <details>.
    let body = page(&w, "/t/AGE-1").await;
    let start = body.find("<h2>Usage</h2>").unwrap();
    let usage = &body[start..start + body[start..].find("</section>").unwrap()];
    assert!(
        usage.contains("<p>0 rounds · no usage recorded · "),
        "{usage}"
    );
    let details = usage.find("<details class=\"method\">").expect("details");
    let end = usage.find("</details>").expect("end of details");
    let table = usage.find("<table>").unwrap();
    let note = usage.find("Turns / model calls:").unwrap();
    assert!(details < table && table < end, "{usage}");
    assert!(details < note && note < end, "{usage}");
}

/// `/activity.json` items and the project page's events carry `summary`.
#[tokio::test]
async fn activity_and_project_events_carry_the_summary() {
    let w = world(&["SECRET"]).await;
    let (_, json) = get_with(&w.base, "/activity.json?hours=48", None).await;
    let data: serde_json::Value = serde_json::from_str(&json).unwrap();
    let items = activity_items(&data);
    assert!(!items.is_empty(), "{data}");
    for i in items {
        let s = i["summary"].as_str().unwrap_or_else(|| panic!("{i}"));
        assert!(!s.is_empty() && !s.contains('{'), "{i}");
    }
    let claimed = &items[activity_pos(&data, "task_claimed")];
    assert!(
        claimed["summary"].as_str().unwrap().starts_with("claimed"),
        "{claimed}"
    );
    let body = page(&w, "/p/WEB").await;
    let project = page_data("/p/WEB", &body);
    let events = project["events"].as_array().unwrap();
    assert!(!events.is_empty(), "{project}");
    for e in events {
        let s = e["summary"].as_str().unwrap_or_else(|| panic!("{e}"));
        assert!(!s.is_empty() && !s.contains('{'), "{e}");
    }
}

/// The activity items of a page or endpoint's data, in order.
fn activity_items(data: &serde_json::Value) -> &Vec<serde_json::Value> {
    data["items"].as_array().unwrap()
}

/// The index of the first item of `kind`.
fn activity_pos(data: &serde_json::Value, kind: &str) -> usize {
    activity_items(data)
        .iter()
        .position(|i| i["kind"] == kind)
        .unwrap_or_else(|| panic!("no {kind} in {data}"))
}

#[tokio::test]
async fn activity_page_is_the_catch_up_feed() {
    let w = world(&["SECRET"]).await;
    let body = page(&w, "/activity").await;
    let data = page_data("/activity", &body);
    let items = activity_items(&data);
    assert_eq!(data["hours"], 24);
    assert_eq!(data["dropped_older"], false);
    assert!(data["stopped_at"].is_null(), "{data}");
    assert_eq!(data["limit"], 1000);
    assert_eq!(data["events_read_max"], 20_000);
    for kind in ["task_created", "handoff_written", "attempt_reviewed"] {
        activity_pos(&data, kind);
    }
    let created = items
        .iter()
        .find(|i| i["task"] == "WEB-1" && i["kind"] == "task_created")
        .unwrap_or_else(|| panic!("{data}"));
    assert_eq!(created["project"], "WEB");
    assert!(
        items.iter().any(|i| i["task_title"]
            .as_str()
            .is_some_and(|t| t.contains("Rotate the certificates"))),
        "{data}"
    );
    let handoff = items
        .iter()
        .find(|i| i["kind"] == "handoff_written")
        .unwrap();
    // The handoff's summary line.
    assert_eq!(handoff["handoff_title"], "Fix it.");
    assert_no_hidden("/activity", &body);
    // Newest first: the review comes before the claim.
    assert!(
        activity_pos(&data, "attempt_reviewed") < activity_pos(&data, "task_claimed"),
        "{data}"
    );
    // The page is the Svelte shell, not a template.
    assert!(body.contains(r#"<div id="app"></div>"#), "{body}");
    assert!(!body.contains("<!--autobahn:data-->"), "{body}");
}

#[tokio::test]
async fn activity_json_carries_the_page_data() {
    let w = world(&["SECRET"]).await;
    let body = page(&w, "/activity?hours=48").await;
    let resp = reqwest::get(format!("{}/activity.json?hours=48", w.base))
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "application/json"
    );
    let json = resp.text().await.unwrap();
    assert_no_hidden("/activity.json", &json);
    assert!(!json.contains('<'), "{json}");
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(value["hours"], 48);
    assert_eq!(value, page_data("/activity", &body));
}

#[tokio::test]
async fn activity_json_refuses_a_disallowed_host_and_writes() {
    let w = world(&["SECRET"]).await;
    let (status, body) = get_with(&w.base, "/activity.json", Some("evil.example")).await;
    assert_eq!(status, 403);
    assert!(!body.contains("WEB"), "{body}");
    let resp = reqwest::Client::new()
        .post(format!("{}/activity.json", w.base))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 405);
    let resp = reqwest::Client::new()
        .post(format!("{}/activity", w.base))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 405);
}

#[tokio::test]
async fn activity_hours_default_and_clamp() {
    let w = world(&[]).await;
    for (q, want) in [
        ("", 24),
        ("?hours=6", 6),
        ("?hours=0", 1),
        ("?hours=-5", 1),
        ("?hours=100000", 720),
        ("?hours=720", 720),
    ] {
        let body = page(&w, &format!("/activity{q}")).await;
        assert_eq!(page_data("/activity", &body)["hours"], want, "{q}");
        let (status, json) = get_with(&w.base, &format!("/activity.json{q}"), None).await;
        assert_eq!(status, 200, "{q}");
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["hours"], want, "{q}");
    }
}

#[tokio::test]
async fn activity_hours_that_are_not_a_number_are_refused() {
    let w = world(&[]).await;
    let (status, _) = get_with(&w.base, "/activity?hours=abc", None).await;
    assert_eq!(status, 400);
    let (status, _) = get_with(&w.base, "/activity.json?hours=abc", None).await;
    assert_eq!(status, 400);
}

#[tokio::test]
async fn activity_hours_bound_the_window() {
    // The bulk events are one hour old: inside ?hours=2, and outside it
    // once they are moved two hours further back.
    let w = world(&[]).await;
    bulk_events(&w, 3).await;
    let (_, json) = get_with(&w.base, "/activity.json?hours=2", None).await;
    let v: serde_json::Value = serde_json::from_str(&json).unwrap();
    let n = |v: &serde_json::Value| {
        activity_items(v)
            .iter()
            .filter(|i| {
                i["kind"] == "project_updated" && i["data"].as_str().unwrap().contains("bulk")
            })
            .count()
    };
    assert_eq!(n(&v), 3, "{v}");
    // Move the bulk events out of the two-hour window.
    sqlx::query("UPDATE events SET at = at - 7200000 WHERE data LIKE '%bulk%'")
        .execute(w.svc.pool())
        .await
        .unwrap();
    let (_, json) = get_with(&w.base, "/activity.json?hours=2", None).await;
    let v: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(n(&v), 0, "{v}");
}

/// Every event gets an age and a day heading; the fixture's events are
/// all recorded now, so under `Today`.
#[tokio::test]
async fn activity_items_carry_an_age_and_a_day() {
    let w = world(&["SECRET"]).await;
    let data = json(&w, "/activity.json").await;
    let items = activity_items(&data);
    assert!(!items.is_empty(), "{data}");
    for i in items {
        assert_eq!(i["day"], "Today", "{i}");
        let age = i["at_age"].as_str().unwrap();
        assert!(age == "just now" || age.ends_with(" ago"), "{i}");
        // `at` stays the instant, for the element's datetime.
        assert!(i["at"].as_str().unwrap().ends_with('Z'), "{i}");
    }
}

/// `?hours=` is offered as five links, the current one marked, each
/// keeping a known `?project=`.
#[tokio::test]
async fn activity_offers_window_links() {
    let w = world(&["SECRET"]).await;
    let links = |v: &serde_json::Value| -> Vec<(String, String, bool)> {
        v["window_links"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| {
                (
                    l["label"].as_str().unwrap().to_string(),
                    l["href"].as_str().unwrap().to_string(),
                    l["current"].as_bool().unwrap(),
                )
            })
            .collect()
    };
    let all = json(&w, "/activity.json").await;
    let want = [
        ("6 h", "/activity?hours=6", false),
        ("24 h", "/activity?hours=24", true),
        ("3 d", "/activity?hours=72", false),
        ("7 d", "/activity?hours=168", false),
        ("30 d", "/activity?hours=720", false),
    ];
    let want: Vec<(String, String, bool)> = want
        .iter()
        .map(|(l, h, c)| (l.to_string(), h.to_string(), *c))
        .collect();
    assert_eq!(links(&all), want);
    let web = json(&w, "/activity.json?project=WEB&hours=72").await;
    let got = links(&web);
    assert_eq!(got[0].1, "/activity?project=WEB&hours=6");
    assert!(got[2].2, "{got:?}");
    assert_eq!(got.iter().filter(|l| l.2).count(), 1);
    // A window that is not offered marks none.
    let odd = json(&w, "/activity.json?hours=5").await;
    assert!(links(&odd).iter().all(|l| !l.2));
}

/// `?project=KEY` narrows the feed on the server, in any case; the select
/// still offers every visible project.
#[tokio::test]
async fn activity_filters_on_project() {
    let w = world(&["SECRET"]).await;
    let all = json(&w, "/activity.json?hours=48").await;
    assert!(all["project_filter"].is_null(), "{all}");
    assert!(all["project_note"].is_null(), "{all}");
    assert_eq!(all["project_keys"], serde_json::json!(["OPS", "WEB"]));
    assert_eq!(all["project_clear_href"], "/activity?hours=48");
    let projects = |v: &serde_json::Value| -> std::collections::HashSet<String> {
        activity_items(v)
            .iter()
            .filter_map(|i| i["project"].as_str().map(str::to_string))
            .collect()
    };
    assert!(projects(&all).contains("OPS"), "{all}");
    assert!(projects(&all).contains("WEB"), "{all}");
    let web = json_and_shell(
        &w,
        "/activity?project=web&hours=48",
        "/activity.json?project=web&hours=48",
    )
    .await;
    assert_eq!(web["project_filter"], "WEB", "{web}");
    assert!(web["project_note"].is_null(), "{web}");
    assert_eq!(web["project_clear_href"], "/activity?hours=48");
    assert_eq!(web["project_keys"], all["project_keys"]);
    assert!(!activity_items(&web).is_empty(), "{web}");
    assert_eq!(
        projects(&web),
        std::collections::HashSet::from(["WEB".to_string()]),
        "{web}"
    );
    // An empty value is no filter.
    let empty = json(&w, "/activity.json?project=&hours=48").await;
    assert!(empty["project_filter"].is_null(), "{empty}");
    assert_eq!(empty["items"], all["items"]);
}

/// An unknown or hidden `?project=` gets a note naming what was asked and
/// lists no event; a hidden one reads like an unknown one.
#[tokio::test]
async fn activity_notes_an_unknown_project() {
    let w = world(&["SECRET"]).await;
    for (q, given) in [("NOPES", "NOPES"), ("SECRET", "SECRET"), ("a%20b", "a b")] {
        let path = format!("/activity?project={q}");
        let v = json_and_shell(&w, &path, &format!("/activity.json?project={q}")).await;
        assert_eq!(v["project_filter"], given, "{v}");
        assert_eq!(
            v["project_note"],
            format!("no project with key {given:?}"),
            "{v}"
        );
        assert!(activity_items(&v).is_empty(), "{v}");
        assert!(
            v["memory_activations"].as_array().unwrap().is_empty(),
            "{v}"
        );
        // The links do not keep a key that names nothing.
        assert_eq!(v["window_links"][0]["href"], "/activity?hours=6");
        assert_eq!(v["project_clear_href"], "/activity?hours=24");
        // The page echoes the key as given, and nothing of the project.
        let body = page(&w, &path).await;
        for s in [
            "Hush",
            "hidden-task-title",
            "hidden-proposed",
            "hidden-doc-title",
        ] {
            assert!(!body.contains(s), "{path} shows {s}: {body}");
        }
    }
}

/// The project page lists its last 5 events, with ages, and links the
/// project's full feed.
#[tokio::test]
async fn project_page_lists_the_last_five_events() {
    let w = world(&["SECRET"]).await;
    // A minute ahead, so they are the project's newest.
    bulk_events_in(&w, "WEB", 8, -60_000).await;
    let project = page_data("/p/WEB", &page(&w, "/p/WEB").await);
    let events = project["events"].as_array().unwrap();
    assert_eq!(events.len(), 5, "{project}");
    for e in events {
        assert!(!e["at_age"].as_str().unwrap().is_empty(), "{e}");
    }
    assert_eq!(project["activity_href"], "/activity?project=WEB");
    // They are the newest five of the project's feed.
    let feed = json(&w, "/activity.json?project=WEB").await;
    let newest: Vec<&serde_json::Value> = activity_items(&feed)
        .iter()
        .take(5)
        .map(|i| &i["data"])
        .collect();
    let shown: Vec<&serde_json::Value> = events.iter().map(|e| &e["data"]).collect();
    assert_eq!(shown[0], "{\"bulk\":8}", "{project}");
    assert_eq!(shown, newest, "{project}");
}

#[tokio::test]
async fn activity_reads_no_catch_up_mark() {
    // The page passes an explicit window: a viewer actor that is not in the
    // database must not be written to catchup_marks.
    let w = world(&[]).await;
    page(&w, "/activity").await;
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM catchup_marks")
        .fetch_one(w.svc.pool())
        .await
        .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn hidden_project_pages_are_not_found() {
    let w = world(&["SECRET"]).await;
    for path in [
        "/p/SECRET",
        "/p/secret",
        "/t/SECRET-1",
        "/t/SECRET-2",
        "/d/SECRET/plans",
        "/p/SECRET/about",
    ] {
        let (status, body) = get_with(&w.base, path, None).await;
        assert_eq!(status, 404, "{path}: {body}");
        assert!(!body.contains("hidden-"), "{path}: {body}");
    }
    // The same answer as for a project that does not exist.
    let (status, _) = get_with(&w.base, "/p/NOPE", None).await;
    assert_eq!(status, 404);
}

#[tokio::test]
async fn an_exclusion_survives_a_project_rename() {
    let w = world(&["SECRET"]).await;
    w.svc
        .rename_project("SECRET", "QUIET", false)
        .await
        .unwrap();
    for path in [
        "/p/QUIET",
        "/t/QUIET-1",
        "/d/QUIET/plans",
        "/p/SECRET",
        "/p/QUIET/about",
    ] {
        let (status, _) = get_with(&w.base, path, None).await;
        assert_eq!(status, 404, "{path}");
    }
    for path in [
        "/",
        "/inbox",
        "/activity",
        "/activity.json",
        "/pipeline",
        "/pipeline.json",
    ] {
        let body = page(&w, path).await;
        assert!(!body.contains("QUIET"), "{path}: {body}");
        assert_no_hidden(path, &body);
    }
}

/// A hidden project's merged rows name it, so they are hidden with it,
/// whichever of the two keys is listed.
#[tokio::test]
async fn an_exclusion_hides_projects_merged_into_a_hidden_one() {
    for listed in ["SECRET", "GONE"] {
        let w = world(&[listed]).await;
        let root = w.svc.create_user("merger", "M", true).await.unwrap();
        let customer = w.svc.get_project(&root, "SECRET").await.unwrap().customer;
        w.svc
            .create_project(&root, &customer, "GONE", "Gone", "", None)
            .await
            .unwrap();
        w.svc
            .merge_project("GONE", "SECRET", &Default::default())
            .await
            .unwrap();
        for path in ["/p/GONE_MERGED", "/p/GONE", "/p/SECRET"] {
            let (status, _) = get_with(&w.base, path, None).await;
            assert_eq!(status, 404, "{listed}: {path}");
        }
        let body = page(&w, "/").await;
        assert!(!body.contains("GONE"), "{listed}: {body}");
    }
}

/// What is left of a merged project is off the overview with no exclusion
/// configured, while its old key still resolves to the destination.
#[tokio::test]
async fn the_overview_leaves_out_a_merged_project() {
    let w = world(&[]).await;
    let root = w.svc.create_user("merger", "M", true).await.unwrap();
    let customer = w.svc.get_project(&root, "WEB").await.unwrap().customer;
    w.svc
        .create_project(&root, &customer, "GONE", "Gone", "", None)
        .await
        .unwrap();
    w.svc
        .merge_project("GONE", "WEB", &Default::default())
        .await
        .unwrap();
    let body = page(&w, "/").await;
    let data = overview_data(&body);
    let keys: Vec<&str> = data["projects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["key"].as_str().unwrap())
        .collect();
    assert!(!keys.contains(&"GONE_MERGED"), "{keys:?}");
    assert!(keys.contains(&"WEB"), "{keys:?}");
    // The old key still reaches the destination's page.
    let (status, body) = get_with(&w.base, "/p/GONE", None).await;
    assert_eq!(status, 200);
    assert!(body.contains("WEB"), "{body}");
}

/// Web doc pages under a merged key apply its `doc_prefix`, including when a
/// path exists in both projects, and fall back to the destination's own doc.
#[tokio::test]
async fn web_doc_pages_under_a_merged_key_read_the_moved_doc() {
    let w = world(&[]).await;
    let root = w.svc.create_user("merger", "M", true).await.unwrap();
    let customer = w.svc.get_project(&root, "WEB").await.unwrap().customer;
    w.svc
        .create_project(&root, &customer, "GONE", "Gone", "", None)
        .await
        .unwrap();
    let write = |project: &'static str, path: &'static str, body: &'static str| {
        let svc = &w.svc;
        let root = &root;
        let scope = autobahn_server::service::DocScope {
            project: Some(project.into()),
            customer: None,
        };
        async move {
            svc.write_doc(root, &scope, path, path, body, "", None)
                .await
                .unwrap();
        }
    };
    write("WEB", "notes", "dst notes").await;
    write("WEB", "only-dst", "dst only").await;
    write("GONE", "notes", "gone notes").await;
    write("GONE", "only-gone", "gone only").await;
    w.svc
        .merge_project("GONE", "WEB", &Default::default())
        .await
        .unwrap();

    for (key, path, want_path, want_body, forbid_body) in [
        ("GONE", "notes", "gone/notes", "gone notes", "dst notes"),
        ("gone", "notes", "gone/notes", "gone notes", "dst notes"),
        ("GONE", "only-gone", "gone/only-gone", "gone only", "dst"),
        ("GONE", "only-dst", "only-dst", "dst only", "gone"),
        ("WEB", "notes", "notes", "dst notes", "gone notes"),
    ] {
        let html_url = format!("/d/{key}/{path}");
        let html_body = page(&w, &html_url).await;
        let html_data = page_data(&html_url, &html_body);
        let json_url = format!("/d.json/{key}/{path}");
        let (status, json_body) = get_with(&w.base, &json_url, None).await;
        assert_eq!(status, 200, "{json_url}: {json_body}");
        let json_data: serde_json::Value = serde_json::from_str(&json_body).unwrap();
        for (label, data) in [(&html_url, html_data), (&json_url, json_data)] {
            assert_eq!(data["project"], "WEB", "{label}: {data}");
            assert_eq!(data["path"], want_path, "{label}: {data}");
            let rendered = data["html"].as_str().unwrap();
            assert!(rendered.contains(want_body), "{label}: {rendered}");
            assert!(!rendered.contains(forbid_body), "{label}: {rendered}");
        }
    }
}

/// The web board's `?ws=` filter under a merged key resolves a colliding
/// workstream slug to the moved workstream, not the destination's.
#[tokio::test]
async fn web_board_workstream_filter_under_a_merged_key_selects_the_moved_workstream() {
    let w = world(&[]).await;
    let root = w.svc.create_user("merger", "M", true).await.unwrap();
    let customer = w.svc.get_project(&root, "WEB").await.unwrap().customer;
    w.svc
        .create_project(&root, &customer, "GONE", "Gone", "", None)
        .await
        .unwrap();
    for (project, name) in [("WEB", "Dest Core"), ("GONE", "Gone Core")] {
        w.svc
            .create_workstream(
                &root,
                autobahn_server::service::NewWorkstream {
                    project: project.into(),
                    slug: "core".into(),
                    name: name.into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }
    task(
        &w.svc,
        &root,
        NewTask {
            project: "WEB".into(),
            title: "dest-core-task".into(),
            state: Some(TaskState::Ready),
            workstream: Some("core".into()),
            ..Default::default()
        },
    )
    .await;
    task(
        &w.svc,
        &root,
        NewTask {
            project: "GONE".into(),
            title: "gone-core-task".into(),
            state: Some(TaskState::Ready),
            workstream: Some("core".into()),
            ..Default::default()
        },
    )
    .await;
    w.svc
        .merge_project("GONE", "WEB", &Default::default())
        .await
        .unwrap();

    let body = page(&w, "/p/GONE?view=board&ws=core").await;
    let data = page_data("/p/GONE?view=board&ws=core", &body);
    assert_eq!(data["ws_filter"], "Gone Core", "{data}");
    assert!(data["ws_note"].is_null(), "{data}");
    let columns = data["columns"].to_string();
    assert!(columns.contains("gone-core-task"), "{columns}");
    assert!(!columns.contains("dest-core-task"), "{columns}");
}

#[tokio::test]
async fn without_an_exclusion_every_project_shows() {
    let w = world(&[]).await;
    let body = page(&w, "/").await;
    assert_eq!(overview_row(&body, "SECRET")["name"], "Hush", "{body}");
    let body = page(&w, "/inbox").await;
    assert!(body.contains("hidden-proposed-title"), "{body}");
    page(&w, "/t/SECRET-1").await;
}

#[tokio::test]
async fn a_disallowed_host_is_refused_on_every_page() {
    let w = world(&["SECRET"]).await;
    for path in PAGES {
        let (status, body) = get_with(&w.base, path, Some("evil.example")).await;
        assert_eq!(status, 403, "{path}");
        assert!(!body.contains("WEB"), "{path}: {body}");
        let (status, _) = get_with(&w.base, path, Some("autobahn.internal:7400")).await;
        assert_eq!(status, 200, "{path}");
        let (status, _) = get_with(&w.base, path, Some("localhost")).await;
        assert_eq!(status, 200, "{path}");
    }
}

#[tokio::test]
async fn pages_carry_a_content_security_policy() {
    let w = world(&["SECRET"]).await;
    for path in PAGES {
        let resp = reqwest::get(format!("{}{path}", w.base)).await.unwrap();
        assert_eq!(resp.status().as_u16(), 200, "{path}");
        let csp = resp
            .headers()
            .get("content-security-policy")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(csp.contains("default-src 'none'"), "{path}: {csp}");
        assert!(
            resp.headers()
                .get("content-type")
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("text/html"),
            "{path}"
        );
    }
}

#[tokio::test]
async fn pages_take_no_writes_and_the_api_still_needs_a_token() {
    let w = world(&["SECRET"]).await;
    let client = reqwest::Client::new();
    for path in PAGES {
        for method in [
            reqwest::Method::POST,
            reqwest::Method::PUT,
            reqwest::Method::PATCH,
            reqwest::Method::DELETE,
        ] {
            let resp = client
                .request(method.clone(), format!("{}{path}", w.base))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status().as_u16(), 405, "{method} {path}");
        }
    }
    let resp = client
        .get(format!("{}/api/projects", w.base))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 401);
}

#[tokio::test]
async fn titles_and_names_render_escaped() {
    let w = world(&["SECRET"]).await;
    let body = page(&w, "/t/WEB-1").await;
    assert!(body.contains(&escaped(T_TASK)), "/t/WEB-1: {body}");
    assert!(!body.contains("<u>"), "/t/WEB-1: raw HTML: {body}");
    // The project page is a Svelte page: the titles reach its data with `<`
    // and `>` written as \u003c and \u003e, and Svelte renders them as text.
    let body = page(&w, "/p/WEB").await;
    assert!(!body.contains("<u>"), "/p/WEB: raw HTML: {body}");
    let data = page_data("/p/WEB", &body);
    let text = data.to_string();
    for want in [T_TASK, T_PROPOSED, T_WORKSTREAM, T_DOC] {
        assert!(text.contains(want), "{want} missing: {text}");
        let esc = want.replace('<', "\\u003c").replace('>', "\\u003e");
        assert!(body.contains(&esc), "{want} not escaped: {body}");
    }
}

/// The doc page is a Svelte page: its title reaches the shell and
/// `/d.json/...` escaped, and Svelte renders it as text.
#[tokio::test]
async fn a_doc_title_with_html_reaches_the_doc_escaped() {
    let w = world(&["SECRET"]).await;
    let body = page(&w, "/d/WEB/runbooks/deploy").await;
    let (_, json) = get_with(&w.base, "/d.json/WEB/runbooks/deploy", None).await;
    for text in [&body, &json] {
        assert!(
            text.contains("\\u003cu\\u003et-doc\\u003c/u\\u003e"),
            "{text}"
        );
        assert!(!text.contains("<u>"), "raw HTML: {text}");
    }
}

/// The inbox is a Svelte page: a title reaches it as JSON in the shell,
/// with `<` and `>` escaped, and Svelte renders it as text (web/test/inbox.test.ts).
#[tokio::test]
async fn a_proposed_title_with_html_reaches_the_inbox_escaped() {
    let w = world(&["SECRET"]).await;
    let body = page(&w, "/inbox").await;
    assert!(
        body.contains("\\u003cu\\u003et-proposed\\u003c/u\\u003e"),
        "{body}"
    );
    assert!(!body.contains("<u>"), "raw HTML: {body}");
}

/// The activity feed is a Svelte page too: a task title in an event reaches
/// the shell and `/activity.json` escaped (web/test/activity.test.ts).
#[tokio::test]
async fn a_task_title_with_html_reaches_the_activity_escaped() {
    let w = world(&["SECRET"]).await;
    let body = page(&w, "/activity").await;
    assert!(
        body.contains("\\u003cu\\u003et-task\\u003c/u\\u003e"),
        "{body}"
    );
    assert!(!body.contains("<u>"), "raw HTML: {body}");
    let (_, json) = get_with(&w.base, "/activity.json", None).await;
    assert!(json.contains("\\u003cu\\u003et-task"), "{json}");
    assert!(!json.contains("<u>"), "{json}");
}

#[tokio::test]
async fn a_hidden_key_answers_like_a_missing_one() {
    let w = world(&["SECRET"]).await;
    for (hidden, missing) in [
        ("/p/secret", "/p/nopes"),
        ("/p/SeCrEt", "/p/NoPeS"),
        ("/p/SECRET", "/p/NOPES"),
        ("/d/secret/plans", "/d/nopes/plans"),
        ("/d/SECRET/plans", "/d/NOPES/plans"),
        ("/p/SECRET/about", "/p/NOPES/about"),
        ("/p/secret/about", "/p/nope/about"),
        ("/p/SECRET/about", "/p/nope/about"),
    ] {
        let (hs, hb) = get_with(&w.base, hidden, None).await;
        let (ms, mb) = get_with(&w.base, missing, None).await;
        assert_eq!((hs, ms), (404, 404), "{hidden} {missing}");
        // Equal once the key is replaced, in any case.
        let norm = |b: &str, k: &str| {
            b.replace(k, "KEY")
                .replace(&k.to_ascii_uppercase(), "KEY")
                .replace(&k.to_ascii_lowercase(), "KEY")
        };
        let key = |p: &str| p.split('/').nth(2).unwrap().to_string();
        assert_eq!(
            norm(&hb, &key(hidden)),
            norm(&mb, &key(missing)),
            "{hidden} vs {missing}"
        );
        assert!(hb.contains("&#34;SECRET&#34;"), "{hidden}: {hb}");
    }
}

#[tokio::test]
async fn unknown_paths_need_a_token() {
    let w = world(&["SECRET"]).await;
    let client = reqwest::Client::new();
    for (method, path) in [
        (reqwest::Method::GET, "/unknown"),
        (reqwest::Method::GET, "/api/nope"),
        (reqwest::Method::POST, "/api/nope"),
        (reqwest::Method::POST, "/unknown"),
        (reqwest::Method::POST, "/api/projects"),
    ] {
        let resp = client
            .request(method.clone(), format!("{}{path}", w.base))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 401, "{method} {path}");
    }
    // With a token, an unknown path is not found.
    for path in ["/unknown", "/api/nope"] {
        let resp = client
            .get(format!("{}{path}", w.base))
            .bearer_auth(&w.token)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 404, "{path}");
    }
}

/// Insert `n` `project_updated` events on WEB (a kind the catch-up feed
/// lists) after every existing one, with data `{"bulk":1}` .. `{"bulk":<n>}`
/// in id order.
async fn bulk_events(w: &World, n: i64) {
    bulk_events_in(w, "WEB", n, 3_600_000).await;
}

/// `n` `project_updated` events on project `key`, `age_ms` old.
async fn bulk_events_in(w: &World, key: &str, n: i64, age_ms: i64) {
    let now = w.svc.clock().now();
    sqlx::query(
        "WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM s WHERE i < ?1) \
         INSERT INTO events (at, customer_id, project_id, kind, data) \
         SELECT ?2 + i, p.customer_id, p.id, 'project_updated', '{\"bulk\":' || i || '}' \
         FROM s, projects p WHERE p.key = ?3",
    )
    .bind(n)
    .bind(now - age_ms)
    .bind(key)
    .execute(w.svc.pool())
    .await
    .unwrap();
}

/// Whether the activity data lists bulk event `i`.
fn has_bulk(data: &serde_json::Value, i: i64) -> bool {
    let want = format!("{{\"bulk\":{i}}}");
    activity_items(data).iter().any(|e| e["data"] == want)
}

#[tokio::test]
async fn activity_says_when_it_drops_older_events() {
    let w = world(&["SECRET"]).await;
    bulk_events(&w, 1500).await;
    let body = page(&w, "/activity").await;
    let data = page_data("/activity", &body);
    assert_eq!(data["dropped_older"], true, "{body}");
    assert!(data["stopped_at"].is_null(), "{body}");
    assert_eq!(activity_items(&data).len(), 1000);
    assert!(has_bulk(&data, 1500));
    assert!(!has_bulk(&data, 500));
}

#[tokio::test]
async fn hidden_events_do_not_use_the_activity_budget() {
    // 1001 hidden events newer than every visible one. If the project list
    // sent to catch_up included SECRET, they would fill the 1000-event
    // budget, push the visible events out and raise the notice.
    let w = world(&["SECRET"]).await;
    bulk_events_in(&w, "SECRET", 1001, 60_000).await;
    let (status, json) = get_with(&w.base, "/activity.json", None).await;
    assert_eq!(status, 200);
    let data: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(data["dropped_older"], false, "{json}");
    assert!(data["stopped_at"].is_null(), "{json}");
    assert!(json.contains("WEB-1"), "{json}");
    assert_no_hidden("/activity.json", &json);
}

#[tokio::test]
async fn activity_says_when_it_stops_before_the_newest_events() {
    let w = world(&["SECRET"]).await;
    bulk_events(&w, 20_500).await;
    let body = page(&w, "/activity").await;
    let data = page_data("/activity", &body);
    assert!(data["stopped_at"].is_string(), "{body}");
    assert_eq!(data["events_read_max"], 20_000);
    assert_eq!(activity_items(&data).len(), 1000);
    // Shown up to the last event read; the newest ones are not reached.
    assert!(has_bulk(&data, 19_000));
    assert!(!has_bulk(&data, 20_500));
    // The newest item shown is the one the notice names.
    assert_eq!(activity_items(&data)[0]["at"], data["stopped_at"]);
}

/// The time every badge fixture is built at, and what it reads as in the
/// `title` of a last-activity cell.
const BADGE_START: i64 = 1_700_000_000_000;
const BADGE_START_UTC: &str = "2023-11-14T22:13:20Z";
const MINUTE: i64 = 60_000;
const HOUR: i64 = 3_600_000;
const DAY: i64 = 86_400_000;

/// A failed attempt recorded by worker `pi` on `task`.
fn failed_attempt(task: &str) -> NewAttempt {
    NewAttempt {
        job_id: None,
        served_models: None,
        agent_session_id: None,
        task: task.into(),
        agent: AgentInfo {
            agent: "pi".into(),
            model: None,
            ..Default::default()
        },
        worker: Some("pi-local".into()),
        outcome: AttemptOutcome::Failed,
        error: Some("the build broke".into()),
        base_commit: "93d4dfc".into(),
        code: None,
        handoff_id: None,
        duration_ms: None,
        prompt: String::new(),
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

/// One project per badge rule, on a manual clock, all in customer acme:
///
/// - NEEDY: one task of each kind that waits on a person, though one task
///   covers two kinds: the failed attempt on it is only counted while its
///   lease is not live, and its expired lease is the lease_expired item;
/// - BOTH: a task in review and a task in progress;
/// - MOVING: one task in progress;
/// - WAITING: a blocked task and a ready task;
/// - READY: one ready task;
/// - QUIET: one backlog task;
/// - EMPTY: no tasks, and no events at all;
/// - MIXED: one task in progress and one blocked;
/// - WAITREV: a blocked task and a task in review;
/// - TWOQ: two tasks whose handoffs each leave an open question;
/// - PAUSED: a paused project with a task in progress;
/// - DONE: a done project that still has a task in review;
/// - FAILONLY: a failed attempt on a released task, nothing else;
/// - LEADTWO: a task in review and a failed attempt on a released task;
/// - LEASEONLY: one task whose one-minute lease has run out, nothing else;
/// - PROPONLY: one proposal from a held actor, nothing else;
/// - QREV: an open question and a task in review;
/// - RQONLY: an open question on the task that is itself in review;
/// - RQREADY: the same, plus an open question on a ready task that a worker
///   claimed (in progress, claimed from ready);
/// - RQCLAIM: an open question on a task that went to review and was then
///   claimed again (in progress, claimed from review);
/// - QONLY: an open question on a ready task with no label, nothing else;
/// - OWNERQ: the same, on a task labelled needs-owner;
/// - OWNERNOQ: a ready task labelled needs-owner, with no handoff;
/// - OWNERASK: a ready task with an open `ask_owner` decision;
/// - OWNERACT: a blocked task with an open `ask_owner` action (the shape of
///   a client's own owner task, AB-3986);
/// - OWNERSHUT: a done and a canceled task labelled needs-owner, each with
///   an open question, beside one ready task;
/// - OWNERBLK: two blocked tasks with an open question each, one of them
///   labelled needs-owner;
/// - LEADSON and LEADPROP: the two projects whose `lead.enabled` stays true
///   (every other project turns it off). LEADSON has a task in review and
///   an open question on a ready task, both the lead's; LEADPROP has a
///   proposal, which still waits on the owner (AB-3790);
/// - HUSH: excluded from the UI when the caller asks for that.
async fn badge_world(ui_exclude: &[&str]) -> World {
    let clock = Clock::manual(BADGE_START);
    let svc = Service::open_with_clock("sqlite::memory:", clock.clone())
        .await
        .unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    let keys = [
        "NEEDY",
        "BOTH",
        "MOVING",
        "WAITING",
        "READY",
        "QUIET",
        "EMPTY",
        "PAUSED",
        "HUSH",
        "MIXED",
        "WAITREV",
        "TWOQ",
        "DONE",
        "FAILONLY",
        "LEADTWO",
        "LEASEONLY",
        "PROPONLY",
        "QREV",
        "RQONLY",
        "RQREADY",
        "RQCLAIM",
        "QONLY",
        "OWNERQ",
        "OWNERNOQ",
        "OWNERASK",
        "OWNERACT",
        "OWNERSHUT",
        "OWNERBLK",
        "LEADSON",
        "LEADPROP",
    ];
    for key in keys {
        svc.create_project(&alice, "acme", key, key, "", None)
            .await
            .unwrap();
    }
    // `lead.enabled` defaults to true, which leaves the lead-handled
    // attention kinds out of the feed (AB-3790). The fixtures model projects
    // a person runs, so leads are turned off everywhere but LEADSON and
    // LEADPROP, which cover the lead-enabled badge.
    for key in keys {
        if key == "LEADSON" || key == "LEADPROP" {
            continue;
        }
        svc.update_project(
            &alice,
            key,
            None,
            None,
            None,
            None,
            None,
            Some(&autobahn_server::service::clients::LeadSettingsUpdate {
                enabled: Some(false),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
    }
    let (finder, _) = svc
        .create_token_with(
            "alice",
            Some("finder"),
            "",
            ActorSettings {
                held: true,
                can_accept: false,
                can_claim: false,
            },
        )
        .await
        .unwrap();
    let (worker, _) = svc.create_token("alice", Some("pi"), "").await.unwrap();

    let new = |project: &str, title: &str, state: Option<TaskState>| NewTask {
        project: project.into(),
        title: title.into(),
        body: String::new(),
        acceptance: String::new(),
        priority: None,
        state,
        labels: vec![],
        ..Default::default()
    };
    for (key, title, state) in [
        // One task of each attention kind the overview counts.
        ("NEEDY", "a rejected task", Some(TaskState::Review)),
        ("NEEDY", "a failed attempt", Some(TaskState::Ready)),
        // NEEDY-3, labelled needs-owner below.
        ("NEEDY", "an unanswered handoff", None),
        // A task a held actor proposes: the NEEDY badge's proposed item.
        ("NEEDY", "a proposal", None),
        ("BOTH", "a rejected task", Some(TaskState::Review)),
        ("BOTH", "in progress", None),
        ("MOVING", "in progress", None),
        ("WAITING", "blocked", Some(TaskState::Blocked)),
        ("WAITING", "ready", Some(TaskState::Ready)),
        ("READY", "ready", Some(TaskState::Ready)),
        ("QUIET", "backlog", None),
        ("PAUSED", "in progress", None),
        ("MIXED", "in progress", None),
        ("MIXED", "blocked", Some(TaskState::Blocked)),
        ("WAITREV", "blocked", Some(TaskState::Blocked)),
        ("WAITREV", "a rejected task", Some(TaskState::Review)),
        ("TWOQ", "first", None),
        ("TWOQ", "second", None),
        ("DONE", "a rejected task", Some(TaskState::Review)),
        ("FAILONLY", "failed once", Some(TaskState::Ready)),
        ("LEADTWO", "a rejected task", Some(TaskState::Review)),
        ("LEADTWO", "failed once", Some(TaskState::Ready)),
        ("LEASEONLY", "lease runs out", Some(TaskState::Ready)),
        ("QREV", "a rejected task", Some(TaskState::Review)),
        ("QREV", "an unanswered handoff", None),
        ("RQCLAIM", "back from a worker", Some(TaskState::Review)),
        ("RQONLY", "back from a worker", Some(TaskState::Review)),
        ("RQREADY", "back from a worker", Some(TaskState::Review)),
        ("RQREADY", "a ready task", Some(TaskState::Ready)),
        ("HUSH", "excluded", None),
        (
            "QONLY",
            "a question for the next run",
            Some(TaskState::Ready),
        ),
        ("OWNERQ", "a question for the owner", Some(TaskState::Ready)),
        (
            "OWNERNOQ",
            "a decision for the owner",
            Some(TaskState::Ready),
        ),
        ("OWNERASK", "an asked decision", Some(TaskState::Ready)),
        ("OWNERACT", "an owner action", Some(TaskState::Blocked)),
        ("OWNERSHUT", "answered and done", Some(TaskState::Ready)),
        ("OWNERSHUT", "answered and dropped", Some(TaskState::Ready)),
        ("OWNERSHUT", "ready", Some(TaskState::Ready)),
        (
            "OWNERBLK",
            "waits on a host, for the owner",
            Some(TaskState::Ready),
        ),
        ("OWNERBLK", "waits on an experiment", Some(TaskState::Ready)),
        // LEADSON keeps lead.enabled true: its review is the lead's queue.
        ("LEADSON", "a rejected task", Some(TaskState::Review)),
        ("LEADSON", "a question for the lead", Some(TaskState::Ready)),
    ] {
        task(&svc, &alice, new(key, title, state)).await;
    }
    let label = |labels: &[&str]| autobahn_server::service::TaskPatch {
        labels: Some(labels.iter().map(|l| l.to_string()).collect()),
        ..Default::default()
    };
    for key in [
        "NEEDY-3",
        "OWNERQ-1",
        "OWNERNOQ-1",
        "OWNERSHUT-1",
        "OWNERSHUT-2",
        "OWNERBLK-1",
    ] {
        svc.update_task(&alice, key, label(&["needs-owner"]))
            .await
            .unwrap();
    }
    // QONLY-1 carries a label, just not needs-owner.
    svc.update_task(&alice, "QONLY-1", label(&["experiment"]))
        .await
        .unwrap();

    // OWNERASK and OWNERACT carry real owner questions (AB-3986): a
    // decision with options, and an action on a blocked task.
    {
        use autobahn_server::service::questions::{NewQuestion, QuestionOption};
        let opt = |id: &str, label: &str| QuestionOption {
            id: id.into(),
            label: label.into(),
            detail: None,
        };
        svc.ask_owner(
            &alice,
            "OWNERASK-1",
            &NewQuestion {
                question: "Ship it?".into(),
                options: vec![opt("ship", "Ship it"), opt("wait", "Wait")],
                recommendation: "ship".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        svc.ask_owner(
            &alice,
            "OWNERACT-1",
            &NewQuestion {
                kind: Some("action".into()),
                question: "Sign the lead login in.".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }

    // The failed attempt: the newest attempt on an open task, never claimed
    // since. Only an actor that has claimed the task may record one, and a
    // live lease keeps the task off the list, so the claim is a minute long
    // and the clock moves past it before the attempt is recorded.
    // FAILONLY: a failed attempt, then the holder lets go, so no lease is
    // live and no claim follows it.
    svc.claim_task(&worker, "FAILONLY-1", None, None)
        .await
        .unwrap();
    svc.record_attempt(&worker, &failed_attempt("FAILONLY-1"))
        .await
        .unwrap();
    svc.release_task(&worker, "FAILONLY-1", None, None, None, false)
        .await
        .unwrap();
    // LEADTWO: the same, beside a task in review.
    svc.claim_task(&worker, "LEADTWO-2", None, None)
        .await
        .unwrap();
    svc.record_attempt(&worker, &failed_attempt("LEADTWO-2"))
        .await
        .unwrap();
    svc.release_task(&worker, "LEADTWO-2", None, None, None, false)
        .await
        .unwrap();
    // LEASEONLY: a one-minute lease the clock passes below.
    svc.claim_task(&worker, "LEASEONLY-1", Some(1), None)
        .await
        .unwrap();
    svc.claim_task(&worker, "NEEDY-2", Some(1), None)
        .await
        .unwrap();
    clock.advance(2 * MINUTE);
    svc.record_attempt(&worker, &failed_attempt("NEEDY-2"))
        .await
        .unwrap();

    // The open-questions handoff: only its last holder may write one.
    svc.claim_task(&worker, "NEEDY-3", None, None)
        .await
        .unwrap();
    svc.write_handoff(
        &worker,
        "NEEDY-3",
        &NewHandoff {
            body: "# Goal\n\nFix it.\n\n## Open questions\n\n- which?\n".into(),
            code: None,
            agent: None,
        },
    )
    .await
    .unwrap();

    // A proposal, so the project's proposed item is the held actor's.
    task(&svc, &finder, new("NEEDY", "a suggestion", None)).await;
    task(&svc, &finder, new("PROPONLY", "a suggestion", None)).await;
    // With leads on, an open question is the lead's (AB-3790), and a
    // proposal still waits on the owner.
    task(&svc, &finder, new("LEADPROP", "a suggestion", None)).await;
    svc.claim_task(&worker, "LEADSON-2", None, None)
        .await
        .unwrap();
    svc.write_handoff(
        &worker,
        "LEADSON-2",
        &NewHandoff {
            body: "# Goal\n\nFix it.\n\n## Open questions\n\n- which?\n".into(),
            code: None,
            agent: None,
        },
    )
    .await
    .unwrap();
    svc.release_task(&worker, "LEADSON-2", None, None, None, false)
        .await
        .unwrap();

    svc.claim_task(&worker, "QREV-2", None, None).await.unwrap();
    svc.write_handoff(
        &worker,
        "QREV-2",
        &NewHandoff {
            body: "# Goal\n\nFix it.\n\n## Open questions\n\n- which?\n".into(),
            code: None,
            agent: None,
        },
    )
    .await
    .unwrap();

    // RQONLY-1 and RQREADY-1 are in review, and a worker that claimed them
    // from review returns them there with a handoff that asks a question.
    // RQREADY-2 is ready and carries the question, too.
    for key in ["RQONLY-1", "RQREADY-1", "RQREADY-2"] {
        let from_review = key != "RQREADY-2";
        svc.claim_task(&worker, key, None, None).await.unwrap();
        svc.write_handoff(
            &worker,
            key,
            &NewHandoff {
                body: "# Goal\n\nFix it.\n\n## Open questions\n\n- which?\n".into(),
                code: None,
                agent: None,
            },
        )
        .await
        .unwrap();
        if from_review {
            svc.release_task(&worker, key, Some(TaskState::Review), None, None, false)
                .await
                .unwrap();
        }
    }

    // RQCLAIM-1: the same return to review, then the lead claims it again to
    // send it back. It is in progress, claimed from review, so it has no
    // review item and its open question is the only item.
    svc.claim_task(&worker, "RQCLAIM-1", None, None)
        .await
        .unwrap();
    svc.write_handoff(
        &worker,
        "RQCLAIM-1",
        &NewHandoff {
            body: "# Goal\n\nFix it.\n\n## Open questions\n\n- which?\n".into(),
            code: None,
            agent: None,
        },
    )
    .await
    .unwrap();
    svc.release_task(
        &worker,
        "RQCLAIM-1",
        Some(TaskState::Review),
        None,
        None,
        false,
    )
    .await
    .unwrap();
    svc.claim_task(&worker, "RQCLAIM-1", None, None)
        .await
        .unwrap();

    for key in [
        "TWOQ-1",
        "TWOQ-2",
        "QONLY-1",
        "OWNERQ-1",
        "OWNERSHUT-1",
        "OWNERSHUT-2",
        "OWNERBLK-1",
        "OWNERBLK-2",
    ] {
        svc.claim_task(&worker, key, None, None).await.unwrap();
        svc.write_handoff(
            &worker,
            key,
            &NewHandoff {
                body: "# Goal\n\nFix it.\n\n## Open questions\n\n- which?\n".into(),
                code: None,
                agent: None,
            },
        )
        .await
        .unwrap();
    }

    // The two OWNERSHUT tasks are closed with their label still on them.
    // The OWNERBLK tasks are blocked with their questions and label.
    for (key, to) in [
        ("OWNERSHUT-1", TaskState::Done),
        ("OWNERSHUT-2", TaskState::Canceled),
        ("OWNERBLK-1", TaskState::Blocked),
        ("OWNERBLK-2", TaskState::Blocked),
    ] {
        svc.release_task(&worker, key, Some(to), None, None, false)
            .await
            .unwrap();
    }

    for key in ["BOTH-2", "MOVING-1", "PAUSED-1", "MIXED-1"] {
        svc.claim_task(&worker, key, None, None).await.unwrap();
    }
    svc.update_project(
        &alice,
        "PAUSED",
        None,
        None,
        Some(ProjectStatus::Paused),
        None,
        None,
        None,
    )
    .await
    .unwrap();

    svc.update_project(
        &alice,
        "DONE",
        None,
        None,
        Some(ProjectStatus::Done),
        None,
        None,
        None,
    )
    .await
    .unwrap();

    // NEEDY-2's one-minute lease is what the clock is now two minutes past.

    // A project with no events: the server never deletes events, so the test
    // deletes them to reach the "never" path.
    sqlx::query(
        "DELETE FROM events WHERE project_id = (SELECT id FROM projects WHERE key = 'EMPTY')",
    )
    .execute(svc.pool())
    .await
    .unwrap();

    let app = api::router(
        svc.clone(),
        api::Config {
            allowed_hosts: vec!["autobahn.internal".into()],
            metrics_exclude_projects: vec![],
            ui_exclude_projects: ui_exclude.iter().map(|s| s.to_string()).collect(),
            researcher_url: None,
            researcher_token: None,
            web_auth: None,
        },
    );
    let base = listen(app).await;
    World {
        base,
        svc,
        token: String::new(),
    }
}

/// The overview's data, from the page's data block.
fn overview_data(body: &str) -> serde_json::Value {
    page_data("/", body)
}

/// The overview's JSON row for project `key`.
fn overview_row(body: &str, key: &str) -> serde_json::Value {
    let data = overview_data(body);
    data["projects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["key"] == key)
        .unwrap_or_else(|| panic!("{key} has no row in the overview: {data}"))
        .clone()
}

/// The status badge of the overview row for project `key`: the label, the
/// class, and the reason in its `title`.
fn badge_of(body: &str, key: &str) -> (String, String, String) {
    let b = overview_row(body, key)["badge"].clone();
    let get = |f: &str| {
        b[f].as_str()
            .unwrap_or_else(|| panic!("{key} badge has no {f}: {b}"))
            .to_string()
    };
    (get("label"), get("class"), get("reason"))
}

#[tokio::test]
async fn overview_badges_name_the_rule_behind_them() {
    let w = badge_world(&["HUSH"]).await;
    let body = page(&w, "/").await;

    // The customer is in the project link's title.
    assert_eq!(overview_row(&body, "READY")["customer"], "acme", "{body}");
    assert_no_hidden("/", &body);

    let want = [
        // Review, a failed attempt, an expired lease and an open question on
        // an unlabelled task sit with the lead; a proposal waits on the
        // owner. NEEDY-3 carries needs-owner with no open owner question
        // (AB-3986): the lead's to convert, not the owner's, and its handoff
        // question is not counted beside it. The reason counts only the
        // kinds behind the badge shown.
        ("NEEDY", "Needs you", "needs-you", "1 proposed"),
        // A task in review reads With lead, and outranks a task in progress.
        ("BOTH", "With lead", "with-lead", "1 in review"),
        ("FAILONLY", "With lead", "with-lead", "1 failed attempt"),
        ("LEASEONLY", "With lead", "with-lead", "1 expired lease"),
        // Two lead kinds, in the order review, failed attempt, open question,
        // expired lease.
        (
            "LEADTWO",
            "With lead",
            "with-lead",
            "1 in review, 1 failed attempt",
        ),
        ("PROPONLY", "Needs you", "needs-you", "1 proposed"),
        // With lead.enabled true the feed leaves review and open_questions
        // out: the open question pages nobody, and the review reads With
        // lead from the task counts (AB-3790). A proposal still reads Needs
        // you there.
        ("LEADSON", "With lead", "with-lead", "1 in review"),
        ("LEADPROP", "Needs you", "needs-you", "1 proposed"),
        // An open question on a task with no needs-owner label is the lead's,
        // whatever state the task is in.
        ("QONLY", "With lead", "with-lead", "1 open question"),
        (
            "RQONLY",
            "With lead",
            "with-lead",
            "1 in review, 1 open question",
        ),
        ("RQCLAIM", "With lead", "with-lead", "1 open question"),
        (
            "RQREADY",
            "With lead",
            "with-lead",
            "1 in review, 2 open questions",
        ),
        (
            "QREV",
            "With lead",
            "with-lead",
            "1 in review, 1 open question",
        ),
        // The label with no open owner question is the lead's to convert
        // (AB-3986), the task's handoff question folded into it.
        ("OWNERQ", "With lead", "with-lead", "1 to convert"),
        ("OWNERNOQ", "With lead", "with-lead", "1 to convert"),
        // An open owner question is the owner's: a decision, and an action
        // even on a blocked task — the owner is what it waits on.
        ("OWNERASK", "Needs you", "needs-you", "1 owner decision"),
        ("OWNERACT", "Needs you", "needs-you", "1 owner action"),
        // A labelled task that is done or canceled does not count.
        ("OWNERSHUT", "Ready", "ready", "1 ready"),
        // A blocked task's handoff questions wait with it, but its label
        // without an open question is still the lead's to convert.
        ("OWNERBLK", "With lead", "with-lead", "1 to convert"),
        // Moving outranks Waiting.
        ("MIXED", "Moving", "moving", "1 in progress"),
        // With lead outranks Waiting.
        ("WAITREV", "With lead", "with-lead", "1 in review"),
        // A count above 1 reads in the plural.
        ("TWOQ", "With lead", "with-lead", "2 open questions"),
        // A project with no tasks at all.
        ("EMPTY", "Quiet", "quiet", "no open tasks"),
        // A done project shows its status, whatever is still open on it.
        ("DONE", "done", "quiet", "the project is done"),
        // A blocked task outranks a ready one.
        ("WAITING", "Waiting", "waiting", "1 blocked"),
        ("MOVING", "Moving", "moving", "1 in progress"),
        ("READY", "Ready", "ready", "1 ready"),
        ("QUIET", "Quiet", "quiet", "1 in backlog, nothing started"),
        // A paused project shows its own status, whatever else is open.
        ("PAUSED", "paused", "quiet", "the project is paused"),
    ];
    for (key, label, class, reason) in want {
        assert_eq!(
            badge_of(&body, key),
            (label.into(), class.into(), reason.into()),
            "{key}"
        );
    }

    // Active projects first, then paused and done ones, each group by key.
    let order: Vec<&str> = [
        "BOTH",
        "EMPTY",
        "FAILONLY",
        "LEADPROP",
        "LEADSON",
        "LEADTWO",
        "LEASEONLY",
        "MIXED",
        "MOVING",
        "NEEDY",
        "OWNERACT",
        "OWNERASK",
        "OWNERBLK",
        "OWNERNOQ",
        "OWNERQ",
        "OWNERSHUT",
        "PROPONLY",
        "QONLY",
        "QREV",
        "QUIET",
        "READY",
        "RQCLAIM",
        "RQONLY",
        "RQREADY",
        "TWOQ",
        "WAITING",
        "WAITREV",
        "DONE",
        "PAUSED",
    ]
    .into();
    let rows: Vec<String> = overview_data(&body)["projects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["key"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(rows, order, "row order");

    // The attention column counts what the badge counts: OWNERQ-1's
    // handoff question folds into its to-convert item, OWNERSHUT's closed
    // tasks are none, and OWNERBLK counts its two blocked tasks and the
    // labelled one's to-convert item.
    for (key, n) in [
        ("OWNERQ", 1),
        ("OWNERNOQ", 1),
        ("OWNERASK", 1),
        ("OWNERACT", 2),
        ("OWNERSHUT", 0),
        ("OWNERBLK", 3),
        ("NEEDY", 5),
        // The lead-enabled project's review and question are the lead's:
        // they are not attention items (AB-3790). The proposal is.
        ("LEADSON", 0),
        ("LEADPROP", 1),
    ] {
        assert_eq!(overview_row(&body, key)["attention"], n, "{key} attention");
    }

    // The Inbox lists a lead-enabled project's proposal: an unattended lead
    // does not accept it, so the owner must (AB-3790).
    let (_, inbox) = get_with(&w.base, "/inbox.json", Some("autobahn.internal")).await;
    let inbox: serde_json::Value = serde_json::from_str(&inbox).unwrap();
    let refs: Vec<&str> = inbox["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["reference"].as_str())
        .collect();
    assert!(refs.contains(&"LEADPROP-1"), "{inbox}");

    // /overview.json carries the same badges.
    let (_, json) = get_with(&w.base, "/overview.json", Some("autobahn.internal")).await;
    let json: serde_json::Value = serde_json::from_str(&json).unwrap();
    for key in ["OWNERQ", "QONLY", "OWNERSHUT"] {
        let row = json["projects"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["key"] == key)
            .unwrap();
        assert_eq!(row["badge"], overview_row(&body, key)["badge"], "{key}");
    }
}

#[tokio::test]
async fn overview_last_activity_is_relative_and_carries_the_exact_time() {
    let w = badge_world(&[]).await;
    // The fixture ends by moving the clock two minutes on, to expire the lease
    // on NEEDY-2. Put it back, so every event in the fixture reads as an
    // instant of the same time.
    w.svc.clock().set(BADGE_START);
    // Everything in the fixture happened at BADGE_START, so at that instant
    // each project with an event reads "just now".
    let body = page(&w, "/").await;
    let ready = overview_row(&body, "READY");
    assert_eq!(ready["last_activity"], "just now", "{body}");
    assert_eq!(ready["last_activity_at"], BADGE_START_UTC, "{body}");
    // A project whose events are gone says so, and has no timestamp.
    let empty = overview_row(&body, "EMPTY");
    assert_eq!(empty["last_activity"], "never", "{body}");
    assert!(empty["last_activity_at"].is_null(), "{body}");

    for (age, want) in [
        (MINUTE - 1, "just now"),
        (MINUTE, "1 min ago"),
        (2 * MINUTE, "2 min ago"),
        (59 * MINUTE, "59 min ago"),
        (HOUR, "1 h ago"),
        (2 * HOUR, "2 h ago"),
        (47 * HOUR, "47 h ago"),
        (48 * HOUR, "2 d ago"),
        (59 * DAY, "59 d ago"),
        (60 * DAY, "2 mo ago"),
        (400 * DAY, "13 mo ago"),
    ] {
        w.svc.clock().set(BADGE_START + age);
        let body = page(&w, "/").await;
        assert_eq!(
            overview_row(&body, "READY")["last_activity"],
            want,
            "{body}"
        );
    }
}

// ---- Workstream labels and the board filter (AB-162) ---------------------------

/// Alice's actor, from the fixture's token.
async fn alice_of(w: &World) -> autobahn_server::model::Actor {
    w.svc.authenticate(&w.token).await.unwrap()
}

/// The page data of a project page: the JSON in its shell.
async fn project_data(w: &World, path: &str) -> serde_json::Value {
    page_data(path, &page(w, path).await)
}

/// The board's cards, in column order.
fn cards(data: &serde_json::Value) -> Vec<&serde_json::Value> {
    data["columns"]
        .as_array()
        .unwrap_or_else(|| panic!("{data}"))
        .iter()
        .flat_map(|c| c["cards"].as_array().unwrap())
        .collect()
}

/// The board's card with this title, if any. The title also appears in the
/// recent-activity feed's page text, so only the cards are searched.
fn card<'a>(data: &'a serde_json::Value, title: &str) -> Option<&'a serde_json::Value> {
    cards(data).into_iter().find(|c| c["title"] == title)
}

/// The board's card with this reference; panics when there is none.
fn card_ref<'a>(data: &'a serde_json::Value, reference: &str) -> &'a serde_json::Value {
    cards(data)
        .into_iter()
        .find(|c| c["reference"] == reference)
        .unwrap_or_else(|| panic!("no card {reference}: {data}"))
}

fn board_has(data: &serde_json::Value, title: &str) -> bool {
    card(data, title).is_some()
}

/// The count shown in a board column's heading.
fn column_count(data: &serde_json::Value, title: &str) -> i64 {
    data["columns"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["title"] == title)
        .unwrap_or_else(|| panic!("no column {title}: {data}"))["count"]
        .as_i64()
        .unwrap()
}

#[tokio::test]
async fn board_cards_show_a_workstream_label_and_unassigned_tasks_show_none() {
    let w = world(&["SECRET"]).await;
    let alice = alice_of(&w).await;
    for (title, workstream) in [
        ("no-workstream-card", None),
        ("with-workstream-card", Some("login".to_string())),
    ] {
        task(
            &w.svc,
            &alice,
            NewTask {
                project: "WEB".into(),
                title: title.into(),
                workstream,
                ..Default::default()
            },
        )
        .await;
    }
    let data = project_data(&w, "/p/WEB?view=board").await;
    // The label carries the workstream's name, its slug (the `?ws=` link)
    // and its palette index. The fixture's "login" is the project's first
    // workstream, so 0. The name reaches the JSON as text, not markup.
    let ws = &card(&data, "with-workstream-card").unwrap()["ws"];
    assert_eq!(
        *ws,
        serde_json::json!({"name": format!("Login {T_WORKSTREAM}"), "slug": "login", "color": 0})
    );
    // The unassigned task's card has no workstream label.
    assert!(card(&data, "no-workstream-card").unwrap()["ws"].is_null());
}

#[tokio::test]
async fn board_filters_by_workstream_and_notes_an_unknown_slug() {
    let w = world(&["SECRET"]).await;
    let alice = alice_of(&w).await;
    for (title, workstream) in [
        ("ws-login-task", Some("login".to_string())),
        ("ws-none-task", None),
    ] {
        task(
            &w.svc,
            &alice,
            NewTask {
                project: "WEB".into(),
                title: title.into(),
                workstream,
                ..Default::default()
            },
        )
        .await;
    }
    // The unfiltered board has no heading or note.
    let data = project_data(&w, "/p/WEB?view=board").await;
    assert!(
        data["ws_filter"].is_null() && data["ws_note"].is_null(),
        "{data}"
    );
    assert!(board_has(&data, "ws-login-task") && board_has(&data, "ws-none-task"));
    // ?ws=<slug> shows only that workstream's tasks, with a heading that
    // names the workstream.
    let data = project_data(&w, "/p/WEB?view=board&ws=login").await;
    assert!(board_has(&data, "ws-login-task"), "{data}");
    assert!(!board_has(&data, "ws-none-task"), "{data}");
    assert_eq!(data["ws_filter"], format!("Login {T_WORKSTREAM}"));
    assert!(data["ws_note"].is_null());
    // The slug is matched case-insensitively and trimmed.
    let data = project_data(&w, "/p/WEB?view=board&ws=%20LOGIN%20").await;
    assert!(board_has(&data, "ws-login-task"), "{data}");
    // A workstream whose slug is "none" is an ordinary workstream: ?ws=none
    // filters to it, and ?ws=- is the no-workstream filter.
    w.svc
        .create_workstream(
            &alice,
            autobahn_server::service::NewWorkstream {
                project: "WEB".into(),
                slug: "none".into(),
                name: "NoneWs".into(),
                goal: "g".into(),
                done_condition: None,
                state: None,
            },
        )
        .await
        .unwrap();
    task(
        &w.svc,
        &alice,
        NewTask {
            project: "WEB".into(),
            title: "ws-slug-none-task".into(),
            workstream: Some("none".into()),
            ..Default::default()
        },
    )
    .await;
    let data = project_data(&w, "/p/WEB?view=board&ws=none").await;
    assert!(board_has(&data, "ws-slug-none-task"), "{data}");
    assert!(!board_has(&data, "ws-none-task"), "{data}");
    assert!(!board_has(&data, "ws-login-task"), "{data}");
    assert_eq!(data["ws_filter"], "NoneWs");
    // ?ws=- shows only the tasks with no workstream.
    let data = project_data(&w, "/p/WEB?view=board&ws=-").await;
    assert!(!board_has(&data, "ws-slug-none-task"), "{data}");
    assert!(board_has(&data, "ws-none-task"), "{data}");
    assert!(!board_has(&data, "ws-login-task"), "{data}");
    assert_eq!(data["ws_filter"], "(none)");
    assert!(data["ws_note"].is_null());
    // An unknown slug is a 200 with an empty board and a note, not an error.
    let data = project_data(&w, "/p/WEB?view=board&ws=nope").await;
    assert_eq!(data["ws_note"], "no workstream \"nope\" in this project");
    assert_eq!(data["ws_filter"], "nope");
    assert!(cards(&data).is_empty(), "{data}");
    assert_eq!(column_count(&data, "Backlog"), 0);
    // The legend and the other sections do not depend on ?ws=.
    let all = project_data(&w, "/p/WEB?view=board").await;
    for k in ["workstreams", "docs", "events", "key", "name"] {
        assert_eq!(data[k], all[k], "{k}");
    }
}

#[tokio::test]
async fn the_workstream_legend_lists_each_workstream_with_counts() {
    let w = world(&["SECRET"]).await;
    let alice = alice_of(&w).await;
    // Created after the fixture's "login", so it takes the next colour.
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    w.svc
        .create_workstream(
            &alice,
            autobahn_server::service::NewWorkstream {
                project: "WEB".into(),
                slug: "billing".into(),
                name: "Billing".into(),
                goal: "the invoices".into(),
                done_condition: None,
                state: None,
            },
        )
        .await
        .unwrap();
    for state in [TaskState::Ready, TaskState::Ready, TaskState::Done] {
        task(
            &w.svc,
            &alice,
            NewTask {
                project: "WEB".into(),
                title: "invoice-task".into(),
                workstream: Some("billing".into()),
                state: Some(state),
                ..Default::default()
            },
        )
        .await;
    }
    let data = project_data(&w, "/p/WEB?view=board").await;
    // Each workstream's legend row has its palette index, goal and counts.
    // Colours go by creation order: "login" (fixture) is 0, "billing" 1,
    // although "billing" sorts first by name.
    let row = |slug: &str| {
        data["workstreams"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["slug"] == slug)
            .unwrap_or_else(|| panic!("{slug}: {data}"))
    };
    let billing = row("billing");
    assert_eq!(billing["color"], 1);
    assert_eq!(billing["name"], "Billing");
    assert_eq!(billing["goal"], "the invoices");
    // Open 2 (the two ready tasks) and done 1.
    assert_eq!(
        (&billing["open_tasks"], &billing["done_tasks"]),
        (&2.into(), &1.into())
    );
    let login = row("login");
    assert_eq!(login["color"], 0);
    assert_eq!(login["goal"], "a working login");
    // The card agrees with the legend.
    assert_eq!(card(&data, "invoice-task").unwrap()["ws"]["color"], 1);
}

#[tokio::test]
async fn workstream_colours_follow_creation_order_and_wrap_after_ten() {
    let w = world(&["SECRET"]).await;
    let alice = alice_of(&w).await;
    // The fixture's "login" is 0. Eleven more, each a few ms later: 1 to 9,
    // then 0 again. Slugs are in reverse alphabetical order, so a colour by
    // name or by hash order would not match.
    for i in 0..11 {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let slug = format!("w{:02}", 20 - i);
        w.svc
            .create_workstream(
                &alice,
                autobahn_server::service::NewWorkstream {
                    project: "WEB".into(),
                    slug,
                    name: format!("N{i}"),
                    goal: "g".into(),
                    done_condition: None,
                    state: None,
                },
            )
            .await
            .unwrap();
    }
    let data = project_data(&w, "/p/WEB?view=board").await;
    for i in 0..11 {
        let slug = format!("w{:02}", 20 - i);
        let want = (i + 1) % 10;
        let row = data["workstreams"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["slug"] == slug.as_str())
            .unwrap();
        assert_eq!(row["color"], want, "{slug}: {data}");
    }
}

/// Create `n` tasks in WEB titled `{prefix}-{i}`.
async fn bulk_tasks(w: &World, n: usize, prefix: &str, state: TaskState, workstream: Option<&str>) {
    let alice = alice_of(w).await;
    for i in 0..n {
        task(
            &w.svc,
            &alice,
            NewTask {
                project: "WEB".into(),
                title: format!("{prefix}-{i}"),
                state: Some(state),
                workstream: workstream.map(str::to_string),
                ..Default::default()
            },
        )
        .await;
    }
}

/// The board column with this title.
fn column<'a>(data: &'a serde_json::Value, title: &str) -> &'a serde_json::Value {
    data["columns"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["title"] == title)
        .unwrap_or_else(|| panic!("no column {title}: {data}"))
}

fn card_count(data: &serde_json::Value, title: &str) -> usize {
    column(data, title)["cards"].as_array().unwrap().len()
}

fn column_titles(data: &serde_json::Value) -> Vec<&str> {
    data["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["title"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn a_board_column_shows_twenty_cards_and_links_to_the_rest() {
    let w = world(&["SECRET"]).await;
    let before = project_data(&w, "/p/WEB?view=board").await;
    let ready = column_count(&before, "Ready") as usize;
    let backlog = column_count(&before, "Backlog") as usize;
    bulk_tasks(&w, 25 - ready, "bulk-ready", TaskState::Ready, None).await;
    bulk_tasks(&w, 3 - backlog, "bulk-backlog", TaskState::Backlog, None).await;
    // Past the 100 tasks of the brief's list, which ready tasks sort ahead of
    // backlog in.
    bulk_tasks(&w, 100, "bulk-blocked", TaskState::Blocked, None).await;

    let data = project_data(&w, "/p/WEB?view=board").await;
    assert_eq!(column_count(&data, "Ready"), 25, "{data}");
    assert_eq!(card_count(&data, "Ready"), 20, "{data}");
    assert_eq!(
        column(&data, "Ready")["more"],
        serde_json::json!({ "count": 5, "href": "/p/WEB?state=ready" })
    );
    assert_eq!(column_count(&data, "Backlog"), 3, "{data}");
    assert_eq!(card_count(&data, "Backlog"), 3, "{data}");
    assert!(column(&data, "Backlog")["more"].is_null(), "{data}");
    assert!(data["state_filter"].is_null() && data["state_note"].is_null());

    let data = project_data(&w, "/p/WEB?state=%20READY%20&days=7").await;
    assert_eq!(column_titles(&data), ["Ready"], "{data}");
    assert_eq!(card_count(&data, "Ready"), 25, "{data}");
    assert!(column(&data, "Ready")["more"].is_null(), "{data}");
    assert_eq!(data["state_filter"], "Ready");
    assert_eq!(data["state_clear_href"], "/p/WEB?view=board");
    assert!(data["state_note"].is_null(), "{data}");
    assert_eq!(
        data["period_links"][0]["href"], "/p/WEB?state=ready&days=7",
        "{data}"
    );
}

#[tokio::test]
async fn a_board_column_puts_higher_priority_cards_first() {
    let w = world(&["SECRET"]).await;
    let alice = alice_of(&w).await;
    bulk_tasks(&w, 25, "normal", TaskState::Ready, None).await;
    // Created last, so only its priority puts it first.
    task(
        &w.svc,
        &alice,
        NewTask {
            project: "WEB".into(),
            title: "urgent".into(),
            state: Some(TaskState::Ready),
            priority: Some(0),
            ..Default::default()
        },
    )
    .await;
    let data = project_data(&w, "/p/WEB?view=board").await;
    assert_eq!(
        column(&data, "Ready")["cards"][0]["title"],
        "urgent",
        "{data}"
    );
}

#[tokio::test]
async fn a_state_board_combines_with_a_workstream_filter() {
    let w = world(&["SECRET"]).await;
    bulk_tasks(&w, 22, "login-ready", TaskState::Ready, Some("login")).await;
    bulk_tasks(&w, 1, "login-backlog", TaskState::Backlog, Some("login")).await;
    bulk_tasks(&w, 4, "other-ready", TaskState::Ready, None).await;

    let data = project_data(&w, "/p/WEB?view=board&ws=login").await;
    // The counts are the workstream's, not the project's or the cards'.
    assert_eq!(column_count(&data, "Ready"), 22, "{data}");
    assert_eq!(card_count(&data, "Ready"), 20, "{data}");
    assert_eq!(
        column(&data, "Ready")["more"],
        serde_json::json!({ "count": 2, "href": "/p/WEB?ws=login&state=ready" })
    );

    let data = project_data(&w, "/p/WEB?ws=login&state=ready").await;
    assert_eq!(column_titles(&data), ["Ready"], "{data}");
    assert_eq!(column_count(&data, "Ready"), 22, "{data}");
    assert_eq!(card_count(&data, "Ready"), 22, "{data}");
    assert!(!board_has(&data, "other-ready-0"), "{data}");
    assert_eq!(data["ws_clear_href"], "/p/WEB?state=ready");
    assert_eq!(data["state_clear_href"], "/p/WEB?view=board&ws=login");
    assert_eq!(
        data["period_links"][0]["href"], "/p/WEB?ws=login&state=ready&days=7",
        "{data}"
    );

    let data = project_data(&w, "/p/WEB?ws=-&state=ready").await;
    assert!(board_has(&data, "other-ready-0"), "{data}");
    assert!(!board_has(&data, "login-ready-0"), "{data}");
    assert_eq!(
        column_count(&data, "Ready") as usize,
        card_count(&data, "Ready"),
        "{data}"
    );
}

#[tokio::test]
async fn an_unknown_state_empties_the_board_with_a_note() {
    let w = world(&["SECRET"]).await;
    bulk_tasks(&w, 1, "ready", TaskState::Ready, None).await;
    // `done` is a task state with no board column.
    for (path, value) in [
        ("/p/WEB?state=nope", "nope"),
        ("/p/WEB?state=done&ws=login", "done"),
    ] {
        let data = project_data(&w, path).await;
        assert_eq!(
            data["state_note"],
            format!("no board column for state {value:?}"),
            "{data}"
        );
        assert_eq!(data["state_filter"], value);
        assert_eq!(column_titles(&data).len(), 5, "{data}");
        assert!(cards(&data).is_empty(), "{data}");
        for title in column_titles(&data) {
            assert_eq!(column_count(&data, title), 0, "{data}");
            assert!(column(&data, title)["more"].is_null(), "{data}");
        }
        assert!(
            !data["period_links"][0]["href"]
                .as_str()
                .unwrap()
                .contains("state="),
            "{data}"
        );
    }
}

#[tokio::test]
async fn a_state_board_says_when_it_stops_at_five_hundred() {
    let w = world(&["SECRET"]).await;
    bulk_tasks(&w, 501, "many", TaskState::Backlog, None).await;
    let data = project_data(&w, "/p/WEB?state=backlog").await;
    let total = column_count(&data, "Backlog");
    assert!(total > 500, "{data}");
    assert_eq!(card_count(&data, "Backlog"), 500);
    assert_eq!(
        data["state_note"],
        format!("Only the first 500 of {total} tasks are shown: that is the most the board lists.")
    );
}

#[tokio::test]
async fn task_page_shows_the_workstream_label_linking_to_the_filtered_board() {
    let w = world(&["SECRET"]).await;
    let alice = alice_of(&w).await;
    let with_ws = task(
        &w.svc,
        &alice,
        NewTask {
            project: "WEB".into(),
            title: "labelled".into(),
            workstream: Some("login".into()),
            ..Default::default()
        },
    )
    .await;
    let no_ws = task(
        &w.svc,
        &alice,
        NewTask {
            project: "WEB".into(),
            title: "unlabelled".into(),
            ..Default::default()
        },
    )
    .await;
    // "login" is the project's first workstream, so ws0.
    let body = page(&w, &format!("/t/{with_ws}")).await;
    assert!(
        body.contains("tag ws0\" href=\"/p/WEB?ws=login\">Login "),
        "{body}"
    );
    // A task in the project's second workstream gets ws1 on its page, the
    // same class the creation-order map gives the board and the legend.
    w.svc
        .create_workstream(
            &alice,
            autobahn_server::service::NewWorkstream {
                project: "WEB".into(),
                slug: "billing".into(),
                name: "Billing".into(),
                goal: "g".into(),
                done_condition: None,
                state: None,
            },
        )
        .await
        .unwrap();
    let second = task(
        &w.svc,
        &alice,
        NewTask {
            project: "WEB".into(),
            title: "second-ws".into(),
            workstream: Some("billing".into()),
            ..Default::default()
        },
    )
    .await;
    let body = page(&w, &format!("/t/{second}")).await;
    assert!(
        body.contains("tag ws1\" href=\"/p/WEB?ws=billing\">Billing<"),
        "{body}"
    );
    // A task with no workstream shows no label and no filter link.
    let body = page(&w, &format!("/t/{no_ws}")).await;
    assert!(!body.contains("?ws="), "{body}");
}

#[tokio::test]
async fn a_workstream_name_with_html_renders_escaped() {
    let w = world(&["SECRET"]).await;
    let alice = alice_of(&w).await;
    let ref_ = task(
        &w.svc,
        &alice,
        NewTask {
            project: "WEB".into(),
            title: "labelled".into(),
            workstream: Some("login".into()),
            ..Default::default()
        },
    )
    .await;
    // The fixture's workstream name is "Login <u>t-ws</u>". The project page
    // carries it in its JSON with `<` and `>` escaped, so the shell has no
    // raw markup; the task page escapes it in HTML.
    for path in ["/p/WEB", "/p/WEB?ws=login"] {
        let body = page(&w, path).await;
        assert!(!body.contains("<u>t-ws"), "{path} shows raw HTML");
        assert!(body.contains("\\u003cu\\u003et-ws"), "{path}: {body}");
        let data = page_data(path, &body);
        assert!(
            data.to_string().contains(&format!("Login {T_WORKSTREAM}")),
            "{path}"
        );
    }
    let body = page(&w, &format!("/t/{ref_}")).await;
    assert!(
        body.contains(&format!("Login {}</a>", escaped(T_WORKSTREAM))),
        "{body}"
    );
    assert!(!body.contains("<u>t-ws"), "task page shows raw HTML");
}

#[tokio::test]
async fn a_hidden_project_workstream_filter_answers_like_a_missing_one() {
    let w = world(&["SECRET"]).await;
    for (hidden, missing) in [
        ("/p/SECRET?ws=login", "/p/nopes?ws=login"),
        ("/p/secret?ws=-", "/p/nope?ws=-"),
        ("/p/SECRET?ws=nope", "/p/NOPES?ws=nope"),
    ] {
        let (hs, hb) = get_with(&w.base, hidden, None).await;
        let (ms, mb) = get_with(&w.base, missing, None).await;
        assert_eq!((hs, ms), (404, 404), "{hidden} {missing}");
        let norm = |b: &str, k: &str| {
            b.replace(k, "KEY")
                .replace(&k.to_ascii_uppercase(), "KEY")
                .replace(&k.to_ascii_lowercase(), "KEY")
        };
        let key = |p: &str| {
            p.split('/')
                .nth(2)
                .unwrap()
                .split('?')
                .next()
                .unwrap()
                .to_string()
        };
        assert_eq!(
            norm(&hb, &key(hidden)),
            norm(&mb, &key(missing)),
            "{hidden} vs {missing}"
        );
    }
}

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;

// ---- Usage pages, heatmaps and JSON (AB-158) -------------------------------

/// The hidden project's figures: each must be absent from every usage page,
/// JSON document, total and heatmap cell.
const SECRET_COST: &str = "777.77";
const SECRET_TOKENS: &str = "7777777";

/// The CSP every UI response carries, written out so a change to the
/// constant in `src/web/mod.rs` fails the test.
const WANT_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
    connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// The new pages and JSON endpoints.
const USAGE_PAGES: [&str; 4] = ["/usage", "/usage?project=WEB", "/", "/p/WEB"];
const USAGE_JSON: [&str; 6] = [
    "/overview.json",
    "/usage.json",
    "/usage.json?days=7",
    "/usage.json?project=WEB",
    "/heatmaps.json",
    "/p/WEB/usage.json",
];

fn usage_of(input: i64, output: i64, cost: f64) -> autobahn_server::usage::Usage {
    autobahn_server::usage::Usage {
        input_tokens: Some(input),
        output_tokens: Some(output),
        cost_usd: Some(cost),
        turns: Some(1),
        ..Default::default()
    }
}

async fn usage_attempt(
    w: &World,
    who: &autobahn_server::model::Actor,
    task: &str,
    model: &str,
    usage: autobahn_server::usage::Usage,
) {
    w.svc
        .record_attempt(
            who,
            &NewAttempt {
                job_id: None,
                served_models: None,
                agent_session_id: None,
                task: task.into(),
                agent: AgentInfo {
                    agent: "pi".into(),
                    model: Some(model.into()),
                    ..Default::default()
                },
                worker: Some("pi-usage".into()),
                outcome: AttemptOutcome::Succeeded,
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
                usage: Some(usage),
                sibling_refs: None,
                default_branch_commit: None,
                delivered_memories: vec![],
                memory_arm: None,
                memory_fetch_status: None,
                idempotency_key: None,
            },
        )
        .await
        .unwrap();
}

async fn usage_lead(
    w: &World,
    who: &autobahn_server::model::Actor,
    project: &str,
    session: &str,
    tokens: i64,
    cost: f64,
) {
    let now = w.svc.clock().now();
    w.svc
        .record_lead_usage(
            who,
            project,
            &serde_json::from_value(serde_json::json!({
                "session_id": session,
                "windows": [{
                    "started_at": now,
                    "ended_at": now,
                    "model": "lead-model",
                    "usage": { "input_tokens": tokens, "turns": 1, "cost_usd": cost },
                }],
            }))
            .unwrap(),
        )
        .await
        .unwrap();
}

/// The base world plus usage, all recorded today:
///
/// - WEB: an attempt on WEB-1 by pi-usage/m-usage (1000 + 200 tokens,
///   $1.25), and a lead window ($0.50, 500 tokens) while WEB-1 holds the
///   project's only lease, so it is attributed to WEB-1; WEB-1 is then
///   completed.
/// - OPS: a lead window ($2.50, 2500 tokens) with no task leased, so it is
///   unattributed.
/// - SECRET (hidden): an attempt and a lead window with 7777777 tokens and
///   $777.77 each, SECRET-2 claimed and completed, and 50 more events.
///
/// Visible totals: attempts $1.25, lead $3.00 (of which $2.50
/// unattributed), $4.25 in all; 4200 tokens.
async fn usage_world() -> World {
    let w = world(&["SECRET"]).await;
    let worker = w.svc.authenticate(&w.token).await.unwrap();
    let (lead_a, _) = w
        .svc
        .create_token("alice", Some("lead-a"), "")
        .await
        .unwrap();
    let (lead_b, _) = w.svc.create_token("bob", Some("lead-b"), "").await.unwrap();
    usage_attempt(&w, &worker, "WEB-1", "m-usage", usage_of(1000, 200, 1.25)).await;
    usage_lead(&w, &lead_a, "WEB", "lead-web", 500, 0.5).await;
    usage_lead(&w, &lead_b, "OPS", "lead-ops", 2500, 2.5).await;
    w.svc
        .complete_task(&worker, "WEB-1", "done", None, None)
        .await
        .unwrap();

    w.svc
        .claim_task(&worker, "SECRET-2", None, None)
        .await
        .unwrap();
    usage_attempt(
        &w,
        &worker,
        "SECRET-2",
        "m-secret",
        usage_of(7_000_000, 777_777, 777.77),
    )
    .await;
    usage_lead(&w, &lead_a, "SECRET", "lead-secret", 7_777_777, 777.77).await;
    w.svc
        .complete_task(&worker, "SECRET-2", "done", None, None)
        .await
        .unwrap();
    let now = w.svc.clock().now();
    sqlx::query(
        "WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM s WHERE i < 50) \
         INSERT INTO events (at, customer_id, project_id, kind, data) \
         SELECT ?1, p.customer_id, p.id, 'project_updated', '{}' \
         FROM s, projects p WHERE p.key = 'SECRET'",
    )
    .bind(now)
    .execute(w.svc.pool())
    .await
    .unwrap();
    w
}

/// GET `path` and return the status, the headers and the body bytes.
async fn fetch(w: &World, path: &str) -> (u16, reqwest::header::HeaderMap, Vec<u8>) {
    let resp = reqwest::get(format!("{}{path}", w.base)).await.unwrap();
    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    (status, headers, resp.bytes().await.unwrap().to_vec())
}

async fn json(w: &World, path: &str) -> serde_json::Value {
    let (status, headers, body) = fetch(w, path).await;
    let body = String::from_utf8(body).unwrap();
    assert_eq!(status, 200, "{path}: {body}");
    assert_eq!(
        headers.get("content-type").unwrap().to_str().unwrap(),
        "application/json",
        "{path}"
    );
    serde_json::from_str(&body).unwrap()
}

fn today(w: &World) -> String {
    chrono::DateTime::from_timestamp_millis(w.svc.clock().now())
        .unwrap()
        .format("%Y-%m-%d")
        .to_string()
}

/// A number within a cent of `want`.
fn cents(v: &serde_json::Value, want: f64) -> bool {
    v.as_f64().is_some_and(|x| (x - want).abs() < 0.005)
}

#[tokio::test]
async fn usage_page_carries_the_json_figures_and_the_notes() {
    let w = usage_world().await;
    // The page's data is /usage.json's, byte for byte once parsed.
    let u = json_and_shell(&w, "/usage", "/usage.json").await;
    assert_eq!(u["days"], 30);
    assert!(cents(&u["kinds"]["total"]["cost_usd"], 4.25), "{u}");
    // By project: WEB attempts 1.25, lead 0.50; OPS lead 2.50, all of it
    // unattributed.
    let by_key = |k: &str| {
        u["projects"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["key"] == k)
            .unwrap_or_else(|| panic!("no project {k}: {u}"))
            .clone()
    };
    assert!(cents(&by_key("WEB")["attempts"]["cost_usd"], 1.25), "{u}");
    assert!(cents(&by_key("WEB")["lead"]["cost_usd"], 0.5), "{u}");
    assert_eq!(by_key("WEB")["total"]["tokens"], 1700, "{u}");
    assert!(
        cents(&by_key("OPS")["lead_unattributed"]["cost_usd"], 2.5),
        "{u}"
    );
    // By model and worker.
    let models = u["by_model"].as_array().unwrap();
    assert!(
        models.iter().any(|m| m["kind"] == "attempt"
            && m["worker"] == "pi-usage"
            && m["model"] == "m-usage"),
        "{u}"
    );
    assert!(
        models
            .iter()
            .any(|m| m["kind"] == "lead" && m["worker"].is_null() && m["model"] == "lead-model"),
        "{u}"
    );
    // Top tasks: WEB-1 has the attempt and the attributed lead.
    assert_eq!(u["top_tasks"][0]["task"], "WEB-1");
    assert_eq!(u["top_tasks"][0]["tokens"], 1700);
    // The notes.
    assert!(u["note"].as_str().unwrap().contains("is notional"));
    assert!(
        u["not_covered"]
            .as_str()
            .unwrap()
            .contains("Not counted: lead sessions before server 0.1.20")
    );
    // The page is the Svelte shell: its script and the one data element.
    let body = page(&w, "/usage").await;
    assert!(body.contains("<script type=\"module\""), "{body}");
    assert!(body.contains("<title>Usage"), "{body}");
    let week = json_and_shell(&w, "/usage?days=7", "/usage.json?days=7").await;
    assert_eq!(week["days"], 7);
}

#[tokio::test]
async fn usage_json_carries_the_page_figures() {
    let w = usage_world().await;
    let u = json(&w, "/usage.json").await;
    assert_eq!(u["days"], 30);
    assert_eq!(u["to"], today(&w));
    assert!(cents(&u["kinds"]["total"]["cost_usd"], 4.25), "{u}");
    assert!(cents(&u["kinds"]["attempts"]["cost_usd"], 1.25), "{u}");
    assert!(cents(&u["kinds"]["lead"]["cost_usd"], 3.0), "{u}");
    assert!(
        cents(&u["kinds"]["lead_unattributed"]["cost_usd"], 2.5),
        "{u}"
    );
    assert_eq!(u["kinds"]["total"]["tokens"], 4200);
    let keys: Vec<&str> = u["projects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["key"].as_str().unwrap())
        .collect();
    // Most spend first.
    assert_eq!(keys, ["OPS", "WEB"], "{u}");
    assert_eq!(u["top_tasks"][0]["task"], "WEB-1");
    assert!(cents(&u["top_tasks"][0]["cost_usd"], 1.75), "{u}");
    let day = &u["daily"].as_array().unwrap()[0];
    assert_eq!(day["day"], today(&w));
    assert!(cents(&day["cost_usd"], 4.25), "{u}");
    assert!(u["note"].as_str().unwrap().contains("notional"));
    assert!(u["not_covered"].as_str().unwrap().contains("0.1.20"));

    let p = json(&w, "/p/WEB/usage.json").await;
    assert!(
        cents(&p["usage"]["kinds"]["total"]["cost_usd"], 1.75),
        "{p}"
    );
    assert!(cents(&p["usage"]["kinds"]["lead"]["cost_usd"], 0.5), "{p}");
    let h = &p["heatmaps"]["days"].as_array().unwrap()[0];
    assert_eq!(h["day"], today(&w));
    assert_eq!(h["completed"], 1, "{p}");
    assert_eq!(h["tokens"], 1700, "{p}");
}

/// The `model_scorecard` MCP tool's result, called as alice.
async fn mcp_scorecard(w: &World, args: serde_json::Value) -> serde_json::Value {
    use rmcp::ServiceExt;
    use rmcp::transport::StreamableHttpClientTransport;
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
    let cfg = StreamableHttpClientTransportConfig::with_uri(format!("{}/mcp", w.base))
        .auth_header(w.token.clone());
    let client = rmcp::model::ClientConfig::default()
        .serve(StreamableHttpClientTransport::from_config(cfg))
        .await
        .unwrap();
    let params = rmcp::model::CallToolRequestParams::new("model_scorecard")
        .with_arguments(args.as_object().unwrap().clone());
    let r = client.call_tool(params).await.unwrap();
    r.structured_content.expect("a structured result")
}

#[tokio::test]
async fn the_usage_page_and_the_mcp_call_give_the_same_scorecard() {
    let w = usage_world().await;
    let u = json(&w, "/usage.json?days=7").await;
    let card = &u["scorecard"];
    // The base world's rejected attempt by m1 and usage_world's unreviewed
    // one by m-usage; the hidden project's is not listed.
    assert_eq!(card["reviewed_attempts"], 1, "{u}");
    assert_eq!(card["unreviewed_attempts"], 1, "{u}");
    let models: Vec<&str> = card["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["model"].as_str().unwrap())
        .collect();
    assert_eq!(models, ["m1", "m-usage"], "{u}");
    assert!(!card.to_string().contains("m-secret"), "{u}");
    assert_eq!(card["from"], u["from"], "{u}");

    // The MCP call sees every project of the actor's, hidden or not, so it
    // is compared project by project.
    let from = u["from"].as_str().unwrap();
    let web = mcp_scorecard(&w, serde_json::json!({"project": "WEB", "from": from})).await;
    assert_eq!(&web, card);

    let p = json_and_shell(&w, "/usage?days=7", "/usage.json?days=7").await;
    assert_eq!(p["scorecard"], *card);
}

#[tokio::test]
async fn heatmaps_count_events_completions_and_spend_per_day() {
    let w = usage_world().await;
    let h = json(&w, "/heatmaps.json").await;
    assert_eq!(h["to"], today(&w));
    let days = h["days"].as_array().unwrap();
    let d = days.iter().find(|d| d["day"] == today(&w)).unwrap();
    // The visible projects' events today, read from the service; the
    // hidden project's are not in the cell.
    let mut visible = 0;
    let admin = w.svc.create_user("viewer", "Viewer", true).await.unwrap();
    for key in ["WEB", "OPS"] {
        visible += w
            .svc
            .activity_by_day(&admin, key, &today(&w))
            .await
            .unwrap()
            .iter()
            .map(|a| a.events)
            .sum::<i64>();
    }
    let secret: i64 = w
        .svc
        .activity_by_day(&admin, "SECRET", &today(&w))
        .await
        .unwrap()
        .iter()
        .map(|a| a.events)
        .sum();
    assert!(secret > 50, "{secret}");
    assert_eq!(d["events"], visible, "{h}");
    // WEB-1 was completed; SECRET-2 was too, and is not counted.
    assert_eq!(d["completed"], 1, "{h}");
    assert!(cents(&d["cost_usd"], 4.25), "{h}");
    assert_eq!(d["tokens"], 4200, "{h}");
}

#[tokio::test]
async fn a_hidden_project_is_absent_from_usage_pages_json_totals_and_heatmaps() {
    let w = usage_world().await;
    for path in USAGE_PAGES.iter().chain(USAGE_JSON.iter()) {
        let (status, _, body) = fetch(&w, path).await;
        let body = String::from_utf8(body).unwrap();
        assert_eq!(status, 200, "{path}");
        assert_no_hidden(path, &body);
        for s in [SECRET_COST, SECRET_TOKENS, "m-secret", "lead-secret"] {
            assert!(!body.contains(s), "{path} shows {s}: {body}");
        }
    }
    // Its own JSON answers like a missing project's.
    let (hs, _, _) = fetch(&w, "/p/SECRET/usage.json").await;
    let (ms, _, _) = fetch(&w, "/p/NOPES/usage.json").await;
    assert_eq!((hs, ms), (404, 404));
    // Without the exclusion, the same figures do show: the absence above
    // is the exclusion's doing.
    let open = world(&[]).await;
    let worker = open.svc.authenticate(&open.token).await.unwrap();
    open.svc
        .claim_task(&worker, "SECRET-2", None, None)
        .await
        .unwrap();
    usage_attempt(
        &open,
        &worker,
        "SECRET-2",
        "m-secret",
        usage_of(7_000_000, 777_777, 777.77),
    )
    .await;
    let body = page(&open, "/usage").await;
    assert!(
        body.contains(SECRET_COST) && body.contains("m-secret"),
        "{body}"
    );
    let h = json(&open, "/heatmaps.json").await;
    assert!(h.to_string().contains(SECRET_TOKENS), "{h}");
}

/// An attempt with token counts and no cost (`cost_usd: None`, as for agy
/// workers) still shows its tokens across `/usage`, `/p/KEY`, `/heatmaps.json`,
/// the model scorecard and the task page, without inventing a cost.
#[tokio::test]
async fn usage_pages_and_scorecard_show_tokens_for_an_attempt_without_cost() {
    let w = world(&[]).await;
    let alice = w.svc.authenticate(&w.token).await.unwrap();
    let (worker, _) = w
        .svc
        .create_token("alice", Some("antigravity"), "")
        .await
        .unwrap();
    let (reviewer, _) = w
        .svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    let t = task(
        &w.svc,
        &alice,
        NewTask {
            project: "WEB".into(),
            title: "Agy task".into(),
            state: Some(TaskState::Ready),
            labels: vec!["feature".into()],
            ..Default::default()
        },
    )
    .await;
    w.svc.claim_task(&worker, &t, None, None).await.unwrap();
    let attempt_id = w
        .svc
        .record_attempt(
            &worker,
            &NewAttempt {
                task: t.clone(),
                agent: AgentInfo {
                    agent: "antigravity".into(),
                    model: Some("gemini-no-cost".into()),
                    ..Default::default()
                },
                worker: Some("agy".into()),
                outcome: AttemptOutcome::Succeeded,
                error: None,
                base_commit: "93d4dfc".into(),
                code: None,
                handoff_id: None,
                duration_ms: Some(15_000),
                prompt: "p".into(),
                prompt_sources: vec![],
                prompt_template: None,
                prompt_template_version: None,
                trajectory: None,
                trajectory_format: None,
                diff: None,
                usage: Some(autobahn_server::usage::Usage {
                    input_tokens: Some(3000),
                    output_tokens: Some(500),
                    cache_read_tokens: Some(10_000),
                    turns: Some(4),
                    cost_usd: None,
                    ..Default::default()
                }),
                job_id: None,
                served_models: None,
                agent_session_id: None,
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
    w.svc
        .review_attempt(
            &reviewer,
            &t,
            &attempt_id,
            &NewReview {
                verdict: Verdict::Accept,
                findings: vec![],
                claims: vec![],
                corrected_handoff: None,
                corrected_by: None,
                agent: Some(AgentInfo {
                    agent: "claude-code".into(),
                    model: Some("claude-opus-5-5".into()),
                    ..Default::default()
                }),
                prompt_template: None,
                prompt_template_version: None,
                usage: None,
                usage_window: None,
                usage_omitted: None,
            },
        )
        .await
        .unwrap();

    // /usage.json: projects, kinds, by_model, top_tasks, daily, scorecard.
    let u = json(&w, "/usage.json?days=7").await;
    assert_eq!(u["kinds"]["attempts"]["tokens"], 13_500, "{u}");
    assert_eq!(u["kinds"]["attempts"]["with_usage"], 1, "{u}");
    assert_eq!(u["kinds"]["attempts"]["with_cost"], 0, "{u}");
    assert_eq!(
        u["kinds"]["attempts"]["cost_usd"],
        serde_json::Value::Null,
        "{u}"
    );
    let model_row = u["by_model"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["model"] == "gemini-no-cost")
        .expect("gemini-no-cost row in by_model");
    assert_eq!(model_row["tokens"], 13_500, "{model_row}");
    assert_eq!(model_row["with_cost"], 0, "{model_row}");
    assert_eq!(
        model_row["cost_usd"],
        serde_json::Value::Null,
        "{model_row}"
    );
    let task_row = u["top_tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["task"] == t)
        .expect("task row in top_tasks");
    assert_eq!(task_row["tokens"], 13_500, "{task_row}");
    assert_eq!(task_row["with_cost"], 0, "{task_row}");
    assert_eq!(task_row["cost_usd"], serde_json::Value::Null, "{task_row}");
    let day_row = u["daily"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["day"] == today(&w))
        .expect("today in daily");
    assert_eq!(day_row["tokens"], 13_500, "{day_row}");
    assert_eq!(day_row["with_cost"], 0, "{day_row}");
    assert_eq!(day_row["cost_usd"], serde_json::Value::Null, "{day_row}");
    let card_row = u["scorecard"]["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["model"] == "gemini-no-cost")
        .expect("gemini-no-cost in scorecard");
    assert_eq!(card_row["attempts_with_tokens"], 1, "{card_row}");
    assert_eq!(card_row["attempts_with_cost"], 0, "{card_row}");
    assert_eq!(card_row["tokens_per_accepted_task"], 13_500.0, "{card_row}");
    assert_eq!(
        card_row["cost_per_accepted_task_usd"],
        serde_json::Value::Null,
        "{card_row}"
    );

    // /p/WEB/usage.json, /overview.json and /heatmaps.json.
    let p = json(&w, "/p/WEB/usage.json?days=7").await;
    assert_eq!(p["usage"]["kinds"]["attempts"]["tokens"], 13_500, "{p}");
    assert_eq!(
        p["usage"]["kinds"]["attempts"]["cost_usd"],
        serde_json::Value::Null,
        "{p}"
    );
    let ph = p["heatmaps"]["days"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["day"] == today(&w))
        .unwrap();
    assert_eq!(ph["tokens"], 13_500, "{ph}");
    assert_eq!(ph["with_cost"], 0, "{ph}");
    assert_eq!(ph["cost_usd"], serde_json::Value::Null, "{ph}");
    let h = json(&w, "/heatmaps.json").await;
    let hd = h["days"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["day"] == today(&w))
        .unwrap();
    assert_eq!(hd["tokens"], 13_500, "{hd}");
    assert_eq!(hd["with_cost"], 0, "{hd}");
    assert_eq!(hd["cost_usd"], serde_json::Value::Null, "{hd}");
    let ov = json(&w, "/overview.json?days=7").await;
    let web_ov = ov["projects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["key"] == "WEB")
        .unwrap();
    assert_eq!(web_ov["spend_usd"], serde_json::Value::Null, "{web_ov}");
    assert_eq!(web_ov["spend_with_cost"], 0, "{web_ov}");
    assert_eq!(web_ov["spend_records"], 4, "{web_ov}");

    // Task page /t/REF shows the token count and "unknown" cost in both the
    // attempts table and the usage summary table (never 0.00).
    let task_html = page(&w, &format!("/t/{t}")).await;
    assert!(task_html.contains("13500"), "{task_html}");
    assert!(task_html.contains("unknown"), "{task_html}");
    assert!(!task_html.contains("no usage"), "{task_html}");
    assert!(
        !task_html.contains("<td>0.00</td>"),
        "uncosted task summary must not show 0.00: {task_html}"
    );

    // Add a costed attempt ($4.00) on the same task: now partially costed
    // across /usage.json, /p/WEB/usage.json, /heatmaps.json, /overview.json
    // and /t/REF.
    let t2 = task(
        &w.svc,
        &alice,
        NewTask {
            project: "WEB".into(),
            title: "All costed task".into(),
            state: Some(TaskState::Ready),
            labels: vec!["feature".into()],
            ..Default::default()
        },
    )
    .await;
    w.svc
        .record_attempt(
            &worker,
            &NewAttempt {
                task: t.clone(),
                agent: AgentInfo {
                    agent: "claude-code".into(),
                    model: Some("claude-costed".into()),
                    ..Default::default()
                },
                worker: Some("claude".into()),
                outcome: AttemptOutcome::Succeeded,
                error: None,
                base_commit: "93d4dfc".into(),
                code: None,
                handoff_id: None,
                duration_ms: Some(15_000),
                prompt: "p2".into(),
                prompt_sources: vec![],
                prompt_template: None,
                prompt_template_version: None,
                trajectory: None,
                trajectory_format: None,
                diff: None,
                usage: Some(autobahn_server::usage::Usage {
                    input_tokens: Some(1000),
                    output_tokens: Some(200),
                    turns: Some(2),
                    cost_usd: Some(4.0),
                    ..Default::default()
                }),
                job_id: None,
                served_models: None,
                agent_session_id: None,
                sibling_refs: None,
                default_branch_commit: None,
                delivered_memories: vec![],
                memory_arm: None,
                memory_fetch_status: None,
                idempotency_key: None,
            },
        )
        .await
        .unwrap();
    w.svc.claim_task(&worker, &t2, None, None).await.unwrap();
    w.svc
        .record_attempt(
            &worker,
            &NewAttempt {
                task: t2.clone(),
                agent: AgentInfo {
                    agent: "claude-code".into(),
                    model: Some("claude-costed".into()),
                    ..Default::default()
                },
                worker: Some("claude".into()),
                outcome: AttemptOutcome::Succeeded,
                error: None,
                base_commit: "93d4dfc".into(),
                code: None,
                handoff_id: None,
                duration_ms: Some(15_000),
                prompt: "p3".into(),
                prompt_sources: vec![],
                prompt_template: None,
                prompt_template_version: None,
                trajectory: None,
                trajectory_format: None,
                diff: None,
                usage: Some(autobahn_server::usage::Usage {
                    input_tokens: Some(500),
                    output_tokens: Some(100),
                    turns: Some(1),
                    cost_usd: Some(2.0),
                    ..Default::default()
                }),
                job_id: None,
                served_models: None,
                agent_session_id: None,
                sibling_refs: None,
                default_branch_commit: None,
                delivered_memories: vec![],
                memory_arm: None,
                memory_fetch_status: None,
                idempotency_key: None,
            },
        )
        .await
        .unwrap();

    // Some costed (kinds.attempts: 2 of 4 costed = $6.00; task t: 1 of 3
    // records costed = $4.00) and all costed (claude-costed: 2 of 2 = $6.00;
    // task t2: 1 of 1 = $2.00).
    let u2 = json(&w, "/usage.json?days=7").await;
    assert_eq!(u2["kinds"]["attempts"]["records"], 4, "{u2}");
    assert_eq!(u2["kinds"]["attempts"]["with_cost"], 2, "{u2}");
    assert!(cents(&u2["kinds"]["attempts"]["cost_usd"], 6.0), "{u2}");
    let ov2 = json(&w, "/overview.json?days=7").await;
    let web_ov2 = ov2["projects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["key"] == "WEB")
        .unwrap();
    assert!(cents(&web_ov2["spend_usd"], 6.0), "{web_ov2}");
    assert_eq!(web_ov2["spend_with_cost"], 2, "{web_ov2}");
    assert_eq!(web_ov2["spend_records"], 6, "{web_ov2}");
    let all_model = u2["by_model"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["model"] == "claude-costed")
        .unwrap();
    assert_eq!(all_model["records"], 2, "{all_model}");
    assert_eq!(all_model["with_cost"], 2, "{all_model}");
    assert!(cents(&all_model["cost_usd"], 6.0), "{all_model}");
    let mixed_html = page(&w, &format!("/t/{t}")).await;
    assert!(
        mixed_html.contains("<td>4.00 (1/2)</td>"),
        "partially costed Attempts row must show costed count: {mixed_html}"
    );
    assert!(
        mixed_html.contains("<td>4.00 (1/3)</td>"),
        "partially costed Total row must show costed count: {mixed_html}"
    );
    let all_html = page(&w, &format!("/t/{t2}")).await;
    assert!(
        all_html.contains("<td>2.00</td>"),
        "all-costed task summary shows plain cost: {all_html}"
    );
    assert!(
        !all_html.contains("2.00 ("),
        "all-costed task summary must not append a fraction: {all_html}"
    );
}

/// The Heatmaps JSON of a page: the data block holds it as `heatmaps`.
fn heatmaps_of(path: &str, body: &str) -> serde_json::Value {
    page_data(path, body)["heatmaps"].clone()
}

#[tokio::test]
async fn the_overview_heatmaps_leave_out_hidden_projects() {
    let w = usage_world().await;
    let h = heatmaps_of("/", &page(&w, "/").await);
    let d = h["days"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["day"] == today(&w))
        .unwrap();
    // Same sums as /heatmaps.json: visible projects only.
    assert!(cents(&d["cost_usd"], 4.25), "{h}");
    assert_eq!(d["tokens"], 4200, "{h}");
    assert!(!h.to_string().contains(SECRET_TOKENS), "{h}");
    // Under ?project=WEB, /usage's heatmaps are WEB's alone.
    let p = heatmaps_of("/usage?project=WEB", &page(&w, "/usage?project=WEB").await);
    let d = p["days"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["day"] == today(&w))
        .unwrap();
    assert_eq!(d["tokens"], 1700, "{p}");
}

#[tokio::test]
async fn completions_count_through_complete_release_and_update() {
    let w = usage_world().await;
    let worker = w.svc.authenticate(&w.token).await.unwrap();
    let alice = w.svc.create_user("carol", "Carol", true).await.unwrap();
    let mut refs = vec![];
    for title in ["via release", "via update"] {
        refs.push(
            task(
                &w.svc,
                &alice,
                NewTask {
                    project: "WEB".into(),
                    title: title.into(),
                    state: Some(TaskState::Ready),
                    ..Default::default()
                },
            )
            .await,
        );
    }
    let completed = |h: serde_json::Value| {
        h["days"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["day"] == today(&w))
            .map(|d| d["completed"].as_i64().unwrap())
            .unwrap_or(0)
    };
    // WEB-1 was completed by usage_world.
    assert_eq!(completed(json(&w, "/heatmaps.json").await), 1);
    w.svc
        .claim_task(&worker, &refs[0], None, None)
        .await
        .unwrap();
    w.svc
        .release_task(&worker, &refs[0], Some(TaskState::Done), None, None, false)
        .await
        .unwrap();
    assert_eq!(completed(json(&w, "/heatmaps.json").await), 2);
    let done = || autobahn_server::service::TaskPatch {
        state: Some(TaskState::Done),
        ..Default::default()
    };
    w.svc.update_task(&alice, &refs[1], done()).await.unwrap();
    assert_eq!(completed(json(&w, "/heatmaps.json").await), 3);
    // Setting a done task to done again moves nothing.
    w.svc.update_task(&alice, &refs[1], done()).await.unwrap();
    assert_eq!(completed(json(&w, "/heatmaps.json").await), 3);
    let p = json(&w, "/p/WEB/usage.json").await;
    assert_eq!(completed(p["heatmaps"].clone()), 3, "{p}");
}

#[tokio::test]
async fn usage_pages_and_json_refuse_a_disallowed_host_and_writes() {
    let w = usage_world().await;
    let paths: Vec<&str> = USAGE_PAGES
        .iter()
        .chain(USAGE_JSON.iter())
        .copied()
        .collect();
    let client = reqwest::Client::new();
    for path in paths {
        let (status, body) = get_with(&w.base, path, Some("evil.example")).await;
        assert_eq!(status, 403, "{path}");
        assert!(!body.contains("WEB"), "{path}: {body}");
        let (status, _) = get_with(&w.base, path, Some("autobahn.internal")).await;
        assert_eq!(status, 200, "{path}");
        for method in [
            reqwest::Method::POST,
            reqwest::Method::PUT,
            reqwest::Method::PATCH,
            reqwest::Method::DELETE,
        ] {
            let resp = client
                .request(method.clone(), format!("{}{path}", w.base))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status().as_u16(), 405, "{method} {path}");
        }
    }
}

#[tokio::test]
async fn every_ui_response_carries_the_script_csp() {
    let w = usage_world().await;
    let paths: Vec<&str> = PAGES
        .iter()
        .chain(USAGE_PAGES.iter())
        .chain(USAGE_JSON.iter())
        .copied()
        .collect();
    for path in paths {
        let (status, headers, _) = fetch(&w, path).await;
        assert_eq!(status, 200, "{path}");
        assert_eq!(
            headers
                .get("content-security-policy")
                .unwrap()
                .to_str()
                .unwrap(),
            WANT_CSP,
            "{path}"
        );
        assert_eq!(headers.get("x-content-type-options").unwrap(), "nosniff");
    }
}

#[tokio::test]
async fn the_vendored_chart_scripts_are_gone() {
    let w = world(&["SECRET"]).await;
    for path in [
        "/static/chart-4.6.3.umd.min.js",
        "/static/charts.js",
        concat!("/static/charts-", env!("CARGO_PKG_VERSION"), ".js"),
    ] {
        // Not a UI route any more: the API's fallback asks for a token.
        assert_eq!(fetch(&w, path).await.0, 401, "{path}");
    }
}

#[tokio::test]
async fn html_in_titles_and_names_reaches_the_json_escaped() {
    let w = usage_world().await;
    // A project whose name is markup, with spend, so it is in /usage.json.
    let admin = w.svc.create_user("carol", "Carol", true).await.unwrap();
    w.svc
        .create_project(&admin, "acme", "HTML", "<u>t-project</u>", "", None)
        .await
        .unwrap();
    usage_lead(&w, &admin, "HTML", "lead-html", 10, 0.01).await;
    for path in ["/usage.json", "/p/WEB/usage.json"] {
        let (_, _, body) = fetch(&w, path).await;
        let body = String::from_utf8(body).unwrap();
        assert!(!body.contains('<') && !body.contains('>'), "{path}: {body}");
        // WEB-1's title carries T_TASK; it is a top task in both.
        assert!(
            body.contains("\\u003cu\\u003et-task\\u003c/u\\u003e"),
            "{path}: {body}"
        );
        // Parsed, it is the same text.
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(v.to_string().contains(T_TASK), "{path}");
    }
    let (_, _, body) = fetch(&w, "/usage.json").await;
    assert!(
        String::from_utf8(body)
            .unwrap()
            .contains("\\u003cu\\u003et-project\\u003c/u\\u003e")
    );
    // On the pages, in tables and in the data attribute, it is escaped too.
    for path in ["/usage", "/p/WEB"] {
        let body = page(&w, path).await;
        assert!(!body.contains("<u>"), "{path}: raw HTML: {body}");
    }
    assert!(
        page(&w, "/usage")
            .await
            .contains("\\u003cu\\u003et-project\\u003c/u\\u003e")
    );
}

#[tokio::test]
async fn overview_shows_heatmaps_and_a_spend_column() {
    let w = usage_world().await;
    let body = page(&w, "/").await;
    let data = overview_data(&body);
    assert_eq!(data["period"]["days"], 30, "{data}");
    assert!(
        cents(&overview_row(&body, "WEB")["spend_usd"], 1.75),
        "{data}"
    );
    assert!(
        cents(&overview_row(&body, "OPS")["spend_usd"], 2.50),
        "{data}"
    );
    let heat = &data["heatmaps"];
    assert!(!heat["days"].as_array().unwrap().is_empty(), "{heat}");
    assert!(heat["note"].as_str().unwrap().contains("is notional"));
    assert!(
        heat["not_covered"]
            .as_str()
            .unwrap()
            .starts_with("Not counted:")
    );
    // `/overview.json` is the same data, for the same `?days=`.
    let same = json_and_shell(&w, "/?days=7", "/overview.json?days=7").await;
    assert_eq!(same["period"]["days"], 7, "{same}");
    assert_eq!(json(&w, "/overview.json").await["period"]["days"], 30);
}

#[tokio::test]
async fn project_page_has_a_usage_line_over_the_whole_project() {
    let w = usage_world().await;
    let data = project_data(&w, "/p/WEB").await;
    for k in ["columns", "workstreams", "usage", "events", "docs"] {
        assert!(data.get(k).is_some(), "{k} missing: {data}");
    }
    // The figures behind the line are on /usage?project=WEB, not here.
    assert!(data.get("heatmaps").is_none(), "{data}");
    let usage = &data["usage"];
    assert_eq!(usage["days"], 30, "{usage}");
    assert!(cents(&usage["total"]["cost_usd"], 1.75), "{usage}");
    // The base world's rejected attempt and its review, and usage_world's
    // attempt.
    assert_eq!(usage["attempts"], 2, "{usage}");
    assert_eq!(usage["reviews"], 1, "{usage}");
    assert_eq!(usage["lead_windows"], 1, "{usage}");
    assert_eq!(usage["href"], "/usage?project=WEB&days=30", "{usage}");
    for k in ["note", "not_covered", "by_model", "top_tasks", "daily"] {
        assert!(usage.get(k).is_none(), "{k} on the usage line: {usage}");
    }
    // OPS's spend is not WEB's.
    assert!(!data.to_string().contains("2.5"), "{data}");
    // ?days= sets the line's period, and ?ws= does not narrow it.
    let ws = project_data(&w, "/p/WEB?ws=login&days=90").await;
    assert_eq!(ws["usage"]["days"], 90);
    assert_eq!(ws["usage"]["href"], "/usage?project=WEB&days=90");
    assert_eq!(
        ws["usage"]["total"],
        project_data(&w, "/p/WEB?days=90").await["usage"]["total"]
    );
    // The offered periods, each a link back to this page that keeps a known
    // workstream filter and drops an unknown one.
    let links: Vec<(i64, String, bool)> = data["period_links"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| {
            (
                l["days"].as_i64().unwrap(),
                l["href"].as_str().unwrap().to_string(),
                l["current"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        links,
        [
            (7, "/p/WEB?days=7".to_string(), false),
            (30, "/p/WEB?days=30".to_string(), true),
            (90, "/p/WEB?days=90".to_string(), false),
            (365, "/p/WEB?days=365".to_string(), false),
        ]
    );
    assert!(
        ws["period_links"]
            .to_string()
            .contains("/p/WEB?ws=login&days=7"),
        "{ws}"
    );
    let bad = project_data(&w, "/p/WEB?ws=nope").await;
    assert_eq!(bad["period_links"][0]["href"], "/p/WEB?days=7", "{bad}");
}

/// The `/usage` page under `?project=`: only that project's figures, the
/// filter named with a link that clears it, and links that keep it.
#[tokio::test]
async fn usage_page_narrows_to_one_project() {
    let w = usage_world().await;
    // An OPS attempt, so an unfiltered scorecard differs from WEB's. OPS is
    // bob's customer's project.
    let (bob, _) = w
        .svc
        .create_token("bob", Some("ops-worker"), "")
        .await
        .unwrap();
    let ops = w
        .svc
        .create_task(
            &bob,
            NewTask {
                project: "OPS".into(),
                title: "Renew the leases".into(),
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .reference;
    w.svc.claim_task(&bob, &ops, None, None).await.unwrap();
    usage_attempt(&w, &bob, &ops, "m-ops", usage_of(300, 30, 0.25)).await;
    let all = json_and_shell(&w, "/usage", "/usage.json").await;
    assert!(all["scorecard"].to_string().contains("m-ops"), "{all}");
    assert!(all["project_filter"].is_null(), "{all}");
    assert!(all["project_note"].is_null(), "{all}");
    assert_eq!(all["project_keys"], serde_json::json!(["OPS", "WEB"]));
    assert_eq!(all["json_href"], "/usage.json?days=30");
    assert_eq!(all["period_links"][0]["href"], "/usage?days=7");
    assert!(!all["heatmaps"]["days"].as_array().unwrap().is_empty());

    let u = json_and_shell(&w, "/usage?project=WEB", "/usage.json?project=WEB").await;
    assert_eq!(u["project_filter"], "WEB", "{u}");
    assert!(u["project_note"].is_null(), "{u}");
    assert_eq!(u["project_clear_href"], "/usage?days=30");
    // The select still offers every project.
    assert_eq!(u["project_keys"], serde_json::json!(["OPS", "WEB"]));
    let keys: Vec<&str> = u["projects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["key"].as_str().unwrap())
        .collect();
    assert_eq!(keys, ["WEB"], "{u}");
    assert!(cents(&u["kinds"]["total"]["cost_usd"], 1.75), "{u}");
    assert!(
        cents(&u["kinds"]["lead_unattributed"]["cost_usd"], 0.0)
            || u["kinds"]["lead_unattributed"]["cost_usd"].is_null(),
        "{u}"
    );
    assert_eq!(u["top_tasks"][0]["task"], "WEB-1", "{u}");
    let day = &u["daily"].as_array().unwrap()[0];
    assert!(cents(&day["cost_usd"], 1.75), "{u}");
    // The heatmaps are WEB's: its attempt and lead window, and WEB-1 done.
    let h = u["heatmaps"]["days"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["day"] == today(&w))
        .unwrap()
        .clone();
    assert_eq!(h["tokens"], 1700, "{h}");
    assert_eq!(h["completed"], 1, "{h}");
    // The scorecard is WEB's too: the base world's m1 attempt is on WEB.
    let card = mcp_scorecard(
        &w,
        serde_json::json!({"project": "WEB", "from": u["from"].as_str().unwrap()}),
    )
    .await;
    assert_eq!(u["scorecard"], card, "{u}");
    assert_ne!(u["scorecard"], all["scorecard"], "{u}");
    // OPS's spend is not shown.
    assert!(!u.to_string().contains("lead-ops"), "{u}");
    assert!(!u.to_string().contains("m-ops"), "{u}");
    assert!(!u["projects"].to_string().contains("OPS"), "{u}");
    // The period links and the JSON link keep the filter.
    assert_eq!(u["period_links"][0]["href"], "/usage?project=WEB&days=7");
    assert_eq!(u["json_href"], "/usage.json?project=WEB&days=30");
    let week = json_and_shell(
        &w,
        "/usage?project=WEB&days=7",
        "/usage.json?project=WEB&days=7",
    )
    .await;
    assert_eq!(week["days"], 7);
    assert_eq!(week["project_clear_href"], "/usage?days=7");

    // A key is matched as the project page matches it: any case, trimmed.
    let lower = json(&w, "/usage.json?project=%20web%20").await;
    assert_eq!(lower["project_filter"], "WEB", "{lower}");
    assert_eq!(lower["projects"], u["projects"]);
    // An empty value is no filter.
    let empty = json(&w, "/usage.json?project=").await;
    assert!(empty["project_filter"].is_null(), "{empty}");
    assert_eq!(empty["projects"], all["projects"]);
}

/// An unknown or hidden `?project=` gets a note naming what was asked and
/// lists no project; a hidden one reads like an unknown one.
#[tokio::test]
async fn usage_page_notes_an_unknown_project() {
    let w = usage_world().await;
    for (q, given) in [("NOPES", "NOPES"), ("SECRET", "SECRET"), ("a%20b", "a b")] {
        let path = format!("/usage?project={q}");
        let u = json_and_shell(&w, &path, &format!("/usage.json?project={q}")).await;
        assert_eq!(u["project_filter"], given, "{u}");
        assert_eq!(
            u["project_note"],
            format!("no project with key {given:?}"),
            "{u}"
        );
        assert_eq!(u["project_clear_href"], "/usage?days=30");
        assert!(u["projects"].as_array().unwrap().is_empty(), "{u}");
        assert!(u["top_tasks"].as_array().unwrap().is_empty(), "{u}");
        assert!(u["daily"].as_array().unwrap().is_empty(), "{u}");
        assert!(u["heatmaps"]["days"].as_array().unwrap().is_empty(), "{u}");
        assert!(u["scorecard"]["rows"].as_array().unwrap().is_empty(), "{u}");
        // The links do not keep a key that names nothing.
        assert_eq!(u["period_links"][0]["href"], "/usage?days=7");
        assert_eq!(u["json_href"], "/usage.json?days=30");
        let (status, _, body) = fetch(&w, &path).await;
        let body = String::from_utf8(body).unwrap();
        assert_eq!(status, 200, "{path}");
        for s in [SECRET_COST, SECRET_TOKENS, "m-secret", "lead-secret"] {
            assert!(!body.contains(s), "{path} shows {s}: {body}");
        }
    }
    // A repeated `project` is refused, as a repeated `days` is.
    for path in [
        "/usage?project=WEB&project=OPS",
        "/usage.json?project=WEB&project=OPS",
    ] {
        let (status, _, _) = fetch(&w, path).await;
        assert_eq!(status, 400, "{path}");
    }
}

#[tokio::test]
async fn task_page_shows_usage_per_attempt() {
    let w = usage_world().await;
    let body = page(&w, "/t/WEB-1").await;
    assert!(body.contains("<section id=\"attempts\">"), "{body}");
    // The summary counts every record of the task, not only its attempts'.
    assert!(
        body.contains("<p>2 rounds · $1.75 (2 of 4 records costed) · "),
        "{body}"
    );
    assert!(
        body.contains("<a href=\"#attempts\">per attempt</a>"),
        "{body}"
    );
    // The attempt with usage shows its tokens and cost; the one without
    // says so.
    assert!(
        body.contains("<td class=\"n\">1200</td><td class=\"n\">1.25</td>"),
        "{body}"
    );
    assert!(body.contains("no usage</td>"), "{body}");
    // The project's spend: one link, to /usage filtered to the project.
    assert!(
        body.contains("<a href=\"/usage?project=WEB\">project spend</a>"),
        "{body}"
    );
    // A task a held actor proposed names it as held in the meta line.
    let body = page(&w, "/t/WEB-2").await;
    assert!(
        body.contains("created by alice/finder <span class=\"tag held\">held</span> <time "),
        "{body}"
    );
}

#[tokio::test]
async fn the_period_leaves_out_older_records() {
    let w = usage_world().await;
    // Move WEB's attempt and OPS's lead window ten days back: in the 30-day
    // period, not in the 7-day one.
    let ten_days = 10 * 86_400_000_i64;
    sqlx::query("UPDATE attempts SET created_at = created_at - ? WHERE model = 'm-usage'")
        .bind(ten_days)
        .execute(w.svc.pool())
        .await
        .unwrap();
    sqlx::query(
        "UPDATE lead_usage SET started_at = started_at - ?1, ended_at = ended_at - ?1 \
         WHERE session_id = 'lead-ops'",
    )
    .bind(ten_days)
    .execute(w.svc.pool())
    .await
    .unwrap();
    // A review of WEB-1's attempt, also ten days back, costing $3.
    let attempt_id: String = sqlx::query_scalar("SELECT id FROM attempts WHERE model = 'm-usage'")
        .fetch_one(w.svc.pool())
        .await
        .unwrap();
    let reviewer = w.svc.create_user("rita", "Rita", true).await.unwrap();
    w.svc
        .review_attempt(
            &reviewer,
            "WEB-1",
            &attempt_id,
            &NewReview {
                usage_window: None,
                usage_omitted: None,
                verdict: Verdict::Accept,
                findings: vec![],
                claims: vec![],
                corrected_handoff: None,
                corrected_by: None,
                agent: Some(AgentInfo {
                    agent: "claude-code".into(),
                    model: Some("m-reviewer".into()),
                    ..Default::default()
                }),
                prompt_template: None,
                prompt_template_version: None,
                usage: Some(usage_of(100, 10, 3.0)),
            },
        )
        .await
        .unwrap();
    sqlx::query("UPDATE reviews SET created_at = created_at - ? WHERE model = 'm-reviewer'")
        .bind(ten_days)
        .execute(w.svc.pool())
        .await
        .unwrap();
    let month = json(&w, "/usage.json?days=30").await;
    assert!(cents(&month["kinds"]["total"]["cost_usd"], 7.25), "{month}");
    assert!(
        cents(&month["kinds"]["reviews"]["cost_usd"], 3.0),
        "{month}"
    );
    let week = json(&w, "/usage.json?days=7").await;
    assert!(cents(&week["kinds"]["total"]["cost_usd"], 0.5), "{week}");
    assert_eq!(
        week["kinds"]["attempts"]["cost_usd"],
        serde_json::Value::Null,
        "{week}"
    );
    assert_eq!(
        week["kinds"]["reviews"]["cost_usd"],
        serde_json::Value::Null,
        "{week}"
    );
    assert_eq!(
        week["kinds"]["lead_unattributed"]["cost_usd"],
        serde_json::Value::Null,
        "{week}"
    );
    assert!(!week["by_model"].to_string().contains("m-usage"), "{week}");
    assert!(month["by_model"].to_string().contains("m-usage"), "{month}");
    let body = page(&w, "/?days=7").await;
    assert_eq!(
        overview_row(&body, "OPS")["spend_usd"],
        serde_json::Value::Null,
        "{body}"
    );
}

#[tokio::test]
async fn a_bad_days_value_never_answers_400() {
    let w = usage_world().await;
    for path in [
        "/?days=abc",
        "/?days=",
        "/p/WEB?days=x",
        "/usage?days=99999999999999999999",
        "/usage.json?days=1.5",
        "/p/WEB/usage.json?days=zzz",
    ] {
        let (status, _, body) = fetch(&w, path).await;
        assert_eq!(status, 200, "{path}: {}", String::from_utf8_lossy(&body));
    }
    // Unparseable means 30 days; a number outside 1..=365 is clamped.
    assert_eq!(json(&w, "/usage.json?days=abc").await["days"], 30);
    assert_eq!(json(&w, "/usage.json?days=").await["days"], 30);
    assert_eq!(json(&w, "/usage.json?days=-5").await["days"], 1);
    assert_eq!(json(&w, "/usage.json?days=0").await["days"], 1);
    assert_eq!(json(&w, "/usage.json?days=400").await["days"], 365);
    let data = json_and_shell(&w, "/usage?days=-5", "/usage.json?days=-5").await;
    let t = today(&w);
    assert_eq!(
        (data["from"].as_str(), data["to"].as_str()),
        (Some(t.as_str()), Some(t.as_str())),
        "{data}"
    );
}

#[tokio::test]
async fn an_attempt_with_tokens_and_no_cost_shows_unknown_not_zero() {
    let w = world(&["SECRET"]).await;
    let worker = w.svc.authenticate(&w.token).await.unwrap();
    let no_cost = autobahn_server::usage::Usage {
        input_tokens: Some(4321),
        output_tokens: Some(1),
        cost_usd: None,
        turns: Some(1),
        ..Default::default()
    };
    usage_attempt(&w, &worker, "WEB-1", "m-nocost", no_cost).await;
    let body = page(&w, "/t/WEB-1").await;
    assert!(
        body.contains("<td class=\"n\">4322</td><td class=\"n\">unknown</td>"),
        "{body}"
    );
    assert!(
        !body.contains("<td class=\"n\">4322</td><td class=\"n\">0.00</td>"),
        "{body}"
    );
}

/// AB-172: every page, askama and Svelte alike, links the one theme
/// stylesheet and has no inline `<style>`; the stylesheet is served from
/// `/assets/` with immutable caching and holds the light set and the
/// `prefers-color-scheme: dark` set.
#[tokio::test]
async fn every_page_links_the_theme_stylesheet() {
    let w = usage_world().await;
    let theme = autobahn_server::web::THEME_CSS_PATH;
    assert!(
        theme.starts_with("/assets/theme-") && theme.ends_with(".css"),
        "{theme}"
    );
    let link = format!("<link rel=\"stylesheet\" href=\"{theme}\">");
    let mut paths: Vec<&str> = PAGES.iter().chain(USAGE_PAGES.iter()).copied().collect();
    paths.sort();
    paths.dedup();
    for path in paths {
        let body = page(&w, path).await;
        assert_eq!(
            body.matches(&link).count(),
            1,
            "{path} links {theme} once: {body}"
        );
        assert!(!body.contains("<style"), "{path} has an inline <style>");
    }
    // The error page is a template too.
    let (status, body) = get_with(&w.base, "/p/NOPE", None).await;
    assert_eq!(status, 404);
    assert!(body.contains(&link), "the 404 page: {body}");

    let (status, headers, body) = fetch(&w, theme).await;
    assert_eq!(status, 200);
    assert_eq!(
        headers.get("content-type").unwrap(),
        "text/css; charset=utf-8"
    );
    assert_eq!(
        headers.get("cache-control").unwrap(),
        "public, max-age=31536000, immutable"
    );
    let css = String::from_utf8(body).unwrap();
    assert!(css.contains("color-scheme:light dark"), "{css}");
    // The build minifies, so the media query has no space after the colon.
    let (light, dark) = css
        .split_once("@media (prefers-color-scheme:dark)")
        .expect("a prefers-color-scheme: dark set");
    for var in [
        "--bg:",
        "--text:",
        "--badge-ready-bg:",
        "--ws0:",
        "--heat-4:",
        "--chart-lead:",
    ] {
        assert!(light.contains(var), "light set lacks {var}");
        let dark_root = &dark[..dark.find('}').unwrap()];
        assert!(dark_root.contains(var), "dark set lacks {var}");
    }
}

/// AB-172: every `<table>` on a server-rendered page sits directly in a
/// `.scroll-x` box, so a wide table scrolls inside it and a narrow one still
/// fills the width. (The Svelte pages build their tables in the browser;
/// web/test/theme.test.ts checks their sources.)
#[tokio::test]
async fn every_table_sits_in_a_scroll_box() {
    let w = usage_world().await;
    let mut paths: Vec<&str> = PAGES.iter().chain(USAGE_PAGES.iter()).copied().collect();
    paths.sort();
    paths.dedup();
    let mut tables = 0;
    for path in paths {
        let body = page(&w, path).await;
        for (at, _) in body.match_indices("<table") {
            tables += 1;
            assert!(
                body[..at].trim_end().ends_with("<div class=\"scroll-x\">"),
                "{path}: a <table> outside .scroll-x: {}",
                &body[at.saturating_sub(80)..at]
            );
        }
    }
    // The task page's attempts, usage and history tables.
    assert!(tables >= 3, "only {tables} tables found");
}

/// No page shows the description or the body of a person's own memory, in any
/// status, nor do the events of writing and reviewing it reach the activity
/// feed.
#[tokio::test]
async fn no_page_shows_a_user_scoped_memory() {
    use autobahn_server::model::{MemoryScope, MemorySourceKind, MemoryType, ts};
    use autobahn_server::service::{MemoryReview, MemoryReviewAction, MemoryRoute, NewMemory};

    let w = world(&[]).await;
    let alice = w.svc.human_actor("alice").await.unwrap();
    let (agent, _) = w
        .svc
        .create_token_with(
            "alice",
            Some("claude-code"),
            "",
            ActorSettings {
                can_accept: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let memory = |n: u8| NewMemory {
        scope: MemoryScope::User,
        customer: None,
        project: None,
        repo: None,
        mem_type: MemoryType::User,
        authority: None,
        description: format!("private-description {n}"),
        body: format!("private-body {n}"),
        source_kind: MemorySourceKind::Conversation,
        source_ref: "private-source".into(),
        task: None,
        expires_with_source_task: false,
        model: None,
        reverify_after_days: None,
        supersedes_id: None,
        confirm_supersede_owner: false,
        allow_similar: true,
        distinct_reason: Some("private-reason".into()),
        route: MemoryRoute::Api,
    };
    // Active, proposed, accepted and retracted.
    w.svc.write_memory(&alice, memory(1)).await.unwrap();
    w.svc.write_memory(&agent, memory(2)).await.unwrap();
    let m = w.svc.write_memory(&agent, memory(3)).await.unwrap();
    assert_eq!(m.status, "proposed");
    let accept = MemoryReview {
        updated_at: Some(ts::fmt(m.updated_at)),
        allow_similar: true,
        distinct_reason: Some("private-reason".into()),
        ..MemoryReview::new(&m.id, MemoryReviewAction::Accept)
    };
    w.svc.review_memory(&alice, accept).await.unwrap();
    let m = w.svc.write_memory(&alice, memory(4)).await.unwrap();
    let retract = MemoryReview {
        reason: Some("private-reason".into()),
        ..MemoryReview::new(&m.id, MemoryReviewAction::Retract)
    };
    w.svc.review_memory(&alice, retract).await.unwrap();

    for path in PAGES.into_iter().chain(["/usage", "/activity.json"]) {
        let body = page(&w, path).await;
        assert!(!body.contains("private-"), "{path}: {body}");
    }
}

/// Not a check: serves the test worlds for screenshots of the theme in a
/// browser (AB-172). Run with
/// `cargo test -p autobahn-server --test web serve_for_screenshots -- --ignored --nocapture`;
/// it prints two base URLs (the usage world with ten workstreams on WEB,
/// and the badge world for the overview's badges) and serves them for
/// `AB_SCREENSHOT_SECS` seconds (default 600).
#[tokio::test]
#[ignore]
async fn serve_for_screenshots() {
    let w = usage_world().await;
    let alice = w.svc.authenticate(&w.token).await.unwrap();
    for i in 0..9 {
        let slug = format!("stream-{i}");
        w.svc
            .create_workstream(
                &alice,
                autobahn_server::service::NewWorkstream {
                    project: "WEB".into(),
                    slug: slug.clone(),
                    name: format!("Stream {i}"),
                    goal: format!("goal {i}"),
                    done_condition: None,
                    state: None,
                },
            )
            .await
            .unwrap();
        task(
            &w.svc,
            &alice,
            NewTask {
                project: "WEB".into(),
                title: format!("Task in stream {i}"),
                priority: Some(i % 4),
                state: Some(
                    [TaskState::Ready, TaskState::Backlog, TaskState::Blocked][(i % 3) as usize],
                ),
                labels: vec!["ui".into()],
                workstream: Some(slug),
                ..Default::default()
            },
        )
        .await;
    }
    let b = badge_world(&[]).await;
    println!("usage world: {}", w.base);
    println!("badge world: {}", b.base);
    let secs = std::env::var("AB_SCREENSHOT_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(600);
    tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
}

// ---- Attempt group on the task page (AB-541) ------------------------------

/// The `<section id="group">` block of a task page, so assertions cannot be
/// satisfied by the same strings in the handoffs, attempts or history.
fn group_section(html: &str) -> String {
    let start = html.find("<section id=\"group\">").expect("group section");
    let end = html[start..].find("</section>").expect("section end") + start;
    html[start..end].to_string()
}

#[tokio::test]
async fn task_page_shows_the_attempt_group_and_its_selection() {
    use autobahn_server::model::{CodeRef, GroupState};
    use autobahn_server::service::{GroupClaim, NewGroup, NewSelection};

    let w = world(&["SECRET"]).await;
    let svc = &w.svc;
    let alice = svc.authenticate(&w.token).await.unwrap();
    let (lead, _) = svc
        .create_token("alice", Some("claude-code"), "laptop")
        .await
        .unwrap();
    let (pi, _) = svc
        .create_token("alice", Some("pi-local"), "worker")
        .await
        .unwrap();
    let t = task(
        svc,
        &alice,
        NewTask {
            project: "WEB".into(),
            title: "Fix the footer".into(),
            state: Some(TaskState::Ready),
            ..Default::default()
        },
    )
    .await;

    // A task without a group shows none.
    let before = page(&w, &format!("/t/{t}")).await;
    assert!(!before.contains("Attempt group"), "{before}");

    let job = "19a2b3c4-100-1-0a1b2c3d";
    let gid = "g19a2b3c4-100-1-0a1b2c3d";
    let base = "93d4dfc0123456789abcdef0123456789abcdef0";
    svc.create_group(
        &lead,
        &NewGroup {
            task: t.clone(),
            group: gid.into(),
            repo: "https://example.com/acme/web.git".into(),
            base_commit: base.into(),
            handoff_id: None,
            prompt_sha256: "a".repeat(64),
            task_text_sha256: "b".repeat(64),
            workers: vec!["pi-local".into()],
        },
    )
    .await
    .unwrap();
    let planned = group_section(&page(&w, &format!("/t/{t}")).await);
    for want in [gid, base, "planned", "pi-local", "No selection yet"] {
        assert!(planned.contains(want), "{want} missing: {planned}");
    }

    let agent = AgentInfo {
        agent: "pi".into(),
        model: Some("qwen-27b".into()),
        session_id: Some(job.into()),
        machine: None,
    };
    svc.claim_task_in(
        &pi,
        &t,
        None,
        Some(&agent),
        Some(&GroupClaim {
            group: gid.into(),
            slot: 0,
        }),
    )
    .await
    .unwrap();
    let code = CodeRef {
        repo: "https://example.com/acme/web.git".into(),
        branch: Some("task/web-9".into()),
        commit: "abcdef1".into(),
    };
    let handoff = NewHandoff {
        body: "done".into(),
        code: Some(code.clone()),
        agent: Some(agent.clone()),
    };
    svc.release_task_job(
        &pi,
        &t,
        Some(TaskState::Review),
        None,
        Some(&handoff),
        false,
        Some(job),
        None,
    )
    .await
    .unwrap();
    let attempt = svc
        .record_attempt(
            &pi,
            &NewAttempt {
                task: t.clone(),
                agent,
                worker: Some("pi-local".into()),
                outcome: AttemptOutcome::Succeeded,
                error: None,
                base_commit: base.into(),
                code: Some(code),
                handoff_id: None,
                duration_ms: Some(1000),
                prompt: "prompt".into(),
                prompt_sources: vec![],
                prompt_template: None,
                prompt_template_version: None,
                trajectory: None,
                trajectory_format: None,
                diff: None,
                usage: None,
                job_id: Some(job.into()),
                served_models: None,
                agent_session_id: None,
                sibling_refs: None,
                default_branch_commit: None,
                delivered_memories: vec![],
                memory_arm: None,
                memory_fetch_status: None,
                idempotency_key: None,
            },
        )
        .await
        .unwrap();
    svc.review_attempt(
        &lead,
        &t,
        &attempt.id,
        &NewReview {
            verdict: Verdict::Accept,
            agent: Some(AgentInfo {
                agent: "claude-code".into(),
                model: Some("opus".into()),
                ..Default::default()
            }),
            ..serde_json::from_value(serde_json::json!({"verdict": "accept"})).unwrap()
        },
    )
    .await
    .unwrap();
    let ran = group_section(&page(&w, &format!("/t/{t}")).await);
    for want in [
        gid,
        base,
        "pi-local",
        "qwen-27b",
        "ended",
        "succeeded",
        "accept",
        "task/web-9 @ abcdef1",
        &attempt.id,
        "No selection yet",
    ] {
        assert!(ran.contains(want), "{want} missing: {ran}");
    }

    svc.select_attempt(
        &lead,
        &NewSelection {
            group: gid.into(),
            chosen: Some(attempt.id.clone()),
            ranking: None,
            reason: "only <b>one</b> accepted".into(),
            agent: "claude-code".into(),
            model: "opus".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        svc.get_group(&lead, gid).await.unwrap().group.state,
        GroupState::Finished
    );
    let chosen = group_section(&page(&w, &format!("/t/{t}")).await);
    for want in [
        "Selection",
        "Chosen: <code>",
        "Tier 1: ",
        "only &#60;b&#62;one&#60;/b&#62; accepted",
    ] {
        assert!(chosen.contains(want), "{want} missing: {chosen}");
    }
    assert!(!chosen.contains("No selection yet"), "{chosen}");
    assert!(!chosen.contains("<b>one"), "{chosen}");
}

/// Runs slot `slot` of group `gid` as `pi` and records a succeeded attempt
/// on `branch`; reviews it when `verdict` is given. Returns the attempt id.
#[allow(clippy::too_many_arguments)]
async fn run_group_slot(
    svc: &Service,
    lead: &autobahn_server::model::Actor,
    pi: &autobahn_server::model::Actor,
    t: &str,
    gid: &str,
    slot: u32,
    job: &str,
    branch: &str,
    verdict: Option<Verdict>,
    outcome: AttemptOutcome,
) -> String {
    use autobahn_server::model::CodeRef;
    use autobahn_server::service::GroupClaim;
    let agent = AgentInfo {
        agent: "pi".into(),
        model: Some("qwen-27b".into()),
        session_id: Some(job.into()),
        machine: None,
    };
    // A later slot runs once the task is back in ready.
    let _ = svc
        .update_task(
            lead,
            t,
            autobahn_server::service::TaskPatch {
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await;
    svc.claim_task_in(
        pi,
        t,
        None,
        Some(&agent),
        Some(&GroupClaim {
            group: gid.into(),
            slot: slot.into(),
        }),
    )
    .await
    .unwrap();
    let code = CodeRef {
        repo: "https://example.com/acme/web.git".into(),
        branch: Some(branch.into()),
        commit: "abcdef1".into(),
    };
    let handoff = NewHandoff {
        body: "done".into(),
        code: Some(code.clone()),
        agent: Some(agent.clone()),
    };
    svc.release_task_job(
        pi,
        t,
        Some(TaskState::Review),
        None,
        Some(&handoff),
        false,
        Some(job),
        None,
    )
    .await
    .unwrap();
    let mut new = failed_attempt(t);
    new.agent = agent;
    new.error = (outcome == AttemptOutcome::Failed).then(|| "broke".to_string());
    new.outcome = outcome;
    new.code = Some(code);
    new.job_id = Some(job.into());
    new.prompt = "prompt".into();
    new.base_commit = "93d4dfc0123456789abcdef0123456789abcdef0".into();
    let attempt = svc.record_attempt(pi, &new).await.unwrap();
    if let Some(verdict) = verdict {
        svc.review_attempt(
            lead,
            t,
            &attempt.id,
            &NewReview {
                verdict,
                agent: Some(AgentInfo {
                    agent: "claude-code".into(),
                    model: Some("opus".into()),
                    ..Default::default()
                }),
                ..serde_json::from_value(serde_json::json!({
                    "verdict": "accept",
                    "findings": if verdict == Verdict::Accept { vec![] } else { vec!["wrong"] },
                }))
                .unwrap()
            },
        )
        .await
        .unwrap();
    }
    attempt.id
}

async fn new_group(
    svc: &Service,
    lead: &autobahn_server::model::Actor,
    t: &str,
    gid: &str,
    workers: &[&str],
) {
    use autobahn_server::service::NewGroup;
    svc.create_group(
        lead,
        &NewGroup {
            task: t.into(),
            group: gid.into(),
            repo: "https://example.com/acme/web.git".into(),
            base_commit: "93d4dfc0123456789abcdef0123456789abcdef0".into(),
            handoff_id: None,
            prompt_sha256: "a".repeat(64),
            task_text_sha256: "b".repeat(64),
            workers: workers.iter().map(|w| w.to_string()).collect(),
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn task_page_group_shows_tiers_ties_unreviewed_and_no_choice() {
    use autobahn_server::service::NewSelection;

    let w = world(&["SECRET"]).await;
    let svc = &w.svc;
    let alice = svc.authenticate(&w.token).await.unwrap();
    let (lead, _) = svc
        .create_token("alice", Some("claude-code"), "laptop")
        .await
        .unwrap();
    let (pi, _) = svc
        .create_token("alice", Some("pi-local"), "worker")
        .await
        .unwrap();
    let mk = |title: &str| NewTask {
        project: "WEB".into(),
        title: title.into(),
        state: Some(TaskState::Ready),
        ..Default::default()
    };
    let sel = |gid: &str, chosen: Option<String>, ranking: Option<Vec<Vec<String>>>| NewSelection {
        group: gid.into(),
        chosen,
        ranking,
        reason: "r".into(),
        agent: "claude-code".into(),
        model: "opus".into(),
    };

    // Two tiers, and a third slot whose attempt has no review.
    let t = task(svc, &alice, mk("Tiers")).await;
    let gid = "g19a2b3c4-200-1-0a1b2c3d";
    new_group(svc, &lead, &t, gid, &["pi-local", "pi-local", "pi-local"]).await;
    let a0 = run_group_slot(
        svc,
        &lead,
        &pi,
        &t,
        gid,
        0,
        "19a2b3c4-200-1-aaaaaaa0",
        "task/tier-a",
        Some(Verdict::Accept),
        AttemptOutcome::Succeeded,
    )
    .await;
    let a1 = run_group_slot(
        svc,
        &lead,
        &pi,
        &t,
        gid,
        1,
        "19a2b3c4-200-1-aaaaaaa1",
        "task/tier-b",
        Some(Verdict::Accept),
        AttemptOutcome::Succeeded,
    )
    .await;
    let a2 = run_group_slot(
        svc,
        &lead,
        &pi,
        &t,
        gid,
        2,
        "19a2b3c4-200-1-aaaaaaa2",
        "task/tier-c",
        None,
        AttemptOutcome::Succeeded,
    )
    .await;
    let open = group_section(&page(&w, &format!("/t/{t}")).await);
    assert!(open.contains("unreviewed"), "{open}");
    // A selection needs every succeeded attempt reviewed.
    svc.review_attempt(
        &lead,
        &t,
        &a2,
        &NewReview {
            agent: Some(AgentInfo {
                agent: "claude-code".into(),
                model: Some("opus".into()),
                ..Default::default()
            }),
            ..serde_json::from_value(
                serde_json::json!({"verdict": "reject", "findings": ["wrong"]}),
            )
            .unwrap()
        },
    )
    .await
    .unwrap();
    svc.select_attempt(&lead, &sel(gid, Some(a0.clone()), None))
        .await
        .unwrap();
    let got = group_section(&page(&w, &format!("/t/{t}")).await);
    assert!(got.contains("Tier 1: "), "{got}");
    assert!(got.contains("Tier 2: "), "{got}");
    assert!(!got.contains("<ol>"), "{got}");
    assert!(
        got.contains(&a1) && got.contains(&a2) || got.contains(&a1),
        "{got}"
    );

    // A tie: both attempts in tier 1, joined by a comma.
    let t = task(svc, &alice, mk("Tie")).await;
    let gid = "g19a2b3c4-201-1-0a1b2c3d";
    new_group(svc, &lead, &t, gid, &["pi-local", "pi-local"]).await;
    let b0 = run_group_slot(
        svc,
        &lead,
        &pi,
        &t,
        gid,
        0,
        "19a2b3c4-201-1-bbbbbbb0",
        "task/tie-a",
        Some(Verdict::Accept),
        AttemptOutcome::Succeeded,
    )
    .await;
    let b1 = run_group_slot(
        svc,
        &lead,
        &pi,
        &t,
        gid,
        1,
        "19a2b3c4-201-1-bbbbbbb1",
        "task/tie-b",
        Some(Verdict::Accept),
        AttemptOutcome::Succeeded,
    )
    .await;
    svc.select_attempt(
        &lead,
        &sel(
            gid,
            Some(b0.clone()),
            Some(vec![vec![b0.clone(), b1.clone()]]),
        ),
    )
    .await
    .unwrap();
    let got = group_section(&page(&w, &format!("/t/{t}")).await);
    assert!(got.contains("Tier 1: "), "{got}");
    assert!(!got.contains("Tier 2"), "{got}");
    assert!(got.contains("</code>, <code>"), "{got}");

    // No choice: nothing accepted, so the selection names none.
    let t = task(svc, &alice, mk("None")).await;
    let gid = "g19a2b3c4-202-1-0a1b2c3d";
    new_group(svc, &lead, &t, gid, &["pi-local"]).await;
    run_group_slot(
        svc,
        &lead,
        &pi,
        &t,
        gid,
        0,
        "19a2b3c4-202-1-ccccccc0",
        "task/none-a",
        Some(Verdict::Reject),
        AttemptOutcome::Succeeded,
    )
    .await;
    svc.select_attempt(&lead, &sel(gid, None, None))
        .await
        .unwrap();
    let got = group_section(&page(&w, &format!("/t/{t}")).await);
    assert!(got.contains("Chosen: none"), "{got}");
    assert!(!got.contains("Tier 1"), "{got}");
}

#[tokio::test]
async fn task_page_group_shows_replaced_slot_and_escaped_abandon_reason() {
    let w = world(&["SECRET"]).await;
    let svc = &w.svc;
    let alice = svc.authenticate(&w.token).await.unwrap();
    let (lead, _) = svc
        .create_token("alice", Some("claude-code"), "laptop")
        .await
        .unwrap();
    let t = task(
        svc,
        &alice,
        NewTask {
            project: "WEB".into(),
            title: "Abandon".into(),
            state: Some(TaskState::Ready),
            ..Default::default()
        },
    )
    .await;
    let gid = "g19a2b3c4-203-1-0a1b2c3d";
    new_group(svc, &lead, &t, gid, &["pi-local"]).await;
    let (pi, _) = svc
        .create_token("alice", Some("pi-local"), "worker")
        .await
        .unwrap();
    let job = "19a2b3c4-203-1-ddddddd0";
    run_group_slot(
        svc,
        &lead,
        &pi,
        &t,
        gid,
        0,
        job,
        "task/old",
        None,
        AttemptOutcome::Failed,
    )
    .await;
    svc.add_group_jobs(&lead, gid, "req-1", &["pi-local".to_string()], Some(job))
        .await
        .unwrap();
    let before = group_section(&page(&w, &format!("/t/{t}")).await);
    assert!(before.contains(&format!("re-runs {job}")), "{before}");
    svc.abandon_group(&lead, gid, "no <i>good</i>")
        .await
        .unwrap();
    let got = group_section(&page(&w, &format!("/t/{t}")).await);
    assert!(got.contains("abandoned"), "{got}");
    assert!(got.contains("no &#60;i&#62;good&#60;/i&#62;"), "{got}");
    assert!(!got.contains("<i>good"), "{got}");
}

#[tokio::test]
async fn overview_shows_memory_activations_without_user_description_and_outside_badges() {
    use autobahn_server::model::{MemoryAuthority, MemoryScope, MemorySourceKind, MemoryType};
    use autobahn_server::service::{MemoryRoute, NewMemory};

    const DAY: i64 = 86_400_000;
    let clock = Clock::manual(1_800_000_000_000);
    let svc = Service::open_with_clock("sqlite::memory:", clock.clone())
        .await
        .unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.create_project(&alice, "acme", "WEB", "Website", "", None)
        .await
        .unwrap();
    svc.create_project(&alice, "acme", "SECRET", "Secret", "", None)
        .await
        .unwrap();
    let app = api::router(
        svc.clone(),
        api::Config {
            allowed_hosts: vec![],
            metrics_exclude_projects: vec![],
            ui_exclude_projects: vec!["SECRET".into()],
            researcher_url: None,
            researcher_token: None,
            web_auth: None,
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let w = World {
        base,
        svc: svc.clone(),
        token: String::new(),
    };

    let base_mem = |scope: MemoryScope, desc: &str| NewMemory {
        scope,
        customer: None,
        project: None,
        repo: None,
        mem_type: MemoryType::Feedback,
        authority: Some(MemoryAuthority::Owner),
        description: desc.into(),
        body: format!("Body for {desc}"),
        source_kind: MemorySourceKind::Conversation,
        source_ref: "session:private-ref".into(),
        task: None,
        expires_with_source_task: false,
        model: None,
        reverify_after_days: None,
        supersedes_id: None,
        confirm_supersede_owner: false,
        allow_similar: true,
        distinct_reason: Some("test".into()),
        route: MemoryRoute::Api,
    };

    // 1. User-scoped activation via api -> shown WITHOUT description, body, or source_ref!
    let user_m = svc
        .write_memory(&alice, base_mem(MemoryScope::User, "secret-personal-desc"))
        .await
        .unwrap();
    // 2. Project-scoped owner activation on visible WEB via autobahn-admin -> shown WITH description.
    clock.advance(1000);
    let web_m = svc
        .write_memory(
            &alice,
            NewMemory {
                project: Some("WEB".into()),
                route: MemoryRoute::Admin,
                ..base_mem(MemoryScope::Project, "Visible WEB owner rule")
            },
        )
        .await
        .unwrap();
    // 3. Project-scoped owner activation on hidden SECRET -> excluded from web UI.
    clock.advance(1000);
    let secret_m = svc
        .write_memory(
            &alice,
            NewMemory {
                project: Some("SECRET".into()),
                ..base_mem(MemoryScope::Project, "Hidden SECRET owner rule")
            },
        )
        .await
        .unwrap();
    // 4. Import batch of 2 rules on WEB -> grouped as one row with count 2 and batch_id.
    clock.advance(1000);
    let mut batch_ids = Vec::new();
    for file in ["one.md", "two.md"] {
        let m = svc
            .write_memory(
                &alice,
                NewMemory {
                    project: Some("WEB".into()),
                    source_kind: MemorySourceKind::Import,
                    source_ref: format!("import:imp-7:{file}"),
                    ..base_mem(MemoryScope::Project, &format!("Batch {file}"))
                },
            )
            .await
            .unwrap();
        batch_ids.push(m.id);
    }

    let ov = json(&w, "/overview.json").await;
    // WEB has no tasks: memory_activated must stay out of overview badges and attention count.
    let web_row = ov["projects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["key"] == "WEB")
        .unwrap();
    assert_eq!(web_row["badge"]["label"], "Quiet");
    assert_eq!(web_row["attention"], 0);

    let acts = ov["memory_activations"].as_array().unwrap();
    assert_eq!(acts.len(), 3, "{acts:?}");

    let u = acts
        .iter()
        .find(|a| a["memory_ids"] == serde_json::json!([user_m.id]))
        .unwrap();
    assert_eq!(u["scope"], "user");
    assert_eq!(u["actor"], "alice");
    assert_eq!(u["route"], "api");
    assert!(u["description"].is_null(), "{u:?}");

    let p = acts
        .iter()
        .find(|a| a["memory_ids"] == serde_json::json!([web_m.id]))
        .unwrap();
    assert_eq!(p["scope"], "project");
    assert_eq!(p["project"], "WEB");
    assert_eq!(p["route"], "autobahn-admin");
    assert_eq!(p["description"], "Visible WEB owner rule");

    let b = acts.iter().find(|a| a["batch_id"] == "imp-7").unwrap();
    assert_eq!(b["count"], 2);
    assert_eq!(b["memory_ids"], serde_json::json!(batch_ids));

    // Neither the user-scoped text nor the hidden project's activation reaches `/` or `/overview.json`.
    let html = page(&w, "/").await;
    let raw_json = page(&w, "/overview.json").await;
    for body in [&html, &raw_json] {
        assert!(body.contains(&user_m.id), "{body}");
        assert!(!body.contains("secret-personal-desc"), "{body}");
        assert!(!body.contains("private-ref"), "{body}");
        assert!(!body.contains(&secret_m.id), "{body}");
        assert!(!body.contains("Hidden SECRET owner rule"), "{body}");
    }

    // `/activity` lists the same activations; under `?project=WEB`, only
    // WEB's, and under an unknown key, none.
    let act = json(&w, "/activity.json").await;
    assert_eq!(act["memory_activations"], ov["memory_activations"]);
    let web = json(&w, "/activity.json?project=WEB").await;
    let web_acts = web["memory_activations"].as_array().unwrap();
    assert_eq!(web_acts.len(), 2, "{web_acts:?}");
    assert!(
        web_acts.iter().all(|a| a["project"] == "WEB"),
        "{web_acts:?}"
    );
    let nope = json(&w, "/activity.json?project=NOPE").await;
    assert!(nope["memory_activations"].as_array().unwrap().is_empty());
    let html = page(&w, "/activity").await;
    assert!(html.contains(&user_m.id), "{html}");
    assert!(!html.contains("secret-personal-desc"), "{html}");
    assert!(!html.contains(&secret_m.id), "{html}");

    // After 14 days, activations expire from the web UI too.
    clock.advance(14 * DAY + 10_000);
    let after = json(&w, "/overview.json").await;
    assert!(after["memory_activations"].as_array().unwrap().is_empty());
    let after = json(&w, "/activity.json").await;
    assert!(after["memory_activations"].as_array().unwrap().is_empty());
}

/// A project merged into a hidden one keeps its repository on its leftover
/// row, so a repository-scoped activation for that repository stays off the
/// overview, though the leftover is in no listing and the customer has
/// another visible project.
#[tokio::test]
async fn overview_hides_a_repository_activation_of_a_project_merged_into_a_hidden_one() {
    use autobahn_server::model::{MemoryAuthority, MemoryScope, MemorySourceKind, MemoryType};
    use autobahn_server::service::{MemoryRoute, NewMemory};

    let svc = Service::open("sqlite::memory:").await.unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.create_project(&alice, "acme", "WEB", "Website", "", None)
        .await
        .unwrap();
    svc.create_project(&alice, "acme", "SECRET", "Secret", "", None)
        .await
        .unwrap();
    svc.create_project(&alice, "acme", "GONE", "Gone", "", Some("acme/gone-repo"))
        .await
        .unwrap();
    svc.merge_project("GONE", "SECRET", &Default::default())
        .await
        .unwrap();
    let app = api::router(
        svc.clone(),
        api::Config {
            allowed_hosts: vec![],
            metrics_exclude_projects: vec![],
            ui_exclude_projects: vec!["SECRET".into()],
            researcher_url: None,
            researcher_token: None,
            web_auth: None,
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let w = World {
        base,
        svc: svc.clone(),
        token: String::new(),
    };
    let m = svc
        .write_memory(
            &alice,
            NewMemory {
                scope: MemoryScope::Repository,
                customer: Some("acme".into()),
                project: None,
                repo: Some("acme/gone-repo".into()),
                mem_type: MemoryType::Feedback,
                authority: Some(MemoryAuthority::Owner),
                description: "Hidden gone-repo owner rule".into(),
                body: "Body of the gone-repo rule".into(),
                source_kind: MemorySourceKind::Conversation,
                source_ref: "session:1".into(),
                task: None,
                expires_with_source_task: false,
                model: None,
                reverify_after_days: None,
                supersedes_id: None,
                confirm_supersede_owner: false,
                allow_similar: true,
                distinct_reason: Some("test".into()),
                route: MemoryRoute::Api,
            },
        )
        .await
        .unwrap();
    let raw = page(&w, "/overview.json").await;
    assert!(!raw.contains(&m.id), "{raw}");
    assert!(!raw.contains("gone-repo"), "{raw}");
}

#[tokio::test]
async fn overview_json_reflects_task_claim_and_move_to_review_with_connect_src_csp() {
    let clock = Clock::manual(1_800_000_000_000);
    let svc = Service::open_with_clock("sqlite::memory:", clock.clone())
        .await
        .unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    let (worker, _) = svc.create_token("alice", Some("pi"), "").await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.create_project(&alice, "acme", "WEB", "Website", "", None)
        .await
        .unwrap();
    let ref_id = task(
        &svc,
        &alice,
        NewTask {
            project: "WEB".into(),
            title: "Live overview check".into(),
            state: Some(TaskState::Ready),
            ..Default::default()
        },
    )
    .await;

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
    let w = World {
        base,
        svc: svc.clone(),
        token: String::new(),
    };

    // Initial state: Ready, and both `/` and `/overview.json` carry exact WANT_CSP.
    for path in ["/", "/overview.json?days=30"] {
        let (status, headers, _) = fetch(&w, path).await;
        assert_eq!(status, 200, "{path}");
        assert_eq!(
            headers
                .get("content-security-policy")
                .unwrap()
                .to_str()
                .unwrap(),
            WANT_CSP,
            "{path}"
        );
    }
    let before = json(&w, "/overview.json?days=30").await;
    let row = &before["projects"][0];
    assert_eq!(row["badge"]["label"], "Ready");
    assert_eq!(row["badge"]["class"], "ready");
    assert_eq!(row["ready"], 1);
    assert_eq!(row["in_progress"], 0);
    assert_eq!(row["review"], 0);

    // Claiming the task updates `/overview.json` to Moving / in_progress = 1.
    clock.advance(120_000);
    svc.claim_task(&worker, &ref_id, None, None).await.unwrap();
    let claimed = json(&w, "/overview.json?days=30").await;
    let row = &claimed["projects"][0];
    assert_eq!(row["badge"]["label"], "Moving");
    assert_eq!(row["badge"]["class"], "moving");
    assert_eq!(row["ready"], 0);
    assert_eq!(row["in_progress"], 1);
    assert_eq!(row["review"], 0);

    // Releasing the task to review updates `/overview.json` to With lead / review = 1.
    clock.advance(120_000);
    svc.release_task(&worker, &ref_id, Some(TaskState::Review), None, None, false)
        .await
        .unwrap();
    let in_review = json(&w, "/overview.json?days=30").await;
    let row = &in_review["projects"][0];
    assert_eq!(row["badge"]["label"], "With lead");
    assert_eq!(row["badge"]["class"], "with-lead");
    assert_eq!(row["in_progress"], 0);
    assert_eq!(row["review"], 1);
    // The project keeps the default lead.enabled = true, so the review is
    // the lead's: the badge reads With lead from the task counts while the
    // attention feed carries no item (AB-3790).
    assert_eq!(row["attention"], 0);
}

/// An owner question (AB-2529) on the inbox and in `/inbox.json`: its
/// options, the recommendation, the other box, markdown rendered without raw
/// HTML; a question in a hidden project left out; and the task page's
/// question list. The needs-owner renderings (AB-3986): a task with an open
/// question appears once, in questions; one labelled with no open question
/// is only counted, as conversion debt, hidden projects left out.
#[tokio::test]
async fn inbox_shows_owner_questions() {
    use autobahn_server::service::questions::{NewQuestion, QuestionOption};
    let w = world(&["SECRET"]).await;
    let pi = w.svc.authenticate(&w.token).await.unwrap();
    let opt = |id: &str, label: &str, detail: Option<&str>| QuestionOption {
        id: id.into(),
        label: label.into(),
        detail: detail.map(Into::into),
    };
    let asked = w
        .svc
        .ask_owner(
            &pi,
            "WEB-1",
            &NewQuestion {
                question: "Ship the **new** form? <script>alert('q')</script>".into(),
                context: Some("Seen in the logs.".into()),
                options: vec![
                    opt("ship", "Ship it", Some("behind a *flag*")),
                    opt("wait", "Wait a week", None),
                ],
                recommendation: "ship".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(asked.question.id, "WEB-1#q1");
    let hidden = task(
        &w.svc,
        &pi,
        NewTask {
            project: "SECRET".into(),
            title: "hidden-task-title 2".into(),
            state: Some(TaskState::Ready),
            ..Default::default()
        },
    )
    .await;
    w.svc
        .ask_owner(
            &pi,
            &hidden,
            &NewQuestion {
                question: "hidden-question".into(),
                options: vec![opt("a", "A", None), opt("b", "B", None)],
                recommendation: "a".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    // Conversion debt: labelled, no question record at all.
    task(
        &w.svc,
        &pi,
        NewTask {
            project: "WEB".into(),
            title: "Old style question".into(),
            state: Some(TaskState::Blocked),
            labels: vec!["needs-owner".into()],
            ..Default::default()
        },
    )
    .await;
    // The same state in a hidden project counts nowhere.
    task(
        &w.svc,
        &pi,
        NewTask {
            project: "SECRET".into(),
            title: "hidden-task-title 3".into(),
            labels: vec!["needs-owner".into()],
            ..Default::default()
        },
    )
    .await;

    let body = page(&w, "/inbox").await;
    assert_no_hidden("/inbox", &body);
    assert!(!body.contains("hidden-question"), "{body}");
    let data = page_data("/inbox", &body);
    let qs = data["questions"].as_array().unwrap();
    assert_eq!(qs.len(), 1, "{data}");
    let q = &qs[0];
    assert_eq!(q["id"], "WEB-1#q1");
    assert_eq!(q["anchor"], "WEB-1-q1");
    assert_eq!(q["task"], "WEB-1");
    assert_eq!(q["project"], "WEB");
    assert_eq!(q["title"], format!("Fix the login form {T_TASK}"));
    assert_eq!(q["recommendation"], "ship");
    assert_eq!(q["allow_other"], true);
    assert_eq!(q["asked_by"], "alice/pi");
    let html = q["question_html"].as_str().unwrap();
    assert!(html.contains("<strong>new</strong>"), "{html}");
    assert!(!html.contains("<script"), "{html}");
    assert!(html.contains("&lt;script&gt;"), "{html}");
    assert_eq!(q["context_html"], "<p>Seen in the logs.</p>\n");
    let opts = q["options"].as_array().unwrap();
    assert_eq!(opts.len(), 2);
    assert_eq!(opts[0]["id"], "ship");
    assert_eq!(opts[0]["label"], "Ship it");
    assert_eq!(opts[0]["recommended"], true);
    assert_eq!(opts[0]["detail_html"], "<p>behind a <em>flag</em></p>\n");
    assert_eq!(opts[1]["recommended"], false);
    assert!(opts[1]["detail_html"].is_null());
    // WEB-1 carries needs-owner with its open question: it appears once,
    // in questions — not as a to-do and not in the conversion count. The
    // labelled task with no question is only counted; the hidden one not
    // even there.
    assert_eq!(data["waiting"].as_array().unwrap().len(), 0, "{data}");
    assert_eq!(data["needs_conversion"], 1, "{data}");

    let resp = reqwest::get(format!("{}/inbox.json", w.base))
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let json = resp.text().await.unwrap();
    assert!(!json.contains("hidden-question"), "{json}");
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(value, data);

    // The task page lists the question with its options and state.
    let t = page(&w, "/t/WEB-1").await;
    assert!(t.contains(r#"id="WEB-1-q1""#), "{t}");
    assert!(t.contains("WEB-1#q1 · open"), "{t}");
    assert!(t.contains("Ship it"), "{t}");
    assert!(t.contains("recommended"), "{t}");
    assert!(t.contains(r#"href="/inbox#WEB-1-q1""#), "{t}");
    assert!(!t.contains("<script>alert('q')"), "{t}");

    // Answered, it leaves the inbox and the task page shows the answer.
    let (alice, _) = w.svc.create_token("alice", None, "").await.unwrap();
    w.svc
        .answer_question(
            &alice,
            "WEB-1#q1",
            &autobahn_server::service::questions::NewAnswer {
                answer: "wait".into(),
                note: Some("after the release".into()),
            },
        )
        .await
        .unwrap();
    let data = page_data("/inbox", &page(&w, "/inbox").await);
    assert_eq!(data["questions"].as_array().unwrap().len(), 0, "{data}");
    let t = page(&w, "/t/WEB-1").await;
    assert!(t.contains("WEB-1#q1 · answered"), "{t}");
    assert!(t.contains("Answered by alice"), "{t}");
    assert!(t.contains("after the release"), "{t}");

    // Applied, nothing waits on the owner for it; re-labelled by hand with
    // no open question, the task is conversion debt beside the old-style
    // one (AB-3986), never a list the owner reads.
    w.svc
        .apply_answer(&pi, "WEB-1#q1", "Waiting a week.", None)
        .await
        .unwrap();
    w.svc
        .update_task(
            &pi,
            "WEB-1",
            autobahn_server::service::TaskPatch {
                labels: Some(vec!["needs-owner".into()]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let data = page_data("/inbox", &page(&w, "/inbox").await);
    assert_eq!(data["questions"].as_array().unwrap().len(), 0, "{data}");
    assert_eq!(data["waiting"].as_array().unwrap().len(), 0, "{data}");
    assert_eq!(data["needs_conversion"], 2, "{data}");
}

/// The "Waiting on you" list (AB-3986): an open `action` question is a
/// one-line to-do, answered through the question path like any question. A
/// decision and an action on one task each show once; an applied question
/// beside an open one leaves the task listed once; a later answer or
/// withdrawal of another question does not drop an open action; an
/// answered action leaves the list; and a task whose questions are all
/// withdrawn counts only for conversion.
#[tokio::test]
async fn inbox_waiting_lists_open_actions() {
    use autobahn_server::service::questions::{NewAnswer, NewQuestion, QuestionOption};
    let w = world(&[]).await;
    let pi = w.svc.authenticate(&w.token).await.unwrap();
    let decision = |q: &str| NewQuestion {
        question: q.into(),
        options: vec![
            QuestionOption {
                id: "yes".into(),
                label: "Yes".into(),
                detail: None,
            },
            QuestionOption {
                id: "no".into(),
                label: "No".into(),
                detail: None,
            },
        ],
        recommendation: "yes".into(),
        ..Default::default()
    };
    // An action with defaulted options, and a decision, on one task.
    let action = w
        .svc
        .ask_owner(
            &pi,
            "WEB-1",
            &NewQuestion {
                kind: Some("action".into()),
                question: "Rotate the *production* key.".into(),
                context: Some("`step one`, then step two.".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(action.question.kind, "action");
    assert_eq!(action.question.id, "WEB-1#q1");
    w.svc
        .ask_owner(&pi, "WEB-1", &decision("Ship it?"))
        .await
        .unwrap();

    // Each open question shows once: the decision as a card, the action as
    // a to-do row with the default answers; the task is in no third place.
    let data = page_data("/inbox", &page(&w, "/inbox").await);
    let qs = data["questions"].as_array().unwrap();
    assert_eq!(qs.len(), 1, "{data}");
    assert_eq!(qs[0]["id"], "WEB-1#q2");
    let waiting = data["waiting"].as_array().unwrap();
    assert_eq!(waiting.len(), 1, "{data}");
    let row = &waiting[0];
    assert_eq!(row["id"], "WEB-1#q1");
    assert_eq!(row["anchor"], "WEB-1-q1");
    assert_eq!(row["reference"], "WEB-1");
    assert_eq!(row["project"], "WEB");
    assert_eq!(row["title"], format!("Fix the login form {T_TASK}"));
    // The action line is plain text, not rendered markdown.
    assert_eq!(row["action"], "Rotate the *production* key.");
    assert_eq!(
        row["context_html"],
        "<p><code>step one</code>, then step two.</p>\n"
    );
    let opts = row["options"].as_array().unwrap();
    assert_eq!(opts.len(), 2, "{data}");
    assert_eq!(opts[0]["id"], "done");
    assert_eq!(opts[0]["label"], "Done");
    assert_eq!(opts[0]["recommended"], true);
    assert_eq!(opts[1]["id"], "wont");
    assert_eq!(opts[1]["label"], "Not doing this");
    assert_eq!(row["recommendation"], "done");
    assert_eq!(row["allow_other"], true);
    assert_eq!(data["needs_conversion"], 0, "{data}");

    // Answering and applying the decision drops its card but not the open
    // action: the task still appears exactly once.
    let (alice, _) = w.svc.create_token("alice", None, "").await.unwrap();
    w.svc
        .answer_question(
            &alice,
            "WEB-1#q2",
            &NewAnswer {
                answer: "yes".into(),
                note: None,
            },
        )
        .await
        .unwrap();
    w.svc
        .apply_answer(&pi, "WEB-1#q2", "Shipped.", None)
        .await
        .unwrap();
    // A third question, withdrawn, does not drop the action either.
    w.svc
        .ask_owner(&pi, "WEB-1", &decision("Also this?"))
        .await
        .unwrap();
    w.svc
        .withdraw_question(&pi, "WEB-1#q3", "moot")
        .await
        .unwrap();
    let data = page_data("/inbox", &page(&w, "/inbox").await);
    assert_eq!(data["questions"].as_array().unwrap().len(), 0, "{data}");
    let waiting = data["waiting"].as_array().unwrap();
    assert_eq!(waiting.len(), 1, "{data}");
    assert_eq!(waiting[0]["id"], "WEB-1#q1");
    assert_eq!(data["needs_conversion"], 0, "{data}");

    // The owner ticks the action off: it leaves the list, and the label
    // goes with it — nothing is left to convert.
    w.svc
        .answer_question(
            &alice,
            "WEB-1#q1",
            &NewAnswer {
                answer: "done".into(),
                note: Some("Rotated this morning.".into()),
            },
        )
        .await
        .unwrap();
    let data = page_data("/inbox", &page(&w, "/inbox").await);
    assert_eq!(data["waiting"].as_array().unwrap().len(), 0, "{data}");
    assert_eq!(data["needs_conversion"], 0, "{data}");

    // A task whose questions are all withdrawn but still carries the label
    // (re-added by hand) counts only for conversion.
    let other = task(
        &w.svc,
        &pi,
        NewTask {
            project: "WEB".into(),
            title: "an old ask".into(),
            state: Some(TaskState::Ready),
            ..Default::default()
        },
    )
    .await;
    w.svc
        .ask_owner(&pi, &other, &decision("Still relevant?"))
        .await
        .unwrap();
    w.svc
        .withdraw_question(&pi, &format!("{other}#q1"), "stale")
        .await
        .unwrap();
    w.svc
        .update_task(
            &pi,
            &other,
            autobahn_server::service::TaskPatch {
                labels: Some(vec!["needs-owner".into()]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let data = page_data("/inbox", &page(&w, "/inbox").await);
    assert_eq!(data["questions"].as_array().unwrap().len(), 0, "{data}");
    assert_eq!(data["waiting"].as_array().unwrap().len(), 0, "{data}");
    assert_eq!(data["needs_conversion"], 1, "{data}");
}

/// A push notification that failed its last retry (AB-2530) is listed on
/// the inbox with its error; one in a hidden project is left out, and one
/// still pending is not listed.
#[tokio::test]
async fn inbox_lists_failed_notifications() {
    let w = world(&["SECRET"]).await;
    let fail = |id: String| {
        let svc = w.svc.clone();
        async move {
            for _ in 0..4 {
                svc.record_notification_attempt(&id, &[], Some("url: POST x: 500"))
                    .await
                    .unwrap();
            }
        }
    };
    let id = w
        .svc
        .queue_lead_alert("WEB", Some("WEB-1"), "no client can lead WEB")
        .await
        .unwrap();
    fail(id).await;
    let hidden = w
        .svc
        .queue_lead_alert("SECRET", None, "hidden-alert")
        .await
        .unwrap();
    fail(hidden).await;
    w.svc
        .queue_lead_alert("WEB", None, "still pending")
        .await
        .unwrap();

    let body = page(&w, "/inbox").await;
    assert_no_hidden("/inbox", &body);
    assert!(!body.contains("hidden-alert"), "{body}");
    let data = page_data("/inbox", &body);
    let ns = data["notifications"].as_array().unwrap();
    assert_eq!(ns.len(), 1, "{data}");
    assert_eq!(ns[0]["kind"], "lead_alert");
    assert_eq!(ns[0]["project"], "WEB");
    assert_eq!(ns[0]["task"], "WEB-1");
    assert_eq!(ns[0]["about"], "no client can lead WEB");
    assert_eq!(ns[0]["attempts"], 4);
    assert_eq!(ns[0]["error"], "url: POST x: 500");
}

// ---- Lead status (AB-2543) ------------------------------------------------

/// 2026-12-25T00:00:00Z.
const LEAD_T0: i64 = 1_798_156_800_000;
const LEAD_MIN: i64 = 60_000;

/// A manual-clock world for the lead rows, at `LEAD_T0 + 40 min`: WEB has two
/// tasks in review and no lease (it needs a lead), OPS a live lease and one
/// review, DOCS a lease that expired 10 minutes ago and that the sweep has not
/// cleared, QUIET a lease released cleanly, IDLE nothing, and SECRET (hidden) a
/// review task.
async fn lead_world() -> World {
    use autobahn_server::service::leads::{NewLeadClaim, NewLeadRelease};
    let clock = Clock::manual(LEAD_T0);
    let svc = Service::open_with_clock("sqlite::memory:", clock.clone())
        .await
        .unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    let (lead, token) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    for key in ["WEB", "OPS", "DOCS", "QUIET", "IDLE", "SECRET"] {
        svc.create_project(&alice, "acme", key, key, "", None)
            .await
            .unwrap();
    }
    for (project, n) in [("WEB", 2), ("OPS", 1), ("SECRET", 1)] {
        for i in 0..n {
            task(
                &svc,
                &alice,
                NewTask {
                    project: project.into(),
                    title: format!("review me {i}"),
                    state: Some(TaskState::Review),
                    ..Default::default()
                },
            )
            .await;
        }
    }
    let claim = |session: &str| NewLeadClaim {
        session: session.into(),
        ..Default::default()
    };
    svc.claim_lead(&lead, "DOCS", &claim("docs-lead"))
        .await
        .unwrap();
    svc.claim_lead(&lead, "QUIET", &claim("quiet-lead"))
        .await
        .unwrap();
    svc.release_lead(
        &lead,
        "QUIET",
        &NewLeadRelease {
            session: "quiet-lead".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    clock.advance(30 * LEAD_MIN);
    svc.claim_lead(&lead, "OPS", &claim("ops-lead"))
        .await
        .unwrap();
    clock.advance(10 * LEAD_MIN);

    let app = api::router(
        svc.clone(),
        api::Config {
            allowed_hosts: vec!["autobahn.internal".into()],
            metrics_exclude_projects: vec![],
            ui_exclude_projects: vec!["SECRET".into()],
            researcher_url: None,
            researcher_token: None,
            web_auth: None,
        },
    );
    let base = listen(app).await;
    World { base, svc, token }
}

fn lead_rows(data: &serde_json::Value) -> Vec<serde_json::Value> {
    data["leads"].as_array().expect("leads").clone()
}

fn lead_of(data: &serde_json::Value, key: &str) -> serde_json::Value {
    lead_rows(data)
        .into_iter()
        .find(|r| r["project"] == key)
        .unwrap_or_else(|| panic!("no lead row for {key}: {data}"))
}

#[tokio::test]
async fn inbox_leads_put_demand_without_a_lead_first_and_highlighted() {
    let w = lead_world().await;
    let body = page(&w, "/inbox").await;
    assert_no_hidden("/inbox", &body);
    let data = page_data("/inbox", &body);
    let order: Vec<String> = lead_rows(&data)
        .iter()
        .map(|r| r["project"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(order, ["WEB", "OPS", "DOCS", "IDLE", "QUIET"], "{data}");
    let web = lead_of(&data, "WEB");
    assert_eq!(web["status"], "needed");
    assert!(web["lease"].is_null(), "{web}");
    assert_eq!(web["demand_text"], "2 reviews");
    assert_eq!(web["demand"][0]["kind"], "review");
    assert_eq!(web["demand"][0]["count"], 2);
    assert_eq!(web["href"], "/p/WEB");
    let idle = lead_of(&data, "IDLE");
    assert_eq!(idle["status"], "quiet");
    assert!(idle["last_end"].is_null(), "{idle}");
    assert_eq!(idle["demand_text"], "");
}

#[tokio::test]
async fn inbox_leads_show_a_held_lease_with_holder_and_expiry() {
    let w = lead_world().await;
    let data = page_data("/inbox", &page(&w, "/inbox").await);
    let ops = lead_of(&data, "OPS");
    assert_eq!(ops["status"], "held", "{ops}");
    let lease = &ops["lease"];
    assert_eq!(lease["holder"], "alice/claude-code");
    assert_eq!(lease["session"], "ops-lead");
    assert_eq!(lease["reserved"], false);
    assert_eq!(lease["claimed"], "2026-12-25T00:30:00Z");
    assert_eq!(lease["renewed"], "2026-12-25T00:30:00Z");
    assert_eq!(lease["expires"], "2026-12-25T01:00:00Z");
    assert_eq!(lease["expires_in"], "in 20 min");
    assert!(ops["expired_lease"].is_null(), "{ops}");
    // A held lead with demand still shows the demand.
    assert_eq!(ops["demand_text"], "1 review");
    // A clean release is shown as such.
    let quiet = lead_of(&data, "QUIET");
    assert_eq!(quiet["status"], "quiet");
    assert_eq!(quiet["last_end"]["kind"], "released");
    assert_eq!(quiet["last_end"]["session"], "quiet-lead");
}

#[tokio::test]
async fn inbox_leads_show_an_unswept_expired_lease_as_expired() {
    let w = lead_world().await;
    let data = page_data("/inbox", &page(&w, "/inbox").await);
    let docs = lead_of(&data, "DOCS");
    assert_eq!(docs["status"], "expired", "{docs}");
    assert!(docs["lease"].is_null(), "{docs}");
    assert_eq!(docs["expired_lease"]["session"], "docs-lead");
    assert_eq!(docs["expired_lease"]["expires"], "2026-12-25T00:30:00Z");
    assert_eq!(docs["expired_lease"]["expires_in"], "10 min ago");

    // After the sweep the lease is gone and the last session reads as died.
    assert_eq!(w.svc.sweep_expired_lead_leases().await.unwrap(), 1);
    let data = page_data("/inbox", &page(&w, "/inbox").await);
    let docs = lead_of(&data, "DOCS");
    assert_eq!(docs["status"], "quiet", "{docs}");
    assert!(docs["expired_lease"].is_null(), "{docs}");
    assert_eq!(docs["last_end"]["kind"], "expired");
    assert_eq!(docs["last_end"]["session"], "docs-lead");
    assert_eq!(docs["last_end"]["at"], "2026-12-25T00:30:00Z");

    // DOCS's newer expiry event must not leak into QUIET's row: QUIET's
    // own end stays its clean release (pins last_expiry's project filter).
    let quiet = lead_of(&data, "QUIET");
    assert_eq!(quiet["last_end"]["kind"], "released", "{quiet}");
}

#[tokio::test]
async fn an_expired_lease_with_demand_reads_as_needed() {
    let w = lead_world().await;
    let alice = w.svc.authenticate(&w.token).await.unwrap();
    task(
        &w.svc,
        &alice,
        NewTask {
            project: "DOCS".into(),
            title: "review me".into(),
            state: Some(TaskState::Review),
            ..Default::default()
        },
    )
    .await;
    let data = page_data("/inbox", &page(&w, "/inbox").await);
    let docs = lead_of(&data, "DOCS");
    assert_eq!(docs["status"], "needed", "{docs}");
    assert_eq!(docs["expired_lease"]["session"], "docs-lead");
}

#[tokio::test]
async fn lead_enabled_false_with_demand_reads_as_off_not_quiet() {
    use autobahn_server::service::clients::LeadSettingsUpdate;
    let w = lead_world().await;
    let alice = w.svc.authenticate(&w.token).await.unwrap();
    let disable = |key: &'static str| {
        let svc = w.svc.clone();
        let alice = alice.clone();
        async move {
            svc.update_project(
                &alice,
                key,
                None,
                None,
                None,
                None,
                None,
                Some(&LeadSettingsUpdate {
                    enabled: Some(false),
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
        }
    };
    disable("WEB").await;
    let data = page_data("/inbox", &page(&w, "/inbox").await);
    let web = lead_of(&data, "WEB");
    // The demand stays listed, and the status names the setting that
    // suppresses it instead of reading "quiet" beside it (AB-3756).
    assert_eq!(web["status"], "off", "{web}");
    assert_eq!(web["demand_text"], "2 reviews");
    assert!(web["lease"].is_null(), "{web}");
    // The off row sorts after held and expired, before quiet.
    let order: Vec<String> = lead_rows(&data)
        .iter()
        .map(|r| r["project"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(order, ["OPS", "DOCS", "WEB", "IDLE", "QUIET"], "{data}");
    // The project page's own row says the same.
    let project = page_data("/p/WEB", &page(&w, "/p/WEB").await);
    assert_eq!(project["lead"]["status"], "off");
    assert_eq!(project["lead_enabled"], false);
    // Disabled with nothing waiting is still quiet: the setting is named
    // only while it suppresses demand.
    disable("IDLE").await;
    let data = page_data("/inbox", &page(&w, "/inbox").await);
    assert_eq!(lead_of(&data, "IDLE")["status"], "quiet");
    // Disabled with demand outranks an expired lease: the setting still
    // names itself, and the expired lease's details stay in the row body.
    task(
        &w.svc,
        &alice,
        NewTask {
            project: "DOCS".into(),
            title: "review me".into(),
            state: Some(TaskState::Review),
            ..Default::default()
        },
    )
    .await;
    disable("DOCS").await;
    let data = page_data("/inbox", &page(&w, "/inbox").await);
    let docs = lead_of(&data, "DOCS");
    assert_eq!(docs["status"], "off", "{docs}");
    assert_eq!(docs["expired_lease"]["session"], "docs-lead");
    // A live lease outranks the setting: a hand-run lead still reads held.
    disable("OPS").await;
    let data = page_data("/inbox", &page(&w, "/inbox").await);
    assert_eq!(lead_of(&data, "OPS")["status"], "held");
}

#[tokio::test]
async fn inbox_json_carries_the_lead_rows_from_lead_demand() {
    use autobahn_server::service::lead_demand::LeadDemandQuery;
    let w = lead_world().await;
    let body = page(&w, "/inbox").await;
    let json = reqwest::get(format!("{}/inbox.json", w.base))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_no_hidden("/inbox.json", &json);
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(value, page_data("/inbox", &body));
    // The counts are lead_demand's, the call autobahn-client makes.
    let alice = w.svc.authenticate(&w.token).await.unwrap();
    for key in ["WEB", "OPS", "DOCS", "QUIET", "IDLE"] {
        let d = w
            .svc
            .lead_demand(&alice, key, &LeadDemandQuery::default())
            .await
            .unwrap();
        let row = lead_of(&value, key);
        let total: i64 = row["demand"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["count"].as_i64().unwrap())
            .sum();
        assert_eq!(total as usize, d.reasons.len(), "{key}: {row}");
        assert_eq!(row["lease"].is_null(), d.lead_lease.is_none(), "{key}");
    }
    // The UI router still routes only GET.
    let client = reqwest::Client::new();
    for path in ["/inbox", "/inbox.json", "/p/WEB"] {
        for method in [
            reqwest::Method::POST,
            reqwest::Method::PUT,
            reqwest::Method::PATCH,
            reqwest::Method::DELETE,
        ] {
            let resp = client
                .request(method.clone(), format!("{}{path}", w.base))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status().as_u16(), 405, "{method} {path}");
        }
    }
}

#[tokio::test]
async fn project_page_shows_its_own_lead_status() {
    let w = lead_world().await;
    let data = page_data("/p/OPS", &page(&w, "/p/OPS").await);
    let lead = &data["lead"];
    assert_eq!(lead["project"], "OPS");
    assert_eq!(lead["status"], "held");
    assert_eq!(lead["lease"]["session"], "ops-lead");
    assert_eq!(lead["demand_text"], "1 review");
    let data = page_data("/p/WEB", &page(&w, "/p/WEB").await);
    assert_eq!(data["lead"]["status"], "needed");
    assert_eq!(data["lead"]["demand_text"], "2 reviews");
}

// ---- /leads (docs/web-ui-redesign.md section 4.4) -------------------------

#[tokio::test]
async fn leads_page_groups_projects_by_state_and_lists_clients() {
    use autobahn_server::service::clients::{LeadSettingsUpdate, NewClientRegistration};
    let w = lead_world().await;
    let alice = w.svc.authenticate(&w.token).await.unwrap();
    w.svc
        .update_project(
            &alice,
            "WEB",
            None,
            None,
            None,
            None,
            None,
            Some(&LeadSettingsUpdate {
                requires: Some(vec!["os:macos".into()]),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
    let reg = |display: &str, tags: &[&str], projects: &[&str]| NewClientRegistration {
        display: display.into(),
        version: "0.1.36".into(),
        tags: tags.iter().map(|t| t.to_string()).collect(),
        facts: serde_json::json!({"cores": 24}).as_object().cloned(),
        lead_projects: projects.iter().map(|p| p.to_string()).collect(),
        budget: None,
    };
    w.svc
        .register_client(
            &alice,
            "c2",
            &reg("linux-box", &["os:linux"], &["WEB", "OPS"]),
        )
        .await
        .unwrap();
    // Only the hidden project: it is left out with its project.
    w.svc
        .register_client(&alice, "c3", &reg("secret-box", &[], &["SECRET"]))
        .await
        .unwrap();
    // c2 goes stale (unseen for 6 minutes); c1 is alive.
    w.svc.clock().advance(6 * LEAD_MIN);
    w.svc
        .register_client(&alice, "c1", &reg("mac-studio", &["os:macos"], &["WEB"]))
        .await
        .unwrap();

    let body = page(&w, "/leads").await;
    assert_no_hidden("/leads", &body);
    assert!(!body.contains("secret-box"), "{body}");
    let data = page_data("/leads", &body);
    let (status, json) = get_with(&w.base, "/leads.json", Some("autobahn.internal")).await;
    assert_eq!(status, 200, "{json}");
    let json: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(json, data, "/leads.json is the page's data");

    // The inbox's order (needed, held, expired, off, quiet).
    let order: Vec<&str> = data["leads"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["project"].as_str().unwrap())
        .collect();
    assert_eq!(order, ["WEB", "OPS", "DOCS", "IDLE", "QUIET"], "{data}");
    let ops = &data["leads"][1];
    assert_eq!(ops["status"], "held");
    assert_eq!(ops["lease"]["expires_in"], "in 14 min");
    assert_eq!(data["leads"][0]["oldest_age"], "46 min ago");

    assert_eq!(data["alive_minutes"], 5);
    assert_eq!(data["retention_days"], 30);
    let clients = data["clients"].as_array().unwrap();
    let names: Vec<&str> = clients
        .iter()
        .map(|c| c["display"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["linux-box", "mac-studio"], "{data}");
    let linux = &clients[0];
    assert_eq!(linux["alive"], false);
    assert_eq!(linux["last_seen_age"], "6 min ago");
    assert_eq!(linux["facts"], serde_json::json!(["cores: 24"]));
    assert_eq!(
        linux["projects"],
        serde_json::json!([
            {"project": "OPS", "href": "/p/OPS", "missing": []},
            {"project": "WEB", "href": "/p/WEB", "missing": ["os:macos"]},
        ])
    );
    let mac = &clients[1];
    assert_eq!(mac["alive"], true);
    assert_eq!(
        mac["projects"],
        serde_json::json!([{"project": "WEB", "href": "/p/WEB", "missing": []}])
    );

    // The inbox keeps its leads field, the same rows.
    let inbox = page_data("/inbox", &page(&w, "/inbox").await);
    assert_eq!(inbox["leads"], data["leads"]);
}

#[tokio::test]
async fn inbox_items_carry_the_age_of_the_proposed_task() {
    let w = lead_world().await;
    // A held actor's task is proposed.
    let (finder, _) = w
        .svc
        .create_token_with(
            "alice",
            Some("finder"),
            "",
            ActorSettings {
                held: true,
                can_accept: false,
                can_claim: false,
            },
        )
        .await
        .unwrap();
    task(
        &w.svc,
        &finder,
        NewTask {
            project: "WEB".into(),
            title: "a proposal".into(),
            ..Default::default()
        },
    )
    .await;
    w.svc.clock().advance(120 * LEAD_MIN);
    let data = page_data("/inbox", &page(&w, "/inbox").await);
    assert_eq!(data["items"].as_array().unwrap().len(), 1, "{data}");
    assert_eq!(data["items"][0]["title"], "a proposal");
    assert_eq!(data["items"][0]["created_age"], "2 h ago");
}

// ---- /accounts (AB-5349) --------------------------------------------------

#[tokio::test]
async fn accounts_page_lists_budgets_by_client_and_marks_stale_data() {
    use autobahn_server::service::clients::NewClientRegistration;
    let w = lead_world().await;
    let alice = w.svc.authenticate(&w.token).await.unwrap();
    let t0 = w.svc.clock().now();
    let t = |ms: i64| {
        chrono::DateTime::from_timestamp_millis(ms)
            .unwrap()
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    };
    let sub = |name: &str, state: &str, read: i64| {
        serde_json::json!({
            "name": name, "vendor": "claude", "automatic_share": 0.5,
            "pacing": "linear", "burn_window_hours": 12.0, "burn_share": 1.0,
            "state": state, "phase": "paced", "used_percent": 40.0,
            "allowed_percent": 28.6, "resets_at": t(t0 + 3 * 24 * 60 * LEAD_MIN),
            "read_at": t(read), "workers": ["claude"], "leads": true,
            "lead_projects": ["WEB", "SECRET"],
        })
    };
    let with = |mut v: serde_json::Value, k: &str, x: serde_json::Value| {
        v[k] = x;
        v
    };
    let reg = |display: &str, subs: serde_json::Value| NewClientRegistration {
        display: display.into(),
        version: "0.1.40".into(),
        lead_projects: vec!["WEB".into()],
        budget: Some(
            serde_json::from_value(serde_json::json!({"at": t(t0), "subscriptions": subs}))
                .unwrap(),
        ),
        ..Default::default()
    };
    // c2 is registered first and goes stale; c1's second reading is 20
    // minutes old.
    w.svc
        .register_client(
            &alice,
            "c2",
            &reg("linux-box", serde_json::json!([sub("spare", "under", t0)])),
        )
        .await
        .unwrap();
    // A client with no budget is not listed.
    w.svc
        .register_client(
            &alice,
            "c3",
            &NewClientRegistration {
                display: "no-budget".into(),
                version: "0.1.30".into(),
                lead_projects: vec!["WEB".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    w.svc.clock().advance(20 * LEAD_MIN);
    let now = t0 + 20 * LEAD_MIN;
    w.svc
        .register_client(
            &alice,
            "c1",
            &reg(
                "mac-studio",
                serde_json::Value::Array(vec![
                    sub("team-max", "over_paced", now),
                    sub("old-reading", "under", t0),
                    // The window reset 5 minutes ago, after a reading 10
                    // minutes old.
                    with(
                        sub("reset-since", "under", now - 10 * LEAD_MIN),
                        "resets_at",
                        t(now - 5 * LEAD_MIN).into(),
                    ),
                    with(
                        sub("zero-share", "over_spent", now),
                        "automatic_share",
                        0.0.into(),
                    ),
                    with(sub("expired-old", "under", t0), "unread", "expired".into()),
                ]),
            ),
        )
        .await
        .unwrap();

    let body = page(&w, "/accounts").await;
    assert_no_hidden("/accounts", &body);
    let data = page_data("/accounts", &body);
    let (status, json) = get_with(&w.base, "/accounts.json", Some("autobahn.internal")).await;
    assert_eq!(status, 200, "{json}");
    let json: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(json, data, "/accounts.json is the page's data");
    assert_eq!(data["sign_in_needed"], false);

    let clients = data["clients"].as_array().unwrap();
    let names: Vec<&str> = clients
        .iter()
        .map(|c| c["display"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["linux-box", "mac-studio"], "{data}");
    let linux = &clients[0];
    assert_eq!(linux["alive"], false);
    let spare = &linux["subscriptions"][0];
    assert_eq!(spare["badge"], "running");
    assert_eq!(spare["stale"], true);
    assert_eq!(spare["stale_reason"], "client not seen in 5+ min");

    let mac = &clients[1];
    assert_eq!(mac["alive"], true);
    let team = &mac["subscriptions"][0];
    assert_eq!(team["name"], "team-max");
    assert_eq!(team["badge"], "paused");
    assert_eq!(team["reason"], "ahead of pace");
    assert_eq!(team["stale"], false, "{team}");
    assert_eq!(team["share_percent"], 50.0);
    assert_eq!(team["burn_share_percent"], 100.0);
    assert_eq!(team["used_percent"], 40.0);
    assert_eq!(team["allowed_percent"], 28.6);
    assert_eq!(team["resets_in"], "in 2 d");
    assert_eq!(team["read_age"], "just now");
    // The hidden project stays out of the routing.
    assert_eq!(team["lead_projects"], serde_json::json!(["WEB"]));
    assert_eq!(team["workers"], serde_json::json!(["claude"]));
    let old = &mac["subscriptions"][1];
    assert_eq!(old["stale"], true);
    assert_eq!(old["stale_reason"], "reading older than 15 min");
    assert_eq!(old["read_age"], "20 min ago");
    let reset = &mac["subscriptions"][2];
    assert_eq!(reset["stale"], true);
    assert_eq!(reset["stale_reason"], "the window reset since the reading");
    let zero = &mac["subscriptions"][3];
    assert_eq!(
        (&zero["badge"], &zero["reason"]),
        (&"paused".into(), &"share is 0".into())
    );
    let expired = &mac["subscriptions"][4];
    assert_eq!(
        expired["stale_reason"],
        "reading older than 15 min: login expired"
    );
    assert_eq!(mac["budget_unreadable"], false);
    assert_eq!(mac["left_out_routes"], 0);

    // A stored summary this server cannot read lists the client, flagged;
    // a summary that left entries out says how many.
    sqlx::query("UPDATE clients SET budget = '[1]' WHERE id = 'c2'")
        .execute(w.svc.pool())
        .await
        .unwrap();
    let mut r = reg(
        "mac-studio",
        serde_json::json!([sub("team-max", "under", now)]),
    );
    r.budget.as_mut().unwrap().left_out = Some(autobahn_types::budget::LeftOut {
        subscriptions: 2,
        routes: 3,
    });
    w.svc.register_client(&alice, "c1", &r).await.unwrap();
    let data = page_data("/accounts", &page(&w, "/accounts").await);
    let linux = &data["clients"][0];
    assert_eq!(linux["display"], "linux-box");
    assert_eq!(linux["budget_unreadable"], true);
    assert_eq!(linux["subscriptions"], serde_json::json!([]));
    let mac = &data["clients"][1];
    assert_eq!(mac["left_out_subscriptions"], 2);
    assert_eq!(mac["left_out_routes"], 3);
}

#[tokio::test]
async fn leads_json_is_refused_for_a_disallowed_host() {
    let w = lead_world().await;
    for path in ["/leads", "/leads.json", "/accounts", "/accounts.json"] {
        let (status, body) = get_with(&w.base, path, Some("evil.example")).await;
        assert_eq!(status, 403, "{path}: {body}");
    }
}

// ---- Clients and lead alerts (AB-2531) ------------------------------------

#[tokio::test]
async fn project_page_lists_clients_with_facts_and_inbox_lists_alerts() {
    use autobahn_server::service::clients::{LeadSettingsUpdate, NewClientRegistration};
    let w = lead_world().await;
    let alice = w.svc.authenticate(&w.token).await.unwrap();
    w.svc
        .update_project(
            &alice,
            "WEB",
            None,
            None,
            None,
            None,
            None,
            Some(&LeadSettingsUpdate {
                requires: Some(vec!["os:macos".into()]),
                allow_merge: Some(false),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
    let reg = |display: &str, tags: &[&str], facts: serde_json::Value| NewClientRegistration {
        display: display.into(),
        version: "0.1.36".into(),
        tags: tags.iter().map(|t| t.to_string()).collect(),
        facts: facts.as_object().cloned(),
        lead_projects: vec!["WEB".into()],
        budget: None,
    };
    w.svc
        .register_client(
            &alice,
            "c1",
            &reg(
                "mac-studio",
                &["os:macos"],
                serde_json::json!({"cores": 24, "mem_gb": 128}),
            ),
        )
        .await
        .unwrap();
    w.svc
        .register_client(
            &alice,
            "c2",
            &reg("linux-box", &["os:linux"], serde_json::json!({})),
        )
        .await
        .unwrap();
    // c2 goes stale; c1 stays alive.
    w.svc.clock().advance(6 * LEAD_MIN);
    w.svc
        .register_client(
            &alice,
            "c1",
            &reg(
                "mac-studio",
                &["os:macos"],
                serde_json::json!({"cores": 24, "mem_gb": 128}),
            ),
        )
        .await
        .unwrap();
    let data = page_data("/p/WEB", &page(&w, "/p/WEB").await);
    assert_eq!(data["lead_requires"], serde_json::json!(["os:macos"]));
    assert_eq!(data["lead_allow_merge"], false);
    assert_eq!(data["lead_enabled"], true);
    let clients = data["clients"].as_array().unwrap();
    assert_eq!(clients.len(), 2, "{clients:?}");
    let linux = &clients[0];
    assert_eq!(linux["display"], "linux-box");
    assert_eq!(linux["alive"], false);
    assert_eq!(linux["capable"], false);
    assert_eq!(linux["missing"], serde_json::json!(["os:macos"]));
    let mac = &clients[1];
    assert_eq!(mac["display"], "mac-studio");
    assert_eq!(mac["alive"], true);
    assert_eq!(mac["capable"], true);
    assert_eq!(
        mac["facts"],
        serde_json::json!(["cores: 24", "mem_gb: 128"])
    );
    assert_eq!(mac["tags"], serde_json::json!(["os:macos"]));
    // Another project lists none.
    let data = page_data("/p/OPS", &page(&w, "/p/OPS").await);
    assert_eq!(data["clients"], serde_json::json!([]));

    // WEB needs a lead; once c1 has been stale for 30 minutes, the alert
    // shows on the inbox.
    let data = page_data("/inbox", &page(&w, "/inbox").await);
    assert_eq!(data["alerts"], serde_json::json!([]));
    w.svc.clock().advance(40 * LEAD_MIN);
    w.svc.check_lead_alerts(30).await.unwrap();
    let data = page_data("/inbox", &page(&w, "/inbox").await);
    let alerts = data["alerts"].as_array().unwrap();
    assert!(alerts.iter().any(|a| {
        a["project"] == "WEB"
            && a["href"] == "/p/WEB"
            && a["text"]
                .as_str()
                .unwrap()
                .starts_with("no client can lead WEB: needs os:macos; capable clients: none alive")
    }));
    // The hidden project's alert is left out.
    assert!(
        alerts.iter().all(|a| a["project"] != "SECRET"),
        "{alerts:?}"
    );
}
