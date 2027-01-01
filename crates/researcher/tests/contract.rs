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
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// A server with the projects NET and OPS, which `lead/claude-code` and
/// `lead/finder` (the research tool's actor) can see, and the project
/// HIDDEN of a customer neither belongs to.
struct Server {
    rt: tokio::runtime::Runtime,
    /// What serves the connections, apart from `rt`, which runs the
    /// service's database. None while the server is stopped.
    serving: RefCell<Option<tokio::runtime::Runtime>>,
    svc: Service,
    url: String,
    lead: String,
    finder: String,
}

impl Server {
    fn start() -> Server {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (svc, lead, finder) = rt.block_on(async {
            let svc = Service::open("sqlite::memory:").await.unwrap();
            for (user, customer, project) in
                [("lead", "example", "NET"), ("other", "elsewhere", "HIDDEN")]
            {
                let actor = svc.create_user(user, user, false).await.unwrap();
                svc.create_customer(None, customer, customer).await.unwrap();
                svc.add_member(customer, user).await.unwrap();
                svc.create_project(&actor, customer, project, project, "", None)
                    .await
                    .unwrap();
                if user == "lead" {
                    // A project for NET to be merged into.
                    svc.create_project(&actor, customer, "OPS", "OPS", "", None)
                        .await
                        .unwrap();
                }
            }
            let (_, lead) = svc
                .create_token("lead", Some("claude-code"), "")
                .await
                .unwrap();
            let (_, finder) = svc.create_token("lead", Some("finder"), "").await.unwrap();
            (svc, lead, finder)
        });
        let (serving, url) = serve(&svc, "127.0.0.1:0");
        Server {
            rt,
            serving: RefCell::new(Some(serving)),
            svc,
            url,
            lead,
            finder,
        }
    }

    /// Stop serving: the listener and every open connection are closed, as
    /// when the process is stopped. The database is kept.
    fn stop(&self) {
        let serving = self.serving.take().expect("the server is running");
        serving.shutdown_timeout(std::time::Duration::from_secs(5));
    }

    /// Serve again at the same address, with no MCP sessions.
    fn restart(&self) {
        let (serving, url) = serve(&self.svc, self.url.strip_prefix("http://").unwrap());
        assert_eq!(url, self.url);
        assert!(self.serving.replace(Some(serving)).is_none());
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

/// Serve `svc` at `addr` on a runtime of its own. Returns the runtime and
/// the url.
fn serve(svc: &Service, addr: &str) -> (tokio::runtime::Runtime, String) {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let url = rt.block_on(async {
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
        let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        url
    });
    (rt, url)
}

/// A TCP forwarder to `server`, which accepts a connection whether or not
/// the server is up. While it is down the connection is closed with no
/// response once a request arrives. Returns the forwarder's url.
fn forwarder(server: &Server) -> String {
    let to = server.url.strip_prefix("http://").unwrap().to_string();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let client = client.unwrap();
            let to = to.clone();
            std::thread::spawn(move || {
                let Ok(upstream) = TcpStream::connect(&to) else {
                    let _ = (&client).read(&mut [0; 64 * 1024]);
                    return;
                };
                std::thread::scope(|s| {
                    for (from, to) in [(&client, &upstream), (&upstream, &client)] {
                        s.spawn(move || {
                            let _ = std::io::copy(&mut &*from, &mut &*to);
                            let _ = from.shutdown(Shutdown::Both);
                            let _ = to.shutdown(Shutdown::Both);
                        });
                    }
                });
            });
        }
    });
    url
}

/// A TCP forwarder to `server` that counts the `get_task` calls sent
/// through it. Returns its url and the count.
fn counting_forwarder(server: &Server) -> (String, Arc<AtomicUsize>) {
    let to = server.url.strip_prefix("http://").unwrap().to_string();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let count = Arc::new(AtomicUsize::new(0));
    let counted = count.clone();
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let client = client.unwrap();
            let upstream = TcpStream::connect(&to).unwrap();
            let count = counted.clone();
            std::thread::spawn(move || {
                std::thread::scope(|s| {
                    s.spawn(|| {
                        let _ = std::io::copy(&mut &upstream, &mut &client);
                        let _ = client.shutdown(Shutdown::Both);
                    });
                    // Requests: count the tool name, also across reads.
                    let (needle, mut seen) = (b"\"name\":\"get_task\"", Vec::new());
                    let mut buf = [0; 64 * 1024];
                    while let Ok(n @ 1..) = (&client).read(&mut buf) {
                        seen.extend_from_slice(&buf[..n]);
                        while let Some(at) = seen.windows(needle.len()).position(|w| w == needle) {
                            count.fetch_add(1, Ordering::SeqCst);
                            seen.drain(..at + needle.len());
                        }
                        let keep = seen.len().saturating_sub(needle.len());
                        seen.drain(..keep);
                        if (&upstream).write_all(&buf[..n]).is_err() {
                            break;
                        }
                    }
                    let _ = upstream.shutdown(Shutdown::Both);
                });
            });
        }
    });
    (url, count)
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
        let now = t0() + TimeDelta::hours(hour);
        let mut db = Db::open(&self.path).unwrap();
        let r = post::run_post(&mut db, || Ok(server.finder()), &self.plan(), || now).unwrap();
        assert_eq!(r.failed, 0, "a call failed");
        r
    }

    fn plan(&self) -> PostPlan {
        PostPlan {
            post_from: NaiveDate::from_ymd_opt(2026, 12, 15).unwrap(),
            projects: BTreeMap::from([("paging".to_string(), "NET".to_string())]),
            prompts: BTreeMap::from([("paging".to_string(), "hash1".to_string())]),
            model: "m".to_string(),
            skip_old: false,
            dry_run: false,
            writes: researcher::write::Target::Direct,
            deadline: None,
            ref_retry_for: post::REF_RETRY_FOR,
        }
    }

    /// `posted` rows, and those with a task ref.
    fn rows(&self) -> (i64, i64) {
        self.conn()
            .query_row("SELECT count(*), count(task_ref) FROM posted", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap()
    }

    fn feedback(&self, server: &Server) -> FeedbackReport {
        self.feedback_at(server, &server.url)
    }

    /// `match feedback`, connected through `url`.
    fn feedback_at(&self, server: &Server, url: &str) -> FeedbackReport {
        let mut db = Db::open(&self.path).unwrap();
        post::run_feedback(
            &mut db,
            &mut Client::connect(url, &server.finder).unwrap(),
            t0(),
            researcher::write::Target::Direct,
            post::FEEDBACK_BUDGET,
        )
        .unwrap()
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

/// `get_task` on a held actor's flags: an accept is relevant, a decline is
/// not relevant, each with the lead's progress note as the reason; an accept
/// that a label edit by the held actor re-proposed is waiting; a decline
/// then an accept before the read is relevant; the answer, once read, stays.
#[test]
fn accepts_and_declines_are_read_back() {
    let (server, finder) = (Server::start(), Finder::new());
    server
        .rt
        .block_on(server.svc.set_actor_intake("lead", Some("finder"), "held"))
        .unwrap();
    let ids = [
        "2612.00001",
        "2612.00002",
        "2612.00003",
        "2612.00004",
        "2612.00005",
    ];
    for id in ids {
        finder.flag(id, "weak");
    }
    assert_eq!(finder.post(&server, 0).created, 5);
    let refs = ids.map(|id| finder.task_ref(id).unwrap());
    let accept = |r: &str| {
        let t = server.task(r);
        server.lead(
            "accept_task",
            json!({"task": r, "updated_at": t["updated_at"]}),
        );
    };
    let decline = |r: &str| server.lead("update_task", json!({"task": r, "state": "canceled"}));
    let progress =
        |r: &str, note: &str| server.lead("log_progress", json!({"task": r, "note": note}));
    // 0: accepted. 1: declined. 2: declined, then accepted. 3: accepted,
    // then re-proposed by the held actor's label edit. 4: untouched.
    progress(&refs[0], "Bears on paging.");
    accept(&refs[0]);
    progress(&refs[1], "Acts at the scheduler.");
    decline(&refs[1]);
    progress(&refs[2], "Changed my mind.");
    decline(&refs[2]);
    accept(&refs[2]);
    accept(&refs[3]);
    server
        .finder()
        .call(
            "update_task",
            json!({"task": refs[3], "labels": ["judged-relevant", "research-flag", "research-paging"]}),
        )
        .unwrap();
    assert_eq!(server.task(&refs[3])["proposed"], true);
    let f = finder.feedback(&server);
    assert_eq!(
        (f.read, f.relevant, f.not_relevant, f.none, f.open, f.failed),
        (5, 2, 1, 0, 2, 0)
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
    assert_eq!(
        finder.answer(&refs[2]),
        row("relevant", Some("Changed my mind."))
    );
    assert_eq!(finder.answer(&refs[3]), None);
    assert_eq!(finder.answer(&refs[4]), None);
    // The lead accepts the re-proposed flag; a decline reversed after the
    // read does not change a recorded answer.
    accept(&refs[3]);
    accept(&refs[1]);
    let f = finder.feedback(&server);
    assert_eq!((f.read, f.relevant, f.open), (2, 1, 1));
    assert_eq!(finder.answer(&refs[3]).unwrap().1, "relevant");
    assert_eq!(finder.answer(&refs[1]).unwrap().1, "not-relevant");
}

/// A revision on the real server: a lead's label edit that adds
/// `verdict-revised` and the other verdict label, after a progress note,
/// replaces the recorded answer of a declined flag (to relevant) and of an
/// accepted one (to not relevant), with the note as the reason. The server
/// refuses the held researcher's label edit of a declined flag, and a flag
/// with no revision keeps its answer.
#[test]
fn a_revision_replaces_a_recorded_answer() {
    let (server, finder) = (Server::start(), Finder::new());
    server
        .rt
        .block_on(server.svc.set_actor_intake("lead", Some("finder"), "held"))
        .unwrap();
    let ids = ["2612.00001", "2612.00002", "2612.00003"];
    for id in ids {
        finder.flag(id, "weak");
    }
    assert_eq!(finder.post(&server, 0).created, 3);
    let refs = ids.map(|id| finder.task_ref(id).unwrap());
    let progress =
        |r: &str, note: &str| server.lead("log_progress", json!({"task": r, "note": note}));
    let labels = |r: &str| -> Vec<String> {
        server.task(r)["labels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l.as_str().unwrap().to_string())
            .collect()
    };
    // 0 and 2 declined with the label, as the skill says; 1 accepted.
    for r in [&refs[0], &refs[2]] {
        progress(r, "Acts at the scheduler.");
        let mut l = labels(r);
        l.push("not-relevant".into());
        server.lead(
            "update_task",
            json!({"task": r, "state": "canceled", "labels": l}),
        );
    }
    progress(&refs[1], "Bears on paging.");
    let t = server.task(&refs[1]);
    server.lead(
        "accept_task",
        json!({"task": refs[1], "updated_at": t["updated_at"]}),
    );
    let f = finder.feedback(&server);
    assert_eq!((f.relevant, f.not_relevant, f.revised), (1, 2, 0));

    // The held researcher cannot revise a closed flag.
    let mut l = labels(&refs[0]);
    l.push("verdict-revised".into());
    assert!(
        server
            .finder()
            .call("update_task", json!({"task": refs[0], "labels": l}))
            .is_err()
    );
    // The lead revises 0 to relevant and 1 to not relevant, in a later
    // second: a write to a proposed task moves its `updated_at` to at least
    // the second after its last one (`next_proposed_updated_at`), so a
    // revision right after the decline leaves it after the revision's time,
    // and the flag would be read on every run.
    std::thread::sleep(std::time::Duration::from_millis(2100));
    let revise = |r: &str, from: &str, to: &str, note: &str| {
        progress(r, note);
        let mut l: Vec<String> = labels(r).into_iter().filter(|x| x != from).collect();
        l.extend([to.to_string(), "verdict-revised".to_string()]);
        server.lead("update_task", json!({"task": r, "labels": l}));
    };
    revise(
        &refs[0],
        "not-relevant",
        "relevant",
        "The full reading shows it bears on paging.",
    );
    revise(
        &refs[1],
        "relevant",
        "not-relevant",
        "Its cache needs hardware NET does not run on.",
    );
    let f = finder.feedback(&server);
    assert_eq!((f.read, f.revised, f.failed), (0, 2, 0));
    let lead = |answer: &str, reason: &str| {
        Some((
            "lead/claude-code".to_string(),
            answer.to_string(),
            Some(reason.to_string()),
        ))
    };
    assert_eq!(
        finder.answer(&refs[0]),
        lead("relevant", "The full reading shows it bears on paging.")
    );
    assert_eq!(
        finder.answer(&refs[1]),
        lead(
            "not-relevant",
            "Its cache needs hardware NET does not run on."
        )
    );
    assert_eq!(
        finder.answer(&refs[2]),
        lead("not-relevant", "Acts at the scheduler.")
    );
    // The original answers stay in the tasks' history.
    let history = server.lead("get_task", json!({"task": refs[0]}))["history"].clone();
    assert!(
        history
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["data"]["declined"] == true),
        "{history}"
    );
    // Recorded, a revision is not recorded again, and no task is read:
    // each revised task's `updated_at` is at its recorded answer.
    let (url, reads) = counting_forwarder(&server);
    let f = finder.feedback_at(&server, &url);
    assert_eq!((f.revised, f.failed), (0, 0));
    assert_eq!(reads.load(Ordering::SeqCst), 0);
}

/// Flag NET's papers `ids`, post them, and decline each flag with the
/// label as the skill says. Returns their refs.
fn declined_flags(server: &Server, finder: &Finder, ids: &[&str]) -> Vec<String> {
    server
        .rt
        .block_on(server.svc.set_actor_intake("lead", Some("finder"), "held"))
        .unwrap();
    for id in ids {
        finder.flag(id, "weak");
    }
    assert_eq!(finder.post(server, 0).created, ids.len());
    let refs: Vec<String> = ids.iter().map(|id| finder.task_ref(id).unwrap()).collect();
    for r in &refs {
        server.lead(
            "log_progress",
            json!({"task": r, "note": "Acts at the scheduler."}),
        );
        server.lead(
            "update_task",
            json!({"task": r, "state": "canceled",
                   "labels": ["not-relevant", "research-flag", "research-paging"]}),
        );
    }
    let f = finder.feedback(server);
    assert_eq!((f.not_relevant, f.failed), (ids.len(), 0));
    refs
}

/// A lead revises the declined flag `task_ref` to relevant.
fn revise_relevant(server: &Server, task_ref: &str) {
    server.lead(
        "log_progress",
        json!({"task": task_ref, "note": "The full reading shows it bears on paging."}),
    );
    server.lead(
        "update_task",
        json!({"task": task_ref,
               "labels": ["relevant", "research-flag", "research-paging", "verdict-revised"]}),
    );
}

/// After NET is renamed, its tasks carry the new key and the rows keep the
/// old refs. A revision is still read, under the recorded ref, with no
/// extra read of the tasks not revised.
#[test]
fn a_revision_in_a_renamed_project_is_read() {
    let (server, finder) = (Server::start(), Finder::new());
    let refs = declined_flags(&server, &finder, &["2612.00001", "2612.00002"]);
    server
        .rt
        .block_on(server.svc.rename_project("NET", "PAGE", false))
        .unwrap();
    revise_relevant(&server, &refs[1]);
    assert!(
        server.task(&refs[1])["ref"]
            .as_str()
            .unwrap()
            .starts_with("PAGE-")
    );
    let (url, reads) = counting_forwarder(&server);
    let f = finder.feedback_at(&server, &url);
    assert_eq!((f.revised, f.failed), (1, 0));
    assert_eq!(finder.answer(&refs[1]).unwrap().1, "relevant");
    assert_eq!(finder.answer(&refs[0]).unwrap().1, "not-relevant");
    // One read to tell a rename from a merge, one of the revised task.
    assert_eq!(reads.load(Ordering::SeqCst), 2);
}

/// After NET is merged into OPS, its tasks are numbered after OPS's. A
/// revision of a NET flag is read; one of OPS's own tasks with the same
/// number as a recorded ref is not taken for it.
#[test]
fn a_revision_in_a_merged_project_is_read() {
    let (server, finder) = (Server::start(), Finder::new());
    let refs = declined_flags(&server, &finder, &["2612.00001", "2612.00002"]);
    // OPS-1 and OPS-2 are OPS's own; OPS-2 carries the label too.
    for title in ["one", "two"] {
        server.lead(
            "create_task",
            json!({"project": "OPS", "title": title, "body": "b", "acceptance": "a",
                   "priority": 3, "state": "ready", "labels": ["relevant", "verdict-revised"]}),
        );
    }
    server
        .rt
        .block_on(server.svc.merge_project("NET", "OPS", &Default::default()))
        .unwrap();
    let now = server.task(&refs[1])["ref"].as_str().unwrap().to_string();
    assert!(
        now.starts_with("OPS-") && now != refs[1].replace("NET", "OPS"),
        "{now}"
    );
    let f = finder.feedback(&server);
    assert_eq!((f.revised, f.failed), (0, 0));
    revise_relevant(&server, &refs[1]);
    let f = finder.feedback(&server);
    assert_eq!((f.revised, f.failed), (1, 0));
    assert_eq!(
        finder.answer(&refs[1]),
        Some((
            "lead/claude-code".into(),
            "relevant".into(),
            Some("The full reading shows it bears on paging.".into())
        ))
    );
    assert_eq!(finder.answer(&refs[0]).unwrap().1, "not-relevant");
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

/// Stop the server once a `match post` run over 8 pairs, connected through
/// `url`, has posted 2. The run ends after 3 more pairs. With the server
/// back, the next run posts the 3 pairs not reached, and one 30 minutes or
/// more later the 3 that failed, each once.
fn a_server_stopped_mid_run(server: &Server, url: &str) {
    let finder = Finder::new();
    for i in 1..=8 {
        finder.flag(&format!("2612.{i:05}"), "weak");
    }
    let mut db = Db::open(&finder.path).unwrap();
    let connect = || Client::connect(url, &server.finder);
    // The clock is read before each pair.
    let clock = || {
        if finder.rows().1 == 2 && server.serving.borrow().is_some() {
            server.stop();
        }
        t0()
    };
    let r = post::run_post(&mut db, connect, &finder.plan(), clock).unwrap();
    assert!(r.stopped, "{r:?}");
    assert_eq!((r.created, r.failed), (2, 3));
    assert_eq!(finder.rows(), (5, 2));

    server.restart();
    let soon = || t0() + TimeDelta::minutes(2);
    let r = post::run_post(&mut db, connect, &finder.plan(), soon).unwrap();
    assert_eq!((r.stopped, r.created, r.failed), (false, 3, 0));
    let later = || t0() + TimeDelta::minutes(30);
    let r = post::run_post(&mut db, connect, &finder.plan(), later).unwrap();
    assert_eq!((r.stopped, r.created, r.failed), (false, 3, 0));
    assert_eq!(finder.rows(), (8, 8));
    assert_eq!(server.count(), 8);
}

/// autobahn stopped during a run: its port refuses connections.
#[test]
fn a_server_stopped_mid_run_ends_the_run() {
    let server = Server::start();
    a_server_stopped_mid_run(&server, &server.url);
}

/// autobahn stopped during a run, behind a forwarder that still accepts:
/// each call's connection is closed with no response.
#[test]
fn a_server_stopped_mid_run_behind_a_forwarder_ends_the_run() {
    let server = Server::start();
    a_server_stopped_mid_run(&server, &forwarder(&server));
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
