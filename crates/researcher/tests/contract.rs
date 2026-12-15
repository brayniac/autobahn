//! `match post` and `match feedback` against the real autobahn server.
//!
//! The server of this repository runs in this process on an in-memory
//! database, with its real router and bearer-token check. These tests cover
//! the four tools the client calls (`create_task`, `get_task`,
//! `search_tasks`, `update_task`); `tests/autobahn.rs` covers the failures a
//! real server does not produce on request, with a fake one that answers
//! from captured responses.

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;

use autobahn_server::api;
use autobahn_server::service::Service;
use chrono::{DateTime, NaiveDate, TimeDelta, TimeZone, Utc};
use researcher::autobahn::{CallError, Client, sse_messages};
use researcher::db::Db;
use researcher::post::{self, FeedbackReport, PostPlan, PostReport};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// A server with the project NET, which `lead/claude-code` and
/// `lead/finder` (the research tool's actor) can see, and the project
/// HIDDEN of a customer neither belongs to.
struct Server {
    rt: tokio::runtime::Runtime,
    svc: Service,
    url: String,
    lead: String,
    finder: String,
}

impl Server {
    fn start() -> Server {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (svc, url, lead, finder) = rt.block_on(async {
            let svc = Service::open("sqlite::memory:").await.unwrap();
            let app = api::router(
                svc.clone(),
                api::Config {
                    allowed_hosts: vec![],
                    metrics_exclude_projects: vec![],
                    ui_exclude_projects: vec![],
                },
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            for (user, customer, project) in
                [("lead", "example", "NET"), ("other", "elsewhere", "HIDDEN")]
            {
                let actor = svc.create_user(user, user, false).await.unwrap();
                svc.create_customer(None, customer, customer).await.unwrap();
                svc.add_member(customer, user).await.unwrap();
                svc.create_project(&actor, customer, project, project, "", None)
                    .await
                    .unwrap();
            }
            let (_, lead) = svc
                .create_token("lead", Some("claude-code"), "")
                .await
                .unwrap();
            let (_, finder) = svc.create_token("lead", Some("finder"), "").await.unwrap();
            (svc, url, lead, finder)
        });
        Server {
            rt,
            svc,
            url,
            lead,
            finder,
        }
    }

    fn finder(&self) -> Client {
        Client::connect(&self.url, &self.finder).unwrap()
    }

    /// Call a tool as the lead.
    fn lead(&self, tool: &str, arguments: Value) -> Value {
        Client::connect(&self.url, &self.lead)
            .unwrap()
            .call(tool, arguments)
            .unwrap()
    }

    /// The task's fields, as `get_task` returns them to the lead.
    fn task(&self, task_ref: &str) -> Value {
        self.lead("get_task", json!({"task": task_ref}))["task"].clone()
    }

    /// Number of tasks in NET, whatever their state.
    fn count(&self) -> usize {
        self.lead(
            "search_tasks",
            json!({"project": "NET", "open_only": false}),
        )["items"]
            .as_array()
            .unwrap()
            .len()
    }

    /// Answer a flag as its body asks: replace the labels, then complete.
    fn answer(&self, task_ref: &str, label: &str, summary: &str) {
        self.lead(
            "update_task",
            json!({"task": task_ref, "labels": [label, "research-flag"]}),
        );
        self.lead("claim_task", json!({"task": task_ref}));
        self.lead(
            "complete_task",
            json!({"task": task_ref, "summary": summary}),
        );
    }
}

/// A researcher database.
struct Finder {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

impl Finder {
    fn new() -> Finder {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("r.db");
        Db::open(&path).unwrap();
        Finder { _dir: dir, path }
    }

    fn conn(&self) -> Connection {
        Connection::open(&self.path).unwrap()
    }

    /// A paper judged `verdict` for the profile `paging` and digested.
    fn flag(&self, id: &str, verdict: &str) {
        let c = self.conn();
        c.execute(
            "INSERT OR IGNORE INTO papers (id, datestamp, submitted, title, abstract, harvested_at)
             VALUES (?1, '2026-12-10', '2026-12-10T10:00:00Z', ?2, 'We study offset paging.', 'x')",
            params![id, format!("A paper on paging, {id}")],
        )
        .unwrap();
        c.execute(
            "INSERT OR REPLACE INTO judgements (paper_id, profile, model, prompt, verdict, matches, reason, secs, judged_at, mechanism)
             VALUES (?1, 'paging', 'm', 'hash1', ?2, '[]', 'r', 1, '2026-12-15T00:00:00Z', 'x')",
            params![id, verdict],
        )
        .unwrap();
        c.execute(
            "INSERT INTO digested (paper_id, profile, verdict, digest) VALUES (?1, 'paging', ?2, '2026-12-15')
             ON CONFLICT (paper_id, profile) DO UPDATE SET verdict = excluded.verdict",
            params![id, verdict],
        )
        .unwrap();
    }

    /// `match post`, `hour` hours after the first run: a row attempted less
    /// than 30 minutes before is not tried again.
    fn post(&self, server: &Server, hour: i64) -> PostReport {
        let plan = PostPlan {
            post_from: NaiveDate::from_ymd_opt(2026, 12, 15).unwrap(),
            projects: BTreeMap::from([("paging".to_string(), "NET".to_string())]),
            prompts: BTreeMap::from([("paging".to_string(), "hash1".to_string())]),
            model: "m".to_string(),
            skip_old: false,
            dry_run: false,
        };
        let now = t0() + TimeDelta::hours(hour);
        let mut db = Db::open(&self.path).unwrap();
        let r = post::run_post(&mut db, || Ok(server.finder()), &plan, || now).unwrap();
        assert_eq!(r.failed, 0, "a call failed");
        r
    }

    fn feedback(&self, server: &Server) -> FeedbackReport {
        let mut db = Db::open(&self.path).unwrap();
        post::run_feedback(&mut db, &mut server.finder(), t0()).unwrap()
    }

    fn task_ref(&self, id: &str) -> Option<String> {
        post::posted_task(&Db::open(&self.path).unwrap(), id, "paging")
            .unwrap()
            .flatten()
    }

    fn set_task_ref(&self, id: &str, task_ref: Option<&str>) {
        self.conn()
            .execute(
                "UPDATE posted SET task_ref = ?2 WHERE paper_id = ?1",
                params![id, task_ref],
            )
            .unwrap();
    }

    /// (source, answer, reason) of the answer recorded under `task_ref`.
    fn answer(&self, task_ref: &str) -> Option<(String, String, Option<String>)> {
        self.conn()
            .query_row(
                "SELECT source, answer, reason FROM feedback WHERE task_ref = ?1",
                params![task_ref],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map(Some)
            .or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                e => Err(e),
            })
            .unwrap()
    }
}

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 16, 6, 0, 0).unwrap()
}

/// `create_task`: every argument the tool sends is stored as sent.
#[test]
fn a_flag_becomes_a_task() {
    let (server, finder) = (Server::start(), Finder::new());
    finder.flag("2612.00001", "weak");
    finder.flag("2612.00002", "strong");
    assert_eq!(finder.post(&server, 0).created, 2);
    let weak = server.task(&finder.task_ref("2612.00001").unwrap());
    assert_eq!(weak["project"], "NET");
    assert_eq!(weak["title"], "research: A paper on paging, 2612.00001");
    assert!(
        weak["body"]
            .as_str()
            .unwrap()
            .contains("https://arxiv.org/abs/2612.00001\n")
    );
    assert_eq!(weak["acceptance"], post::ACCEPTANCE);
    assert_eq!(weak["state"], "backlog");
    assert_eq!(weak["priority"], 3);
    assert_eq!(weak["labels"], json!(["research-flag", "research-paging"]));
    assert_eq!(weak["proposed"], false);
    let strong = server.task(&finder.task_ref("2612.00002").unwrap());
    assert_eq!(strong["state"], "backlog");
    assert_eq!(strong["priority"], 2);
    assert_eq!(finder.post(&server, 1).created, 0);
    assert_eq!(server.count(), 2);
}

/// `search_tasks`: a task whose ref was lost is found by its arXiv id, also
/// once the lead has relabelled and completed it, and not duplicated.
#[test]
fn a_lost_task_is_found_again() {
    let (server, finder) = (Server::start(), Finder::new());
    finder.flag("2612.00001", "weak");
    // Its id starts with the first one's.
    finder.flag("2612.000011", "weak");
    finder.post(&server, 0);
    let (a, b) = (
        finder.task_ref("2612.00001").unwrap(),
        finder.task_ref("2612.000011").unwrap(),
    );
    server.answer(&a, "relevant", "Bears on paging.");
    assert_eq!(server.task(&b)["state"], "backlog");
    finder.set_task_ref("2612.00001", None);
    finder.set_task_ref("2612.000011", None);
    let r = finder.post(&server, 1);
    assert_eq!((r.created, r.recovered), (0, 2));
    assert_eq!(finder.task_ref("2612.00001"), Some(a));
    assert_eq!(finder.task_ref("2612.000011"), Some(b));
    assert_eq!(server.count(), 2);
}

/// `update_task`: a weak flag that turns strong raises its task's priority
/// and changes nothing else.
#[test]
fn a_raise_changes_the_priority_only() {
    let (server, finder) = (Server::start(), Finder::new());
    finder.flag("2612.00001", "weak");
    finder.post(&server, 0);
    let task_ref = finder.task_ref("2612.00001").unwrap();
    let before = server.task(&task_ref);
    finder.flag("2612.00001", "strong");
    let r = finder.post(&server, 1);
    assert_eq!((r.created, r.raised), (0, 1));
    let after = server.task(&task_ref);
    assert_eq!(
        (&before["priority"], &after["priority"]),
        (&json!(3), &json!(2))
    );
    for field in ["title", "body", "acceptance", "state", "labels", "proposed"] {
        assert_eq!(before[field], after[field], "{field}");
    }
}

/// `get_task`: the history of a completed and of a canceled task gives the
/// answer, its author and its reason.
#[test]
fn answers_are_read_back() {
    let (server, finder) = (Server::start(), Finder::new());
    let ids = ["2612.00001", "2612.00002", "2612.00003", "2612.00004"];
    for id in ids {
        finder.flag(id, "weak");
    }
    finder.post(&server, 0);
    let refs = ids.map(|id| finder.task_ref(id).unwrap());
    server.answer(&refs[0], "relevant", "Bears on paging.");
    server.answer(&refs[1], "not-relevant", "Acts at the scheduler.");
    server.lead("update_task", json!({"task": refs[2], "state": "canceled"}));
    assert_eq!(server.task(&refs[3])["state"], "backlog");
    let f = finder.feedback(&server);
    assert_eq!(
        (f.read, f.relevant, f.not_relevant, f.none, f.open, f.failed),
        (4, 1, 1, 1, 1, 0)
    );
    let row = |answer: &str, reason: Option<&str>| {
        Some((
            "lead/claude-code".to_string(),
            answer.to_string(),
            reason.map(str::to_string),
        ))
    };
    assert_eq!(
        finder.answer(&refs[0]),
        row("relevant", Some("Bears on paging."))
    );
    assert_eq!(
        finder.answer(&refs[1]),
        row("not-relevant", Some("Acts at the scheduler."))
    );
    assert_eq!(finder.answer(&refs[2]), row("none", None));
    assert_eq!(finder.answer(&refs[3]), None);
}

/// `match feedback` treats a backlog flag as open and reads it again until it
/// is done or canceled.
#[test]
fn a_backlog_flag_is_counted_as_open() {
    let (server, finder) = (Server::start(), Finder::new());
    finder.flag("2612.00001", "weak");
    assert_eq!(finder.post(&server, 0).created, 1);
    let task_ref = finder.task_ref("2612.00001").unwrap();
    let task = server.task(&task_ref);
    assert_eq!(
        (&task["state"], &task["proposed"]),
        (&json!("backlog"), &json!(false))
    );
    let f = finder.feedback(&server);
    assert_eq!(
        (f.read, f.relevant, f.not_relevant, f.none, f.open, f.failed),
        (1, 0, 0, 0, 1, 0)
    );
    assert_eq!(finder.answer(&task_ref), None);
    // Still open on the next run: nothing was recorded in feedback.
    let f = finder.feedback(&server);
    assert_eq!((f.read, f.open, f.failed), (1, 1, 0));
}

/// A held actor's flags are created proposed, in backlog, and can still be
/// read and raised.
#[test]
fn a_held_actors_flag_is_proposed() {
    let (server, finder) = (Server::start(), Finder::new());
    server
        .rt
        .block_on(server.svc.set_actor_intake("lead", Some("finder"), "held"))
        .unwrap();
    finder.flag("2612.00001", "weak");
    assert_eq!(finder.post(&server, 0).created, 1);
    let task_ref = finder.task_ref("2612.00001").unwrap();
    let t = server.task(&task_ref);
    assert_eq!(
        (&t["state"], &t["proposed"]),
        (&json!("backlog"), &json!(true))
    );
    let f = finder.feedback(&server);
    assert_eq!((f.read, f.open), (1, 1));
    finder.flag("2612.00001", "strong");
    assert_eq!(finder.post(&server, 1).raised, 1);
    let t = server.task(&task_ref);
    assert_eq!((&t["priority"], &t["proposed"]), (&json!(2), &json!(true)));
}

/// The server's `not found` is recognised: a task missing from a project the
/// actor can see is recorded as no answer, and one in a project it cannot
/// see is a failure to try again.
#[test]
fn not_found_is_told_apart_by_the_project() {
    let (server, finder) = (Server::start(), Finder::new());
    finder.flag("2612.00001", "weak");
    finder.flag("2612.00002", "weak");
    finder.post(&server, 0);
    finder.set_task_ref("2612.00001", Some("NET-999"));
    finder.set_task_ref("2612.00002", Some("HIDDEN-1"));
    let f = finder.feedback(&server);
    assert_eq!((f.read, f.missing, f.failed), (0, 1, 1));
    assert_eq!(
        finder.answer("NET-999"),
        Some((post::MISSING_SOURCE.to_string(), "none".to_string(), None))
    );
    assert_eq!(finder.answer("HIDDEN-1"), None);
}

#[test]
fn a_wrong_token_is_unreachable() {
    let server = Server::start();
    match Client::connect(&server.url, "ab_nope") {
        Err(CallError::Unreachable(e)) => assert!(format!("{e:#}").contains("401"), "{e:#}"),
        Err(e) => panic!("{e:?}"),
        Ok(_) => panic!("connected with a wrong token"),
    }
}

/// The captured responses `tests/autobahn.rs` answers from still have the
/// server's shape: every field of a captured result is in the result the
/// server returns now, with the same JSON type.
#[test]
fn the_captured_fixtures_match_the_server() {
    let server = Server::start();
    let mut finder = server.finder();
    let created = finder
        .call(
            "create_task",
            json!({
                "project": "NET", "title": "research: x", "body": "2612.99901",
                "acceptance": "a", "priority": 3, "state": "ready",
                "labels": ["research-flag", "research-test"],
            }),
        )
        .unwrap();
    let task_ref = created["ref"].as_str().unwrap().to_string();
    same_shape("create_task.sse", &created);
    let ready = finder.call("get_task", json!({"task": task_ref})).unwrap();
    same_shape("get_task_ready.sse", &ready);
    let found = finder
        .call(
            "search_tasks",
            json!({"project": "NET", "query": "2612.99901", "open_only": false, "detail": "full"}),
        )
        .unwrap();
    same_shape("search_tasks.sse", &found);
    let updated = finder
        .call(
            "update_task",
            json!({"task": task_ref, "labels": ["relevant", "research-flag"]}),
        )
        .unwrap();
    same_shape("update_labels.sse", &updated);
    server.lead("claim_task", json!({"task": task_ref}));
    server.lead("complete_task", json!({"task": task_ref, "summary": "s"}));
    let done = finder.call("get_task", json!({"task": task_ref})).unwrap();
    same_shape("get_task_done_relevant.sse", &done);
}

fn same_shape(fixture: &str, live: &Value) {
    let text = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/autobahn")
            .join(fixture),
    )
    .unwrap();
    let captured = &sse_messages(&text).unwrap()[0]["result"]["structuredContent"];
    compare(fixture, captured, live);
}

/// Arrays are compared by their first elements, except `history`, whose
/// events are matched by kind.
fn compare(at: &str, captured: &Value, live: &Value) {
    match (captured, live) {
        (Value::Object(c), Value::Object(l)) => {
            for (k, v) in c {
                let Some(now) = l.get(k) else {
                    panic!("{at}.{k} is in the capture and not in the server's result: {live}")
                };
                if k == "history" {
                    for event in v.as_array().unwrap() {
                        let kind = &event["kind"];
                        let now = now.as_array().unwrap().iter().find(|e| e["kind"] == *kind);
                        let now = now.unwrap_or_else(|| panic!("{at}: no {kind} event: {live}"));
                        compare(&format!("{at}.history[{kind}]"), event, now);
                    }
                } else {
                    compare(&format!("{at}.{k}"), v, now);
                }
            }
        }
        (Value::Array(c), Value::Array(l)) => {
            if let Some(c) = c.first() {
                let l = l.first().unwrap_or_else(|| panic!("{at} is empty now"));
                compare(&format!("{at}[0]"), c, l);
            }
        }
        // A field that is null on either side has no type to compare.
        (Value::Null, _) | (_, Value::Null) => {}
        _ => assert_eq!(
            std::mem::discriminant(captured),
            std::mem::discriminant(live),
            "{at}: {captured} was captured, the server returns {live}"
        ),
    }
}
