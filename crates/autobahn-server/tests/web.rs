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
            verdict: Verdict::Reject,
            findings: vec!["the form still <b>fails</b> on empty input".into()],
            agent: Some(AgentInfo {
                agent: "claude-code".into(),
                model: Some("m2".into()),
                ..Default::default()
            }),
            ..serde_json::from_value(serde_json::json!({"verdict": "reject"})).unwrap()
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

const PAGES: [&str; 7] = [
    "/",
    "/inbox",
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
    for want in ["/p/WEB", "Website", "/p/OPS", "Operations", "globex"] {
        assert!(body.contains(want), "{want} missing: {body}");
    }
    assert_no_hidden("/", &body);
    // WEB: one backlog (the proposed task), one in progress, one proposed.
    let row = body.split("<tr>").find(|r| r.contains("/p/WEB")).unwrap();
    let cells: Vec<&str> = row
        .split("<td class=\"n\">")
        .skip(1)
        .map(|c| c.split('<').next().unwrap())
        .collect();
    // backlog, ready, in progress, review, blocked, proposed, attention
    assert_eq!(cells, ["1", "0", "1", "0", "0", "1", "1"], "{row}");
}

#[tokio::test]
async fn project_page_shows_board_workstreams_activity_and_docs() {
    let w = world(&["SECRET"]).await;
    let body = page(&w, "/p/WEB").await;
    for want in [
        "In progress (1)",
        "Backlog (1)",
        "href=\"/t/WEB-1\"",
        "Fix the login form",
        "P1",
        ">bug<",
        "assignee: alice/pi",
        "href=\"/t/WEB-2\"",
        "proposed",
        "created by alice/finder",
        "Recent activity",
        "handoff_written",
        "href=\"/d/WEB/runbooks/deploy\"",
        "Deploying the site",
    ] {
        assert!(body.contains(want), "{want} missing: {body}");
    }
    // The trusted creator of WEB-1 is not marked.
    assert!(!body.contains("created by alice<"), "{body}");
    assert_no_hidden("/p/WEB", &body);
}

#[tokio::test]
async fn project_page_links_to_the_about_page_only_when_there_is_a_summary() {
    let w = world(&["SECRET"]).await;
    let body = page(&w, "/p/WEB").await;
    assert!(
        body.contains("href=\"/p/WEB/about\""),
        "About link missing: {body}"
    );
    for gone in NOT_ON_THE_PROJECT_PAGE {
        assert!(!body.contains(gone), "{gone} still on /p/WEB: {body}");
    }
    // SECRET has no summary, so no About link.
    let w = world(&[]).await;
    let body = page(&w, "/p/SECRET").await;
    assert!(!body.contains("/about"), "{body}");
    assert!(body.contains("<h1>SECRET"), "{body}");
}

#[tokio::test]
async fn about_page_renders_the_summary_as_markdown() {
    let w = world(&["SECRET"]).await;
    let body = page(&w, "/p/WEB/about").await;
    for want in [
        "<h1>WEB", // the key, then the name
        "Website",
        "<strong>main</strong>",          // **bold**
        "<li>one item</li>",              // a list
        "&lt;script&gt;alert('summary')", // raw HTML escaped
        "href=\"/p/WEB\"",                // a way back
    ] {
        assert!(body.contains(want), "{want} missing: {body}");
    }
    assert!(!body.contains("<script"), "{body}");
}

#[tokio::test]
async fn about_page_of_a_project_without_a_summary_says_so() {
    let w = world(&[]).await;
    let body = page(&w, "/p/SECRET/about").await;
    assert!(body.contains("No summary."), "{body}");
    assert!(!body.contains("<strong>"), "{body}");
}

#[tokio::test]
async fn inbox_lists_proposed_tasks_with_creator_and_excerpt() {
    let w = world(&["SECRET"]).await;
    let body = page(&w, "/inbox").await;
    for want in [
        "href=\"/t/WEB-2\"",
        "Read the caching paper",
        "alice/finder",
        "A paper on adaptive caching",
    ] {
        assert!(body.contains(want), "{want} missing: {body}");
    }
    assert!(!body.contains("WEB-1"), "{body}");
    assert_no_hidden("/inbox", &body);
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
        "61s",
        "<strong>reject</strong> by bob",
        // askama escapes `<` as `&#60;`.
        "the form still &#60;b&#62;fails&#60;/b&#62;",
        "Rounds",
        "task_claimed",
    ] {
        assert!(body.contains(want), "{want} missing: {body}");
    }
    for bad in ["<script", "<img", "<iframe", "javascript:", "<b>fails"] {
        assert!(!body.contains(bad), "{bad} present: {body}");
    }
}

#[tokio::test]
async fn doc_page_renders_markdown() {
    let w = world(&["SECRET"]).await;
    let body = page(&w, "/d/WEB/runbooks/deploy").await;
    for want in [
        "Deploying the site",
        "<code>make deploy</code>",
        "&lt;script&gt;",
    ] {
        assert!(body.contains(want), "{want} missing: {body}");
    }
    assert!(!body.contains("<script"), "{body}");
    let (status, _) = get_with(&w.base, "/d/WEB/no/such/doc", None).await;
    assert_eq!(status, 404);
}

#[tokio::test]
async fn activity_page_is_the_catch_up_feed() {
    let w = world(&["SECRET"]).await;
    let body = page(&w, "/activity").await;
    for want in [
        "task_created",
        "handoff_written",
        "attempt_reviewed",
        "href=\"/t/WEB-1\"",
        "Rotate the certificates",
        // The handoff's summary line.
        "Fix it.",
    ] {
        assert!(body.contains(want), "{want} missing: {body}");
    }
    assert_no_hidden("/activity", &body);
    // Newest first: the review comes before the claim.
    let review = body.find("attempt_reviewed").unwrap();
    let claim = body.find("task_claimed").unwrap();
    assert!(review < claim, "{body}");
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
    for path in ["/", "/inbox", "/activity"] {
        let body = page(&w, path).await;
        assert!(!body.contains("QUIET"), "{path}: {body}");
        assert_no_hidden(path, &body);
    }
}

#[tokio::test]
async fn without_an_exclusion_every_project_shows() {
    let w = world(&[]).await;
    let body = page(&w, "/").await;
    assert!(body.contains("/p/SECRET"), "{body}");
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
    for (path, wants) in [
        ("/t/WEB-1", vec![T_TASK]),
        ("/p/WEB", vec![T_TASK, T_PROPOSED, T_WORKSTREAM, T_DOC]),
        ("/inbox", vec![T_PROPOSED]),
        ("/d/WEB/runbooks/deploy", vec![T_DOC]),
    ] {
        let body = page(&w, path).await;
        for want in wants {
            assert!(
                body.contains(&escaped(want)),
                "{path}: {want} not escaped: {body}"
            );
        }
        assert!(!body.contains("<u>"), "{path}: raw HTML: {body}");
    }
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
    let now = w.svc.clock().now();
    sqlx::query(
        "WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM s WHERE i < ?1) \
         INSERT INTO events (at, customer_id, project_id, kind, data) \
         SELECT ?2 + i, p.customer_id, p.id, 'project_updated', '{\"bulk\":' || i || '}' \
         FROM s, projects p WHERE p.key = 'WEB'",
    )
    .bind(n)
    .bind(now - 3_600_000)
    .execute(w.svc.pool())
    .await
    .unwrap();
}

/// The data cell of bulk event `i` on the activity page.
fn bulk_cell(i: i64) -> String {
    format!(">{{&#34;bulk&#34;:{i}}}</code>")
}

#[tokio::test]
async fn activity_says_when_it_drops_older_events() {
    let w = world(&["SECRET"]).await;
    bulk_events(&w, 1500).await;
    let body = page(&w, "/activity").await;
    assert!(body.contains("only the newest 1000 are listed"), "{body}");
    assert!(body.contains(&bulk_cell(1500)), "{body}");
    assert!(!body.contains(&bulk_cell(500)), "{body}");
}

#[tokio::test]
async fn activity_says_when_it_stops_before_the_newest_events() {
    let w = world(&["SECRET"]).await;
    bulk_events(&w, 20_500).await;
    let body = page(&w, "/activity").await;
    assert!(
        body.contains("more than 20000 events") && body.contains("not the newest ones"),
        "{body}"
    );
    assert!(!body.contains("only the newest"), "{body}");
    // Shown up to the last event read; the newest ones are not reached.
    assert!(body.contains(&bulk_cell(19_000)), "{body}");
    assert!(!body.contains(&bulk_cell(20_500)), "{body}");
}

/// The time every badge fixture is built at, and what it reads as in the
/// `title` of a last-activity cell.
const BADGE_START: i64 = 1_700_000_000_000;
const BADGE_START_UTC: &str = "2023-11-14T22:13:20Z";
const MINUTE: i64 = 60_000;
const HOUR: i64 = 3_600_000;
const DAY: i64 = 86_400_000;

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
        "NEEDY", "BOTH", "MOVING", "WAITING", "READY", "QUIET", "EMPTY", "PAUSED", "HUSH", "MIXED",
        "WAITREV", "TWOQ", "DONE",
    ];
    for key in keys {
        svc.create_project(&alice, "acme", key, key, "", None)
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
        // Every kind of attention item NEEDS_YOU_KINDS covers.
        ("NEEDY", "a rejected task", Some(TaskState::Review)),
        ("NEEDY", "a failed attempt", Some(TaskState::Ready)),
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
        ("HUSH", "excluded", None),
    ] {
        task(&svc, &alice, new(key, title, state)).await;
    }

    // The failed attempt: the newest attempt on an open task, never claimed
    // since. Only an actor that has claimed the task may record one, and a
    // live lease keeps the task off the list, so the claim is a minute long
    // and the clock moves past it before the attempt is recorded.
    svc.claim_task(&worker, "NEEDY-2", Some(1), None)
        .await
        .unwrap();
    clock.advance(2 * MINUTE);
    svc.record_attempt(
        &worker,
        &NewAttempt {
            task: "NEEDY-2".into(),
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
            idempotency_key: None,
        },
    )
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

    for key in ["TWOQ-1", "TWOQ-2"] {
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
        },
    );
    let base = listen(app).await;
    World {
        base,
        svc,
        token: String::new(),
    }
}

/// The status badge of the overview row for project `key`: the label, the
/// class, and the reason in its `title`.
fn badge_of(body: &str, key: &str) -> (String, String, String) {
    let row = overview_row(body, key);
    let cell = row
        .split("class=\"badge ")
        .nth(1)
        .and_then(|c| c.split("</span>").next())
        .unwrap_or_else(|| panic!("{key} has no badge: {row}"));
    let class = cell.split('"').next().unwrap().to_string();
    let reason = cell
        .split("title=\"")
        .nth(1)
        .and_then(|c| c.split('"').next())
        .unwrap_or_default()
        .to_string();
    let label = cell
        .split('>')
        .nth(1)
        .and_then(|c| c.split('<').next())
        .unwrap_or_default()
        .to_string();
    (label, class, reason)
}

/// The overview's `<tr>` for project `key`.
fn overview_row(body: &str, key: &str) -> String {
    body.split("<tr>")
        .find(|r| r.contains(&format!("/p/{key}")))
        .unwrap_or_else(|| panic!("{key} has no row in the overview: {body}"))
        .to_string()
}

#[tokio::test]
async fn overview_badges_name_the_rule_behind_them() {
    let w = badge_world(&["HUSH"]).await;
    let body = page(&w, "/").await;

    // The customer column is gone; the customer is in the link's title.
    assert!(!body.contains("<th>Customer</th>"), "{body}");
    assert!(
        overview_row(&body, "READY").contains("title=\"acme\""),
        "{body}"
    );
    assert_no_hidden("/", &body);

    let want = [
        // Every attention kind that waits on a person, in rule order.
        (
            "NEEDY",
            "Needs you",
            "needs-you",
            "1 in review, 1 failed attempt, 1 open question, 1 expired lease, 1 proposed",
        ),
        // A task in review outranks a task in progress.
        ("BOTH", "Needs you", "needs-you", "1 in review"),
        // Moving outranks Waiting.
        ("MIXED", "Moving", "moving", "1 in progress"),
        // Needs you outranks Waiting.
        ("WAITREV", "Needs you", "needs-you", "1 in review"),
        // A count above 1 reads in the plural.
        ("TWOQ", "Needs you", "needs-you", "2 open questions"),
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
        "BOTH", "EMPTY", "MIXED", "MOVING", "NEEDY", "QUIET", "READY", "TWOQ", "WAITING",
        "WAITREV", "DONE", "PAUSED",
    ]
    .into();
    let at: Vec<usize> = order
        .iter()
        .map(|k| {
            body.find(&format!("href=\"/p/{k}\""))
                .unwrap_or_else(|| panic!("{k} has no link: {body}"))
        })
        .collect();
    assert!(
        at.windows(2).all(|w| w[0] < w[1]),
        "row order {at:?}: {body}"
    );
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
    assert!(
        overview_row(&body, "READY").contains(">just now</td>"),
        "{body}"
    );
    assert!(
        overview_row(&body, "READY").contains(&format!("title=\"{BADGE_START_UTC}\"")),
        "{body}"
    );
    // A project whose events are gone says so, and has no timestamp.
    let empty = overview_row(&body, "EMPTY");
    assert!(empty.contains(">never</td>"), "{body}");
    assert!(!empty.contains("title=\"20"), "{body}");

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
        assert!(
            overview_row(&body, "READY").contains(&format!(">{want}</td>")),
            "{want}: {body}"
        );
    }
}

// ---- Workstream labels and the board filter (AB-162) ---------------------------

/// Alice's actor, from the fixture's token.
async fn alice_of(w: &World) -> autobahn_server::model::Actor {
    w.svc.authenticate(&w.token).await.unwrap()
}

/// Whether a board page shows a task with this title among its cards. The
/// title also appears in the recent-activity feed, so the check is scoped
/// to the board's cards.
fn board_has(body: &str, title: &str) -> bool {
    body.split("<div class=\"card\">")
        .skip(1)
        .any(|card| card.contains(&format!("<div>{title}</div>")))
}

#[tokio::test]
async fn board_cards_show_a_workstream_label_and_unassigned_tasks_show_none() {
    let w = world(&["SECRET"]).await;
    let alice = alice_of(&w).await;
    let no_ws = task(
        &w.svc,
        &alice,
        NewTask {
            project: "WEB".into(),
            title: "no-workstream-card".into(),
            ..Default::default()
        },
    )
    .await;
    let with_ws = task(
        &w.svc,
        &alice,
        NewTask {
            project: "WEB".into(),
            title: "with-workstream-card".into(),
            workstream: Some("login".into()),
            ..Default::default()
        },
    )
    .await;
    assert_ne!(no_ws, with_ws);
    let body = page(&w, "/p/WEB").await;
    // The label shows the workstream's name, links to the filtered board and
    // carries the class derived from the slug.
    // The fixture's "login" is the project's first workstream, so ws0.
    let cls = 0;
    let name = format!("Login {}", escaped(T_WORKSTREAM));
    assert!(
        body.contains(&format!(
            "tag ws{cls}\" href=\"/p/WEB?ws=login\">{name}</a>"
        )),
        "{body}"
    );
    // The unassigned task's card shows no workstream label.
    let cards: Vec<&str> = body.split("<div class=\"card\">").collect();
    let plain = cards
        .iter()
        .copied()
        .find(|c| c.contains("no-workstream-card"))
        .unwrap_or_else(|| panic!("{no_ws} card missing: {body}"));
    assert!(!plain.contains("?ws="), "{no_ws} card: {plain}");
}

#[tokio::test]
async fn board_filters_by_workstream_and_notes_an_unknown_slug() {
    let w = world(&["SECRET"]).await;
    let alice = alice_of(&w).await;
    task(
        &w.svc,
        &alice,
        NewTask {
            project: "WEB".into(),
            title: "ws-login-task".into(),
            workstream: Some("login".into()),
            ..Default::default()
        },
    )
    .await;
    task(
        &w.svc,
        &alice,
        NewTask {
            project: "WEB".into(),
            title: "ws-none-task".into(),
            ..Default::default()
        },
    )
    .await;
    // ?ws=<slug> shows only that workstream's tasks, with a heading that
    // names the workstream and links back to the unfiltered board.
    let body = page(&w, "/p/WEB?ws=login").await;
    assert!(board_has(&body, "ws-login-task"), "{body}");
    assert!(!board_has(&body, "ws-none-task"), "{body}");
    let name = format!("Login {}", escaped(T_WORKSTREAM));
    assert!(
        body.contains(&format!("<a href=\"/p/WEB\">Workstream: {name} ✕</a>")),
        "{body}"
    );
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
    let body = page(&w, "/p/WEB?ws=none").await;
    assert!(board_has(&body, "ws-slug-none-task"), "{body}");
    assert!(!board_has(&body, "ws-none-task"), "{body}");
    assert!(!board_has(&body, "ws-login-task"), "{body}");
    assert!(body.contains("Workstream: NoneWs ✕"), "{body}");
    // ?ws=- shows only the tasks with no workstream.
    let body = page(&w, "/p/WEB?ws=-").await;
    assert!(!board_has(&body, "ws-slug-none-task"), "{body}");
    assert!(board_has(&body, "ws-none-task"), "{body}");
    assert!(!board_has(&body, "ws-login-task"), "{body}");
    assert!(body.contains("Workstream: (none)"), "{body}");
    // An unknown slug is a 200 with an empty board and a note, not an error.
    let (status, body) = get_with(&w.base, "/p/WEB?ws=nope", None).await;
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains("no workstream &#34;nope&#34; in this project"),
        "{body}"
    );
    assert!(!board_has(&body, "ws-login-task"), "{body}");
    assert!(!board_has(&body, "ws-none-task"), "{body}");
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
    let body = page(&w, "/p/WEB").await;
    // Each workstream's legend entry is its coloured label, linking to the
    // filtered board, with the goal on hover. Colours go by creation order:
    // "login" (fixture) is ws0, "billing" ws1, although "billing" sorts
    // first by name.
    assert!(
        body.contains("tag ws1\" href=\"/p/WEB?ws=billing\" title=\"the invoices\">Billing</a>"),
        "{body}"
    );
    assert!(
        body.contains("tag ws0\" href=\"/p/WEB?ws=login\" title=\"a working login\">Login "),
        "{body}"
    );
    // The card agrees with the legend.
    let card = body
        .split("<div class=\"card\">")
        .find(|c| c.contains("invoice-task"))
        .unwrap_or_else(|| panic!("card missing: {body}"));
    assert!(
        card.contains("tag ws1\" href=\"/p/WEB?ws=billing\""),
        "{card}"
    );
    // Open 2 (the two ready tasks) and done 1, in that order.
    let row = body
        .split("<tr>")
        .find(|r| r.contains(">Billing</a> <span class=\"muted\">billing</span>"))
        .unwrap_or_else(|| panic!("legend row missing: {body}"));
    assert!(
        row.contains("<td class=\"n\">2</td><td class=\"n\">1</td>"),
        "{row}"
    );
}

#[tokio::test]
async fn workstream_colours_follow_creation_order_and_wrap_after_ten() {
    let w = world(&["SECRET"]).await;
    let alice = alice_of(&w).await;
    // The fixture's "login" is ws0. Eleven more, each a few ms later: ws1 to
    // ws9, then ws0 again. Slugs are in reverse alphabetical order, so a
    // colour by name or by hash order would not match.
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
    let body = page(&w, "/p/WEB").await;
    for i in 0..11 {
        let slug = format!("w{:02}", 20 - i);
        let want = (i + 1) % 10;
        assert!(
            body.contains(&format!("tag ws{want}\" href=\"/p/WEB?ws={slug}\"")),
            "{slug} should be ws{want}: {body}"
        );
    }
}

#[tokio::test]
async fn a_filtered_board_counts_its_own_tasks_and_warns_past_the_limit() {
    let w = world(&["SECRET"]).await;
    let alice = alice_of(&w).await;
    task(
        &w.svc,
        &alice,
        NewTask {
            project: "WEB".into(),
            title: "login-ready".into(),
            workstream: Some("login".into()),
            state: Some(TaskState::Ready),
            ..Default::default()
        },
    )
    .await;
    // The project has more ready tasks than the one in "login".
    for i in 0..3 {
        task(
            &w.svc,
            &alice,
            NewTask {
                project: "WEB".into(),
                title: format!("other-ready-{i}"),
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await;
    }
    let body = page(&w, "/p/WEB?ws=login").await;
    // The ready column counts the workstream's tasks (1), not the project's.
    assert!(
        body.contains("<h3>Ready (1)</h3>"),
        "ready count should be the workstream's: {body}"
    );
    assert!(!body.contains("are not shown"), "{body}");
    let body = page(&w, "/p/WEB?ws=-").await;
    assert!(!body.contains("are not shown"), "{body}");
    // Past the 100 the board lists, the filtered board says how many of the
    // workstream's open tasks it leaves out: 101 in "login", 100 shown.
    for i in 0..100 {
        task(
            &w.svc,
            &alice,
            NewTask {
                project: "WEB".into(),
                title: format!("login-more-{i}"),
                workstream: Some("login".into()),
                ..Default::default()
            },
        )
        .await;
    }
    let body = page(&w, "/p/WEB?ws=login").await;
    assert!(body.contains(">1 open tasks are not shown"), "{body}");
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
    // The fixture's workstream name is "Login <u>t-ws</u>"; on the board and
    // the task page the label shows the escaped name, never the raw HTML.
    for path in ["/p/WEB", "/p/WEB?ws=login", &format!("/t/{ref_}")] {
        let body = page(&w, path).await;
        assert!(
            body.contains(&format!("Login {}</a>", escaped(T_WORKSTREAM))),
            "{path}: {body}"
        );
        assert!(!body.contains("<u>t-ws"), "{path} shows raw HTML");
    }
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
