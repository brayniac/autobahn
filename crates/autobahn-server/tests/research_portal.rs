//! Integration tests for the research portal in `autobahn-server` (AB-1230,
//! AB-1232, AB-577b, `docs/research-portal.md` P2a, P2b & AB-577b):
//! - `Service::task_states_by_refs` (batched <= 2 SQLite queries per 200-ref
//!   chunk, alias-aware for rename and merge, live triage derivation).
//! - Router tests: mounted vs unmounted, Host 403, method 405, CSP unchanged,
//!   `#autobahn-ui` and Askama `base.html` nav tab toggle, `--ui-exclude-project`
//!   full alias expansion + existence-probing parity + defense-in-depth
//!   post-filtering, and error mapping (`400`/`404`/`501`/`502`/`503`/`504`)
//!   on both HTML (`ErrorPage`) and `.json` endpoints.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use autobahn_server::api;
use autobahn_server::model::{ProjectStatus, TaskState};
use autobahn_server::service::{
    ActorSettings, LiveTaskTriage, MergeOptions, NewTask, Service, TaskPatch,
};
use autobahn_server::web::CSP;
use autobahn_server::web::research_client::{OverviewQuery, ResearchClient, ResearchError};
use axum::Router;
use axum::extract::RawQuery;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::{Value, json};

#[derive(Clone)]
struct MockState {
    mode: Arc<Mutex<MockMode>>,
    seen_queries: Arc<Mutex<Vec<(String, String)>>>,
}

#[derive(Clone)]
enum MockMode {
    Ok(Value),
    StatusJson(StatusCode, Value),
    StatusText(StatusCode, String),
    Redirect(String),
    InvalidJson,
    Slow(Duration),
}

async fn start_mock_researcher(mode: MockMode) -> (String, MockState) {
    let state = MockState {
        mode: Arc::new(Mutex::new(mode)),
        seen_queries: Arc::new(Mutex::new(Vec::new())),
    };
    let s1 = state.clone();
    let s2 = state.clone();
    let s3 = state.clone();
    let app = Router::new()
        .route(
            "/api/v1/overview",
            get(move |RawQuery(q): RawQuery| {
                let s = s1.clone();
                async move { mock_respond(&s, "/api/v1/overview", q).await }
            }),
        )
        .route(
            "/api/v1/day/{date}",
            get(
                move |axum::extract::Path(date): axum::extract::Path<String>,
                      RawQuery(q): RawQuery| {
                    let s = s2.clone();
                    async move { mock_respond(&s, &format!("/api/v1/day/{date}"), q).await }
                },
            ),
        )
        .route(
            "/api/v1/{*rest}",
            get(
                move |axum::extract::Path(rest): axum::extract::Path<String>,
                      RawQuery(q): RawQuery| {
                    let s = s3.clone();
                    async move { mock_respond(&s, &format!("/api/v1/{rest}"), q).await }
                },
            ),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, state)
}

async fn mock_respond(state: &MockState, path: &str, raw_q: Option<String>) -> Response {
    let q = raw_q.unwrap_or_default();
    state
        .seen_queries
        .lock()
        .unwrap()
        .push((path.to_string(), q));
    let mode = state.mode.lock().unwrap().clone();
    match mode {
        MockMode::Ok(v) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
            v.to_string(),
        )
            .into_response(),
        MockMode::StatusJson(st, v) => (
            st,
            [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
            v.to_string(),
        )
            .into_response(),
        MockMode::StatusText(st, text) => (
            st,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            text,
        )
            .into_response(),
        MockMode::Redirect(loc) => (StatusCode::FOUND, [(header::LOCATION, loc)]).into_response(),
        MockMode::InvalidJson => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
            "{not valid json",
        )
            .into_response(),
        MockMode::Slow(d) => {
            tokio::time::sleep(d).await;
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
                sample_overview_json().to_string(),
            )
                .into_response()
        }
    }
}

fn sample_overview_json() -> Value {
    json!({
        "api_version": 1,
        "generated_at": "2026-12-16T18:00:00Z",
        "model": "test/model-7b",
        "profiles": [
            { "name": "cache", "project": "CACHE", "title": "Cache" },
            { "name": "unmapped", "project": null, "title": "Unmapped" }
        ],
        "posting": {
            "enabled": true,
            "post_from": "2026-12-01",
            "rule": "A flag awaits a task from 2026-12-01."
        },
        "activity": {
            "recent_minutes": 10,
            "recent_judged": 15,
            "rate_per_min": 1.5,
            "latest_judged_at": "2026-12-16T17:58:00Z",
            "remaining_pairs_in_window": 30,
            "eta_seconds": 1200
        },
        "totals": {
            "days_7": { "papers": 40, "strong": 1, "weak": 2, "tasks": 2 },
            "days_30": { "papers": 120, "strong": 3, "weak": 5, "tasks": 6 },
            "all_time": { "papers_stored": 500, "strong": 4, "weak": 6, "tasks": 7 }
        },
        "window": { "from": "2026-12-10", "until": "2026-12-16", "weeks": 1 },
        "days": [
            {
                "day": "2026-12-16",
                "papers": 12,
                "judged_pairs": 24,
                "expected_pairs": 24,
                "strong": 1,
                "weak": 1,
                "harvest_state": "final",
                "harvest_final_days": 4,
                "harvest_required_days": 4
            }
        ],
        "flags": {
            "total_matching": 1,
            "page": 1,
            "page_size": 200,
            "total_pages": 1,
            "sort": "submitted",
            "order": "desc",
            "items": [
                {
                    "day": "2026-12-16",
                    "paper_id": "2612.00001",
                    "title": "Learned Slab Admission",
                    "profile": "cache",
                    "project": "CACHE",
                    "verdict": "strong",
                    "matches": ["Eviction"],
                    "summary": "Cuts flash writes on skewed keys.",
                    "judged_at": "2026-12-16T04:00:00Z",
                    "task_ref": "CACHE-1",
                    "task_status": "posted",
                    "feedback": null
                }
            ]
        }
    })
}

fn sample_day_json() -> Value {
    json!({
        "api_version": 1,
        "day": "2026-12-16",
        "model": "test/model-7b",
        "profiles_count": 2,
        "activity": {
            "recent_minutes": 10,
            "recent_judged": 15,
            "rate_per_min": 1.5,
            "latest_judged_at": "2026-12-16T17:58:00Z",
            "remaining_pairs_in_window": 0,
            "eta_seconds": null
        },
        "day_summary": {
            "papers": 12,
            "judged_pairs": 24,
            "expected_pairs": 24,
            "strong": 1,
            "weak": 0,
            "harvest_state": "final",
            "harvest_final_days": 4,
            "harvest_required_days": 4
        },
        "groups": [
            {
                "profile": "cache",
                "project": "CACHE",
                "flags": [
                    {
                        "day": "2026-12-16",
                        "paper_id": "2612.00001",
                        "title": "Learned Slab Admission",
                        "profile": "cache",
                        "project": "CACHE",
                        "verdict": "strong",
                        "matches": ["Eviction"],
                        "summary": "Cuts flash writes on skewed keys.",
                        "judged_at": "2026-12-16T04:00:00Z",
                        "task_ref": "CACHE-1",
                        "task_status": "posted",
                        "feedback": {
                            "answer": "relevant",
                            "source": "alice",
                            "reason": "Worth prototyping.",
                            "answered_at": "2026-12-16T09:00:00Z"
                        }
                    }
                ]
            }
        ]
    })
}

async fn start_server(
    svc: &Service,
    ui_exclude: Vec<String>,
    researcher_url: Option<String>,
) -> String {
    let app = api::router(
        svc.clone(),
        api::Config {
            allowed_hosts: vec!["autobahn.internal".into()],
            metrics_exclude_projects: vec![],
            ui_exclude_projects: ui_exclude,
            researcher_url,
            researcher_token: None,
            web_auth: None,
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

async fn seed_basic_service() -> (Service, String) {
    let svc = Service::open("sqlite::memory:").await.unwrap();
    let alice = svc.create_user("alice", "Alice", true).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.create_project(&alice, "acme", "CACHE", "Cache", "", None)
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
    let (_, token) = svc.create_token("alice", Some("lead"), "").await.unwrap();
    svc.create_task(
        &finder,
        NewTask {
            project: "CACHE".into(),
            title: "Paper: Learned Slab Admission".into(),
            labels: vec!["research-flag".into()],
            ..Default::default()
        },
    )
    .await
    .unwrap();
    (svc, token)
}

#[tokio::test]
async fn task_states_by_refs_resolves_aliases_triage_cases_and_chunks() {
    let svc = Service::open("sqlite::memory:").await.unwrap();
    let lead = svc.create_user("alice", "Alice", true).await.unwrap();
    let bob = svc.create_user("bob", "Bob", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.create_customer(None, "other", "Other").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.add_member("other", "bob").await.unwrap();

    svc.create_project(&lead, "acme", "OLD", "Cache", "", None)
        .await
        .unwrap();
    svc.create_project(&lead, "acme", "SRC", "Source", "", None)
        .await
        .unwrap();
    svc.create_project(&lead, "acme", "PAUSED", "Paused", "", None)
        .await
        .unwrap();
    svc.update_project(
        &lead,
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
    svc.create_project(&bob, "other", "PRIV", "Private", "", None)
        .await
        .unwrap();

    let (held, _) = svc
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

    // 1. Open proposed task in OLD (will be renamed to NEW -> OLD-1 resolves to NEW-1)
    let t_proposed = svc
        .create_task(
            &held,
            NewTask {
                project: "OLD".into(),
                title: "Proposed flag".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(t_proposed.reference, "OLD-1");

    // 2. Accepted, then later canceled -> must stay Accepted with state Canceled!
    let t_acc_cancel = svc
        .create_task(
            &held,
            NewTask {
                project: "OLD".into(),
                title: "Accepted then canceled".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    svc.accept_task(
        &lead,
        &t_acc_cancel.reference,
        &autobahn_server::model::ts::fmt(t_acc_cancel.updated_at),
        None,
        None,
    )
    .await
    .unwrap();
    svc.update_task(
        &lead,
        &t_acc_cancel.reference,
        TaskPatch {
            state: Some(TaskState::Canceled),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    // 3. Proposed then declined (`task_updated` with `declined: true`)
    let t_declined = svc
        .create_task(
            &held,
            NewTask {
                project: "OLD".into(),
                title: "Declined flag".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    svc.update_task(
        &lead,
        &t_declined.reference,
        TaskPatch {
            state: Some(TaskState::Canceled),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    // 4. Legacy non-proposed done task with BOTH relevant and not-relevant -> Closed!
    let _t_both = svc
        .create_task(
            &lead,
            NewTask {
                project: "OLD".into(),
                title: "Legacy both labels".into(),
                labels: vec!["relevant".into(), "not-relevant".into()],
                state: Some(TaskState::Done),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // 5. Legacy non-proposed done task with only not-relevant -> Declined
    let _t_legacy_no = svc
        .create_task(
            &lead,
            NewTask {
                project: "OLD".into(),
                title: "Legacy not relevant".into(),
                labels: vec!["not-relevant".into()],
                state: Some(TaskState::Done),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // 6. Legacy non-proposed open task with no labels -> Open
    let _t_open = svc
        .create_task(
            &lead,
            NewTask {
                project: "OLD".into(),
                title: "Legacy open".into(),
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // 7. Legacy non-proposed done task with only relevant -> Accepted
    let _t_legacy_yes = svc
        .create_task(
            &lead,
            NewTask {
                project: "OLD".into(),
                title: "Legacy relevant".into(),
                labels: vec!["relevant".into()],
                state: Some(TaskState::Done),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // 8. Declined then accepted -> Accepted
    let t_reaccepted = svc
        .create_task(
            &held,
            NewTask {
                project: "OLD".into(),
                title: "Declined then accepted".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let declined_task = svc
        .update_task(
            &lead,
            &t_reaccepted.reference,
            TaskPatch {
                state: Some(TaskState::Canceled),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    svc.accept_task(
        &lead,
        &t_reaccepted.reference,
        &autobahn_server::model::ts::fmt(declined_task.updated_at),
        None,
        None,
    )
    .await
    .unwrap();

    // 9. Accepted then edited by held actor (re-proposed) -> Proposed
    let t_reproposed = svc
        .create_task(
            &held,
            NewTask {
                project: "OLD".into(),
                title: "Re-proposed".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    svc.accept_task(
        &lead,
        &t_reproposed.reference,
        &autobahn_server::model::ts::fmt(t_reproposed.updated_at),
        None,
        None,
    )
    .await
    .unwrap();
    svc.update_task(
        &held,
        &t_reproposed.reference,
        TaskPatch {
            title: Some("Re-proposed edited".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    // 10. Task in SRC, then rename OLD -> NEW, then merge SRC -> NEW
    let t_merged = svc
        .create_task(
            &lead,
            NewTask {
                project: "SRC".into(),
                title: "Merged task".into(),
                state: Some(TaskState::Done),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(t_merged.reference, "SRC-1");

    // 11. Task in paused project and task in private customer
    let t_paused = svc
        .create_task(
            &lead,
            NewTask {
                project: "PAUSED".into(),
                title: "Paused task".into(),
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let t_priv = svc
        .create_task(
            &bob,
            NewTask {
                project: "PRIV".into(),
                title: "Private task".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    svc.rename_project("OLD", "NEW", false).await.unwrap();
    svc.merge_project("SRC", "NEW", &MergeOptions::default())
        .await
        .unwrap();

    let query_refs = vec![
        "OLD-1".to_string(),
        "NEW-1".to_string(),
        "OLD-2".to_string(),
        "OLD-3".to_string(),
        "OLD-4".to_string(),
        "OLD-5".to_string(),
        "OLD-6".to_string(),
        "OLD-7".to_string(),
        "OLD-8".to_string(),
        "OLD-9".to_string(),
        "SRC-1".to_string(),
        // Merged key with a destination number that was NOT in SRC must NOT resolve!
        "SRC-2".to_string(),
        t_paused.reference.clone(),
        t_priv.reference.clone(),
        "MISSING-99".to_string(),
        "malformed".to_string(),
        "-1".to_string(),
        "KEY-abc".to_string(),
    ];

    let map = svc.task_states_by_refs(&lead, &query_refs).await.unwrap();

    assert_eq!(map["OLD-1"].canonical_ref, "NEW-1");
    assert_eq!(map["OLD-1"].project, "NEW");
    assert_eq!(map["OLD-1"].triage, LiveTaskTriage::Proposed);
    assert_eq!(map["NEW-1"].canonical_ref, "NEW-1");

    assert_eq!(map["OLD-2"].triage, LiveTaskTriage::Accepted);
    assert_eq!(map["OLD-2"].state, TaskState::Canceled);

    assert_eq!(map["OLD-3"].triage, LiveTaskTriage::Declined);
    assert_eq!(map["OLD-3"].state, TaskState::Canceled);

    assert_eq!(map["OLD-4"].triage, LiveTaskTriage::Closed);
    assert_eq!(map["OLD-4"].state, TaskState::Done);

    assert_eq!(map["OLD-5"].triage, LiveTaskTriage::Declined);
    assert_eq!(map["OLD-6"].triage, LiveTaskTriage::Open);
    assert_eq!(map["OLD-7"].triage, LiveTaskTriage::Accepted);
    assert_eq!(map["OLD-8"].triage, LiveTaskTriage::Accepted);
    assert_eq!(map["OLD-9"].triage, LiveTaskTriage::Proposed);

    // Merged ref resolves to canonical NEW-10
    assert_eq!(map["SRC-1"].canonical_ref, "NEW-10");
    assert_eq!(map["SRC-1"].project, "NEW");
    assert_eq!(map["SRC-1"].triage, LiveTaskTriage::Closed);
    assert!(!map.contains_key("SRC-2"));

    assert_eq!(map["PAUSED-1"].project_status, "paused");
    assert!(!map.contains_key("MISSING-99"));
    assert!(!map.contains_key("malformed"));

    // Non-admin bob sees PRIV-1 but NOT NEW-1
    let bob_map = svc
        .task_states_by_refs(&bob, &["NEW-1".into(), "PRIV-1".into()])
        .await
        .unwrap();
    assert!(!bob_map.contains_key("NEW-1"));
    assert_eq!(bob_map["PRIV-1"].canonical_ref, "PRIV-1");

    // Chunking > 200 refs works cleanly across batches
    let mut many: Vec<String> = (1..=220).map(|i| format!("MISSING-{i}")).collect();
    many.push("OLD-1".into());
    many.push("SRC-1".into());
    let chunked = svc.task_states_by_refs(&lead, &many).await.unwrap();
    assert_eq!(chunked.len(), 2);
    assert_eq!(chunked["OLD-1"].canonical_ref, "NEW-1");
    assert_eq!(chunked["SRC-1"].canonical_ref, "NEW-10");
}

#[tokio::test]
async fn unmounted_when_researcher_url_unset_and_mounted_when_set() {
    let (svc, token) = seed_basic_service().await;
    let client = reqwest::Client::new();

    // 1. Unmounted (researcher_url = None)
    let unmounted = start_server(&svc, vec![], None).await;
    for path in [
        "/research",
        "/research.json",
        "/research/day/2026-12-16",
        "/research/day.json/2026-12-16",
        "/research/papers",
        "/research/papers.json",
        "/research/papers/2612.00001",
        "/research/papers.json/2612.00001",
        "/research/papers/cs/0701001",
        "/research/papers.json/cs/0701001",
        "/research/digest",
        "/research/digest.json",
        "/research/feedback",
        "/research/feedback.json",
    ] {
        let r = client
            .get(format!("{unmounted}{path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "unauth {path}");
        let r = client
            .get(format!("{unmounted}{path}"))
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND, "auth {path}");
    }
    // Existing pages hide #autobahn-ui and Research nav link
    let home = client
        .get(format!("{unmounted}/"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!home.contains("autobahn-ui"), "{home}");
    let task_html = client
        .get(format!("{unmounted}/t/CACHE-1"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!task_html.contains("href=\"/research\""), "{task_html}");
    let err_html = client
        .get(format!("{unmounted}/p/NOPE"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!err_html.contains("href=\"/research\""), "{err_html}");

    // 2. Mounted (researcher_url = Some)
    let (mock_url, _) = start_mock_researcher(MockMode::Ok(sample_overview_json())).await;
    let mounted = start_server(&svc, vec![], Some(mock_url)).await;

    let home = client
        .get(format!("{mounted}/"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        home.contains(
            "<script type=\"application/json\" id=\"autobahn-ui\">{\"research\":true}</script>"
        ),
        "{home}"
    );
    // Existing .json endpoints do NOT gain research_enabled
    let ov_json: Value = client
        .get(format!("{mounted}/overview.json"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(ov_json.get("research_enabled").is_none());

    // Askama TaskPage and ErrorPage include Research tab
    let task_html = client
        .get(format!("{mounted}/t/CACHE-1"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        task_html.contains("<a href=\"/research\">Research</a>"),
        "{task_html}"
    );
    let err_html = client
        .get(format!("{mounted}/p/NOPE"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        err_html.contains("<a href=\"/research\">Research</a>"),
        "{err_html}"
    );

    // /research HTML & /research.json return 200 with exact CSP, Host check, and 405 on POST
    let r = client
        .get(format!("{mounted}/research"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(
        r.headers().get(header::CONTENT_SECURITY_POLICY).unwrap(),
        CSP
    );
    assert_eq!(
        r.headers().get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
        "nosniff"
    );
    assert_eq!(
        r.headers().get(header::REFERRER_POLICY).unwrap(),
        "no-referrer"
    );
    let body = r.text().await.unwrap();
    assert!(body.contains("id=\"autobahn-data\""), "{body}");
    assert!(body.contains("id=\"autobahn-ui\""), "{body}");

    let r = client
        .get(format!("{mounted}/research.json"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(
        r.headers().get(header::CONTENT_SECURITY_POLICY).unwrap(),
        CSP
    );
    let data: Value = r.json().await.unwrap();
    assert_eq!(data["flags"]["items"][0]["live_task"]["status"], "proposed");
    assert_eq!(data["flags"]["items"][0]["live_task"]["href"], "/t/CACHE-1");
    assert_eq!(
        data["flags"]["items"][0]["live_task"]["inbox_href"],
        "/p/CACHE?proposed=true"
    );
    assert_eq!(
        data["flags"]["items"][0]["paper_href"],
        "/research/papers/2612.00001"
    );
    assert_eq!(
        data["flags"]["items"][0]["arxiv_url"],
        "https://arxiv.org/abs/2612.00001"
    );

    // Host 403 and POST 405
    for path in [
        "/research",
        "/research.json",
        "/research/day/2026-12-16",
        "/research/day.json/2026-12-16",
        "/research/papers",
        "/research/papers.json",
        "/research/papers/2612.00001",
        "/research/papers.json/2612.00001",
        "/research/papers/cs/0701001",
        "/research/papers.json/cs/0701001",
        "/research/digest",
        "/research/digest.json",
        "/research/feedback",
        "/research/feedback.json",
    ] {
        let r = client
            .get(format!("{mounted}{path}"))
            .header(header::HOST, "evil.example")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "host 403 {path}");

        let r = client
            .post(format!("{mounted}{path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            r.status(),
            StatusCode::METHOD_NOT_ALLOWED,
            "POST 405 {path}"
        );
    }
}

#[tokio::test]
async fn exclude_projects_expands_rename_and_merge_aliases_probing_parity_and_post_filtering() {
    let svc = Service::open("sqlite::memory:").await.unwrap();
    let alice = svc.create_user("alice", "Alice", true).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();

    svc.create_project(&alice, "acme", "CACHE", "Cache", "", None)
        .await
        .unwrap();
    svc.create_project(&alice, "acme", "OLDSEC", "Old Secret", "", None)
        .await
        .unwrap();
    svc.create_project(&alice, "acme", "MERGEOLD", "Merge Old", "", None)
        .await
        .unwrap();
    // Create a task in MERGEOLD before rename + merge so task_ref_aliases maps MERGEOLD-1 -> SECRET-1
    let moved = svc
        .create_task(
            &alice,
            NewTask {
                project: "MERGEOLD".into(),
                title: "Secret moved task".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(moved.reference, "MERGEOLD-1");

    svc.rename_project("OLDSEC", "SECRET", false).await.unwrap();
    svc.rename_project("MERGEOLD", "MERGESRC", false)
        .await
        .unwrap();
    svc.merge_project("MERGESRC", "SECRET", &MergeOptions::default())
        .await
        .unwrap();

    // Mock upstream deliberately ignores exclude_projects to test defense-in-depth post-filtering
    let leaky_overview = json!({
        "api_version": 1,
        "generated_at": "2026-12-16T18:00:00Z",
        "model": "test/model",
        "profiles": [
            { "name": "cache", "project": "CACHE", "title": "Cache" },
            { "name": "sec", "project": "OLDSEC", "title": "Old Secret" }
        ],
        "posting": { "enabled": false, "post_from": null, "rule": "" },
        "activity": {
            "recent_minutes": 10, "recent_judged": 0, "rate_per_min": 0.0,
            "latest_judged_at": null, "remaining_pairs_in_window": 0, "eta_seconds": null
        },
        "totals": {
            "days_7": { "papers": 1, "strong": 1, "weak": 0, "tasks": 0 },
            "days_30": { "papers": 1, "strong": 1, "weak": 0, "tasks": 0 },
            "all_time": { "papers_stored": 1, "strong": 1, "weak": 0, "tasks": 0 }
        },
        "window": { "from": "2026-12-16", "until": "2026-12-16", "weeks": 1 },
        "days": [],
        "flags": {
            "total_matching": 4,
            "page": 1,
            "page_size": 200,
            "total_pages": 1,
            "sort": "submitted",
            "order": "desc",
            "items": [
                {
                    "day": "2026-12-16",
                    "paper_id": "2612.00001",
                    "title": "Visible Paper",
                    "profile": "cache",
                    "project": "CACHE",
                    "verdict": "strong",
                    "matches": [],
                    "summary": "",
                    "judged_at": "2026-12-16T01:00:00Z",
                    "task_ref": null,
                    "task_status": "none",
                    "feedback": null
                },
                {
                    "day": "2026-12-16",
                    "paper_id": "2612.00002",
                    "title": "Leaked by upstream alias project",
                    "profile": "sec",
                    "project": "OLDSEC",
                    "verdict": "strong",
                    "matches": [],
                    "summary": "",
                    "judged_at": "2026-12-16T01:00:00Z",
                    "task_ref": null,
                    "task_status": "none",
                    "feedback": null
                },
                {
                    "day": "2026-12-16",
                    "paper_id": "2612.00003",
                    "title": "Leaked by merged task_ref resolving to SECRET",
                    "profile": "cache",
                    "project": "CACHE",
                    "verdict": "weak",
                    "matches": [],
                    "summary": "",
                    "judged_at": "2026-12-16T01:00:00Z",
                    "task_ref": "MERGEOLD-1",
                    "task_status": "posted",
                    "feedback": null
                },
                {
                    "day": "2026-12-16",
                    "paper_id": "2612.00004",
                    "title": "Leaked by missing task_ref with hidden project prefix",
                    "profile": "unmapped",
                    "project": null,
                    "verdict": "weak",
                    "matches": [],
                    "summary": "",
                    "judged_at": "2026-12-16T01:00:00Z",
                    "task_ref": "SECRET-999",
                    "task_status": "posted",
                    "feedback": null
                }
            ]
        }
    });

    let (mock_url, state) = start_mock_researcher(MockMode::Ok(leaky_overview)).await;
    let base = start_server(&svc, vec!["SECRET".into()], Some(mock_url)).await;
    let client = reqwest::Client::new();

    let data: Value = client
        .get(format!("{base}/research.json"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // Verify /research.json called /api/v1/overview and /api/v1/runs in parallel,
    // and exclude_projects sent to /api/v1/overview contains SECRET + ALL rename & merge aliases.
    let seen = state.seen_queries.lock().unwrap().clone();
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert!(seen.iter().any(|(p, _)| p == "/api/v1/runs"), "{seen:?}");
    let q = &seen
        .iter()
        .find(|(p, _)| p == "/api/v1/overview")
        .expect("missing /api/v1/overview call")
        .1;
    let exclude_val = q
        .split('&')
        .find_map(|p| p.strip_prefix("exclude_projects="))
        .expect("exclude_projects param missing");
    let excluded: Vec<String> = exclude_val
        .replace("%2C", ",")
        .split(',')
        .map(str::to_string)
        .collect();
    for expected in [
        "MERGEOLD",
        "MERGESRC",
        "MERGESRC_MERGED",
        "OLDSEC",
        "SECRET",
    ] {
        assert!(
            excluded.iter().any(|k| k == expected),
            "missing {expected} from exclude_projects={excluded:?}"
        );
    }

    // Defense-in-depth dropped all three leaked rows (and adjusted total_matching) and the hidden profile
    assert_eq!(data["profiles"].as_array().unwrap().len(), 1);
    assert_eq!(data["profiles"][0]["project"], "CACHE");
    let items = data["flags"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["paper_id"], "2612.00001");
    assert_eq!(data["flags"]["total_matching"], 1);

    // Existence-probing parity: ?project=<hidden or alias> matches upstream's unknown project 400!
    *state.mode.lock().unwrap() = MockMode::StatusJson(
        StatusCode::BAD_REQUEST,
        json!({
            "api_version": 1,
            "error": {
                "code": "bad_request",
                "message": "project \"NOPE\" is not the autobahn key or the name of any profile"
            }
        }),
    );
    let nope_resp = client
        .get(format!("{base}/research.json?project=NOPE"))
        .send()
        .await
        .unwrap();
    assert_eq!(nope_resp.status(), StatusCode::BAD_REQUEST);
    let nope_json: Value = nope_resp.json().await.unwrap();
    assert_eq!(
        nope_json["error"],
        "project \"NOPE\" is not the autobahn key or the name of any profile"
    );

    let before_calls = state.seen_queries.lock().unwrap().len();
    for hidden_key in ["SECRET", "secret", "OLDSEC", "MERGESRC", "MERGEOLD"] {
        let r = client
            .get(format!("{base}/research.json?project={hidden_key}"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST, "key {hidden_key}");
        let j: Value = r.json().await.unwrap();
        assert_eq!(
            j["error"],
            format!("project {hidden_key:?} is not the autobahn key or the name of any profile")
        );
    }
    // Hidden keys were rejected locally without hitting upstream
    assert_eq!(state.seen_queries.lock().unwrap().len(), before_calls);

    // Defense-in-depth on /research/day.json/{date} too
    *state.mode.lock().unwrap() = MockMode::Ok(json!({
        "api_version": 1,
        "day": "2026-12-16",
        "model": "test/model",
        "profiles_count": 2,
        "activity": {
            "recent_minutes": 10, "recent_judged": 0, "rate_per_min": 0.0,
            "latest_judged_at": null, "remaining_pairs_in_window": 0, "eta_seconds": null
        },
        "day_summary": {
            "papers": 2, "judged_pairs": 4, "expected_pairs": 4,
            "strong": 1, "weak": 1, "harvest_state": "final",
            "harvest_final_days": 4, "harvest_required_days": 4
        },
        "groups": [
            {
                "profile": "sec",
                "project": "OLDSEC",
                "flags": [{
                    "day": "2026-12-16", "paper_id": "2612.00002", "title": "Hidden",
                    "profile": "sec", "project": "OLDSEC", "verdict": "strong",
                    "matches": [], "summary": "", "judged_at": "2026-12-16T01:00:00Z",
                    "task_ref": null, "task_status": "none", "feedback": null
                }]
            },
            {
                "profile": "cache",
                "project": "CACHE",
                "flags": [
                    {
                        "day": "2026-12-16", "paper_id": "2612.00003", "title": "Hidden via task_ref",
                        "profile": "cache", "project": "CACHE", "verdict": "weak",
                        "matches": [], "summary": "", "judged_at": "2026-12-16T01:00:00Z",
                        "task_ref": "MERGEOLD-1", "task_status": "posted", "feedback": null
                    },
                    {
                        "day": "2026-12-16", "paper_id": "2612.00001", "title": "Visible",
                        "profile": "cache", "project": "CACHE", "verdict": "strong",
                        "matches": [], "summary": "", "judged_at": "2026-12-16T01:00:00Z",
                        "task_ref": null, "task_status": "none", "feedback": null
                    }
                ]
            }
        ]
    }));
    let day_data: Value = client
        .get(format!("{base}/research/day.json/2026-12-16"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let groups = day_data["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0]["profile"], "cache");
    assert_eq!(groups[0]["flags"].as_array().unwrap().len(), 1);
    assert_eq!(groups[0]["flags"][0]["paper_id"], "2612.00001");
}

#[tokio::test]
async fn error_mapping_splits_html_and_json_across_all_status_codes() {
    let (svc, _) = seed_basic_service().await;
    let client = reqwest::Client::new();

    // 1. Upstream down -> 503 on HTML & .json
    let dead_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_url = format!("http://{}", dead_listener.local_addr().unwrap());
    drop(dead_listener);
    let down_base = start_server(&svc, vec![], Some(dead_url)).await;
    for (html_p, json_p) in [
        ("/research", "/research.json"),
        ("/research/day/2026-12-16", "/research/day.json/2026-12-16"),
    ] {
        let h = client
            .get(format!("{down_base}{html_p}"))
            .send()
            .await
            .unwrap();
        assert_eq!(h.status(), StatusCode::SERVICE_UNAVAILABLE, "{html_p}");
        let html = h.text().await.unwrap();
        assert!(
            html.contains("<a href=\"/research\">Research</a>"),
            "{html}"
        );

        let j = client
            .get(format!("{down_base}{json_p}"))
            .send()
            .await
            .unwrap();
        assert_eq!(j.status(), StatusCode::SERVICE_UNAVAILABLE, "{json_p}");
        assert_eq!(
            j.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/json"
        );
        let val: Value = j.json().await.unwrap();
        assert!(val["error"].as_str().is_some());
    }

    // 2. Mock upstream for 503/504/502/501/400 on HTML and .json
    let (mock_url, state) = start_mock_researcher(MockMode::Ok(sample_day_json())).await;
    let base = start_server(&svc, vec![], Some(mock_url.clone())).await;

    // Local 400 validation errors (HTML gets ErrorPage, .json gets JSON {"error"})
    for (html_p, json_p) in [
        ("/research?weeks=0", "/research.json?weeks=0"),
        ("/research?unknown=1", "/research.json?unknown=1"),
        (
            "/research?exclude_projects=CACHE",
            "/research.json?exclude_projects=CACHE",
        ),
        ("/research/day/2026-13-01", "/research/day.json/2026-13-01"),
        (
            "/research/day/2026-12-16?extra=1",
            "/research/day.json/2026-12-16?extra=1",
        ),
    ] {
        let h = client.get(format!("{base}{html_p}")).send().await.unwrap();
        assert_eq!(h.status(), StatusCode::BAD_REQUEST, "{html_p}");
        assert!(
            h.text()
                .await
                .unwrap()
                .contains("<a href=\"/research\">Research</a>")
        );

        let j = client.get(format!("{base}{json_p}")).send().await.unwrap();
        assert_eq!(j.status(), StatusCode::BAD_REQUEST, "{json_p}");
        assert_eq!(
            j.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/json"
        );
        let v: Value = j.json().await.unwrap();
        assert!(v["error"].as_str().is_some());
    }

    // Upstream 503 (no_model) -> 503 forwarding message
    *state.mode.lock().unwrap() = MockMode::StatusJson(
        StatusCode::SERVICE_UNAVAILABLE,
        json!({
            "api_version": 1,
            "error": { "code": "no_model", "message": "no judge model configured" }
        }),
    );
    let r = client
        .get(format!("{base}/research.json"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        r.json::<Value>().await.unwrap()["error"],
        "no judge model configured"
    );
    let h = client.get(format!("{base}/research")).send().await.unwrap();
    assert_eq!(h.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        h.text()
            .await
            .unwrap()
            .contains("no judge model configured")
    );

    // Upstream 504 -> 504
    *state.mode.lock().unwrap() = MockMode::StatusJson(
        StatusCode::GATEWAY_TIMEOUT,
        json!({ "api_version": 1, "error": { "code": "timeout", "message": "query timed out" } }),
    );
    assert_eq!(
        client
            .get(format!("{base}/research"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::GATEWAY_TIMEOUT
    );
    assert_eq!(
        client
            .get(format!("{base}/research.json"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::GATEWAY_TIMEOUT
    );

    // Upstream 404 unknown_route -> 501, and pre-P1 plain-text 404 -> 501
    for mode in [
        MockMode::StatusJson(
            StatusCode::NOT_FOUND,
            json!({ "api_version": 1, "error": { "code": "unknown_route", "message": "unknown" } }),
        ),
        MockMode::StatusText(StatusCode::NOT_FOUND, "not found\n".into()),
    ] {
        *state.mode.lock().unwrap() = mode;
        assert_eq!(
            client
                .get(format!("{base}/research"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_IMPLEMENTED
        );
        let j = client
            .get(format!("{base}/research.json"))
            .send()
            .await
            .unwrap();
        assert_eq!(j.status(), StatusCode::NOT_IMPLEMENTED);
        assert!(
            j.json::<Value>().await.unwrap()["error"]
                .as_str()
                .unwrap()
                .contains("newer researcher serve")
        );
    }

    // Upstream 500, 302 redirect (never followed), invalid JSON -> 502 on HTML & .json
    for mode in [
        MockMode::StatusJson(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "api_version": 1, "error": { "code": "internal", "message": "boom" } }),
        ),
        MockMode::Redirect("http://169.254.169.254/latest/meta-data".into()),
        MockMode::InvalidJson,
    ] {
        *state.mode.lock().unwrap() = mode;
        assert_eq!(
            client
                .get(format!("{base}/research"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_GATEWAY
        );
        let j = client
            .get(format!("{base}/research.json"))
            .send()
            .await
            .unwrap();
        assert_eq!(j.status(), StatusCode::BAD_GATEWAY);
        let v: Value = j.json().await.unwrap();
        assert!(!v["error"].as_str().unwrap().contains("boom"));
    }

    // Direct ResearchClient checks: 404 not_found -> NotFound (distinct from unknown_route -> NotImplemented),
    // client-side timeout -> GatewayTimeout, and streaming body cap -> BadGateway.
    let rc = ResearchClient::new(&mock_url)
        .unwrap()
        .with_timeouts(Duration::from_millis(120), Duration::from_millis(120))
        .with_max_body_bytes(4096);

    *state.mode.lock().unwrap() = MockMode::StatusJson(
        StatusCode::NOT_FOUND,
        json!({ "api_version": 1, "error": { "code": "not_found", "message": "paper not found" } }),
    );
    let err = rc
        .get_raw_v1_for_test::<Value>("papers/2612.99999")
        .await
        .unwrap_err();
    assert_eq!(err, ResearchError::NotFound("paper not found".into()));

    *state.mode.lock().unwrap() = MockMode::Slow(Duration::from_millis(400));
    let err = rc.overview(&OverviewQuery::default()).await.unwrap_err();
    assert_eq!(err.status(), StatusCode::GATEWAY_TIMEOUT);

    // Oversized Content-Length body (valid OverviewWire JSON) -> 502 Bad Gateway
    *state.mode.lock().unwrap() = MockMode::Ok(json!({
        "api_version": 1,
        "pad": "x".repeat(8192)
    }));
    let err = rc.overview(&OverviewQuery::default()).await.unwrap_err();
    assert_eq!(err.status(), StatusCode::BAD_GATEWAY);
    assert!(err.message().contains("oversized"), "{err}");

    // Oversized chunked stream (valid OverviewWire JSON, no Content-Length) -> 502 Bad Gateway
    let chunked_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let chunked_url = format!("http://{}", chunked_listener.local_addr().unwrap());
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        if let Ok((mut sock, _)) = chunked_listener.accept().await {
            let mut req_buf = [0u8; 1024];
            let _ = sock.read(&mut req_buf).await;
            let _ = sock
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n",
                )
                .await;
            let payload = format!(r#"{{"api_version":1,"pad":"{}"}}"#, "x".repeat(8192));
            for part in payload.as_bytes().chunks(1024) {
                let hdr = format!("{:x}\r\n", part.len());
                let _ = sock.write_all(hdr.as_bytes()).await;
                let _ = sock.write_all(part).await;
                let _ = sock.write_all(b"\r\n").await;
            }
            let _ = sock.write_all(b"0\r\n\r\n").await;
        }
    });
    let rc_chunked = ResearchClient::new(&chunked_url)
        .unwrap()
        .with_max_body_bytes(4096);
    let err = rc_chunked
        .overview(&OverviewQuery::default())
        .await
        .unwrap_err();
    assert_eq!(err.status(), StatusCode::BAD_GATEWAY);
    assert!(err.message().contains("oversized"), "{err}");
}

#[tokio::test]
async fn papers_route_joins_live_tasks_forwards_filters_validates_and_enforces_exclude_projects() {
    let svc = Service::open("sqlite::memory:").await.unwrap();
    let alice = svc.create_user("alice", "Alice", true).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();

    svc.create_project(&alice, "acme", "CACHE", "Cache", "", None)
        .await
        .unwrap();
    svc.create_project(&alice, "acme", "OLDSEC", "Old Secret", "", None)
        .await
        .unwrap();
    svc.create_project(&alice, "acme", "MERGEOLD", "Merge Old", "", None)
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
    let visible_flag = svc
        .create_task(
            &finder,
            NewTask {
                project: "CACHE".into(),
                title: "Paper: Learned Slab Admission".into(),
                labels: vec!["research-flag".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(visible_flag.reference, "CACHE-1");

    let secret_moved = svc
        .create_task(
            &alice,
            NewTask {
                project: "MERGEOLD".into(),
                title: "Secret moved paper flag".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(secret_moved.reference, "MERGEOLD-1");

    svc.rename_project("OLDSEC", "SECRET", false).await.unwrap();
    svc.rename_project("MERGEOLD", "MERGESRC", false)
        .await
        .unwrap();
    svc.merge_project("MERGESRC", "SECRET", &MergeOptions::default())
        .await
        .unwrap();

    // Mock upstream deliberately ignores exclude_projects to verify
    // defense-in-depth post-filtering across profiles, verdicts, task links,
    // none_profiles, and unjudged_profiles while keeping public paper rows.
    let leaky_papers = json!({
        "api_version": 1,
        "model": "test/model-7b",
        "profiles": [
            { "name": "cache", "project": "CACHE", "title": "Cache" },
            { "name": "sec", "project": "OLDSEC", "title": "Old Secret" },
            { "name": "unmapped", "project": null, "title": "Unmapped" }
        ],
        "categories": ["cs.DC", "cs.OS"],
        "category_matched": true,
        "page": 2,
        "page_size": 25,
        "has_more": true,
        "items": [
            {
                "id": "2612.00001",
                "submitted": "2026-12-16T01:00:00Z",
                "submitted_day": "2026-12-16",
                "title": "Learned Slab Admission",
                "authors": "A. One, B. Two",
                "abstract_text": "Synthetic abstract.",
                "primary_category": "cs.OS",
                "other_categories": ["cs.DC"],
                "verdicts": [
                    {
                        "profile": "cache",
                        "project": "CACHE",
                        "verdict": "strong",
                        "summary": "Cuts flash writes.",
                        "task_ref": "CACHE-1"
                    },
                    {
                        "profile": "sec",
                        "project": "OLDSEC",
                        "verdict": "strong",
                        "summary": "Leaked via alias project.",
                        "task_ref": null
                    },
                    {
                        "profile": "sec",
                        "project": null,
                        "verdict": "weak",
                        "summary": "Leaked via hidden profile name.",
                        "task_ref": null
                    },
                    {
                        "profile": "cache",
                        "project": "CACHE",
                        "verdict": "weak",
                        "summary": "Leaked via merged task_ref resolving to SECRET.",
                        "task_ref": "MERGEOLD-1"
                    },
                    {
                        "profile": "unmapped",
                        "project": null,
                        "verdict": "weak",
                        "summary": "Leaked via missing task_ref with SECRET prefix.",
                        "task_ref": "SECRET-999"
                    }
                ],
                "none_profiles": ["sec", "unmapped"],
                "unjudged_profiles": ["sec", "SECRET"]
            },
            {
                "id": "cs/0701001",
                "submitted": "2026-12-15T01:00:00Z",
                "submitted_day": "2026-12-15",
                "title": "Classic Old-Style Paper",
                "authors": "C. Three",
                "abstract_text": "",
                "primary_category": "cs.DC",
                "other_categories": [],
                "verdicts": [
                    {
                        "profile": "unmapped",
                        "project": null,
                        "verdict": "weak",
                        "summary": "Missing task stays visible with missing badge.",
                        "task_ref": "OTHER-42"
                    }
                ],
                "none_profiles": [],
                "unjudged_profiles": ["cache"]
            },
            {
                "id": "not-an-arxiv-id/../bad",
                "submitted": "2026-12-14T01:00:00Z",
                "submitted_day": "2026-12-14",
                "title": "Malformed ID Paper",
                "authors": "D. Four",
                "abstract_text": "",
                "primary_category": "cs.OS",
                "other_categories": [],
                "verdicts": [],
                "none_profiles": [],
                "unjudged_profiles": []
            }
        ]
    });

    let (mock_url, state) = start_mock_researcher(MockMode::Ok(leaky_papers)).await;
    let base = start_server(&svc, vec!["SECRET".into()], Some(mock_url)).await;
    let client = reqwest::Client::new();

    // 1. JSON endpoint forwards filters + exclude_projects, joins live tasks, and post-filters
    let resp = client
        .get(format!(
            "{base}/research/papers.json?title=slab&author=One&category=cs.OS&since=2026-12-01&until=2026-12-16&page=2&page_size=25&include_categories=true"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get(header::CONTENT_SECURITY_POLICY).unwrap(),
        CSP
    );
    let data: Value = resp.json().await.unwrap();

    // Verify upstream received typed filters and expanded exclude_projects aliases
    let seen = state.seen_queries.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, "/api/v1/papers");
    let q = &seen[0].1;
    assert!(q.contains("title=slab"), "{q}");
    assert!(q.contains("author=One"), "{q}");
    assert!(q.contains("category=cs.OS"), "{q}");
    assert!(q.contains("since=2026-12-01"), "{q}");
    assert!(q.contains("until=2026-12-16"), "{q}");
    assert!(q.contains("page=2"), "{q}");
    assert!(q.contains("page_size=25"), "{q}");
    assert!(q.contains("include_categories=true"), "{q}");
    let exclude_val = q
        .split('&')
        .find_map(|p| p.strip_prefix("exclude_projects="))
        .expect("exclude_projects param missing");
    let excluded: Vec<String> = exclude_val
        .replace("%2C", ",")
        .split(',')
        .map(str::to_string)
        .collect();
    for expected in [
        "MERGEOLD",
        "MERGESRC",
        "MERGESRC_MERGED",
        "OLDSEC",
        "SECRET",
    ] {
        assert!(
            excluded.iter().any(|k| k == expected),
            "missing {expected} from exclude_projects={excluded:?}"
        );
    }

    // Hidden profile removed from profiles; visible and unmapped kept
    let profiles = data["profiles"].as_array().unwrap();
    assert_eq!(profiles.len(), 2);
    assert!(profiles.iter().all(|p| p["name"] != "sec"));

    // All three public papers remain visible
    let items = data["items"].as_array().unwrap();
    assert_eq!(items.len(), 3);

    // Paper 1: only the visible CACHE verdict survives; live task joined; none/unjudged stripped
    let p0 = &items[0];
    assert_eq!(p0["paper_href"], "/research/papers/2612.00001");
    assert_eq!(p0["arxiv_url"], "https://arxiv.org/abs/2612.00001");
    let v0 = p0["verdicts"].as_array().unwrap();
    assert_eq!(v0.len(), 1, "unexpected verdicts: {v0:?}");
    assert_eq!(v0[0]["profile"], "cache");
    assert_eq!(v0[0]["live_task"]["status"], "proposed");
    assert_eq!(v0[0]["live_task"]["canonical_ref"], "CACHE-1");
    assert_eq!(v0[0]["live_task"]["href"], "/t/CACHE-1");
    assert_eq!(v0[0]["live_task"]["inbox_href"], "/p/CACHE?proposed=true");
    assert_eq!(p0["none_profiles"], json!(["unmapped"]));
    assert_eq!(p0["unjudged_profiles"], json!([]));

    // Paper 2: old-style arXiv URL constructed in Rust; missing task_ref gets status="missing"
    let p1 = &items[1];
    assert_eq!(p1["paper_href"], "/research/papers/cs/0701001");
    assert_eq!(p1["arxiv_url"], "https://arxiv.org/abs/cs/0701001");
    assert_eq!(p1["verdicts"][0]["live_task"]["status"], "missing");
    assert_eq!(p1["verdicts"][0]["live_task"]["canonical_ref"], "OTHER-42");
    assert!(p1["verdicts"][0]["live_task"]["href"].is_null());

    // Paper 3: malformed arXiv ID produces null paper_href and arxiv_url (never passed through)
    assert!(items[2]["paper_href"].is_null());
    assert!(items[2]["arxiv_url"].is_null());

    // Query echoed back cleanly
    assert_eq!(data["query"]["title"], "slab");
    assert_eq!(data["query"]["author"], "One");
    assert_eq!(data["query"]["category"], "cs.OS");
    assert_eq!(data["query"]["since"], "2026-12-01");
    assert_eq!(data["query"]["until"], "2026-12-16");
    assert_eq!(data["query"]["page"], 2);
    assert_eq!(data["query"]["page_size"], 25);
    assert_eq!(data["has_more"], true);

    // 2. HTML shell serves with CSP, nosniff, no-referrer, #autobahn-data, and #autobahn-ui
    let html_resp = client
        .get(format!("{base}/research/papers?title=slab"))
        .send()
        .await
        .unwrap();
    assert_eq!(html_resp.status(), StatusCode::OK);
    assert_eq!(
        html_resp
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .unwrap(),
        CSP
    );
    assert_eq!(
        html_resp
            .headers()
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .unwrap(),
        "nosniff"
    );
    assert_eq!(
        html_resp.headers().get(header::REFERRER_POLICY).unwrap(),
        "no-referrer"
    );
    let html = html_resp.text().await.unwrap();
    assert!(html.contains("id=\"autobahn-data\""), "{html}");
    assert!(html.contains("id=\"autobahn-ui\""), "{html}");

    // 3. Local 400 validation errors split HTML ErrorPage vs JSON {"error"}
    let long_term = "a".repeat(201);
    for qs in [
        format!("title={long_term}"),
        format!("author={long_term}"),
        "since=2026-13-01".to_string(),
        "until=not-a-date".to_string(),
        "page=0".to_string(),
        "page=abc".to_string(),
        "page_size=0".to_string(),
        "page_size=101".to_string(),
        "include_categories=maybe".to_string(),
        "exclude_projects=CACHE".to_string(),
        "unknown=1".to_string(),
    ] {
        let h = client
            .get(format!("{base}/research/papers?{qs}"))
            .send()
            .await
            .unwrap();
        assert_eq!(h.status(), StatusCode::BAD_REQUEST, "html {qs}");
        assert!(
            h.text()
                .await
                .unwrap()
                .contains("<a href=\"/research\">Research</a>")
        );

        let j = client
            .get(format!("{base}/research/papers.json?{qs}"))
            .send()
            .await
            .unwrap();
        assert_eq!(j.status(), StatusCode::BAD_REQUEST, "json {qs}");
        assert_eq!(
            j.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/json"
        );
        let body: Value = j.json().await.unwrap();
        assert!(body["error"].as_str().is_some(), "json {qs}: {body}");
    }

    // 4. Upstream error mapping on /research/papers and /research/papers.json
    for (mode, expected) in [
        (
            MockMode::StatusJson(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({ "api_version": 1, "error": { "code": "no_model", "message": "no model" } }),
            ),
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            MockMode::StatusJson(
                StatusCode::GATEWAY_TIMEOUT,
                json!({ "api_version": 1, "error": { "code": "timeout", "message": "timed out" } }),
            ),
            StatusCode::GATEWAY_TIMEOUT,
        ),
        (
            MockMode::StatusJson(
                StatusCode::NOT_FOUND,
                json!({ "api_version": 1, "error": { "code": "unknown_route", "message": "unknown" } }),
            ),
            StatusCode::NOT_IMPLEMENTED,
        ),
        (
            MockMode::Redirect("http://169.254.169.254/latest/meta-data".into()),
            StatusCode::BAD_GATEWAY,
        ),
        (MockMode::InvalidJson, StatusCode::BAD_GATEWAY),
    ] {
        *state.mode.lock().unwrap() = mode;
        assert_eq!(
            client
                .get(format!("{base}/research/papers"))
                .send()
                .await
                .unwrap()
                .status(),
            expected
        );
        let j = client
            .get(format!("{base}/research/papers.json"))
            .send()
            .await
            .unwrap();
        assert_eq!(j.status(), expected);
        assert!(j.json::<Value>().await.unwrap()["error"].is_string());
    }
}

#[tokio::test]
async fn paper_detail_route_joins_live_tasks_supports_old_style_ids_enforces_exclude_projects_and_maps_404_vs_501()
 {
    let svc = Service::open("sqlite::memory:").await.unwrap();
    let alice = svc.create_user("alice", "Alice", true).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();

    svc.create_project(&alice, "acme", "CACHE", "Cache", "", None)
        .await
        .unwrap();
    svc.create_project(&alice, "acme", "OLDSEC", "Old Secret", "", None)
        .await
        .unwrap();
    svc.create_project(&alice, "acme", "MERGEOLD", "Merge Old", "", None)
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
    let visible_flag = svc
        .create_task(
            &finder,
            NewTask {
                project: "CACHE".into(),
                title: "Paper: Classic Old-Style Paper".into(),
                labels: vec!["research-flag".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(visible_flag.reference, "CACHE-1");

    let secret_moved = svc
        .create_task(
            &alice,
            NewTask {
                project: "MERGEOLD".into(),
                title: "Secret moved flag".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(secret_moved.reference, "MERGEOLD-1");

    svc.rename_project("OLDSEC", "SECRET", false).await.unwrap();
    svc.rename_project("MERGEOLD", "MERGESRC", false)
        .await
        .unwrap();
    svc.merge_project("MERGESRC", "SECRET", &MergeOptions::default())
        .await
        .unwrap();

    // Upstream intentionally leaks OLDSEC and a merged task_ref resolving to SECRET
    // to exercise defense-in-depth post-filtering across verdicts, posted, and feedback.
    let leaky_detail = json!({
        "api_version": 1,
        "model": "test/model-7b",
        "paper": {
            "id": "cs/0701001",
            "datestamp": "2026-12-16",
            "submitted": "2026-12-16T01:00:00Z",
            "latest_version": "v2",
            "latest_posted": "2026-12-16T03:00:00Z",
            "primary_category": "cs.OS",
            "categories": ["cs.OS", "cs.PF"],
            "title": "Classic Old-Style Paper",
            "authors": "A. One",
            "abstract_text": "Synthetic abstract.",
            "comments": "12 pages",
            "license": "http://creativecommons.org/licenses/by/4.0/",
            "deleted": false,
            "harvested_at": "2026-12-16T06:00:00Z"
        },
        "mirror": {
            "versions": [{ "version": 1, "size": 512000, "fetched_at": "2026-12-16T07:00:00Z" }],
            "text_status": "ok"
        },
        "verdicts": [
            {
                "profile": "cache", "project": "CACHE", "model": "test/model-7b",
                "prompt": "cur1", "is_current_prompt": true, "verdict": "strong",
                "matches": ["Eviction"], "mechanism": "Learned filter.", "reason": "Strong fit.",
                "secs": 1.2, "judged_at": "2026-12-16T03:00:00Z"
            },
            {
                "profile": "sec", "project": "OLDSEC", "model": "test/model-7b",
                "prompt": "sec1", "is_current_prompt": true, "verdict": "strong",
                "matches": [], "mechanism": null, "reason": "Hidden by project alias.",
                "secs": 1.0, "judged_at": "2026-12-16T03:00:00Z"
            },
            {
                "profile": "sneaky", "project": null, "model": "test/model-7b",
                "prompt": "snk1", "is_current_prompt": true, "verdict": "weak",
                "matches": [], "mechanism": null, "reason": "Hidden via merged task_ref on posted.",
                "secs": 1.0, "judged_at": "2026-12-16T03:00:00Z"
            }
        ],
        "posted": [
            {
                "profile": "cache", "project": "CACHE", "task_ref": "CACHE-1",
                "kind": "flag", "verdict": "strong", "prompt": "cur1",
                "posted_at": "2026-12-16T03:05:00Z"
            },
            {
                "profile": "sec", "project": "OLDSEC", "task_ref": null,
                "kind": "flag", "verdict": "strong", "prompt": "sec1",
                "posted_at": "2026-12-16T03:05:00Z"
            },
            {
                "profile": "sneaky", "project": null, "task_ref": "MERGEOLD-1",
                "kind": "flag", "verdict": "weak", "prompt": "snk1",
                "posted_at": "2026-12-16T03:05:00Z"
            },
            {
                "profile": "cache", "project": "CACHE", "task_ref": "MERGEOLD-1",
                "kind": "flag", "verdict": "weak", "prompt": "cur1",
                "posted_at": "2026-12-16T03:06:00Z"
            }
        ],
        "feedback": [
            {
                "profile": "cache", "project": "CACHE", "source": "alice/lead",
                "answer": "relevant", "reason": "Confirmed.", "task_ref": "CACHE-1",
                "answered_at": "2026-12-16T09:00:00Z"
            },
            {
                "profile": "cache", "project": "CACHE", "source": "alice/lead",
                "answer": "not-relevant", "reason": "Missing task ref stays visible.",
                "task_ref": "OTHER-7", "answered_at": "2026-12-16T08:00:00Z"
            },
            {
                "profile": "sec", "project": "OLDSEC", "source": "bob",
                "answer": "relevant", "reason": "Hidden feedback.", "task_ref": null,
                "answered_at": "2026-12-16T09:00:00Z"
            },
            {
                "profile": "cache", "project": "CACHE", "source": "bob",
                "answer": "relevant", "reason": "Hidden via merged task_ref.",
                "task_ref": "MERGEOLD-1", "answered_at": "2026-12-16T09:00:00Z"
            }
        ]
    });

    let (mock_url, state) = start_mock_researcher(MockMode::Ok(leaky_detail)).await;
    let base = start_server(&svc, vec!["SECRET".into()], Some(mock_url)).await;
    let client = reqwest::Client::new();

    // 1. Old-style arXiv ID (`cs/0701001`) works on both .json and HTML
    let resp = client
        .get(format!("{base}/research/papers.json/cs/0701001"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get(header::CONTENT_SECURITY_POLICY).unwrap(),
        CSP
    );
    let data: Value = resp.json().await.unwrap();

    // Verify upstream received /api/v1/papers/cs/0701001 and expanded exclude_projects aliases
    let seen = state.seen_queries.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, "/api/v1/papers/cs/0701001");
    for expected in [
        "MERGEOLD",
        "MERGESRC",
        "MERGESRC_MERGED",
        "OLDSEC",
        "SECRET",
    ] {
        assert!(
            seen[0].1.contains(expected),
            "missing {expected} from {}",
            seen[0].1
        );
    }

    assert_eq!(data["paper"]["id"], "cs/0701001");
    assert_eq!(data["paper"]["paper_href"], "/research/papers/cs/0701001");
    assert_eq!(
        data["paper"]["arxiv_url"],
        "https://arxiv.org/abs/cs/0701001"
    );
    assert_eq!(data["paper"]["submitted_day"], "2026-12-16");
    assert_eq!(data["mirror"]["text_status"], "ok");

    // Defense-in-depth stripped OLDSEC and sneaky (whose posted task_ref resolved to SECRET)
    let verdicts = data["verdicts"].as_array().unwrap();
    assert_eq!(verdicts.len(), 1, "{verdicts:?}");
    assert_eq!(verdicts[0]["profile"], "cache");

    let posted = data["posted"].as_array().unwrap();
    assert_eq!(posted.len(), 1, "{posted:?}");
    assert_eq!(posted[0]["live_task"]["status"], "proposed");
    assert_eq!(posted[0]["live_task"]["href"], "/t/CACHE-1");
    assert_eq!(
        posted[0]["live_task"]["inbox_href"],
        "/p/CACHE?proposed=true"
    );

    let feedback = data["feedback"].as_array().unwrap();
    assert_eq!(feedback.len(), 2, "{feedback:?}");
    assert_eq!(feedback[0]["live_task"]["href"], "/t/CACHE-1");
    assert_eq!(feedback[1]["live_task"]["status"], "missing");
    assert!(feedback[1]["live_task"]["href"].is_null());

    // HTML shell serves with CSP, #autobahn-data, #autobahn-ui
    let html_resp = client
        .get(format!("{base}/research/papers/cs/0701001"))
        .send()
        .await
        .unwrap();
    assert_eq!(html_resp.status(), StatusCode::OK);
    assert_eq!(
        html_resp
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .unwrap(),
        CSP
    );
    let html = html_resp.text().await.unwrap();
    assert!(html.contains("id=\"autobahn-data\""), "{html}");
    assert!(html.contains("id=\"autobahn-ui\""), "{html}");

    // 2. Local 400 validation errors (versioned ID, invalid syntax, any query param) do NOT hit upstream
    let before = state.seen_queries.lock().unwrap().len();
    for (html_p, json_p) in [
        (
            "/research/papers/2612.00001v1",
            "/research/papers.json/2612.00001v1",
        ),
        (
            "/research/papers/cs/070100",
            "/research/papers.json/cs/070100",
        ),
        (
            "/research/papers/not-an-id",
            "/research/papers.json/not-an-id",
        ),
        (
            "/research/papers/2612.00001?extra=1",
            "/research/papers.json/2612.00001?extra=1",
        ),
        (
            "/research/papers/2612.00001?exclude_projects=CACHE",
            "/research/papers.json/2612.00001?exclude_projects=CACHE",
        ),
    ] {
        let h = client.get(format!("{base}{html_p}")).send().await.unwrap();
        assert_eq!(h.status(), StatusCode::BAD_REQUEST, "html {html_p}");
        assert!(
            h.text()
                .await
                .unwrap()
                .contains("<a href=\"/research\">Research</a>")
        );
        let j = client.get(format!("{base}{json_p}")).send().await.unwrap();
        assert_eq!(j.status(), StatusCode::BAD_REQUEST, "json {json_p}");
        assert!(j.json::<Value>().await.unwrap()["error"].is_string());
    }
    assert_eq!(
        state.seen_queries.lock().unwrap().len(),
        before,
        "local 400s must not contact upstream"
    );

    // 3. Upstream 404 not_found -> 404 (HTML & .json), whereas 404 unknown_route and plain-text 404 -> 501!
    *state.mode.lock().unwrap() = MockMode::StatusJson(
        StatusCode::NOT_FOUND,
        json!({ "api_version": 1, "error": { "code": "not_found", "message": "paper \"2612.99999\" not found" } }),
    );
    let h404 = client
        .get(format!("{base}/research/papers/2612.99999"))
        .send()
        .await
        .unwrap();
    assert_eq!(h404.status(), StatusCode::NOT_FOUND);
    assert!(
        h404.text()
            .await
            .unwrap()
            .contains("<a href=\"/research\">Research</a>")
    );
    let j404 = client
        .get(format!("{base}/research/papers.json/2612.99999"))
        .send()
        .await
        .unwrap();
    assert_eq!(j404.status(), StatusCode::NOT_FOUND);
    assert!(
        j404.json::<Value>().await.unwrap()["error"]
            .as_str()
            .unwrap()
            .contains("2612.99999")
    );

    for mode in [
        MockMode::StatusJson(
            StatusCode::NOT_FOUND,
            json!({ "api_version": 1, "error": { "code": "unknown_route", "message": "unknown" } }),
        ),
        MockMode::StatusText(StatusCode::NOT_FOUND, "not found\n".into()),
    ] {
        *state.mode.lock().unwrap() = mode;
        assert_eq!(
            client
                .get(format!("{base}/research/papers/2612.00001"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_IMPLEMENTED
        );
        let j501 = client
            .get(format!("{base}/research/papers.json/2612.00001"))
            .send()
            .await
            .unwrap();
        assert_eq!(j501.status(), StatusCode::NOT_IMPLEMENTED);
        assert!(
            j501.json::<Value>().await.unwrap()["error"]
                .as_str()
                .unwrap()
                .contains("newer researcher serve")
        );
    }
}

#[tokio::test]
async fn digest_route_orders_confirmed_first_joins_live_tasks_validates_and_enforces_exclude_projects()
 {
    let svc = Service::open("sqlite::memory:").await.unwrap();
    let alice = svc.create_user("alice", "Alice", true).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();

    svc.create_project(&alice, "acme", "CACHE", "Cache", "", None)
        .await
        .unwrap();
    svc.create_project(&alice, "acme", "OLDSEC", "Old Secret", "", None)
        .await
        .unwrap();
    svc.create_project(&alice, "acme", "MERGEOLD", "Merge Old", "", None)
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
    // CACHE-1: accepted live in autobahn (even before feedback table syncs)
    let t1 = svc
        .create_task(
            &finder,
            NewTask {
                project: "CACHE".into(),
                title: "Live accepted paper".into(),
                labels: vec!["research-flag".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    svc.accept_task(
        &alice,
        &t1.reference,
        &autobahn_server::model::ts::fmt(t1.updated_at),
        None,
        None,
    )
    .await
    .unwrap();
    // CACHE-2: still proposed (open)
    let _t2 = svc
        .create_task(
            &finder,
            NewTask {
                project: "CACHE".into(),
                title: "Open proposed paper".into(),
                labels: vec!["research-flag".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    // CACHE-3: declined live in autobahn
    let t3 = svc
        .create_task(
            &finder,
            NewTask {
                project: "CACHE".into(),
                title: "Live declined paper".into(),
                labels: vec!["research-flag".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    svc.update_task(
        &alice,
        &t3.reference,
        TaskPatch {
            state: Some(TaskState::Canceled),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let _sec_moved = svc
        .create_task(
            &alice,
            NewTask {
                project: "MERGEOLD".into(),
                title: "Secret moved digest task".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    svc.rename_project("OLDSEC", "SECRET", false).await.unwrap();
    svc.rename_project("MERGEOLD", "MERGESRC", false)
        .await
        .unwrap();
    svc.merge_project("MERGESRC", "SECRET", &MergeOptions::default())
        .await
        .unwrap();

    // Deliberately return rejected BEFORE open BEFORE confirmed, plus hidden rows,
    // to verify autobahn-server enforces confirmed-first ordering and post-filtering.
    let leaky_digest = json!({
        "api_version": 1,
        "model": "test/model-7b",
        "mode": "date",
        "date": "2026-12-16",
        "available_dates": ["2026-12-16", "2026-12-15"],
        "profiles": [
            { "name": "cache", "project": "CACHE", "title": "Cache" },
            { "name": "sec", "project": "OLDSEC", "title": "Secret" }
        ],
        "items": [
            {
                "paper_id": "2612.00003", "title": "Live Declined Paper",
                "authors": "C. Three", "submitted_day": "2026-12-16", "primary_category": "cs.OS",
                "profile": "cache", "project": "CACHE", "verdict": "weak", "current_prompt": true,
                "matches": ["Eviction"], "mechanism": "Declined mech.", "reason": "Declined.",
                "digest_date": "2026-12-16", "task_ref": "CACHE-3", "feedback": null
            },
            {
                "paper_id": "2612.00002", "title": "Open Proposed Paper",
                "authors": "B. Two", "submitted_day": "2026-12-16", "primary_category": "cs.OS",
                "profile": "cache", "project": "CACHE", "verdict": "weak", "current_prompt": true,
                "matches": ["Eviction"], "mechanism": "Open mech.", "reason": "Open.",
                "digest_date": "2026-12-16", "task_ref": "CACHE-2", "feedback": null
            },
            {
                "paper_id": "cs/0701001", "title": "Live Accepted Old-Style Paper",
                "authors": "A. One", "submitted_day": "2026-12-16", "primary_category": "cs.OS",
                "profile": "cache", "project": "CACHE", "verdict": "strong", "current_prompt": true,
                "matches": ["Eviction"], "mechanism": "Accepted mech.", "reason": "Accepted.",
                "digest_date": "2026-12-16", "task_ref": "CACHE-1", "feedback": null
            },
            {
                "paper_id": "2612.00004", "title": "Hidden Project Item",
                "authors": "D. Four", "submitted_day": "2026-12-16", "primary_category": "cs.OS",
                "profile": "sec", "project": "OLDSEC", "verdict": "strong", "current_prompt": true,
                "matches": [], "mechanism": null, "reason": "Hidden.",
                "digest_date": "2026-12-16", "task_ref": null, "feedback": null
            },
            {
                "paper_id": "2612.00005", "title": "Hidden Merged Task Item",
                "authors": "E. Five", "submitted_day": "2026-12-16", "primary_category": "cs.OS",
                "profile": "cache", "project": "CACHE", "verdict": "weak", "current_prompt": true,
                "matches": [], "mechanism": null, "reason": "Hidden via task_ref.",
                "digest_date": "2026-12-16", "task_ref": "MERGEOLD-1", "feedback": null
            }
        ]
    });

    let (mock_url, state) = start_mock_researcher(MockMode::Ok(leaky_digest)).await;
    let base = start_server(&svc, vec!["SECRET".into()], Some(mock_url)).await;
    let client = reqwest::Client::new();

    // 1. Confirmed first, open second, rejected last; live task links; paper_href + arxiv_url; exclude_projects
    let resp = client
        .get(format!(
            "{base}/research/digest.json?date=2026-12-16&project=CACHE"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let data: Value = resp.json().await.unwrap();

    let seen = state.seen_queries.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, "/api/v1/digest");
    assert!(seen[0].1.contains("date=2026-12-16"), "{}", seen[0].1);
    assert!(seen[0].1.contains("project=CACHE"), "{}", seen[0].1);
    for expected in ["MERGEOLD", "MERGESRC", "OLDSEC", "SECRET"] {
        assert!(
            seen[0].1.contains(expected),
            "missing {expected} from {}",
            seen[0].1
        );
    }

    assert_eq!(data["profiles"].as_array().unwrap().len(), 1);
    let items = data["items"].as_array().unwrap();
    assert_eq!(items.len(), 3, "{items:?}");
    assert_eq!(items[0]["paper_id"], "cs/0701001");
    assert_eq!(items[0]["feedback_state"], "confirmed");
    assert_eq!(items[0]["paper_href"], "/research/papers/cs/0701001");
    assert_eq!(items[0]["arxiv_url"], "https://arxiv.org/abs/cs/0701001");
    assert_eq!(items[0]["live_task"]["status"], "accepted");
    assert_eq!(items[0]["live_task"]["href"], "/t/CACHE-1");

    assert_eq!(items[1]["paper_id"], "2612.00002");
    assert_eq!(items[1]["feedback_state"], "open");
    assert_eq!(items[1]["live_task"]["status"], "proposed");
    assert_eq!(
        items[1]["live_task"]["inbox_href"],
        "/p/CACHE?proposed=true"
    );

    assert_eq!(items[2]["paper_id"], "2612.00003");
    assert_eq!(items[2]["feedback_state"], "rejected");
    assert_eq!(items[2]["live_task"]["status"], "declined");

    // HTML shell serves with exact CSP
    let html_resp = client
        .get(format!("{base}/research/digest"))
        .send()
        .await
        .unwrap();
    assert_eq!(html_resp.status(), StatusCode::OK);
    assert_eq!(
        html_resp
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .unwrap(),
        CSP
    );
    let html = html_resp.text().await.unwrap();
    assert!(html.contains("id=\"autobahn-data\""), "{html}");
    assert!(html.contains("id=\"autobahn-ui\""), "{html}");

    // 2. Hidden project probing parity + local 400s do not hit upstream
    let before = state.seen_queries.lock().unwrap().len();
    for hidden_key in ["SECRET", "OLDSEC", "MERGEOLD"] {
        let r = client
            .get(format!("{base}/research/digest.json?project={hidden_key}"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{hidden_key}");
        let msg = r.json::<Value>().await.unwrap()["error"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(msg.contains("is not the autobahn key"), "{msg}");
    }
    for qs in [
        "mode=bogus",
        "date=2026-13-01",
        "mode=pending&date=2026-12-16",
        "exclude_projects=CACHE",
        "unknown=1",
    ] {
        let h = client
            .get(format!("{base}/research/digest?{qs}"))
            .send()
            .await
            .unwrap();
        assert_eq!(h.status(), StatusCode::BAD_REQUEST, "html {qs}");
        let j = client
            .get(format!("{base}/research/digest.json?{qs}"))
            .send()
            .await
            .unwrap();
        assert_eq!(j.status(), StatusCode::BAD_REQUEST, "json {qs}");
    }
    assert_eq!(
        state.seen_queries.lock().unwrap().len(),
        before,
        "hidden project / local 400s must not contact upstream"
    );

    // 3. Upstream 404 unknown_route -> 501
    *state.mode.lock().unwrap() = MockMode::StatusJson(
        StatusCode::NOT_FOUND,
        json!({ "api_version": 1, "error": { "code": "unknown_route", "message": "unknown" } }),
    );
    assert_eq!(
        client
            .get(format!("{base}/research/digest"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_IMPLEMENTED
    );
    assert_eq!(
        client
            .get(format!("{base}/research/digest.json"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_IMPLEMENTED
    );
}

#[tokio::test]
async fn feedback_route_joins_live_open_flags_and_tasks_validates_and_enforces_exclude_projects() {
    let svc = Service::open("sqlite::memory:").await.unwrap();
    let alice = svc.create_user("alice", "Alice", true).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();

    svc.create_project(&alice, "acme", "CACHE", "Cache", "", None)
        .await
        .unwrap();
    svc.create_project(&alice, "acme", "OLDSEC", "Old Secret", "", None)
        .await
        .unwrap();
    svc.create_project(&alice, "acme", "MERGEOLD", "Merge Old", "", None)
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
    svc.set_actor_files_flags("alice", Some("finder"), true)
        .await
        .unwrap();
    // Create 2 open research-flag tasks in CACHE and 1 declined one (should not count as open)
    for title in ["Open Flag 1", "Open Flag 2"] {
        svc.create_task(
            &finder,
            NewTask {
                project: "CACHE".into(),
                title: title.into(),
                labels: vec!["research-flag".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }
    let declined = svc
        .create_task(
            &finder,
            NewTask {
                project: "CACHE".into(),
                title: "Declined Flag".into(),
                labels: vec!["research-flag".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(declined.reference, "CACHE-3");
    svc.update_task(
        &alice,
        &declined.reference,
        TaskPatch {
            state: Some(TaskState::Canceled),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let _sec_task = svc
        .create_task(
            &finder,
            NewTask {
                project: "MERGEOLD".into(),
                title: "Hidden flag".into(),
                labels: vec!["research-flag".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();

    svc.rename_project("OLDSEC", "SECRET", false).await.unwrap();
    svc.rename_project("MERGEOLD", "MERGESRC", false)
        .await
        .unwrap();
    svc.merge_project("MERGESRC", "SECRET", &MergeOptions::default())
        .await
        .unwrap();

    // Two visible profiles sharing CACHE (verify total_open_flags does not double-count),
    // plus one hidden OLDSEC profile leaking into by_profile, totals, and not_relevant_reasons.
    let leaky_feedback = json!({
        "api_version": 1,
        "model": "test/model-7b",
        "by_profile": [
            {
                "profile": "cache-a", "project": "CACHE",
                "posted_flags": 10, "answered_relevant": 3, "answered_not_relevant": 1,
                "answered_none": 1, "awaiting_feedback": 5,
                "strong_relevant": 2, "strong_not_relevant": 0, "strong_precision": 1.0,
                "weak_relevant": 1, "weak_not_relevant": 1, "weak_precision": 0.5,
                "overall_precision": 0.75,
                "recall_samples_posted": 1, "recall_samples_relevant": 0, "recall_samples_not_relevant": 1
            },
            {
                "profile": "cache-b", "project": "CACHE",
                "posted_flags": 2, "answered_relevant": 1, "answered_not_relevant": 1,
                "answered_none": 0, "awaiting_feedback": 0,
                "strong_relevant": 1, "strong_not_relevant": 1, "strong_precision": 0.5,
                "weak_relevant": 0, "weak_not_relevant": 0, "weak_precision": null,
                "overall_precision": 0.5,
                "recall_samples_posted": 0, "recall_samples_relevant": 0, "recall_samples_not_relevant": 0
            },
            {
                "profile": "sec", "project": "OLDSEC",
                "posted_flags": 99, "answered_relevant": 99, "answered_not_relevant": 0,
                "answered_none": 0, "awaiting_feedback": 0,
                "strong_relevant": 99, "strong_not_relevant": 0, "strong_precision": 1.0,
                "weak_relevant": 0, "weak_not_relevant": 0, "weak_precision": null,
                "overall_precision": 1.0,
                "recall_samples_posted": 0, "recall_samples_relevant": 0, "recall_samples_not_relevant": 0
            }
        ],
        "totals": {
            "posted_flags": 111, "answered_relevant": 103, "answered_not_relevant": 2,
            "answered_none": 1, "awaiting_feedback": 5,
            "strong_relevant": 102, "strong_not_relevant": 1, "strong_precision": 0.99,
            "weak_relevant": 1, "weak_not_relevant": 1, "weak_precision": 0.5,
            "overall_precision": 0.98,
            "recall_samples_posted": 1, "recall_samples_relevant": 0, "recall_samples_not_relevant": 1
        },
        "not_relevant_reasons": [
            {
                "profile": "cache-a", "project": "CACHE", "total": 2,
                "items": [
                    {
                        "paper_id": "cs/0701001", "title": "Declined Old-Style Paper",
                        "verdict": "weak", "reason": "Out of scope.",
                        "source": "alice/lead", "task_ref": "CACHE-3",
                        "answered_at": "2026-12-16T09:00:00Z"
                    },
                    {
                        "paper_id": "2612.00009", "title": "Leaked Via Merged Ref",
                        "verdict": "weak", "reason": "Secret reason.",
                        "source": "alice/lead", "task_ref": "MERGEOLD-1",
                        "answered_at": "2026-12-16T08:00:00Z"
                    }
                ]
            },
            {
                "profile": "sec", "project": "OLDSEC", "total": 1,
                "items": [
                    {
                        "paper_id": "2612.00010", "title": "Secret Profile Reason",
                        "verdict": "weak", "reason": "Hidden.",
                        "source": "bob", "task_ref": null,
                        "answered_at": "2026-12-16T07:00:00Z"
                    }
                ]
            }
        ]
    });

    let (mock_url, state) = start_mock_researcher(MockMode::Ok(leaky_feedback)).await;
    let base = start_server(&svc, vec!["SECRET".into()], Some(mock_url)).await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!(
            "{base}/research/feedback.json?since=2026-12-01&until=2026-12-16&reasons_limit=25"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let data: Value = resp.json().await.unwrap();

    // Upstream received filters + expanded exclude_projects
    let seen = state.seen_queries.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, "/api/v1/feedback");
    assert!(seen[0].1.contains("since=2026-12-01"), "{}", seen[0].1);
    assert!(seen[0].1.contains("until=2026-12-16"), "{}", seen[0].1);
    assert!(seen[0].1.contains("reasons_limit=25"), "{}", seen[0].1);
    for expected in ["MERGEOLD", "MERGESRC", "OLDSEC", "SECRET"] {
        assert!(seen[0].1.contains(expected), "{}", seen[0].1);
    }

    // Hidden OLDSEC dropped; live open_flags = 2 (deduplicated across cache-a & cache-b in total_open_flags)
    let by_profile = data["by_profile"].as_array().unwrap();
    assert_eq!(by_profile.len(), 2, "{by_profile:?}");
    assert_eq!(by_profile[0]["open_flags"], 2);
    assert_eq!(by_profile[0]["inbox_href"], "/p/CACHE?proposed=true");
    assert_eq!(by_profile[1]["open_flags"], 2);
    assert_eq!(data["total_open_flags"], 2);

    // Totals recomputed from visible rows only (no leakage of OLDSEC's 99 posted_flags!)
    assert_eq!(data["totals"]["posted_flags"], 12);
    assert_eq!(data["totals"]["answered_relevant"], 4);
    assert_eq!(data["totals"]["answered_not_relevant"], 2);
    assert!((data["totals"]["overall_precision"].as_f64().unwrap() - (4.0 / 6.0)).abs() < 1e-9);
    assert!((data["totals"]["strong_precision"].as_f64().unwrap() - 0.75).abs() < 1e-9);

    // Reasons post-filtered: sec group dropped, MERGEOLD-1 item dropped & total decremented
    let reasons = data["not_relevant_reasons"].as_array().unwrap();
    assert_eq!(reasons.len(), 1, "{reasons:?}");
    assert_eq!(reasons[0]["profile"], "cache-a");
    assert_eq!(reasons[0]["total"], 1);
    assert_eq!(reasons[0]["items"].as_array().unwrap().len(), 1);
    assert_eq!(
        reasons[0]["items"][0]["paper_href"],
        "/research/papers/cs/0701001"
    );
    assert_eq!(
        reasons[0]["items"][0]["arxiv_url"],
        "https://arxiv.org/abs/cs/0701001"
    );
    assert_eq!(reasons[0]["items"][0]["live_task"]["status"], "declined");
    assert_eq!(reasons[0]["items"][0]["live_task"]["href"], "/t/CACHE-3");

    // HTML shell serves with exact CSP
    let html_resp = client
        .get(format!("{base}/research/feedback"))
        .send()
        .await
        .unwrap();
    assert_eq!(html_resp.status(), StatusCode::OK);
    assert_eq!(
        html_resp
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .unwrap(),
        CSP
    );
    let html = html_resp.text().await.unwrap();
    assert!(html.contains("id=\"autobahn-data\""), "{html}");
    assert!(html.contains("id=\"autobahn-ui\""), "{html}");

    // Hidden project probing parity + local 400s do not hit upstream
    let before = state.seen_queries.lock().unwrap().len();
    for hidden_key in ["SECRET", "OLDSEC", "MERGEOLD"] {
        let r = client
            .get(format!(
                "{base}/research/feedback.json?project={hidden_key}"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{hidden_key}");
        let msg = r.json::<Value>().await.unwrap()["error"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(msg.contains("is not the autobahn key"), "{msg}");
    }
    for qs in [
        "since=bad",
        "until=2026-02-29",
        "reasons_limit=0",
        "reasons_limit=201",
        "reasons_limit=abc",
        "exclude_projects=CACHE",
        "unknown=1",
    ] {
        let h = client
            .get(format!("{base}/research/feedback?{qs}"))
            .send()
            .await
            .unwrap();
        assert_eq!(h.status(), StatusCode::BAD_REQUEST, "html {qs}");
        let j = client
            .get(format!("{base}/research/feedback.json?{qs}"))
            .send()
            .await
            .unwrap();
        assert_eq!(j.status(), StatusCode::BAD_REQUEST, "json {qs}");
    }
    assert_eq!(
        state.seen_queries.lock().unwrap().len(),
        before,
        "hidden project / local 400s must not contact upstream"
    );

    // Upstream 404 unknown_route -> 501
    *state.mode.lock().unwrap() = MockMode::StatusJson(
        StatusCode::NOT_FOUND,
        json!({ "api_version": 1, "error": { "code": "unknown_route", "message": "unknown" } }),
    );
    assert_eq!(
        client
            .get(format!("{base}/research/feedback"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_IMPLEMENTED
    );
    assert_eq!(
        client
            .get(format!("{base}/research/feedback.json"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_IMPLEMENTED
    );
}

#[tokio::test]
async fn digest_live_triage_overrides_stale_feedback_and_preserves_within_bucket_order() {
    let svc = Service::open("sqlite::memory:").await.unwrap();
    let alice = svc.create_user("alice", "Alice", true).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.create_project(&alice, "acme", "CACHE", "Cache", "", None)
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

    // CACHE-1: declined first (so researcher recorded stale feedback "not-relevant"),
    // then reopened via accept_task so live_task.status is now "accepted".
    let t1 = svc
        .create_task(
            &finder,
            NewTask {
                project: "CACHE".into(),
                title: "Reopened strong paper".into(),
                labels: vec!["research-flag".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let t1_canceled = svc
        .update_task(
            &alice,
            &t1.reference,
            TaskPatch {
                state: Some(TaskState::Canceled),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    svc.accept_task(
        &alice,
        &t1.reference,
        &autobahn_server::model::ts::fmt(t1_canceled.updated_at),
        None,
        None,
    )
    .await
    .unwrap();

    // Upstream returns older weak confirmed item BEFORE newer strong item with stale
    // "not-relevant" feedback. Live acceptance must override the stale feedback AND
    // sort strong (newer) before weak (older) inside the confirmed bucket.
    let digest = json!({
        "api_version": 1,
        "model": "test/model-7b",
        "mode": "date",
        "date": "2026-12-16",
        "available_dates": ["2026-12-16"],
        "profiles": [{ "name": "cache", "project": "CACHE", "title": "Cache" }],
        "items": [
            {
                "paper_id": "2612.00001", "title": "Older Weak Confirmed",
                "authors": "A. One", "submitted_day": "2026-12-10", "primary_category": "cs.OS",
                "profile": "cache", "project": "CACHE", "verdict": "weak", "current_prompt": true,
                "matches": ["Eviction"], "mechanism": "Old weak.", "reason": "Weak.",
                "digest_date": "2026-12-16", "task_ref": null,
                "feedback": { "answer": "relevant", "source": "cli", "reason": "ok", "answered_at": "2026-12-11T00:00:00Z" }
            },
            {
                "paper_id": "2612.00002", "title": "Newer Strong Reopened",
                "authors": "B. Two", "submitted_day": "2026-12-16", "primary_category": "cs.OS",
                "profile": "cache", "project": "CACHE", "verdict": "strong", "current_prompt": true,
                "matches": ["Eviction"], "mechanism": "Reopened strong.", "reason": "Strong.",
                "digest_date": "2026-12-16", "task_ref": "CACHE-1",
                "feedback": { "answer": "not-relevant", "source": "autobahn", "reason": "declined earlier", "answered_at": "2026-12-16T01:00:00Z" }
            }
        ]
    });

    let (mock_url, _) = start_mock_researcher(MockMode::Ok(digest)).await;
    let base = start_server(&svc, vec![], Some(mock_url)).await;
    let client = reqwest::Client::new();

    let data: Value = client
        .get(format!("{base}/research/digest.json"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let items = data["items"].as_array().unwrap();
    assert_eq!(items.len(), 2, "{items:?}");
    assert_eq!(items[0]["paper_id"], "2612.00002");
    assert_eq!(items[0]["feedback_state"], "confirmed");
    assert_eq!(items[0]["live_task"]["status"], "accepted");
    assert_eq!(items[1]["paper_id"], "2612.00001");
    assert_eq!(items[1]["feedback_state"], "confirmed");
}

#[tokio::test]
async fn feedback_post_filtering_hides_unmapped_hidden_task_profile_and_drops_empty_reason_groups()
{
    let svc = Service::open("sqlite::memory:").await.unwrap();
    let alice = svc.create_user("alice", "Alice", true).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.create_project(&alice, "acme", "CACHE", "Cache", "", None)
        .await
        .unwrap();
    svc.create_project(&alice, "acme", "SECRET", "Secret", "", None)
        .await
        .unwrap();

    svc.create_task(
        &alice,
        NewTask {
            project: "SECRET".into(),
            title: "Hidden task".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    // Upstream leaks an unmapped profile ("sneaky", project: null) whose reason item
    // points to SECRET-1, and a visible profile ("cache") whose sole reason item points
    // to SECRET-1 (so after dropping that item, the group must be omitted instead of
    // emitting total: 0, items: []).
    let leaky = json!({
        "api_version": 1,
        "model": "test/model-7b",
        "by_profile": [
            {
                "profile": "cache", "project": "CACHE",
                "posted_flags": 4, "answered_relevant": 3, "answered_not_relevant": 1,
                "answered_none": 0, "awaiting_feedback": 0,
                "strong_relevant": 2, "strong_not_relevant": 0, "strong_precision": 1.0,
                "weak_relevant": 1, "weak_not_relevant": 1, "weak_precision": 0.5,
                "overall_precision": 0.75,
                "recall_samples_posted": 0, "recall_samples_relevant": 0, "recall_samples_not_relevant": 0
            },
            {
                "profile": "sneaky", "project": null,
                "posted_flags": 5, "answered_relevant": 0, "answered_not_relevant": 5,
                "answered_none": 0, "awaiting_feedback": 0,
                "strong_relevant": 0, "strong_not_relevant": 5, "strong_precision": 0.0,
                "weak_relevant": 0, "weak_not_relevant": 0, "weak_precision": null,
                "overall_precision": 0.0,
                "recall_samples_posted": 0, "recall_samples_relevant": 0, "recall_samples_not_relevant": 0
            }
        ],
        "totals": {
            "posted_flags": 9, "answered_relevant": 3, "answered_not_relevant": 6,
            "answered_none": 0, "awaiting_feedback": 0,
            "strong_relevant": 2, "strong_not_relevant": 5, "strong_precision": 0.2857,
            "weak_relevant": 1, "weak_not_relevant": 1, "weak_precision": 0.5,
            "overall_precision": 0.3333,
            "recall_samples_posted": 0, "recall_samples_relevant": 0, "recall_samples_not_relevant": 0
        },
        "not_relevant_reasons": [
            {
                "profile": "sneaky", "project": null, "total": 1,
                "items": [{
                    "paper_id": "2612.00010", "title": "Leaky Secret Paper",
                    "verdict": "strong", "reason": "Hidden.", "source": "autobahn",
                    "task_ref": "SECRET-1", "answered_at": "2026-12-16T01:00:00Z"
                }]
            },
            {
                "profile": "cache", "project": "CACHE", "total": 1,
                "items": [{
                    "paper_id": "2612.00011", "title": "Stray Hidden Task Paper",
                    "verdict": "weak", "reason": "Merged away.", "source": "autobahn",
                    "task_ref": "SECRET-1", "answered_at": "2026-12-16T02:00:00Z"
                }]
            }
        ]
    });

    let (mock_url, _) = start_mock_researcher(MockMode::Ok(leaky)).await;
    let base = start_server(&svc, vec!["SECRET".into()], Some(mock_url)).await;
    let client = reqwest::Client::new();

    let data: Value = client
        .get(format!("{base}/research/feedback.json"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let by_profile = data["by_profile"].as_array().unwrap();
    assert_eq!(by_profile.len(), 1, "{by_profile:?}");
    assert_eq!(by_profile[0]["profile"], "cache");
    assert_eq!(data["totals"]["posted_flags"], 4);
    assert_eq!(data["totals"]["answered_not_relevant"], 1);
    let reasons = data["not_relevant_reasons"].as_array().unwrap();
    assert!(
        reasons.is_empty(),
        "empty and hidden reason groups must be omitted: {reasons:?}"
    );
}

#[tokio::test]
async fn research_overview_fetches_runs_in_parallel_and_degrades_cleanly_on_404_and_errors() {
    let svc = Service::open("sqlite::memory:").await.unwrap();

    let runs_mode: Arc<Mutex<MockMode>> = Arc::new(Mutex::new(MockMode::Ok(json!({
        "api_version": 1,
        "judge": {
            "current": null,
            "last": {
                "id": 7,
                "kind": "judge",
                "started_at": "2026-12-16T02:00:00Z",
                "finished_at": "2026-12-16T03:00:00Z",
                "updated_at": "2026-12-16T03:00:00Z",
                "done": 500,
                "total": 500,
                "url": "http://u:secret@127.0.0.1:8090/v1",
                "status": "ok"
            }
        },
        "daily": { "current": null, "last": null },
        "recent": [{
            "id": 7,
            "kind": "judge",
            "started_at": "2026-12-16T02:00:00Z",
            "finished_at": "2026-12-16T03:00:00Z",
            "updated_at": "2026-12-16T03:00:00Z",
            "done": 500,
            "total": 500,
            "url": "http://u:secret@127.0.0.1:8090/v1",
            "status": "ok"
        }],
        "mirror": {
            "pdfs_stored": 420000,
            "pdfs_bytes": 1280000000000_i64,
            "texts_ok": 410000,
            "texts_empty": 8500,
            "texts_failed": 1500,
            "last_target_wanted": 430000,
            "last_run_at": "2026-12-15T06:00:00Z"
        }
    }))));
    // First request uses a 2-party barrier across /api/v1/overview and /api/v1/runs:
    // if they are fetched sequentially rather than in parallel, the barrier times out.
    let barrier: Arc<Mutex<Option<Arc<tokio::sync::Barrier>>>> =
        Arc::new(Mutex::new(Some(Arc::new(tokio::sync::Barrier::new(2)))));

    let b_ov = Arc::clone(&barrier);
    let b_ru = Arc::clone(&barrier);
    let m_ru = Arc::clone(&runs_mode);
    let mock_app = Router::new()
        .route(
            "/api/v1/overview",
            get(move || {
                let b = Arc::clone(&b_ov);
                async move {
                    let bar = b.lock().unwrap().clone();
                    if let Some(bar) = bar {
                        tokio::time::timeout(Duration::from_secs(2), bar.wait())
                            .await
                            .expect("overview and runs must be fetched in parallel");
                    }
                    (
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
                        sample_overview_json().to_string(),
                    )
                        .into_response()
                }
            }),
        )
        .route(
            "/api/v1/runs",
            get(move || {
                let b = Arc::clone(&b_ru);
                let mode = Arc::clone(&m_ru);
                async move {
                    let bar = b.lock().unwrap().clone();
                    if let Some(bar) = bar {
                        tokio::time::timeout(Duration::from_secs(2), bar.wait())
                            .await
                            .expect("overview and runs must be fetched in parallel");
                    }
                    let cur = mode.lock().unwrap().clone();
                    match cur {
                        MockMode::Ok(v) => (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
                            v.to_string(),
                        )
                            .into_response(),
                        MockMode::StatusJson(st, v) => (
                            st,
                            [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
                            v.to_string(),
                        )
                            .into_response(),
                        MockMode::StatusText(st, t) => {
                            (st, [(header::CONTENT_TYPE, "text/plain; charset=utf-8")], t)
                                .into_response()
                        }
                        _ => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
                    }
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, mock_app).await.unwrap() });

    let base = start_server(&svc, vec![], Some(mock_url)).await;
    let client = reqwest::Client::new();

    // 1. Parallel fetch succeeds: runs populated, runs_note null, credentials stripped.
    let resp = client
        .get(format!("{base}/research.json"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let data: Value = resp.json().await.unwrap();
    assert!(data["runs_note"].is_null());
    assert_eq!(data["runs"]["judge"]["last"]["done"], 500);
    assert_eq!(
        data["runs"]["judge"]["last"]["url"],
        "http://127.0.0.1:8090/v1"
    );
    assert!(!data.to_string().contains("u:secret"));
    assert_eq!(data["runs"]["mirror"]["pdfs_stored"], 420000);
    assert_eq!(data["runs"]["mirror"]["last_target_wanted"], 430000);

    // Disable barrier for the degradation checks below.
    *barrier.lock().unwrap() = None;

    // 2. Older researcher returning 404 unknown_route JSON -> 200 OK with runs: null + note.
    *runs_mode.lock().unwrap() = MockMode::StatusJson(
        StatusCode::NOT_FOUND,
        json!({
            "api_version": 1,
            "error": { "code": "unknown_route", "message": "unknown API route: /api/v1/runs" }
        }),
    );
    let r_json: Value = client
        .get(format!("{base}/research.json"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(r_json["runs"].is_null());
    assert_eq!(
        r_json["runs_note"],
        "Run status requires a newer researcher serve."
    );
    let r_html = client.get(format!("{base}/research")).send().await.unwrap();
    assert_eq!(r_html.status(), StatusCode::OK);
    assert_eq!(
        r_html
            .headers()
            .get("content-security-policy")
            .and_then(|v| v.to_str().ok()),
        Some(CSP)
    );
    let html_body = r_html.text().await.unwrap();
    assert!(
        html_body.contains("Run status requires a newer researcher serve."),
        "{html_body}"
    );

    // 3. Pre-P1 non-JSON plain-text 404 -> 200 OK with runs: null + same muted note.
    *runs_mode.lock().unwrap() = MockMode::StatusText(StatusCode::NOT_FOUND, "not found\n".into());
    let r_plain = client
        .get(format!("{base}/research.json"))
        .send()
        .await
        .unwrap();
    assert_eq!(r_plain.status(), StatusCode::OK);
    let r_plain_json: Value = r_plain.json().await.unwrap();
    assert!(r_plain_json["runs"].is_null());
    assert_eq!(
        r_plain_json["runs_note"],
        "Run status requires a newer researcher serve."
    );

    // 4. Optional /api/v1/runs transient 503 -> 200 OK with runs: null + unavailable note.
    *runs_mode.lock().unwrap() = MockMode::StatusJson(
        StatusCode::SERVICE_UNAVAILABLE,
        json!({
            "api_version": 1,
            "error": { "code": "busy", "message": "database is busy" }
        }),
    );
    let r_busy = client
        .get(format!("{base}/research.json"))
        .send()
        .await
        .unwrap();
    assert_eq!(r_busy.status(), StatusCode::OK);
    let r_busy_json: Value = r_busy.json().await.unwrap();
    assert!(r_busy_json["runs"].is_null());
    assert_eq!(
        r_busy_json["runs_note"],
        "Run status is temporarily unavailable."
    );
}
