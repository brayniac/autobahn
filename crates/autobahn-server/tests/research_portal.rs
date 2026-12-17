//! Integration tests for the research portal in `autobahn-server` (AB-1230,
//! AB-1232, `docs/research-portal.md` P2a & P2b):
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

    // Verify exclude_projects sent to upstream contains SECRET + ALL rename & merge aliases
    let seen = state.seen_queries.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    let q = &seen[0].1;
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
    assert_eq!(p1["arxiv_url"], "https://arxiv.org/abs/cs/0701001");
    assert_eq!(p1["verdicts"][0]["live_task"]["status"], "missing");
    assert_eq!(p1["verdicts"][0]["live_task"]["canonical_ref"], "OTHER-42");
    assert!(p1["verdicts"][0]["live_task"]["href"].is_null());

    // Paper 3: malformed arXiv ID produces null arxiv_url (never passed through)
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
