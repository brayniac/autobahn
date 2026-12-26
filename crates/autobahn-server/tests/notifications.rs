//! Push notifications (AB-2530): one notification per ask, coalescing on a
//! project within 2 minutes, delivery with a stub command (a script that
//! writes its stdin to a file) and a local HTTP listener, the retry
//! schedule on a manual clock, the failed state after the last retry, the
//! minimal payload, the unsent state with no delivery configured, no shell
//! around the command, and rows drained after the database is reopened.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};

use autobahn_server::clock::Clock;
use autobahn_server::model::{Actor, TaskState};
use autobahn_server::notify::{self, DrainReport, NotifyConfig};
use autobahn_server::service::notifications::{
    COALESCE_MS, Notification, PayloadMode, QUESTION_EXCERPT_CHARS,
};
use autobahn_server::service::questions::{NewQuestion, QuestionOption};
use autobahn_server::service::{NewTask, Service};

/// 2026-12-25T00:00:00Z.
const T0: i64 = 1_798_156_800_000;
const MIN: i64 = 60_000;

struct World {
    svc: Service,
    clock: Clock,
    alice: Actor,
    lead: Actor,
    dir: tempfile::TempDir,
}

async fn open(url: &str, clock: &Clock) -> Service {
    Service::open_with_clock(url, clock.clone()).await.unwrap()
}

async fn seed(svc: &Service) -> (Actor, Actor) {
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    let (lead, _) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.create_project(&alice, "acme", "WEB", "Web", "", None)
        .await
        .unwrap();
    svc.create_project(&alice, "acme", "API", "Api", "", None)
        .await
        .unwrap();
    (alice, lead)
}

async fn world() -> World {
    let clock = Clock::manual(T0);
    let svc = open("sqlite::memory:", &clock).await;
    let (alice, lead) = seed(&svc).await;
    World {
        svc,
        clock,
        alice,
        lead,
        dir: tempfile::tempdir().unwrap(),
    }
}

async fn task(svc: &Service, alice: &Actor, project: &str, title: &str) -> String {
    svc.create_task(
        alice,
        NewTask {
            project: project.into(),
            title: title.into(),
            state: Some(TaskState::Ready),
            ..Default::default()
        },
    )
    .await
    .unwrap()
    .reference
}

fn opt(id: &str) -> QuestionOption {
    QuestionOption {
        id: id.into(),
        label: format!("Option {id}"),
        detail: Some("detail never sent".into()),
    }
}

fn question(text: &str) -> NewQuestion {
    NewQuestion {
        question: text.into(),
        context: Some("SECRET context never sent".into()),
        options: vec![opt("a"), opt("b")],
        recommendation: "b".into(),
        ..Default::default()
    }
}

async fn ask(svc: &Service, lead: &Actor, task: &str, text: &str) -> String {
    svc.ask_owner(lead, task, &question(text))
        .await
        .unwrap()
        .question
        .id
}

/// A script in `dir` named `name` that appends its stdin, then a newline,
/// to `out`, and exits with `code`.
fn script(dir: &Path, name: &str, out: &Path, code: i32) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(
        &path,
        format!(
            "#!/bin/sh\ncat >> '{0}'\necho >> '{0}'\nexit {code}\n",
            out.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// The JSON payloads the stub command received, in order.
fn received(out: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(out)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn command(path: &Path) -> NotifyConfig {
    NotifyConfig {
        command: Some(path.to_path_buf()),
        ..Default::default()
    }
}

async fn all(svc: &Service) -> Vec<Notification> {
    svc.notifications(100).await.unwrap()
}

/// A local HTTP listener that records each POST body and answers with the
/// status in `status`.
struct Listener {
    url: String,
    status: Arc<AtomicU16>,
    bodies: Arc<Mutex<Vec<(String, serde_json::Value)>>>,
}

async fn listener() -> Listener {
    use axum::http::{HeaderMap, StatusCode};
    let status = Arc::new(AtomicU16::new(200));
    let bodies: Arc<Mutex<Vec<(String, serde_json::Value)>>> = Arc::default();
    let (s, b) = (status.clone(), bodies.clone());
    let app = axum::Router::new().route(
        "/hook",
        axum::routing::post(move |headers: HeaderMap, body: String| {
            let (s, b) = (s.clone(), b.clone());
            async move {
                let ct = headers
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                b.lock()
                    .unwrap()
                    .push((ct, serde_json::from_str(&body).unwrap()));
                StatusCode::from_u16(s.load(Ordering::SeqCst)).unwrap()
            }
        }),
    );
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(tcp, app).await.unwrap() });
    Listener {
        url: format!("http://{addr}/hook"),
        status,
        bodies,
    }
}

#[tokio::test]
async fn one_notification_per_ask_with_the_full_payload() {
    let w = world().await;
    let t = task(&w.svc, &w.alice, "WEB", "Pick a database").await;
    let long = "x".repeat(QUESTION_EXCERPT_CHARS + 100);
    let id = ask(&w.svc, &w.lead, &t, &long).await;
    // Asking the same open question again returns it and queues nothing.
    ask(&w.svc, &w.lead, &t, &long).await;
    assert_eq!(all(&w.svc).await.len(), 1);

    let out = w.dir.path().join("out.jsonl");
    let mut cfg = command(&script(w.dir.path(), "notify", &out, 0));
    cfg.public_url = Some("https://ab.example".into());

    // Not due inside its coalescing window.
    w.clock.advance(COALESCE_MS - 1);
    assert_eq!(notify::drain(&w.svc, &cfg).await.unwrap().sent, 0);
    assert!(received(&out).is_empty());

    w.clock.advance(1);
    let r = notify::drain(&w.svc, &cfg).await.unwrap();
    assert_eq!(r.sent, 1);
    let got = received(&out);
    assert_eq!(got.len(), 1);
    let p = &got[0];
    assert_eq!(p["kind"], "owner_question");
    assert_eq!(p["project"], "WEB");
    assert_eq!(p["task"], t.as_str());
    assert_eq!(p["title"], "Pick a database");
    assert_eq!(
        p["url"],
        format!("https://ab.example/inbox#{}", id.replace('#', "-"))
    );
    let q = &p["questions"][0];
    assert_eq!(q["id"], id.as_str());
    assert_eq!(q["task"], t.as_str());
    assert_eq!(
        q["question"].as_str().unwrap().chars().count(),
        QUESTION_EXCERPT_CHARS
    );
    assert_eq!(
        q["options"],
        serde_json::json!(["a: Option a", "b: Option b"])
    );
    assert_eq!(q["recommendation"], "b");
    let text = p.to_string();
    assert!(!text.contains("SECRET"), "{text}");
    assert!(!text.contains("detail never sent"), "{text}");

    let n = &all(&w.svc).await[0];
    assert_eq!((n.state.as_str(), n.attempts), ("sent", 1));
    assert_eq!(n.sent_at, Some(T0 + COALESCE_MS));
    assert_eq!(n.delivered, ["command"]);

    // Nothing is sent twice.
    w.clock.advance(60 * MIN);
    assert_eq!(
        notify::drain(&w.svc, &cfg).await.unwrap(),
        DrainReport::default()
    );
    assert_eq!(received(&out).len(), 1);
}

#[tokio::test]
async fn questions_on_one_project_within_two_minutes_are_coalesced() {
    let w = world().await;
    let t1 = task(&w.svc, &w.alice, "WEB", "One").await;
    let t2 = task(&w.svc, &w.alice, "WEB", "Two").await;
    let other = task(&w.svc, &w.alice, "API", "Other project").await;
    let q1 = ask(&w.svc, &w.lead, &t1, "First?").await;
    w.clock.advance(MIN);
    let q2 = ask(&w.svc, &w.lead, &t2, "Second?").await;
    // Another project gets its own notification.
    let q_api = ask(&w.svc, &w.lead, &other, "Elsewhere?").await;
    // Past the first one's window: a new notification.
    w.clock.advance(MIN + 1);
    let q3 = ask(&w.svc, &w.lead, &t1, "Third?").await;
    assert_eq!(all(&w.svc).await.len(), 3);

    let out = w.dir.path().join("out.jsonl");
    let cfg = command(&script(w.dir.path(), "notify", &out, 0));
    // T0 + 2 min + 1: only WEB's first notification is due.
    assert_eq!(notify::drain(&w.svc, &cfg).await.unwrap().sent, 1);
    let got = received(&out);
    let ids: Vec<&str> = got[0]["questions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|q| q["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, [q1.as_str(), q2.as_str()]);
    assert_eq!(got[0]["task"], t1.as_str());
    assert_eq!(got[0]["url"], "/inbox");

    w.clock.advance(2 * MIN);
    assert_eq!(notify::drain(&w.svc, &cfg).await.unwrap().sent, 2);
    let got = received(&out);
    assert_eq!(got.len(), 3);
    let firsts: Vec<&str> = got[1..]
        .iter()
        .map(|p| p["questions"][0]["id"].as_str().unwrap())
        .collect();
    assert_eq!(firsts, [q_api.as_str(), q3.as_str()]);
    assert_eq!(got[1]["project"], "API");
}

#[tokio::test]
async fn a_failing_command_is_retried_at_1_5_and_30_minutes_then_failed() {
    let w = world().await;
    let t = task(&w.svc, &w.alice, "WEB", "T").await;
    ask(&w.svc, &w.lead, &t, "Q?").await;
    let out = w.dir.path().join("out.jsonl");
    let cfg = command(&script(w.dir.path(), "notify", &out, 3));

    w.clock.advance(COALESCE_MS);
    let mut at = T0 + COALESCE_MS;
    for (i, delay) in [MIN, 5 * MIN, 30 * MIN].into_iter().enumerate() {
        let r = notify::drain(&w.svc, &cfg).await.unwrap();
        assert_eq!(r.retrying, 1, "attempt {}", i + 1);
        let n = &all(&w.svc).await[0];
        assert_eq!(n.state, "pending");
        assert_eq!(n.attempts, i as i64 + 1);
        assert_eq!(n.next_at, Some(at + delay));
        assert!(n.error.as_deref().unwrap().contains("exited"), "{n:?}");
        // Not tried again before the delay.
        w.clock.advance(delay - 1);
        assert_eq!(
            notify::drain(&w.svc, &cfg).await.unwrap(),
            DrainReport::default()
        );
        w.clock.advance(1);
        at += delay;
    }
    let r = notify::drain(&w.svc, &cfg).await.unwrap();
    assert_eq!(r.failed, 1);
    let n = &all(&w.svc).await[0];
    assert_eq!((n.state.as_str(), n.attempts), ("failed", 4));
    assert_eq!((n.next_at, n.failed_at), (None, Some(at)));
    assert_eq!(received(&out).len(), 4, "the script ran once per attempt");

    // Listed for the inbox, and nothing more is tried.
    let failed = w.svc.failed_notifications(&w.alice, 0, 10).await.unwrap();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].task.as_deref(), Some(t.as_str()));
    w.clock.advance(24 * 60 * MIN);
    assert_eq!(
        notify::drain(&w.svc, &cfg).await.unwrap(),
        DrainReport::default()
    );
}

#[tokio::test]
async fn the_url_gets_a_json_post_and_2xx_means_sent() {
    let w = world().await;
    let l = listener().await;
    let t = task(&w.svc, &w.alice, "WEB", "T").await;
    ask(&w.svc, &w.lead, &t, "Q?").await;
    let cfg = NotifyConfig {
        url: Some(l.url.clone()),
        ..Default::default()
    };
    l.status.store(500, Ordering::SeqCst);
    w.clock.advance(COALESCE_MS);
    assert_eq!(notify::drain(&w.svc, &cfg).await.unwrap().retrying, 1);
    let n = &all(&w.svc).await[0];
    assert!(n.error.as_deref().unwrap().contains("500"), "{n:?}");

    l.status.store(204, Ordering::SeqCst);
    w.clock.advance(MIN);
    assert_eq!(notify::drain(&w.svc, &cfg).await.unwrap().sent, 1);
    let bodies = l.bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[1].0, "application/json");
    assert_eq!(bodies[1].1["kind"], "owner_question");
    assert_eq!(bodies[1].1["questions"][0]["question"], "Q?");
}

#[tokio::test]
async fn minimal_payload_carries_kind_project_task_and_url_only() {
    let w = world().await;
    let l = listener().await;
    let t = task(&w.svc, &w.alice, "WEB", "Secret title").await;
    let id = ask(&w.svc, &w.lead, &t, "Secret question?").await;
    let out = w.dir.path().join("out.jsonl");
    let cfg = NotifyConfig {
        command: Some(script(w.dir.path(), "notify", &out, 0)),
        url: Some(l.url.clone()),
        public_url: Some("https://ab.example".into()),
        payload: PayloadMode::Minimal,
    };
    w.clock.advance(COALESCE_MS);
    assert_eq!(notify::drain(&w.svc, &cfg).await.unwrap().sent, 1);
    let want = serde_json::json!({
        "kind": "owner_question",
        "project": "WEB",
        "task": t,
        "url": format!("https://ab.example/inbox#{}", id.replace('#', "-")),
    });
    assert_eq!(received(&out), std::slice::from_ref(&want));
    assert_eq!(l.bodies.lock().unwrap()[0].1, want);
}

#[tokio::test]
async fn a_channel_that_took_it_is_not_retried_when_the_other_fails() {
    let w = world().await;
    let l = listener().await;
    let t = task(&w.svc, &w.alice, "WEB", "T").await;
    ask(&w.svc, &w.lead, &t, "Q?").await;
    let out = w.dir.path().join("out.jsonl");
    let cfg = NotifyConfig {
        command: Some(script(w.dir.path(), "notify", &out, 0)),
        url: Some(l.url.clone()),
        ..Default::default()
    };
    l.status.store(503, Ordering::SeqCst);
    w.clock.advance(COALESCE_MS);
    assert_eq!(notify::drain(&w.svc, &cfg).await.unwrap().retrying, 1);
    assert_eq!(all(&w.svc).await[0].delivered, ["command"]);
    l.status.store(200, Ordering::SeqCst);
    w.clock.advance(MIN);
    assert_eq!(notify::drain(&w.svc, &cfg).await.unwrap().sent, 1);
    assert_eq!(received(&out).len(), 1, "the command ran once");
    assert_eq!(l.bodies.lock().unwrap().len(), 2);
    assert_eq!(all(&w.svc).await[0].delivered, ["command", "url"]);
}

#[tokio::test]
async fn with_no_delivery_configured_notifications_are_recorded_only() {
    let w = world().await;
    let t = task(&w.svc, &w.alice, "WEB", "T").await;
    ask(&w.svc, &w.lead, &t, "Q?").await;
    w.clock.advance(COALESCE_MS);
    let r = notify::drain(&w.svc, &NotifyConfig::default())
        .await
        .unwrap();
    assert_eq!(r.unsent, 1);
    let n = &all(&w.svc).await[0];
    assert_eq!(
        (n.state.as_str(), n.attempts, n.next_at),
        ("unsent", 0, None)
    );
    // Turning delivery on later does not send the backlog.
    let out = w.dir.path().join("out.jsonl");
    let cfg = command(&script(w.dir.path(), "notify", &out, 0));
    assert_eq!(
        notify::drain(&w.svc, &cfg).await.unwrap(),
        DrainReport::default()
    );
    assert!(received(&out).is_empty());
}

#[tokio::test]
async fn the_command_runs_without_a_shell() {
    let w = world().await;
    let t = task(&w.svc, &w.alice, "WEB", "T").await;
    ask(&w.svc, &w.lead, &t, "Q?").await;
    let out = w.dir.path().join("out.jsonl");
    // A shell would run `<dir>/notify` (missing) and then `touch`, in the
    // directory below.
    let cwd = std::env::current_dir().unwrap();
    let pwned = cwd.join("ab2530-pwned");
    let path = script(w.dir.path(), "notify;touch ab2530-pwned", &out, 0);
    assert!(path.to_str().unwrap().contains(';'));
    w.clock.advance(COALESCE_MS);
    let r = notify::drain(&w.svc, &command(&path)).await.unwrap();
    let shell_ran = pwned.exists();
    let _ = std::fs::remove_file(&pwned);
    assert!(!shell_ran, "a shell split the command at ';'");
    assert_eq!(r.sent, 1);
    assert_eq!(received(&out).len(), 1);
}

#[tokio::test]
async fn a_missing_command_is_a_failed_attempt() {
    let w = world().await;
    let t = task(&w.svc, &w.alice, "WEB", "T").await;
    ask(&w.svc, &w.lead, &t, "Q?").await;
    w.clock.advance(COALESCE_MS);
    let cfg = command(&w.dir.path().join("does-not-exist"));
    assert_eq!(notify::drain(&w.svc, &cfg).await.unwrap().retrying, 1);
    let n = &all(&w.svc).await[0];
    assert!(
        n.error.as_deref().unwrap().contains("could not run"),
        "{n:?}"
    );
}

#[tokio::test]
async fn a_lead_alert_is_due_at_once_and_not_coalesced() {
    let w = world().await;
    let t = task(&w.svc, &w.alice, "WEB", "Lead keeps dying").await;
    w.svc
        .queue_lead_alert("web", None, "no client can lead WEB")
        .await
        .unwrap();
    w.svc
        .queue_lead_alert("WEB", Some(&t), "second")
        .await
        .unwrap();
    assert!(w.svc.queue_lead_alert("NOPE", None, "x").await.is_err());
    let out = w.dir.path().join("out.jsonl");
    let cfg = command(&script(w.dir.path(), "notify", &out, 0));
    assert_eq!(notify::drain(&w.svc, &cfg).await.unwrap().sent, 2);
    let got = received(&out);
    assert_eq!(got[0]["kind"], "lead_alert");
    assert_eq!(got[0]["alert"], "no client can lead WEB");
    assert_eq!(got[0]["url"], "/inbox");
    assert_eq!(got[0]["task"], serde_json::Value::Null);
    assert_eq!(got[1]["task"], t.as_str());
    assert_eq!(got[1]["title"], "Lead keeps dying");
}

#[tokio::test]
async fn queued_rows_are_drained_after_the_database_is_reopened() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}", dir.path().join("ab.db").display());
    let clock = Clock::manual(T0);
    let svc = open(&url, &clock).await;
    let (alice, lead) = seed(&svc).await;
    let t = task(&svc, &alice, "WEB", "T").await;
    let id = ask(&svc, &lead, &t, "Before the restart?").await;
    svc.pool().close().await;
    drop(svc);

    clock.advance(COALESCE_MS);
    let svc = open(&url, &clock).await;
    let out = dir.path().join("out.jsonl");
    let cfg = command(&script(dir.path(), "notify", &out, 0));
    assert_eq!(notify::drain(&svc, &cfg).await.unwrap().sent, 1);
    assert_eq!(received(&out)[0]["questions"][0]["id"], id.as_str());
}

/// A question short enough to survive the excerpt cut whole: a context
/// wrongly concatenated into the text would be visible here, where the
/// long-question test above truncates it away.
#[tokio::test]
async fn a_short_question_still_carries_no_context() {
    let w = world().await;
    let t = task(&w.svc, &w.alice, "WEB", "Pick a database").await;
    ask(&w.svc, &w.lead, &t, "Short question").await;
    let out = w.dir.path().join("out.jsonl");
    let cfg = command(&script(w.dir.path(), "notify", &out, 0));
    w.clock.advance(COALESCE_MS);
    assert_eq!(notify::drain(&w.svc, &cfg).await.unwrap().sent, 1);
    let got = received(&out);
    assert_eq!(got.len(), 1);
    let q = &got[0]["questions"][0];
    assert_eq!(q["question"], "Short question");
    let text = got[0].to_string();
    assert!(!text.contains("SECRET"), "{text}");
}
