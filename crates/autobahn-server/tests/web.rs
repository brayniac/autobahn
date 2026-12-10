//! The read-only web UI (AB-6) through the real router: each page renders
//! from the service layer, hidden projects stay hidden (including after a
//! rename), a disallowed Host is refused, raw HTML from a task body or a
//! handoff is escaped, and no page accepts a write.

use autobahn_server::api;
use autobahn_server::model::{
    AgentInfo, AttemptOutcome, NewAttempt, NewHandoff, NewReview, TaskState, Verdict,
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
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    World { base, svc, token }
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
    let body = page(&w, "/t/WEB-1").await;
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
    let cls = autobahn_server::web::workstream_color("login");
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
    // ?ws=none shows only the tasks with no workstream.
    let body = page(&w, "/p/WEB?ws=none").await;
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
    for state in [TaskState::Ready, TaskState::Done] {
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
    // filtered board, with the goal on hover.
    let billing = autobahn_server::web::workstream_color("billing");
    assert!(
        body.contains(&format!(
            "tag ws{billing}\" href=\"/p/WEB?ws=billing\" title=\"the invoices\">Billing</a>"
        )),
        "{body}"
    );
    let login = autobahn_server::web::workstream_color("login");
    assert!(
        body.contains(&format!(
            "tag ws{login}\" href=\"/p/WEB?ws=login\" title=\"a working login\">Login "
        )),
        "{body}"
    );
    // The legend shows open and done counts per workstream. The legend row,
    // not the card: its label is followed by the muted slug.
    let row = body
        .split("<tr>")
        .find(|r| r.contains(">Billing</a> <span class=\"muted\">billing</span>"))
        .unwrap_or_else(|| panic!("legend row missing: {body}"));
    assert!(
        row.contains("<td class=\"n\">1</td><td class=\"n\">1</td>"),
        "{row}"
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
    let cls = autobahn_server::web::workstream_color("login");
    let body = page(&w, &format!("/t/{with_ws}")).await;
    assert!(
        body.contains(&format!("tag ws{cls}\" href=\"/p/WEB?ws=login\">Login ")),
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
        ("/p/secret?ws=none", "/p/nope?ws=none"),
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
