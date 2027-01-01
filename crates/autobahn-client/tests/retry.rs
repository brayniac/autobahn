//! Retrying server calls (docs/design.md, "Retrying server calls"): a call
//! that gets no response is retried with backoff until its budget runs out,
//! and a refusal is never retried. The server sits behind a proxy that the
//! tests stop and start again.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use autobahn_client::tracker::{RetryPolicy, Tracker, is_refusal, is_unreachable};
use autobahn_server::api;
use autobahn_server::model::TaskState;
use autobahn_server::service::{NewTask, Service};
use axum::response::IntoResponse;
use serde_json::{Value, json};

/// What the stub saw, and the faults it injects.
#[derive(Default)]
struct Counts {
    /// POSTs to /mcp.
    mcp_posts: AtomicUsize,
    /// POSTs to /mcp carrying a `tools/call`.
    tool_calls: AtomicUsize,
    /// POSTs to /api/attempts.
    attempt_posts: AtomicUsize,
    /// How many of the next tool calls are applied and then answered 503,
    /// as a response lost after the server applied the request.
    lose_responses: AtomicUsize,
    /// How many of the next tool calls and attempt POSTs are answered 500
    /// without reaching the handler, as the `database is locked` 500 from
    /// `authenticate` was.
    fail_500: AtomicUsize,
    /// How many of the next tool calls are answered 503 with `Retry-After`
    /// without reaching the handler, as a busy database answers.
    busy_503: AtomicUsize,
    /// How many of the next tool calls are answered 503 without
    /// `Retry-After`, without reaching the handler.
    plain_503: AtomicUsize,
}

struct Stub {
    _tmp: tempfile::TempDir,
    proxy: proxy::Proxy,
    counts: Arc<Counts>,
    token: String,
    db: std::path::PathBuf,
}

async fn stub() -> Stub {
    stub_with_busy_timeout(autobahn_server::service::BUSY_TIMEOUT).await
}

/// A stub whose server gives up on a held lock after `busy_timeout`.
async fn stub_with_busy_timeout(busy_timeout: Duration) -> Stub {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("db.sqlite");
    let svc = Service::open_with(
        &format!("sqlite://{}", db.display()),
        autobahn_server::clock::Clock::System,
        busy_timeout,
    )
    .await
    .unwrap();
    let admin = svc.create_user("root", "Root", true).await.unwrap();
    svc.create_user("alice", "Alice", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.create_project(&admin, "acme", "WEB", "Website", "", None)
        .await
        .unwrap();
    svc.create_task(
        &admin,
        NewTask {
            project: "WEB".into(),
            title: "First".into(),
            body: "Do it.".into(),
            state: Some(TaskState::Ready),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let (_, token) = svc.create_token("alice", Some("pi"), "").await.unwrap();
    let counts = Arc::new(Counts::default());
    let c = counts.clone();
    let app = api::router(
        svc,
        api::Config {
            allowed_hosts: vec![],
            metrics_exclude_projects: vec![],
            ui_exclude_projects: vec![],
            researcher_url: None,
            researcher_token: None,
            web_auth: None,
        },
    )
    .layer(axum::middleware::from_fn(
        move |req: axum::extract::Request, next: axum::middleware::Next| {
            let c = c.clone();
            async move {
                let path = req.uri().path().to_string();
                let post = req.method() == axum::http::Method::POST;
                let fail_500 = |c: &Counts| {
                    c.fail_500
                        .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                        .is_ok()
                };
                if post && path == "/api/attempts" {
                    c.attempt_posts.fetch_add(1, Ordering::SeqCst);
                    if fail_500(&c) {
                        return axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response();
                    }
                }
                if !(post && path == "/mcp") {
                    return next.run(req).await;
                }
                c.mcp_posts.fetch_add(1, Ordering::SeqCst);
                let (parts, body) = req.into_parts();
                let bytes = axum::body::to_bytes(body, 1 << 20).await.unwrap();
                let tool_call = String::from_utf8_lossy(&bytes).contains("\"tools/call\"");
                let req = axum::extract::Request::from_parts(parts, axum::body::Body::from(bytes));
                if !tool_call {
                    return next.run(req).await;
                }
                c.tool_calls.fetch_add(1, Ordering::SeqCst);
                if fail_500(&c) {
                    return axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
                let take = |n: &AtomicUsize| {
                    n.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                        .is_ok()
                };
                if take(&c.busy_503) {
                    return (
                        axum::http::StatusCode::SERVICE_UNAVAILABLE,
                        [(axum::http::header::RETRY_AFTER, "1")],
                    )
                        .into_response();
                }
                if take(&c.plain_503) {
                    return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                let lose = c
                    .lose_responses
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                    .is_ok();
                let resp = next.run(req).await;
                if lose {
                    // rmcp answers a request with an SSE stream as soon as it
                    // has queued it, before the tool runs (session mode,
                    // `legacy_session_mode`, the default in rmcp 3.11;
                    // `handle_post`). Read the stream to its end, so the
                    // server has applied the call before its response is
                    // lost.
                    let _ = axum::body::to_bytes(resp.into_body(), 1 << 20).await;
                    return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                resp
            }
        },
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Stub {
        _tmp: tmp,
        proxy: proxy::Proxy::start(&upstream).await,
        counts,
        token,
        db,
    }
}

/// Waits from 100 ms doubling to 1 s, for `budget`.
fn fast(budget: Duration) -> RetryPolicy {
    RetryPolicy {
        first_delay: Duration::from_millis(100),
        max_delay: Duration::from_secs(1),
        budget,
    }
}

#[tokio::test]
async fn a_call_made_while_the_server_is_down_succeeds_when_it_comes_back() {
    let s = stub().await;
    let t = Arc::new(Tracker::with_policy(
        &s.proxy.url(),
        &s.token,
        fast(Duration::from_secs(20)),
    ));
    // Connected first, so the call must also notice the connection is gone.
    let _: Value = t.call("whoami", json!({})).await.unwrap();
    s.proxy.stop().await;
    let started = Instant::now();
    let call = {
        let t = t.clone();
        tokio::spawn(async move {
            t.call::<Value>("get_task", json!({ "task": "WEB-1" }))
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        !call.is_finished(),
        "the call ended while the server was down"
    );
    s.proxy.restart().await;
    let v = call.await.unwrap().unwrap();
    assert_eq!(v["task"]["ref"], "WEB-1");
    assert!(started.elapsed() >= Duration::from_millis(1500));
    // Waits of 50-100, 100-200, 200-400, 400-800 and 500-1000 ms cover the
    // 1.5 s outage in four to six retries. A retry loop without waits makes
    // thousands.
    let retries = t.retries();
    assert!((2..=8).contains(&retries), "{retries} retries");
}

#[tokio::test]
async fn a_call_fails_as_unreachable_when_the_server_stays_down() {
    let s = stub().await;
    let t = Tracker::with_policy(&s.proxy.url(), &s.token, fast(Duration::from_secs(1)));
    s.proxy.stop().await;
    let started = Instant::now();
    let e = t
        .call::<Value>("get_task", json!({ "task": "WEB-1" }))
        .await
        .unwrap_err();
    let took = started.elapsed();
    assert!(is_unreachable(&e), "{e:#}");
    assert!(!is_refusal(&e));
    let msg = format!("{e:#}");
    assert!(
        msg.contains(&format!("autobahn at {} unreachable for 1.", s.proxy.url())),
        "{msg}"
    );
    assert!(
        took >= Duration::from_secs(1) && took < Duration::from_secs(5),
        "{took:?}"
    );
    // The same for the HTTP API.
    let e = t
        .post::<Value>("/api/attempts", &json!({}))
        .await
        .unwrap_err();
    assert!(is_unreachable(&e), "{e:#}");
}

#[tokio::test]
async fn a_tool_error_is_not_retried() {
    let s = stub().await;
    let t = Tracker::with_policy(&s.proxy.url(), &s.token, fast(Duration::from_secs(20)));
    let e = t
        .call::<Value>("get_task", json!({ "task": "WEB-999" }))
        .await
        .unwrap_err();
    assert!(is_refusal(&e), "{e:#}");
    assert_eq!(s.counts.tool_calls.load(Ordering::SeqCst), 1);
    assert_eq!(t.retries(), 0);
}

#[tokio::test]
async fn a_4xx_is_not_retried() {
    let s = stub().await;
    let t = Tracker::with_policy(&s.proxy.url(), &s.token, fast(Duration::from_secs(20)));
    let e = t
        .post::<Value>("/api/attempts", &json!({ "not": "an attempt" }))
        .await
        .unwrap_err();
    let r = e
        .downcast_ref::<autobahn_client::tracker::PostRejected>()
        .unwrap_or_else(|| panic!("{e:#}"));
    assert!(r.status.is_client_error(), "{}", r.status);
    assert_eq!(s.counts.attempt_posts.load(Ordering::SeqCst), 1);
    // A token the server does not know: refused at connect, with one POST.
    let bad = Tracker::with_policy(&s.proxy.url(), "not-a-token", fast(Duration::from_secs(20)));
    let before = s.counts.mcp_posts.load(Ordering::SeqCst);
    let started = Instant::now();
    let e = bad.call::<Value>("whoami", json!({})).await.unwrap_err();
    assert!(!is_unreachable(&e), "{e:#}");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(s.counts.mcp_posts.load(Ordering::SeqCst) - before, 1);
    assert_eq!(t.retries() + bad.retries(), 0);
}

#[tokio::test]
async fn a_500_is_not_retried() {
    let s = stub().await;
    let t = Tracker::with_policy(&s.proxy.url(), &s.token, fast(Duration::from_secs(20)));
    let _: Value = t.call("whoami", json!({})).await.unwrap();
    s.counts.tool_calls.store(0, Ordering::SeqCst);
    s.counts.fail_500.store(1, Ordering::SeqCst);
    let started = Instant::now();
    let e = t
        .call::<Value>("get_task", json!({ "task": "WEB-1" }))
        .await
        .unwrap_err();
    assert!(!is_unreachable(&e), "{e:#}");
    assert!(started.elapsed() < Duration::from_secs(5), "{e:#}");
    assert_eq!(s.counts.tool_calls.load(Ordering::SeqCst), 1, "{e:#}");
    s.counts.fail_500.store(1, Ordering::SeqCst);
    let e = t
        .post::<Value>("/api/attempts", &json!({ "not": "an attempt" }))
        .await
        .unwrap_err();
    let r = e
        .downcast_ref::<autobahn_client::tracker::PostRejected>()
        .unwrap_or_else(|| panic!("{e:#}"));
    assert_eq!(r.status.as_u16(), 500);
    assert_eq!(s.counts.attempt_posts.load(Ordering::SeqCst), 1);
    assert_eq!(t.retries(), 0);
}

#[tokio::test]
async fn after_a_lost_response_only_a_call_safe_to_repeat_is_sent_again() {
    let s = stub().await;
    let t = Tracker::with_policy(&s.proxy.url(), &s.token, fast(Duration::from_secs(20)));
    let _: Value = t.call("whoami", json!({})).await.unwrap();
    // A read is sent again.
    s.counts.tool_calls.store(0, Ordering::SeqCst);
    s.counts.lose_responses.store(1, Ordering::SeqCst);
    let v: Value = t
        .call("get_task", json!({ "task": "WEB-1" }))
        .await
        .unwrap();
    assert_eq!(v["task"]["ref"], "WEB-1");
    assert_eq!(s.counts.tool_calls.load(Ordering::SeqCst), 2);
    // A claim is not: the server applied it, and the error says so.
    s.counts.tool_calls.store(0, Ordering::SeqCst);
    s.counts.lose_responses.store(1, Ordering::SeqCst);
    let e = t
        .call::<Value>("claim_task", json!({ "task": "WEB-1" }))
        .await
        .unwrap_err();
    assert!(format!("{e:#}").contains("not sent again"), "{e:#}");
    assert_eq!(s.counts.tool_calls.load(Ordering::SeqCst), 1);
    let v: Value = t
        .call("get_task", json!({ "task": "WEB-1" }))
        .await
        .unwrap();
    assert_eq!(v["task"]["state"], "in_progress");
}

const NEW_TASK: &str = r#"{"project":"WEB","title":"Retried","state":"ready"}"#;

async fn create_task(t: &Tracker) -> anyhow::Result<Value> {
    t.call(
        "create_task",
        serde_json::from_str::<Value>(NEW_TASK).unwrap(),
    )
    .await
}

async fn task_count(t: &Tracker) -> usize {
    let v: Value = t
        .call("search_tasks", json!({ "project": "WEB" }))
        .await
        .unwrap();
    v["items"].as_array().unwrap().len()
}

/// AB-98: the server holds the write lock past its busy timeout, answers a
/// write tool with the not-applied text, and the client sends the call
/// again until the lock is free. The task is created once.
#[tokio::test]
async fn a_write_refused_for_a_busy_database_is_retried_until_the_lock_is_free() {
    use sqlx::ConnectOptions;
    // A short busy timeout, so a write fails with BUSY while the lock is held.
    let s = stub_with_busy_timeout(Duration::from_millis(500)).await;
    let t = Tracker::with_policy(&s.proxy.url(), &s.token, fast(Duration::from_secs(30)));
    let _: Value = t.call("whoami", json!({})).await.unwrap();
    let before = task_count(&t).await;
    let mut holder = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&s.db)
        .connect()
        .await
        .unwrap();
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut holder)
        .await
        .unwrap();
    s.counts.tool_calls.store(0, Ordering::SeqCst);
    // Hold the lock until the client has sent the call a second time, so at
    // least one try fails with BUSY however slow the run is.
    let counts = s.counts.clone();
    let release = tokio::spawn(async move {
        while counts.tool_calls.load(Ordering::SeqCst) < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        sqlx::query("COMMIT").execute(&mut holder).await.unwrap();
    });
    let v = create_task(&t).await.unwrap_or_else(|e| panic!("{e:#}"));
    release.await.unwrap();
    assert_eq!(v["title"], "Retried");
    // The first try failed with BUSY and was sent again.
    assert!(s.counts.tool_calls.load(Ordering::SeqCst) >= 2);
    assert!(t.retries() >= 1);
    assert_eq!(task_count(&t).await, before + 1);
}

/// A 503 with `Retry-After` was not applied, so a call that is not safe to
/// repeat is sent again. A 503 without it may have come from an
/// intermediary after the server applied the call, so it is not.
#[tokio::test]
async fn a_503_counts_as_not_applied_only_with_retry_after() {
    let s = stub().await;
    let t = Tracker::with_policy(&s.proxy.url(), &s.token, fast(Duration::from_secs(20)));
    let _: Value = t.call("whoami", json!({})).await.unwrap();
    let before = task_count(&t).await;
    s.counts.tool_calls.store(0, Ordering::SeqCst);
    s.counts.busy_503.store(2, Ordering::SeqCst);
    create_task(&t).await.unwrap_or_else(|e| panic!("{e:#}"));
    assert_eq!(s.counts.tool_calls.load(Ordering::SeqCst), 3);
    assert_eq!(t.retries(), 2);
    assert_eq!(task_count(&t).await, before + 1);

    s.counts.tool_calls.store(0, Ordering::SeqCst);
    s.counts.plain_503.store(1, Ordering::SeqCst);
    let e = create_task(&t).await.unwrap_err();
    assert!(format!("{e:#}").contains("not sent again"), "{e:#}");
    assert_eq!(s.counts.tool_calls.load(Ordering::SeqCst), 1);
}

/// A tool error that only quotes the not-applied marker, here in a task
/// reference the server echoes back, is a refusal and is not sent again.
#[tokio::test]
async fn a_tool_error_quoting_the_busy_marker_is_not_retried() {
    let s = stub().await;
    let t = Tracker::with_policy(&s.proxy.url(), &s.token, fast(Duration::from_secs(20)));
    let _: Value = t.call("whoami", json!({})).await.unwrap();
    s.counts.tool_calls.store(0, Ordering::SeqCst);
    let started = Instant::now();
    let e = t
        .call::<Value>(
            "claim_task",
            json!({ "task": format!("{} WEB-1", autobahn_types::BUSY_NOT_APPLIED) }),
        )
        .await
        .unwrap_err();
    assert!(is_refusal(&e), "{e:#}");
    assert!(
        format!("{e:#}").contains(autobahn_types::BUSY_NOT_APPLIED),
        "{e:#}"
    );
    assert!(started.elapsed() < Duration::from_secs(5), "{e:#}");
    assert_eq!(s.counts.tool_calls.load(Ordering::SeqCst), 1);
    assert_eq!(t.retries(), 0);
}

/// A second server over `db`, as the server process is after a restart:
/// it has none of the first one's MCP sessions. Returns its URL, a count of
/// the `initialize` requests it gets and a count of its 404 answers.
async fn restarted_server(db: &std::path::Path) -> (String, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let svc = Service::open(&format!("sqlite://{}", db.display()))
        .await
        .unwrap();
    let inits = Arc::new(AtomicUsize::new(0));
    let not_found = Arc::new(AtomicUsize::new(0));
    let (n, nf) = (inits.clone(), not_found.clone());
    let app = api::router(
        svc,
        api::Config {
            allowed_hosts: vec![],
            metrics_exclude_projects: vec![],
            ui_exclude_projects: vec![],
            researcher_url: None,
            researcher_token: None,
            web_auth: None,
        },
    )
    .layer(axum::middleware::from_fn(
        move |req: axum::extract::Request, next: axum::middleware::Next| {
            let (n, nf) = (n.clone(), nf.clone());
            async move {
                let (parts, body) = req.into_parts();
                let bytes = axum::body::to_bytes(body, 1 << 20).await.unwrap();
                if String::from_utf8_lossy(&bytes).contains("\"initialize\"") {
                    n.fetch_add(1, Ordering::SeqCst);
                }
                let resp = next
                    .run(axum::extract::Request::from_parts(
                        parts,
                        axum::body::Body::from(bytes),
                    ))
                    .await;
                if resp.status() == axum::http::StatusCode::NOT_FOUND {
                    nf.fetch_add(1, Ordering::SeqCst);
                }
                resp
            }
        },
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, inits, not_found)
}

/// AB-100: the server restarts between two calls on one connection. The
/// new process does not know the tracker's MCP session, answers its next
/// request 404; rmcp's transport initializes a new session and re-sends the
/// request, so the call succeeds, one that is not safe to repeat included.
#[tokio::test]
async fn calls_across_a_server_restart_that_loses_the_session_succeed() {
    let s = stub().await;
    let t = Tracker::with_policy(&s.proxy.url(), &s.token, fast(Duration::from_secs(20)));
    let _: Value = t.call("whoami", json!({})).await.unwrap();
    s.proxy.stop().await;
    let (url, inits, not_found) = restarted_server(&s.db).await;
    s.proxy.restart_to(&url).await;
    let v: Value = t
        .call("get_task", json!({ "task": "WEB-1" }))
        .await
        .unwrap_or_else(|e| panic!("{e:#}"));
    assert_eq!(v["task"]["ref"], "WEB-1");
    // The old session was sent to the new server and refused.
    assert!(not_found.load(Ordering::SeqCst) >= 1, "no 404");
    assert_eq!(inits.load(Ordering::SeqCst), 1, "no new session was made");
    let v: Value = t
        .call("claim_task", json!({ "task": "WEB-1" }))
        .await
        .unwrap_or_else(|e| panic!("{e:#}"));
    assert_eq!(v["task"]["state"], "in_progress", "{v}");
    assert_eq!(inits.load(Ordering::SeqCst), 1);
}

#[path = "support/proxy.rs"]
mod proxy;

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;
