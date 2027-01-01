//! Writes while another connection holds SQLite's write lock (AB-74). The
//! server runs a pool of connections over one database file in WAL mode,
//! so a write that finds the lock taken retries for up to the busy timeout
//! and then fails with SQLITE_BUSY ("database is locked").

use std::sync::Arc;
use std::time::Duration;

use autobahn_server::api;
use autobahn_server::clock::Clock;
use autobahn_server::model::TaskState;
use autobahn_server::service::{LAST_USED_INTERVAL_MS, NewTask, Service, TaskFilter};
use sqlx::ConnectOptions;
use sqlx::sqlite::SqliteConnectOptions;

/// Requests arriving while the lock is held.
const WRITERS: usize = 8;

/// How long the test below holds the write lock: longer than the 5 s busy
/// timeout the server used to have, well inside the 30 s it has now.
const HOLD: Duration = Duration::from_secs(7);

/// The failure AB-74 saw: another connection holds the write lock for
/// longer than the old 5 s busy timeout, and requests arrive meanwhile. In
/// the server's log each failed request was the token's `last_used_at`
/// update, after waiting 5.006 s. With the lock held for [`HOLD`], every
/// request (authenticate, then create_task) must still succeed. Half the
/// tokens were used just before, so their authenticate does not write and
/// their create_task waits for the whole hold.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn requests_wait_out_a_long_write_lock() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("autobahn.db");
    let svc = Arc::new(
        Service::open(&format!("sqlite://{}", path.display()))
            .await
            .unwrap(),
    );
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.create_project(&alice, "acme", "WEB", "Website", "", None)
        .await
        .unwrap();
    let mut tokens = Vec::new();
    for w in 0..WRITERS {
        let (_, t) = svc
            .create_token("alice", Some("claude-code"), &format!("w{w}"))
            .await
            .unwrap();
        tokens.push(t);
    }

    for t in tokens.iter().skip(1).step_by(2) {
        svc.authenticate(t).await.unwrap();
    }

    // A separate connection takes the write lock and keeps it.
    let mut holder = SqliteConnectOptions::new()
        .filename(&path)
        .connect()
        .await
        .unwrap();
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut holder)
        .await
        .unwrap();
    let release = tokio::spawn(async move {
        tokio::time::sleep(HOLD).await;
        sqlx::query("COMMIT").execute(&mut holder).await.unwrap();
    });

    let mut handles = Vec::new();
    for (w, token) in tokens.into_iter().enumerate() {
        let svc = svc.clone();
        handles.push(tokio::spawn(async move {
            let actor = svc.authenticate(&token).await?;
            svc.create_task(
                &actor,
                NewTask {
                    project: "WEB".into(),
                    title: format!("writer {w}"),
                    state: Some(TaskState::Ready),
                    ..Default::default()
                },
            )
            .await
            .map(|_| ())
        }));
    }
    let mut errors = Vec::new();
    for (w, h) in handles.into_iter().enumerate() {
        if let Err(e) = h.await.unwrap() {
            errors.push(format!("writer {w}: {e}"));
        }
    }
    release.await.unwrap();
    assert!(
        errors.is_empty(),
        "{} failed:\n{}",
        errors.len(),
        errors.join("\n")
    );
}

/// AB-98: a request whose write finds the lock held past the busy timeout
/// gets a 503 with `Retry-After`, not a 500, and an MCP tool gets an error
/// text that starts with the not-applied prefix. Once the lock is free the
/// same requests succeed, and the failed `create_task` left no task behind.
#[tokio::test]
async fn busy_database_answers_503_with_retry_after() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("autobahn.db");
    let svc = Service::open_with(
        &format!("sqlite://{}", path.display()),
        Clock::System,
        Duration::from_millis(200),
    )
    .await
    .unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.create_project(&alice, "acme", "WEB", "Website", "", None)
        .await
        .unwrap();
    let (_, token) = svc
        .create_token("alice", Some("claude-code"), "")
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
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let http = reqwest::Client::new();

    let mut holder = SqliteConnectOptions::new()
        .filename(&path)
        .connect()
        .await
        .unwrap();
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut holder)
        .await
        .unwrap();

    // HTTP API: catch_up records its mark with one write.
    let get = || http.get(format!("{base}/api/catchup")).bearer_auth(&token);
    let r = get().send().await.unwrap();
    assert_eq!(r.status().as_u16(), 503, "{}", r.text().await.unwrap());
    assert_eq!(r.headers()["retry-after"], "1");

    // The service error and the tool text.
    let e = svc
        .create_task(
            &alice,
            NewTask {
                project: "WEB".into(),
                title: "blocked".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(e.is_busy(), "{e}");
    assert!(
        e.tool_text().starts_with(autobahn_types::BUSY_NOT_APPLIED),
        "{}",
        e.tool_text()
    );
    // A database error that is not BUSY keeps its 500.
    let other = autobahn_server::error::Error::Db(sqlx::Error::RowNotFound);
    assert!(!other.is_busy());
    assert_eq!(other.status().as_u16(), 500);

    sqlx::query("COMMIT").execute(&mut holder).await.unwrap();
    let r = get().send().await.unwrap();
    assert_eq!(r.status().as_u16(), 200);
    let tasks = svc
        .search_tasks(&alice, &TaskFilter::default())
        .await
        .unwrap();
    assert!(tasks.is_empty(), "{} tasks", tasks.len());
}

/// A request updates its token's `last_used_at` only when the stored value
/// is at least [`LAST_USED_INTERVAL_MS`] old, so most requests do not write.
#[tokio::test]
async fn last_used_is_written_at_most_once_per_interval() {
    let clock = Clock::manual(1_000_000);
    let svc = Service::open_with_clock("sqlite::memory:", clock.clone())
        .await
        .unwrap();
    svc.create_user("alice", "Alice", false).await.unwrap();
    let (_, token) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    let last_used =
        || async { svc.list_tokens(Some("alice"), false).await.unwrap()[0].last_used_at };
    assert_eq!(last_used().await, None);
    svc.authenticate(&token).await.unwrap();
    assert_eq!(last_used().await, Some(1_000_000));
    clock.advance(LAST_USED_INTERVAL_MS - 1);
    svc.authenticate(&token).await.unwrap();
    assert_eq!(last_used().await, Some(1_000_000));
    clock.advance(1);
    svc.authenticate(&token).await.unwrap();
    assert_eq!(last_used().await, Some(1_000_000 + LAST_USED_INTERVAL_MS));
}

/// A failed `last_used_at` write is logged and the request still succeeds.
#[tokio::test]
async fn a_failed_last_used_write_does_not_fail_the_request() {
    let svc = Service::open("sqlite::memory:").await.unwrap();
    svc.create_user("alice", "Alice", false).await.unwrap();
    let (_, token) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    sqlx::query(
        "CREATE TRIGGER no_last_used BEFORE UPDATE OF last_used_at ON tokens \
         BEGIN SELECT RAISE(ABORT, 'refused'); END",
    )
    .execute(svc.pool())
    .await
    .unwrap();
    svc.authenticate(&token).await.unwrap();
    let tokens = svc.list_tokens(Some("alice"), false).await.unwrap();
    assert_eq!(tokens[0].last_used_at, None);
}

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;
