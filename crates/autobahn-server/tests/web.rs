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

struct World {
    base: String,
    svc: Service,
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
    svc.create_project(&alice, "acme", "WEB", "Website", "the site", None)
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
    let (worker, _) = svc.create_token("alice", Some("pi"), "").await.unwrap();

    let web1 = task(
        &svc,
        &alice,
        NewTask {
            project: "WEB".into(),
            title: "Fix the login form".into(),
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
            title: "Read the caching paper".into(),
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

    for (project, path, title, body) in [
        (
            "WEB",
            "runbooks/deploy",
            "Deploying the site",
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
    World { base, svc }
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

const PAGES: [&str; 6] = [
    "/",
    "/inbox",
    "/activity",
    "/p/WEB",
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
    for path in ["/p/QUIET", "/t/QUIET-1", "/d/QUIET/plans", "/p/SECRET"] {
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

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;
