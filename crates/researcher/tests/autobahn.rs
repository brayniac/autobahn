//! `match post` and `match feedback` against a fake autobahn `/mcp` server.
//!
//! The fake answers with the responses captured in
//! `tests/fixtures/autobahn`, with the task fields (ref, title, labels,
//! state, ...) replaced by those of the tasks it was asked to create. It
//! requires the bearer token and the session id, and records every tool
//! call.

use chrono::{DateTime, NaiveDate, SecondsFormat, TimeDelta, TimeZone, Utc};
use researcher::autobahn::{CallError, Client, sse_messages};
use researcher::db::Db;
use researcher::post::{self, PostPlan};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

const TOKEN: &str = "t0k";
const SESSION: &str = "d91b0bc0-7a61-4572-80c0-a5098e4da707";

fn fixture_text(name: &str) -> String {
    std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/autobahn")
            .join(name),
    )
    .unwrap()
}

/// The JSON-RPC message in a captured response.
fn fixture(name: &str) -> Value {
    sse_messages(&fixture_text(name)).unwrap().remove(0)
}

/// A captured response with its message replaced by `msg`, framing kept.
fn respond_like(name: &str, msg: &Value) -> String {
    fixture_text(name)
        .lines()
        .map(|l| {
            if l.starts_with("data: {") {
                format!("data: {msg}")
            } else {
                l.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

#[derive(Clone, Debug)]
struct Task {
    reference: String,
    project: String,
    title: String,
    body: String,
    labels: Vec<String>,
    priority: i64,
    state: String,
    proposed: bool,
    /// `updated_at` in search results; the fixture's if None.
    updated_at: Option<String>,
}

#[derive(Default)]
struct State {
    tasks: Vec<Task>,
    /// get_task results set by a test (an answered task).
    views: HashMap<String, Value>,
    calls: Vec<(String, Value)>,
    /// create_task returns a tool error without creating.
    fail_create: bool,
    /// create_task creates the task, then returns a tool error, as when the
    /// response is lost.
    lose_create_response: bool,
    /// The actor is held: tasks are created proposed, in backlog.
    held: bool,
    /// Tasks deleted on the server: get_task and update_task answer
    /// `not found`.
    gone: HashSet<String>,
    /// Tasks deleted between a get_task and an update_task: only
    /// update_task answers `not found`.
    gone_for_update: HashSet<String>,
    /// get_task returns a tool error that is not `not found`.
    fail_get: bool,
    /// Projects the token's actor cannot see: search_tasks answers
    /// `not found: project`, as autobahn does.
    hidden_projects: HashSet<String>,
    /// HTTP requests received, `initialize` included.
    requests: usize,
    /// create_task gets HTTP 400 without creating.
    reject_create: bool,
    /// create_task is never answered. `Some(true)` creates the task first.
    block_create: Option<bool>,
    /// create_task is answered only once this is false again. Other
    /// requests are answered meanwhile.
    hold_create: bool,
    /// create_task requests held so far.
    holding: usize,
    /// What tool calls get in place of an answer; they change nothing.
    outage: Option<Outage>,
    /// Papers whose create_task gets HTTP 400.
    reject_papers: HashSet<String>,
    /// At most this many tasks per search_tasks page, if set, whatever
    /// the `limit`.
    page_size: Option<usize>,
}

#[derive(Clone, Copy, Debug)]
enum Outage {
    /// Read the request and never answer.
    Hang,
    Status(u16),
}

struct Fake {
    url: String,
    state: Arc<Mutex<State>>,
}

fn msg_is_create(body: &str) -> bool {
    serde_json::from_str::<Value>(body).is_ok_and(|msg| msg["params"]["name"] == "create_task")
}

/// Answer one request of the fake server.
fn answer(st: &Mutex<State>, req: tiny_http::Request, body: &str) {
    let header = |name: &'static str| {
        req.headers()
            .iter()
            .find(|h| h.field.equiv(name))
            .map(|h| h.value.as_str().to_string())
    };
    let (status, text, session) = if req.url() != "/mcp" {
        (404, String::new(), false)
    } else if header("Authorization").as_deref() != Some(&format!("Bearer {TOKEN}")) {
        (401, "unauthorized".into(), false)
    } else {
        let msg: Value = serde_json::from_str(body).unwrap();
        let method = msg["method"].as_str().unwrap();
        if method != "initialize" && header("Mcp-Session-Id").as_deref() != Some(SESSION) {
            (400, "no session".into(), false)
        } else if method == "initialize" {
            let mut m = fixture("initialize.sse");
            m["id"] = msg["id"].clone();
            (200, respond_like("initialize.sse", &m), true)
        } else if method.starts_with("notifications/") {
            (202, String::new(), false)
        } else {
            let tool = msg["params"]["name"].as_str().unwrap().to_string();
            let args = msg["params"]["arguments"].clone();
            let (template, result) = handle(&mut st.lock().unwrap(), &tool, args);
            let mut m = fixture(template);
            m["id"] = msg["id"].clone();
            m["result"] = result;
            (200, respond_like(template, &m), false)
        }
    };
    let mut resp = tiny_http::Response::from_string(text)
        .with_status_code(status)
        .with_header(
            "Content-Type: text/event-stream"
                .parse::<tiny_http::Header>()
                .unwrap(),
        );
    if session {
        resp = resp.with_header(
            format!("mcp-session-id: {SESSION}")
                .parse::<tiny_http::Header>()
                .unwrap(),
        );
    }
    let _ = req.respond(resp);
}

impl Fake {
    fn start() -> Fake {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr().to_ip().unwrap());
        let state = Arc::new(Mutex::new(State::default()));
        let st = state.clone();
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                req.as_reader().read_to_string(&mut body).unwrap();
                st.lock().unwrap().requests += 1;
                let msg: Value = serde_json::from_str(&body).unwrap_or_default();
                if msg["method"] == "tools/call" {
                    let mut s = st.lock().unwrap();
                    let args = &msg["params"]["arguments"];
                    let rejected = msg["params"]["name"] == "create_task"
                        && s.reject_papers
                            .iter()
                            .any(|p| args["body"].as_str().unwrap().contains(p.as_str()));
                    let outage = if rejected {
                        Some(Outage::Status(400))
                    } else {
                        s.outage
                    };
                    if let Some(outage) = outage {
                        let tool = msg["params"]["name"].as_str().unwrap();
                        s.calls.push((tool.into(), args.clone()));
                        drop(s);
                        match outage {
                            // Dropping the request would answer it.
                            Outage::Hang => std::mem::forget(req),
                            Outage::Status(status) => {
                                let resp = tiny_http::Response::from_string("no");
                                let _ = req.respond(resp.with_status_code(status));
                            }
                        }
                        continue;
                    }
                }
                if let Ok(msg) = serde_json::from_str::<Value>(&body)
                    && msg["params"]["name"] == "create_task"
                {
                    let mut s = st.lock().unwrap();
                    if let Some(create_first) = s.block_create {
                        let args = msg["params"]["arguments"].clone();
                        if create_first {
                            handle(&mut s, "create_task", args);
                        } else {
                            s.calls.push(("create_task".into(), args));
                        }
                        // Dropping the request would answer it.
                        std::mem::forget(req);
                        continue;
                    }
                    if s.reject_create {
                        let args = msg["params"]["arguments"].clone();
                        s.calls.push(("create_task".into(), args));
                        drop(s);
                        let resp = tiny_http::Response::from_string("no").with_status_code(400);
                        let _ = req.respond(resp);
                        continue;
                    }
                }
                if msg_is_create(&body) && st.lock().unwrap().hold_create {
                    st.lock().unwrap().holding += 1;
                    let st = st.clone();
                    std::thread::spawn(move || {
                        while st.lock().unwrap().hold_create {
                            std::thread::sleep(std::time::Duration::from_millis(10));
                        }
                        answer(&st, req, &body);
                    });
                    continue;
                }
                answer(&st, req, &body);
            }
        });
        Fake { url, state }
    }

    fn client(&self) -> Client {
        Client::connect(&self.url, TOKEN).unwrap()
    }

    fn calls(&self, tool: &str) -> Vec<Value> {
        let s = self.state.lock().unwrap();
        s.calls
            .iter()
            .filter(|(t, _)| t == tool)
            .map(|(_, a)| a.clone())
            .collect()
    }

    /// Change a task on the server, as a lead would.
    fn edit(&self, task_ref: &str, f: impl FnOnce(&mut Task)) {
        let mut s = self.state.lock().unwrap();
        f(s.tasks
            .iter_mut()
            .find(|t| t.reference == task_ref)
            .unwrap());
    }

    /// The calls of `tool` naming `task_ref`.
    fn calls_for(&self, tool: &str, task_ref: &str) -> usize {
        self.calls(tool)
            .iter()
            .filter(|a| a["task"] == task_ref)
            .count()
    }

    fn tasks(&self) -> Vec<Task> {
        self.state.lock().unwrap().tasks.clone()
    }

    /// Complete `task_ref` with these labels and summary, as the captured
    /// NET-1 was.
    fn complete(&self, task_ref: &str, labels: &[&str], summary: &str) {
        if let Some(t) = self
            .state
            .lock()
            .unwrap()
            .tasks
            .iter_mut()
            .find(|t| t.reference == task_ref)
        {
            t.state = "done".into();
            t.labels = labels.iter().map(|l| l.to_string()).collect();
        }
        let mut v = fixture("get_task_done_relevant.sse")["result"]["structuredContent"].clone();
        v["task"]["ref"] = json!(task_ref);
        v["task"]["labels"] = json!(labels);
        for e in v["history"].as_array_mut().unwrap() {
            e["task"] = json!(task_ref);
            if e["kind"] == "task_completed" {
                e["data"]["summary"] = json!(summary);
                e["actor"] = json!("lead/claude-code");
            }
        }
        self.state
            .lock()
            .unwrap()
            .views
            .insert(task_ref.to_string(), v);
    }

    /// Set `task_ref` to `state` with `labels` and these history events,
    /// given as (at, actor, kind, data), as a lead's calls would leave it.
    /// Its `updated_at` is the last event's time.
    fn history(
        &self,
        task_ref: &str,
        state: &str,
        proposed: bool,
        labels: &[&str],
        events: &[(&str, &str, &str, Value)],
    ) {
        let updated_at = events.last().unwrap().0.to_string();
        self.edit(task_ref, |t| {
            t.state = state.into();
            t.proposed = proposed;
            t.labels = labels.iter().map(|l| l.to_string()).collect();
            t.updated_at = Some(updated_at.clone());
        });
        let history: Vec<Value> = events
            .iter()
            .enumerate()
            .map(|(i, (at, actor, kind, data))| {
                json!({"id": i + 1, "at": at, "actor": actor, "kind": kind, "data": data,
                       "task": task_ref})
            })
            .collect();
        let v = json!({
            "task": {"ref": task_ref, "state": state, "proposed": proposed,
                     "labels": labels, "updated_at": updated_at},
            "history": history,
        });
        self.state
            .lock()
            .unwrap()
            .views
            .insert(task_ref.to_string(), v);
    }

    fn cancel(&self, task_ref: &str) {
        let mut v = fixture("get_task_canceled.sse")["result"]["structuredContent"].clone();
        v["task"]["ref"] = json!(task_ref);
        self.state
            .lock()
            .unwrap()
            .views
            .insert(task_ref.to_string(), v);
    }
}

fn ok(v: Value) -> Value {
    json!({
        "content": [{"type": "text", "text": v.to_string()}],
        "structuredContent": v,
        "isError": false,
    })
}

fn tool_error(text: &str) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": true})
}

/// The fields of a task brief (`TaskBrief` in autobahn-server's
/// `brief.rs`): no `updated_at`, no body.
const BRIEF_FIELDS: &[&str] = &[
    "ref",
    "project",
    "title",
    "state",
    "priority",
    "assignee",
    "workstream",
    "labels",
    "lease_holder",
    "blocked_on",
    "proposed",
    "stage",
    "needs_owner",
    "excerpt",
];

/// One tool call: the fixture whose framing to use and the result.
fn handle(s: &mut State, tool: &str, args: Value) -> (&'static str, Value) {
    s.calls.push((tool.to_string(), args.clone()));
    let task_json = |t: &Task, template: Value| {
        let mut v = template;
        v["ref"] = json!(t.reference);
        v["project"] = json!(t.project);
        v["title"] = json!(t.title);
        v["labels"] = json!(t.labels);
        v["priority"] = json!(t.priority);
        v["state"] = json!(t.state);
        v["proposed"] = json!(t.proposed);
        if let Some(at) = &t.updated_at {
            v["updated_at"] = json!(at);
        }
        if v.get("body").is_some() {
            v["body"] = json!(t.body);
        }
        v
    };
    match tool {
        "create_task" => {
            if s.fail_create {
                return (
                    "get_task_missing.sse",
                    tool_error("database busy, not applied, retry: x"),
                );
            }
            let project = args["project"].as_str().unwrap().to_string();
            let n = s.tasks.iter().filter(|t| t.project == project).count() + 1;
            let mut labels: Vec<String> = args["labels"]
                .as_array()
                .unwrap()
                .iter()
                .map(|l| l.as_str().unwrap().to_string())
                .collect();
            labels.sort();
            let t = Task {
                reference: format!("{project}-{n}"),
                project,
                title: args["title"].as_str().unwrap().into(),
                body: args["body"].as_str().unwrap().into(),
                labels,
                priority: args["priority"].as_i64().unwrap(),
                state: if s.held {
                    "backlog".into()
                } else {
                    args["state"].as_str().unwrap().into()
                },
                proposed: s.held,
                updated_at: None,
            };
            s.tasks.push(t.clone());
            if s.lose_create_response {
                return ("get_task_missing.sse", tool_error("connection reset"));
            }
            let template = fixture("create_task.sse")["result"]["structuredContent"].clone();
            ("create_task.sse", ok(task_json(&t, template)))
        }
        "search_tasks" => {
            let project = args["project"].as_str().unwrap();
            if s.hidden_projects.contains(project) {
                return (
                    "get_task_missing.sse",
                    tool_error(&format!("not found: project {project:?}")),
                );
            }
            let template =
                fixture("search_tasks.sse")["result"]["structuredContent"]["items"][0].clone();
            let terms: Vec<String> = args["query"]
                .as_str()
                .unwrap_or("")
                .split(|c: char| !c.is_alphanumeric())
                .filter(|w| !w.is_empty())
                .map(str::to_string)
                .collect();
            // Like the server: open_only defaults to true, and among tasks
            // of one state and priority the newest comes first.
            let open_only = args["open_only"].as_bool().unwrap_or(true);
            let items: Vec<Value> = s
                .tasks
                .iter()
                .rev()
                .filter(|t| t.project == project)
                .filter(|t| !open_only || !matches!(t.state.as_str(), "done" | "canceled"))
                .filter(|t| {
                    args["label"]
                        .as_str()
                        .is_none_or(|l| t.labels.iter().any(|x| x == l))
                })
                .filter(|t| terms.iter().all(|w| t.body.contains(w.as_str())))
                .map(|t| task_json(t, template.clone()))
                .map(|mut v| {
                    // A brief, as autobahn returns without detail full.
                    if args["detail"] != "full" {
                        v.as_object_mut()
                            .unwrap()
                            .retain(|k, _| BRIEF_FIELDS.contains(&k.as_str()));
                    }
                    v
                })
                .collect();
            // Pages as autobahn's: `cursor` is where the page starts, and
            // `next_cursor` is "" after the last one.
            let from: usize = args["cursor"].as_str().unwrap_or("").parse().unwrap_or(0);
            let size = s.page_size.unwrap_or(usize::MAX);
            let size = args["limit"]
                .as_u64()
                .map_or(size, |l| size.min(l as usize));
            let to = items.len().min(from.saturating_add(size));
            let next = if to < items.len() {
                to.to_string()
            } else {
                String::new()
            };
            let items = items[from.min(to)..to].to_vec();
            (
                "search_tasks.sse",
                ok(json!({ "items": items, "next_cursor": next })),
            )
        }
        "get_task" => {
            let r = args["task"].as_str().unwrap();
            if s.gone.contains(r) {
                return (
                    "get_task_missing.sse",
                    tool_error(&format!("not found: task {r:?}")),
                );
            }
            if s.fail_get {
                return (
                    "get_task_missing.sse",
                    tool_error("database busy, not applied, retry: x"),
                );
            }
            if let Some(v) = s.views.get(r) {
                return ("get_task_done_relevant.sse", ok(v.clone()));
            }
            match s.tasks.iter().find(|t| t.reference == r) {
                Some(t) => {
                    let mut v =
                        fixture("get_task_ready.sse")["result"]["structuredContent"].clone();
                    v["task"] = task_json(t, v["task"].clone());
                    ("get_task_ready.sse", ok(v))
                }
                None => (
                    "get_task_missing.sse",
                    tool_error(&format!("not found: task {r:?}")),
                ),
            }
        }
        "update_task" => {
            let r = args["task"].as_str().unwrap();
            let found = s.tasks.iter_mut().find(|t| t.reference == r);
            let Some(t) = found.filter(|t| {
                !s.gone.contains(&t.reference) && !s.gone_for_update.contains(&t.reference)
            }) else {
                return (
                    "get_task_missing.sse",
                    tool_error(&format!("not found: task {r:?}")),
                );
            };
            if let Some(p) = args["priority"].as_i64() {
                t.priority = p;
            }
            let t = t.clone();
            let mut v = task_json(
                &t,
                fixture("update_labels.sse")["result"]["structuredContent"].clone(),
            );
            v["changed"] = json!(["priority"]);
            ("update_labels.sse", ok(v))
        }
        "log_progress" => {
            let r = args["task"].as_str().unwrap();
            if s.gone.contains(r) || !s.tasks.iter().any(|t| t.reference == r) {
                return (
                    "get_task_missing.sse",
                    tool_error(&format!("not found: task {r:?}")),
                );
            }
            ("update_labels.sse", ok(json!({"ref": r})))
        }
        other => panic!("unexpected tool {other}"),
    }
}

/// paper_id, profile, source, answer, reason, task_ref.
type FeedbackRow = (
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
);

/// A paper judged `verdict` for `profile` by model `m` under prompt
/// `hash1`, and digested on `digest`.
fn flag_at(db: &Path, id: &str, profile: &str, verdict: &str, digest: &str) {
    flag_under(db, id, profile, "m", "hash1", verdict, digest);
}

/// The hash of `profile`'s prompt as the binary computes it, from the
/// profiles directory beside the instance database `db`.
fn hash_of(db: &Path, profile: &str) -> String {
    let dir = db.parent().unwrap().join("profiles");
    let prompts = researcher::judge::load_prompts(&dir, &[profile.to_string()]).unwrap();
    prompts[0].hash.clone()
}

/// [`flag_at`] for a [`post_instance`]: judged under the profile's real
/// prompt hash, by the instance's model `m`.
fn cli_flag(db: &Path, id: &str, profile: &str, verdict: &str, digest: &str) {
    flag_under(db, id, profile, "m", &hash_of(db, profile), verdict, digest);
}

/// A paper judged `verdict` for `profile` by `model` under `prompt` on the
/// day `digest`, and digested that day.
fn flag_under(
    db: &Path,
    id: &str,
    profile: &str,
    model: &str,
    prompt: &str,
    verdict: &str,
    digest: &str,
) {
    judge_under(
        db,
        id,
        profile,
        model,
        prompt,
        verdict,
        &format!("{digest}T00:00:00Z"),
    );
    let c = Connection::open(db).unwrap();
    c.execute(
        "INSERT INTO digested (paper_id, profile, verdict, digest) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (paper_id, profile) DO UPDATE SET verdict = excluded.verdict, digest = excluded.digest",
        params![id, profile, verdict, digest],
    )
    .unwrap();
}

/// A paper judged `verdict` for `profile` by `model` under `prompt` at
/// `judged_at`, and not digested.
fn judge_under(
    db: &Path,
    id: &str,
    profile: &str,
    model: &str,
    prompt: &str,
    verdict: &str,
    judged_at: &str,
) {
    let c = Connection::open(db).unwrap();
    c.execute(
        "INSERT OR IGNORE INTO papers (id, datestamp, submitted, title, abstract, harvested_at)
         VALUES (?1, '2026-12-10', '2026-12-10T10:00:00Z', ?2, ?3, 'x')",
        params![
            id,
            format!("A paper on paging, {id}"),
            format!("We study offset paging in {id}.\nIt is\tslow.")
        ],
    )
    .unwrap();
    c.execute(
        "INSERT OR REPLACE INTO judgements (paper_id, profile, model, prompt, verdict, matches, reason, secs, judged_at, mechanism)
         VALUES (?1, ?2, ?3, ?4, ?5, '[\"JUDGE-MATCHED-PROBLEM\"]', 'JUDGE-REASON-TEXT', 1, ?6, 'JUDGE-MECHANISM-SENTENCE')",
        params![id, profile, model, prompt, verdict, judged_at],
    )
    .unwrap();
}

struct Setup {
    _dir: tempfile::TempDir,
    path: PathBuf,
    /// Runs made by [`post_once`] and [`post_with`].
    runs: Cell<i64>,
}

impl Setup {
    /// In a directory with a short path: macOS limits a socket path to 104
    /// bytes, and its default temporary directory is long.
    fn new() -> Setup {
        let dir = tempfile::Builder::new()
            .prefix("ra")
            .tempdir_in("/tmp")
            .unwrap();
        let path = dir.path().join("r.db");
        Db::open(&path).unwrap();
        Setup {
            _dir: dir,
            path,
            runs: Cell::new(0),
        }
    }

    /// The time of the next run: an hour after the one before, so a row the
    /// earlier run attempted is due again.
    fn next_run(&self) -> DateTime<Utc> {
        let n = self.runs.replace(self.runs.get() + 1);
        t0() + TimeDelta::hours(n)
    }

    fn conn(&self) -> Connection {
        Connection::open(&self.path).unwrap()
    }

    fn db(&self) -> Db {
        Db::open(&self.path).unwrap()
    }

    /// A paper judged `verdict` for `profile` and digested on `digest`.
    fn flag(&self, id: &str, profile: &str, verdict: &str, digest: &str) {
        flag_at(&self.path, id, profile, verdict, digest);
    }

    fn task_ref(&self, id: &str, profile: &str) -> Option<String> {
        post::posted_task(&self.db(), id, profile)
            .unwrap()
            .flatten()
    }

    fn feedback(&self) -> Vec<FeedbackRow> {
        let c = self.conn();
        let mut stmt = c
            .prepare(
                "SELECT paper_id, profile, source, answer, reason, task_ref FROM feedback
                 ORDER BY paper_id, profile, source",
            )
            .unwrap();
        stmt.query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    }
}

fn plan(post_from: &str) -> PostPlan {
    PostPlan {
        post_from: NaiveDate::parse_from_str(post_from, "%Y-%m-%d").unwrap(),
        projects: BTreeMap::from([
            ("scheduler".to_string(), "SCHED".to_string()),
            ("gpukern".to_string(), "GPU".to_string()),
        ]),
        prompts: prompts(),
        model: "m".to_string(),
        skip_old: false,
        dry_run: false,
        writes: researcher::write::Target::Direct,
        deadline: None,
        ref_retry_for: post::REF_RETRY_FOR,
    }
}

/// The current prompt hash of every profile the tests use: `hash1`, as
/// [`flag_at`] judges.
fn prompts() -> BTreeMap<String, String> {
    ["scheduler", "gpukern", "sched", "telemetry"]
        .into_iter()
        .map(|p| (p.to_string(), "hash1".to_string()))
        .collect()
}

/// The time of a test's first run.
fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 16, 6, 0, 0).unwrap()
}

/// `minutes` after [`t0`].
fn minutes(minutes: i64) -> DateTime<Utc> {
    t0() + TimeDelta::minutes(minutes)
}

fn post_once(s: &Setup, fake: &Fake, from: &str) -> post::PostReport {
    post_with(s, fake, &plan(from))
}

fn post_at(s: &Setup, fake: &Fake, plan: &PostPlan, now: DateTime<Utc>) -> post::PostReport {
    post::run_post(&mut s.db(), || Ok(fake.client()), plan, || now).unwrap()
}

fn feedback_once(s: &Setup, fake: &Fake) -> post::FeedbackReport {
    let now = Utc.with_ymd_and_hms(2026, 12, 17, 6, 0, 0).unwrap();
    post::run_feedback(
        &mut s.db(),
        &mut fake.client(),
        now,
        researcher::write::Target::Direct,
        post::FEEDBACK_BUDGET,
    )
    .unwrap()
}

#[test]
fn each_flag_becomes_one_task_in_its_profiles_project() {
    let s = Setup::new();
    let fake = Fake::start();
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    s.flag("2612.00002", "gpukern", "strong", "2026-12-16");
    s.flag("2612.00002", "scheduler", "weak", "2026-12-16");
    s.flag("2612.00003", "telemetry", "strong", "2026-12-16");
    let r = post_once(&s, &fake, "2026-12-15");
    assert_eq!((r.created, r.failed), (3, 0));
    let created = fake.calls("create_task");
    assert_eq!(created.len(), 3);
    let first = &created[0];
    assert_eq!(first["project"], "SCHED");
    assert_eq!(first["title"], "research: A paper on paging, 2612.00001");
    assert_eq!(first["state"], "backlog");
    assert_eq!(first["priority"], 3);
    assert_eq!(
        first["labels"],
        json!(["research-flag", "research-scheduler"])
    );
    assert_eq!(first["acceptance"], post::ACCEPTANCE);
    let strong = created.iter().find(|a| a["project"] == "GPU").unwrap();
    assert_eq!(strong["state"], "backlog");
    assert_eq!(strong["priority"], 2);
    assert_eq!(
        s.task_ref("2612.00001", "scheduler").as_deref(),
        Some("SCHED-1")
    );
    assert_eq!(
        s.task_ref("2612.00002", "gpukern").as_deref(),
        Some("GPU-1")
    );
    assert_eq!(s.task_ref("2612.00003", "telemetry"), None);

    // A second run, and one after a later digest of the same pair, post
    // nothing again.
    let r = post_once(&s, &fake, "2026-12-15");
    assert_eq!((r.created, r.recovered), (0, 0));
    s.flag("2612.00001", "scheduler", "weak", "2026-12-17");
    post_once(&s, &fake, "2026-12-15");
    assert_eq!(fake.calls("create_task").len(), 3);
    assert_eq!(fake.tasks().len(), 3);
    assert!(fake.calls("search_tasks").is_empty());
}

/// A project two profiles post to gets tasks that name the profile, in the
/// title and in the question, so a lead is asked about that profile's
/// problems and not about the whole project. A project one profile posts to
/// gets the body as before.
#[test]
fn a_project_two_profiles_post_to_names_the_profile() {
    let s = Setup::new();
    let fake = Fake::start();
    let both = PostPlan {
        post_from: NaiveDate::from_ymd_opt(2026, 12, 15).unwrap(),
        projects: BTreeMap::from([
            ("scheduler".to_string(), "SCHED".to_string()),
            ("gpukern".to_string(), "SCHED".to_string()),
            // GPU has this one profile only.
            ("telemetry".to_string(), "GPU".to_string()),
        ]),
        prompts: prompts(),
        model: "m".to_string(),
        skip_old: false,
        dry_run: false,
        writes: researcher::write::Target::Direct,
        deadline: None,
        ref_retry_for: post::REF_RETRY_FOR,
    };
    // A paper for each SCHED profile (a paper both flag gets one task: see
    // `two_profiles_flagging_one_paper_into_one_project_share_a_task`), and
    // one GPU's own.
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    s.flag("2612.00003", "gpukern", "weak", "2026-12-15");
    s.flag("2612.00002", "telemetry", "weak", "2026-12-15");
    assert_eq!(post_with(&s, &fake, &both).created, 3);
    let created = fake.calls("create_task");
    assert_eq!(created.len(), 3);

    let mut named: Vec<String> = Vec::new();
    for call in created.iter().filter(|c| c["project"] == "SCHED") {
        let profile = call["labels"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|l| l.as_str())
            .filter(|l| *l != post::FLAG_LABEL)
            .find_map(|l| l.strip_prefix("research-"))
            .unwrap()
            .to_string();
        assert_eq!(
            call["title"],
            json!(format!(
                "research: [{profile}] A paper on paging, {}",
                if profile == "scheduler" {
                    "2612.00001"
                } else {
                    "2612.00003"
                }
            ))
        );
        let body = call["body"].as_str().unwrap();
        assert_eq!(
            body.split("## Question\n\n")
                .nth(1)
                .unwrap()
                .split('\n')
                .next()
                .unwrap(),
            format!(
                "Is this paper relevant to SCHED (profile `{profile}`), and if so, to which of its problems?"
            )
        );
        // The rest of the body is as it is for a project of one profile.
        named.push(body.to_string());
    }
    assert_eq!(named.len(), 2);
    assert_ne!(named[0], named[1], "each flag names its own profile");

    // GPU has one profile, so its title and question name the project alone.
    let gpu = created.iter().find(|c| c["project"] == "GPU").unwrap();
    assert_eq!(
        gpu["title"],
        json!("research: A paper on paging, 2612.00002")
    );
    assert_eq!(
        gpu["body"].as_str().unwrap(),
        task_body_for_test("2612.00002", "GPU")
    );
}

/// The body `match post` sends for a flag of one profile in a project.
fn task_body_for_test(paper_id: &str, project: &str) -> String {
    format!(
        "https://arxiv.org/abs/{paper_id}\n\n**A paper on paging, {paper_id}**\n\n\
         We study offset paging in {paper_id}. It is slow.\n\n\
         ## Question\n\n\
         Is this paper relevant to {project}, and if so, to which of its problems?\n\n\
         ## How to answer\n\n\
         - Relevant: add a one-sentence progress note saying which problem the paper bears on and how, then accept the task.\n\
         - Not relevant: add a one-sentence progress note saying why not (for example, \"acts at the cluster scheduler, which {project} does not control\"), then decline the task (set its state to canceled).\n"
    )
}

#[test]
fn nothing_digested_before_post_from_is_posted() {
    let s = Setup::new();
    let fake = Fake::start();
    s.flag("2612.00001", "scheduler", "strong", "2026-12-14");
    s.flag("2612.00002", "scheduler", "weak", "2026-12-15");
    let r = post_once(&s, &fake, "2026-12-15");
    assert_eq!(r.created, 1);
    let created = fake.calls("create_task");
    assert_eq!(created.len(), 1);
    assert!(
        created[0]["body"]
            .as_str()
            .unwrap()
            .contains("https://arxiv.org/abs/2612.00002\n")
    );
    assert_eq!(
        post::posted_task(&s.db(), "2612.00001", "scheduler").unwrap(),
        None
    );
}

#[test]
fn the_task_has_nothing_the_judge_wrote() {
    let s = Setup::new();
    let fake = Fake::start();
    s.flag("2612.00001", "scheduler", "strong", "2026-12-15");
    post_once(&s, &fake, "2026-12-15");
    let a = &fake.calls("create_task")[0];
    let text = format!("{}\n{}\n{}", a["title"], a["body"], a["acceptance"]);
    for judge_wrote in [
        "JUDGE-REASON-TEXT",
        "JUDGE-MECHANISM-SENTENCE",
        "JUDGE-MATCHED-PROBLEM",
        "strong",
        "weak",
        "hash1",
    ] {
        assert!(!text.contains(judge_wrote), "{judge_wrote:?} in {text}");
    }
    let body = a["body"].as_str().unwrap();
    assert!(body.starts_with("https://arxiv.org/abs/2612.00001\n"));
    assert!(body.contains("We study offset paging in 2612.00001. It is slow."));
    assert!(body.contains("Is this paper relevant to SCHED"));
}

/// The run stops after create_task and before task_ref is recorded: the
/// next run finds the task by its link and does not create a second one.
#[test]
fn a_pair_is_posted_once_after_a_crash_between_create_and_record() {
    let s = Setup::new();
    let fake = Fake::start();
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    // A paper whose id the first one's starts with, in the same project.
    s.flag("2612.000011", "scheduler", "weak", "2026-12-15");
    post_once(&s, &fake, "2026-12-15");
    assert_eq!(fake.tasks().len(), 2);
    let before = s.task_ref("2612.00001", "scheduler").unwrap();
    // What a run killed between the two steps leaves.
    s.conn()
        .execute("UPDATE posted SET task_ref = NULL", [])
        .unwrap();
    let r = post_once(&s, &fake, "2026-12-15");
    assert_eq!((r.created, r.recovered, r.failed), (0, 2, 0));
    assert_eq!(fake.tasks().len(), 2, "a second task was created");
    assert_eq!(s.task_ref("2612.00001", "scheduler"), Some(before));
    assert_eq!(
        s.task_ref("2612.000011", "scheduler").as_deref(),
        Some("SCHED-2")
    );
}

/// create_task creates the task but its response is lost: the pair is
/// left unrecorded, and the next run finds the task instead of creating
/// another.
#[test]
fn a_lost_create_response_does_not_post_twice() {
    let s = Setup::new();
    let fake = Fake::start();
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    fake.state.lock().unwrap().lose_create_response = true;
    let r = post_once(&s, &fake, "2026-12-15");
    assert_eq!((r.created, r.failed), (0, 1));
    assert_eq!(
        post::posted_task(&s.db(), "2612.00001", "scheduler").unwrap(),
        Some(None)
    );
    fake.state.lock().unwrap().lose_create_response = false;
    let r = post_once(&s, &fake, "2026-12-15");
    assert_eq!((r.created, r.recovered), (0, 1));
    assert_eq!(fake.tasks().len(), 1);
    assert_eq!(
        s.task_ref("2612.00001", "scheduler").as_deref(),
        Some("SCHED-1")
    );
}

/// The response is lost, then the lead replaces the task's labels and
/// completes it before the next run: the task is still found, by its link,
/// and its answer read.
#[test]
fn a_lost_task_is_found_after_the_lead_relabels_and_completes_it() {
    let s = Setup::new();
    let fake = Fake::start();
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    fake.state.lock().unwrap().lose_create_response = true;
    post_once(&s, &fake, "2026-12-15");
    fake.state.lock().unwrap().lose_create_response = false;
    fake.complete("SCHED-1", &["relevant"], "Bears on paging.");
    let r = post_once(&s, &fake, "2026-12-15");
    assert_eq!((r.created, r.recovered), (0, 1));
    assert_eq!(fake.tasks().len(), 1);
    let f = feedback_once(&s, &fake);
    assert_eq!(f.relevant, 1);
}

/// A create_task that fails without creating: the pair is skipped, the
/// run goes on, and a later run creates it once.
#[test]
fn a_failed_create_is_tried_again_by_a_later_run() {
    let s = Setup::new();
    let fake = Fake::start();
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    s.flag("2612.00002", "scheduler", "weak", "2026-12-15");
    fake.state.lock().unwrap().fail_create = true;
    let r = post_once(&s, &fake, "2026-12-15");
    assert_eq!((r.created, r.failed), (0, 2));
    assert!(r.last_error.unwrap().contains("not applied"));
    fake.state.lock().unwrap().fail_create = false;
    let r = post_once(&s, &fake, "2026-12-15");
    assert_eq!((r.created, r.failed), (2, 0));
    assert_eq!(fake.tasks().len(), 2);
    post_once(&s, &fake, "2026-12-15");
    assert_eq!(fake.tasks().len(), 2);
}

#[test]
fn a_held_actors_proposed_task_is_recorded_and_read_without_error() {
    let s = Setup::new();
    let fake = Fake::start();
    fake.state.lock().unwrap().held = true;
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    let r = post_once(&s, &fake, "2026-12-15");
    assert_eq!((r.created, r.failed), (1, 0));
    assert_eq!(
        s.task_ref("2612.00001", "scheduler").as_deref(),
        Some("SCHED-1")
    );
    let t = &fake.tasks()[0];
    assert_eq!((t.state.as_str(), t.proposed), ("backlog", true));
    let f = feedback_once(&s, &fake);
    assert_eq!((f.read, f.open, f.failed), (1, 1, 0));
    assert!(s.feedback().is_empty());
}

#[test]
fn answers_are_read_back() {
    let s = Setup::new();
    let fake = Fake::start();
    for id in [
        "2612.00001",
        "2612.00002",
        "2612.00003",
        "2612.00004",
        "2612.00005",
    ] {
        s.flag(id, "scheduler", "weak", "2026-12-15");
    }
    post_once(&s, &fake, "2026-12-15");
    fake.complete(
        "SCHED-1",
        &["relevant", "research-flag"],
        "Bears on paging.",
    );
    fake.complete("SCHED-2", &["not-relevant"], "Acts at the scheduler.");
    fake.complete("SCHED-3", &["research-flag", "research-scheduler"], "");
    fake.cancel("SCHED-4");
    // SCHED-5 stays open.
    let f = feedback_once(&s, &fake);
    assert_eq!(
        (f.read, f.relevant, f.not_relevant, f.none, f.open, f.failed),
        (5, 1, 1, 2, 1, 0)
    );
    let lead = "lead/claude-code".to_string();
    assert_eq!(
        s.feedback(),
        vec![
            (
                "2612.00001".into(),
                "scheduler".into(),
                lead.clone(),
                "relevant".into(),
                Some("Bears on paging.".into()),
                Some("SCHED-1".into())
            ),
            (
                "2612.00002".into(),
                "scheduler".into(),
                lead.clone(),
                "not-relevant".into(),
                Some("Acts at the scheduler.".into()),
                Some("SCHED-2".into())
            ),
            (
                "2612.00003".into(),
                "scheduler".into(),
                lead.clone(),
                "none".into(),
                None,
                Some("SCHED-3".into())
            ),
            (
                "2612.00004".into(),
                "scheduler".into(),
                "alice/agent".into(),
                "none".into(),
                None,
                Some("SCHED-4".into())
            ),
        ]
    );
    // Answered tasks are not read again; the open one is.
    let before = fake.calls("get_task").len();
    let f = feedback_once(&s, &fake);
    assert_eq!((f.read, f.open), (1, 1));
    assert_eq!(fake.calls("get_task").len(), before + 1);
    assert_eq!(fake.calls("get_task").last().unwrap()["task"], "SCHED-5");
}

#[test]
fn a_web_answer_does_not_stop_the_tasks_answer_being_read() {
    let s = Setup::new();
    let fake = Fake::start();
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    post_once(&s, &fake, "2026-12-15");
    s.conn()
        .execute(
            "INSERT INTO feedback (paper_id, profile, source, answer, reason, task_ref, client, answered_at)
             VALUES ('2612.00001', 'scheduler', 'web', 'not-relevant', 'from the form', NULL, '192.0.2.5', '2026-12-16T00:00:00Z')",
            [],
        )
        .unwrap();
    fake.complete("SCHED-1", &["relevant"], "Bears on paging.");
    let f = feedback_once(&s, &fake);
    assert_eq!((f.read, f.relevant), (1, 1));
    let answers: Vec<(String, String)> = s.feedback().into_iter().map(|r| (r.2, r.3)).collect();
    assert_eq!(
        answers,
        vec![
            ("lead/claude-code".into(), "relevant".into()),
            ("web".into(), "not-relevant".into()),
        ]
    );
}

#[test]
fn a_weak_flag_turned_strong_raises_its_open_task_once() {
    let s = Setup::new();
    let fake = Fake::start();
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    s.flag("2612.00002", "scheduler", "weak", "2026-12-15");
    post_once(&s, &fake, "2026-12-15");
    // Both turn strong; the second was already answered.
    fake.complete("SCHED-2", &["relevant"], "Yes.");
    feedback_once(&s, &fake);
    s.flag("2612.00001", "scheduler", "strong", "2026-12-17");
    s.flag("2612.00002", "scheduler", "strong", "2026-12-17");
    let r = post_once(&s, &fake, "2026-12-15");
    assert_eq!((r.created, r.raised), (0, 1));
    let updates = fake.calls("update_task");
    assert_eq!(updates, vec![json!({"task": "SCHED-1", "priority": 2})]);
    post_once(&s, &fake, "2026-12-15");
    assert_eq!(fake.calls("update_task").len(), 1);
}

#[test]
fn a_wrong_token_is_refused() {
    let fake = Fake::start();
    let e = Client::connect(&fake.url, "wrong").err().unwrap();
    assert!(format!("{e:#}").contains("401"), "{e:#}");
}

fn post_with(s: &Setup, fake: &Fake, plan: &PostPlan) -> post::PostReport {
    post_at(s, fake, plan, s.next_run())
}

/// The `posted.verdict` of a pair.
fn posted_verdict(s: &Setup, id: &str, profile: &str) -> String {
    s.conn()
        .query_row(
            "SELECT verdict FROM posted WHERE paper_id = ?1 AND profile = ?2",
            params![id, profile],
            |r| r.get(0),
        )
        .unwrap()
}

/// A task deleted on the server is recorded as no answer from `missing`,
/// the run does not fail, and the next run does not ask for it again.
#[test]
fn a_task_not_found_is_recorded_once_as_no_answer() {
    let s = Setup::new();
    let fake = Fake::start();
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    s.flag("2612.00002", "scheduler", "weak", "2026-12-15");
    post_once(&s, &fake, "2026-12-15");
    fake.state.lock().unwrap().gone.insert("SCHED-1".into());
    let f = feedback_once(&s, &fake);
    assert_eq!(
        (f.read, f.open, f.missing, f.none, f.failed),
        (1, 1, 1, 0, 0)
    );
    assert_eq!(
        s.feedback(),
        vec![(
            "2612.00001".into(),
            "scheduler".into(),
            "missing".into(),
            "none".into(),
            None,
            Some("SCHED-1".into())
        )]
    );
    let f = feedback_once(&s, &fake);
    assert_eq!((f.read, f.open, f.missing, f.failed), (1, 1, 0, 0));
    assert_eq!(fake.calls_for("get_task", "SCHED-1"), 1);
}

/// Another tool error is not taken for `not found`: the task is counted
/// as failed and nothing is recorded.
#[test]
fn another_get_task_error_fails_and_records_nothing() {
    let s = Setup::new();
    let fake = Fake::start();
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    post_once(&s, &fake, "2026-12-15");
    fake.state.lock().unwrap().fail_get = true;
    let f = feedback_once(&s, &fake);
    assert_eq!((f.read, f.missing, f.failed), (0, 0, 1));
    assert!(s.feedback().is_empty());
}

/// The raise of a task deleted on the server is given up: the run does
/// not fail, and the next run makes no call for the task.
#[test]
fn the_raise_of_a_task_not_found_is_not_retried() {
    let s = Setup::new();
    let fake = Fake::start();
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    post_once(&s, &fake, "2026-12-15");
    fake.state.lock().unwrap().gone.insert("SCHED-1".into());
    s.flag("2612.00001", "scheduler", "strong", "2026-12-17");
    let r = post_once(&s, &fake, "2026-12-15");
    assert_eq!(
        (r.raised, r.missing, r.raise_failed, r.failed),
        (0, 1, 0, 0)
    );
    assert_eq!(posted_verdict(&s, "2612.00001", "scheduler"), "strong");
    let before = fake.state.lock().unwrap().calls.len();
    let r = post_once(&s, &fake, "2026-12-15");
    assert_eq!((r.missing, r.raise_failed), (0, 0));
    assert_eq!(fake.state.lock().unwrap().calls.len(), before);

    // Deleted after get_task read it, before update_task.
    s.flag("2612.00002", "scheduler", "weak", "2026-12-15");
    post_once(&s, &fake, "2026-12-15");
    fake.state
        .lock()
        .unwrap()
        .gone_for_update
        .insert("SCHED-2".into());
    s.flag("2612.00002", "scheduler", "strong", "2026-12-17");
    let r = post_once(&s, &fake, "2026-12-15");
    assert_eq!((r.raised, r.missing, r.raise_failed), (0, 1, 0));
    assert_eq!(posted_verdict(&s, "2612.00002", "scheduler"), "strong");
    post_once(&s, &fake, "2026-12-15");
    assert_eq!(fake.calls_for("update_task", "SCHED-2"), 1);
}

/// A priority the lead raised to 1 is not lowered to 2 when the weak flag
/// turns strong, and the raise is not tried again.
#[test]
fn a_raise_does_not_lower_a_priority_the_lead_set() {
    let s = Setup::new();
    let fake = Fake::start();
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    post_once(&s, &fake, "2026-12-15");
    fake.edit("SCHED-1", |t| t.priority = 1);
    s.flag("2612.00001", "scheduler", "strong", "2026-12-17");
    let r = post_once(&s, &fake, "2026-12-15");
    assert_eq!((r.raised, r.already_high, r.raise_failed), (0, 1, 0));
    assert!(fake.calls("update_task").is_empty());
    assert_eq!(fake.tasks()[0].priority, 1);
    assert_eq!(posted_verdict(&s, "2612.00001", "scheduler"), "strong");
    post_once(&s, &fake, "2026-12-15");
    assert_eq!(fake.calls_for("get_task", "SCHED-1"), 1);
}

/// A run stopped after inserting the row and before create_task, while the
/// flag was weak; by the next run it is strong. The task is created at
/// priority 2 and recorded strong, so no raise follows. A task created
/// weak and found by search is recorded weak and is raised the run after.
#[test]
fn a_recovered_pair_records_the_verdict_its_task_was_created_for() {
    let s = Setup::new();
    let fake = Fake::start();
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    s.conn()
        .execute(
            "INSERT INTO posted (paper_id, profile, task_ref, kind, verdict, prompt, posted_at)
             VALUES ('2612.00001', 'scheduler', NULL, 'flag', 'weak', 'hash1', '2026-12-15T06:00:00Z')",
            [],
        )
        .unwrap();
    s.flag("2612.00001", "scheduler", "strong", "2026-12-17");
    let r = post_once(&s, &fake, "2026-12-15");
    assert_eq!((r.created, r.recovered), (1, 0));
    assert_eq!(fake.calls("create_task")[0]["priority"], 2);
    assert_eq!(posted_verdict(&s, "2612.00001", "scheduler"), "strong");
    let r = post_once(&s, &fake, "2026-12-15");
    assert_eq!((r.raised, r.already_high), (0, 0));
    assert!(fake.calls("get_task").is_empty());
    assert!(fake.calls("update_task").is_empty());

    // Created weak, response lost, then the flag turns strong.
    s.flag("2612.00002", "scheduler", "weak", "2026-12-15");
    fake.state.lock().unwrap().lose_create_response = true;
    post_once(&s, &fake, "2026-12-15");
    fake.state.lock().unwrap().lose_create_response = false;
    s.flag("2612.00002", "scheduler", "strong", "2026-12-17");
    let r = post_once(&s, &fake, "2026-12-15");
    assert_eq!((r.created, r.recovered), (0, 1));
    assert_eq!(posted_verdict(&s, "2612.00002", "scheduler"), "weak");
    let r = post_once(&s, &fake, "2026-12-15");
    assert_eq!(r.raised, 1);
    assert_eq!(
        fake.calls("update_task"),
        vec![json!({"task": "SCHED-2", "priority": 2})]
    );
}

/// Two profiles post to one project, and both had a task for one paper
/// posted before links (Q, both create responses lost). Recovery takes
/// neither another profile's task (by its label) nor a task already
/// recorded for another pair (when the lead removed the profile labels). A
/// pair whose create_task never ran (P for gpukern) links to the task the
/// other profile's recovery records, and a stale recovery of that other
/// pair does not create a second task.
#[test]
fn recovery_does_not_take_another_pairs_task() {
    let s = Setup::new();
    let fake = Fake::start();
    let both = plan_to("SCHED", "SCHED");
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    s.flag("2612.00001", "gpukern", "weak", "2026-12-15");
    s.flag("2612.00002", "gpukern", "weak", "2026-12-15");
    s.flag("2612.00002", "scheduler", "weak", "2026-12-15");
    // P: scheduler's create response was lost (SCHED-1); gpukern's run
    // stopped before its create_task. Q: both responses were lost (SCHED-2
    // gpukern, SCHED-3 scheduler), and the lead kept only research-flag.
    server_task(&fake, "SCHED-1", "scheduler", "2612.00001");
    server_task(&fake, "SCHED-2", "gpukern", "2612.00002");
    server_task(&fake, "SCHED-3", "scheduler", "2612.00002");
    for t in ["SCHED-2", "SCHED-3"] {
        fake.edit(t, |t| t.labels = vec!["research-flag".into()]);
    }
    for (id, profile) in [
        ("2612.00001", "scheduler"),
        ("2612.00001", "gpukern"),
        ("2612.00002", "gpukern"),
        ("2612.00002", "scheduler"),
    ] {
        posted_row(&s, id, profile, None, "2026-12-15T06:00:00Z");
    }

    let r = post_with(&s, &fake, &both);
    assert_eq!(
        (r.created, r.recovered, r.linked, r.failed),
        (0, 3, 1, 0),
        "{r:?}"
    );
    assert_eq!(fake.tasks().len(), 3);
    assert_eq!(
        s.task_ref("2612.00001", "scheduler").as_deref(),
        Some("SCHED-1")
    );
    assert_eq!(
        posted_link(&s, "2612.00001", "gpukern"),
        ("link:scheduler".to_string(), None)
    );
    let mut q: Vec<String> = ["gpukern", "scheduler"]
        .iter()
        .map(|p| s.task_ref("2612.00002", p).unwrap())
        .collect();
    q.sort();
    assert_eq!(q, vec!["SCHED-2".to_string(), "SCHED-3".to_string()]);
    let r = post_with(&s, &fake, &both);
    assert_eq!((r.created, r.recovered, r.failed), (0, 0, 0), "{r:?}");
}

/// A profile removed from the plan still owns the task its earlier run
/// created: its `research-scheduler` label marks a task as another
/// pair's by that profile's `posted` row, so gpukern's recovery creates
/// its own task instead of taking SCHED-1, and the lead's answer on SCHED-1 is
/// not gpukern's.
#[test]
fn recovery_does_not_take_a_removed_profiles_task() {
    let s = Setup::new();
    let fake = Fake::start();
    // Run 1: scheduler (mapped to SCHED) has a flag, and its create response is lost,
    // so SCHED-1 exists and its `posted` row has task_ref NULL.
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    fake.state.lock().unwrap().lose_create_response = true;
    let r = post_once(&s, &fake, "2026-12-15");
    assert_eq!((r.created, r.recovered, r.failed), (0, 0, 1));
    fake.state.lock().unwrap().lose_create_response = false;
    assert_eq!(fake.tasks().len(), 1);
    assert_eq!(
        fake.tasks()[0].labels,
        vec!["research-flag", "research-scheduler"]
    );

    // Run 2: scheduler is unmapped. gpukern maps to SCHED, and a run of it
    // stopped before its create_task.
    let gpukern_only = PostPlan {
        post_from: NaiveDate::from_ymd_opt(2026, 12, 15).unwrap(),
        projects: BTreeMap::from([("gpukern".to_string(), "SCHED".to_string())]),
        prompts: prompts(),
        model: "m".to_string(),
        skip_old: false,
        dry_run: false,
        writes: researcher::write::Target::Direct,
        deadline: None,
        ref_retry_for: post::REF_RETRY_FOR,
    };
    s.flag("2612.00001", "gpukern", "weak", "2026-12-15");
    s.conn()
        .execute(
            "INSERT INTO posted (paper_id, profile, task_ref, kind, verdict, prompt, posted_at)
             VALUES ('2612.00001', 'gpukern', NULL, 'flag', 'weak', 'hash1', '2026-12-15T06:00:00Z')",
            [],
        )
        .unwrap();

    let r = post_with(&s, &fake, &gpukern_only);
    assert_eq!((r.created, r.recovered, r.failed), (1, 0, 0));
    assert_eq!(fake.tasks().len(), 2);
    assert_eq!(
        s.task_ref("2612.00001", "gpukern").as_deref(),
        Some("SCHED-2")
    );
    assert_eq!(s.task_ref("2612.00001", "scheduler"), None);
    let t = fake
        .tasks()
        .into_iter()
        .find(|t| t.reference == "SCHED-2")
        .unwrap();
    assert!(t.labels.contains(&"research-gpukern".to_string()), "{t:?}");

    // The lead answers SCHED-1; that is scheduler's task, not gpukern's.
    fake.complete("SCHED-1", &["relevant"], "Bears on paging.");
    let f = feedback_once(&s, &fake);
    assert_eq!((f.read, f.relevant, f.open, f.failed), (1, 0, 1, 0));
    assert!(s.feedback().is_empty());
}

/// The token reaches another autobahn (fake B) that has neither the task
/// nor its project: `not found` is not taken to mean the task is gone.
/// Nothing is recorded, each task counts as failed, the project is asked
/// about once, and the answer is read later from the right autobahn (A).
#[test]
fn a_task_not_found_in_a_project_the_actor_cannot_see_is_read_again() {
    let s = Setup::new();
    let a = Fake::start();
    let b = Fake::start();
    b.state
        .lock()
        .unwrap()
        .hidden_projects
        .insert("SCHED".into());
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    s.flag("2612.00002", "scheduler", "weak", "2026-12-15");
    post_once(&s, &a, "2026-12-15");

    let f = feedback_once(&s, &b);
    assert_eq!((f.read, f.missing, f.failed), (0, 0, 2));
    assert!(
        f.last_error
            .unwrap()
            .contains("project SCHED cannot be read")
    );
    assert!(s.feedback().is_empty());
    assert_eq!(b.calls("search_tasks").len(), 1);

    a.complete("SCHED-1", &["relevant"], "Bears on paging.");
    let f = feedback_once(&s, &a);
    assert_eq!((f.relevant, f.open, f.missing, f.failed), (1, 1, 0, 0));
    assert_eq!(s.feedback()[0].3, "relevant");
}

/// The same for a raise: a weak flag turned strong is not given up when
/// its task is `not found` in a project the actor cannot see, and is
/// raised on the right autobahn.
#[test]
fn a_raise_not_found_in_a_project_the_actor_cannot_see_is_retried() {
    let s = Setup::new();
    let a = Fake::start();
    let b = Fake::start();
    b.state
        .lock()
        .unwrap()
        .hidden_projects
        .insert("SCHED".into());
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    post_once(&s, &a, "2026-12-15");
    s.flag("2612.00001", "scheduler", "strong", "2026-12-17");

    let r = post_once(&s, &b, "2026-12-15");
    assert_eq!((r.raised, r.missing, r.raise_failed), (0, 0, 1));
    assert_eq!(posted_verdict(&s, "2612.00001", "scheduler"), "weak");

    let r = post_once(&s, &a, "2026-12-15");
    assert_eq!((r.raised, r.missing, r.raise_failed), (1, 0, 0));
    assert_eq!(a.tasks()[0].priority, 2);
}

/// Recovery compares a task's labels with the profiles' labels exactly.
/// `research-inter` is a prefix of `research-scheduler`, but no profile is
/// named `scheduler`, so a task carrying that label belongs to none of the
/// run's profiles and gpukern's recovery takes it. Under a prefix match the
/// task would count as `sched`'s, recovery would skip it and gpukern would
/// post a second task for the same pair.
#[test]
fn a_label_that_only_starts_with_a_profiles_is_not_another_profiles() {
    let s = Setup::new();
    let fake = Fake::start();
    // A run stopped after its create_task, so SCHED-1 exists and gpukern's
    // `posted` row has task_ref NULL.
    let ix = PostPlan {
        post_from: NaiveDate::from_ymd_opt(2026, 12, 15).unwrap(),
        projects: BTreeMap::from([("gpukern".to_string(), "SCHED".to_string())]),
        prompts: prompts(),
        model: "m".to_string(),
        skip_old: false,
        dry_run: false,
        writes: researcher::write::Target::Direct,
        deadline: None,
        ref_retry_for: post::REF_RETRY_FOR,
    };
    s.flag("2612.00001", "gpukern", "weak", "2026-12-15");
    fake.state.lock().unwrap().lose_create_response = true;
    post_with(&s, &fake, &ix);
    fake.state.lock().unwrap().lose_create_response = false;
    assert_eq!(fake.tasks().len(), 1);
    // The task carries a `research-<profile>` label no profile of this run
    // has: the scheduler profile was renamed to sched and scheduler has
    // no rows in `posted`.
    fake.edit("SCHED-1", |t| t.labels.push("research-scheduler".into()));
    assert_eq!(
        fake.tasks()[0].labels,
        vec!["research-flag", "research-gpukern", "research-scheduler"]
    );

    let both = PostPlan {
        post_from: NaiveDate::from_ymd_opt(2026, 12, 15).unwrap(),
        projects: BTreeMap::from([
            ("sched".to_string(), "SCHED".to_string()),
            ("gpukern".to_string(), "SCHED".to_string()),
        ]),
        prompts: prompts(),
        model: "m".to_string(),
        skip_old: false,
        dry_run: false,
        writes: researcher::write::Target::Direct,
        deadline: None,
        ref_retry_for: post::REF_RETRY_FOR,
    };
    let r = post_with(&s, &fake, &both);
    assert_eq!((r.created, r.recovered, r.failed), (0, 1, 0));
    assert_eq!(fake.tasks().len(), 1);
    assert_eq!(
        s.task_ref("2612.00001", "gpukern").as_deref(),
        Some("SCHED-1")
    );
}

/// A lead adds a `research-` label that names no profile in the plan to a
/// task whose create response was lost: recovery still takes the task.
#[test]
fn a_lead_added_research_label_does_not_stop_recovery() {
    let s = Setup::new();
    let fake = Fake::start();
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    fake.state.lock().unwrap().lose_create_response = true;
    post_once(&s, &fake, "2026-12-15");
    fake.state.lock().unwrap().lose_create_response = false;
    fake.edit("SCHED-1", |t| t.labels.push("research-later".into()));
    let r = post_once(&s, &fake, "2026-12-15");
    assert_eq!((r.created, r.recovered), (0, 1));
    assert_eq!(fake.tasks().len(), 1);
    assert_eq!(
        s.task_ref("2612.00001", "scheduler").as_deref(),
        Some("SCHED-1")
    );
}

/// Recovery records the verdict the lost create_task was sent with, not
/// the task's current priority: a strong task is recorded strong and not
/// read or raised, also after the lead lowered it to 3, and also when the
/// row was inserted weak by a run that stopped before its create_task.
#[test]
fn a_lost_strong_task_is_recovered_strong() {
    let s = Setup::new();
    let fake = Fake::start();
    s.flag("2612.00001", "scheduler", "strong", "2026-12-15");
    s.flag("2612.00002", "scheduler", "strong", "2026-12-15");
    s.flag("2612.00003", "scheduler", "weak", "2026-12-15");
    // 2612.00003: a run inserts its row weak and stops before create_task.
    s.conn()
        .execute(
            "INSERT INTO posted (paper_id, profile, task_ref, kind, verdict, prompt, posted_at)
             VALUES ('2612.00003', 'scheduler', NULL, 'flag', 'weak', 'hash1', '2026-12-15T06:00:00Z')",
            [],
        )
        .unwrap();
    s.flag("2612.00003", "scheduler", "strong", "2026-12-17");
    fake.state.lock().unwrap().lose_create_response = true;
    let r = post_once(&s, &fake, "2026-12-15");
    assert_eq!((r.created, r.failed), (0, 3));
    fake.state.lock().unwrap().lose_create_response = false;
    assert!(fake.tasks().iter().all(|t| t.priority == 2));
    // The lead lowers 2612.00002's task before the next run.
    let lowered = fake
        .tasks()
        .into_iter()
        .find(|t| t.body.contains("2612.00002"))
        .unwrap()
        .reference;
    fake.edit(&lowered, |t| t.priority = 3);

    let r = post_once(&s, &fake, "2026-12-15");
    assert_eq!((r.created, r.recovered, r.failed), (0, 3, 0));
    for id in ["2612.00001", "2612.00002", "2612.00003"] {
        assert_eq!(posted_verdict(&s, id, "scheduler"), "strong", "{id}");
    }
    let r = post_once(&s, &fake, "2026-12-15");
    assert_eq!((r.raised, r.already_high, r.raise_failed), (0, 0, 0));
    assert!(fake.calls("get_task").is_empty());
    assert!(fake.calls("update_task").is_empty());
    assert_eq!(fake.tasks().len(), 3);
}

/// An instance directory set up for `match post` and `match feedback`
/// against `url`: a token file, `[autobahn]` with post_from, and a profile
/// `valuecache` posting to SCHED.
fn post_instance(url: &str) -> (tempfile::TempDir, PathBuf) {
    // A short path, so a write socket beside the database fits in
    // `sockaddr_un` on macOS too.
    let dir = tempfile::Builder::new()
        .prefix("ra")
        .tempdir_in("/tmp")
        .unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    std::fs::write(root.join("token"), format!("{TOKEN}\n")).unwrap();
    std::fs::write(
        root.join("config.toml"),
        format!(
            "[judge]\nmodel = \"m\"\n\n[autobahn]\nurl = \"{url}\"\ntoken_file = \"token\"\npost_from = \"2026-12-01\"\n"
        ),
    )
    .unwrap();
    std::fs::create_dir(root.join("profiles")).unwrap();
    let profile = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("profiles/examples/valuecache.toml"),
    )
    .unwrap()
    .replacen(
        "name = \"valuecache\"\n",
        "name = \"valuecache\"\nautobahn = \"SCHED\"\n",
        1,
    );
    assert!(profile.contains("autobahn = \"SCHED\""));
    std::fs::write(root.join("profiles/valuecache.toml"), profile).unwrap();
    Db::open(&root.join("researcher.db")).unwrap();
    (dir, root)
}

fn researcher(instance: &Path, args: &[&str]) -> std::process::Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_researcher"))
        .current_dir(instance)
        .arg("--instance")
        .arg(instance)
        .args(args)
        .env_remove("RESEARCHER_INSTANCE")
        .env_remove("RESEARCHER_DB")
        .output()
        .unwrap()
}

fn exit_code(o: &std::process::Output) -> i32 {
    o.status.code().unwrap()
}

#[test]
fn the_cli_exits_0_on_success_and_1_when_a_call_fails() {
    let fake = Fake::start();
    let (_dir, root) = post_instance(&fake.url);
    let db = root.join("researcher.db");
    cli_flag(&db, "2612.00001", "valuecache", "weak", "2026-12-15");
    cli_flag(&db, "2612.00002", "valuecache", "weak", "2026-12-15");

    let o = researcher(&root, &["match", "post"]);
    assert_eq!(exit_code(&o), 0, "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(fake.tasks().len(), 2);
    let o = researcher(&root, &["match", "feedback"]);
    assert_eq!(exit_code(&o), 0, "{}", String::from_utf8_lossy(&o.stderr));

    // A task deleted on the server: two runs in a row exit 0, and the
    // second does not ask for it.
    fake.state.lock().unwrap().gone.insert("SCHED-1".into());
    for _ in 0..2 {
        let o = researcher(&root, &["match", "feedback"]);
        assert_eq!(exit_code(&o), 0, "{}", String::from_utf8_lossy(&o.stderr));
    }
    assert_eq!(fake.calls_for("get_task", "SCHED-1"), 2);

    // A get_task that fails otherwise: exit 1.
    fake.state.lock().unwrap().fail_get = true;
    let o = researcher(&root, &["match", "feedback"]);
    assert_eq!(exit_code(&o), 1, "{}", String::from_utf8_lossy(&o.stderr));
    fake.state.lock().unwrap().fail_get = false;

    // A create_task that fails: exit 1.
    cli_flag(&db, "2612.00003", "valuecache", "weak", "2026-12-15");
    // Not old, whatever the date the test runs on.
    judged(&db, "2612.00003", Utc::now());
    fake.state.lock().unwrap().fail_create = true;
    let o = researcher(&root, &["match", "post"]);
    assert_eq!(exit_code(&o), 1, "{}", String::from_utf8_lossy(&o.stderr));
    fake.state.lock().unwrap().fail_create = false;
    attempted(&db, "2612.00003", Utc::now() - TimeDelta::minutes(31));
    let o = researcher(&root, &["match", "post"]);
    assert_eq!(exit_code(&o), 0, "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(fake.tasks().len(), 3);

    // The config names another autobahn, which has neither the tasks
    // nor project SCHED: exit 1, nothing recorded; back on the right one,
    // the answer is read.
    let other = Fake::start();
    other
        .state
        .lock()
        .unwrap()
        .hidden_projects
        .insert("SCHED".into());
    let config = std::fs::read_to_string(root.join("config.toml")).unwrap();
    std::fs::write(
        root.join("config.toml"),
        config.replace(&fake.url, &other.url),
    )
    .unwrap();
    let answers = |db: &Path| -> i64 {
        Connection::open(db)
            .unwrap()
            .query_row("SELECT count(*) FROM feedback", [], |r| r.get(0))
            .unwrap()
    };
    let before = answers(&db);
    let o = researcher(&root, &["match", "feedback"]);
    assert_eq!(exit_code(&o), 1, "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(answers(&db), before);
    std::fs::write(root.join("config.toml"), &config).unwrap();
    fake.complete("SCHED-2", &["relevant"], "Bears on paging.");
    let o = researcher(&root, &["match", "feedback"]);
    assert_eq!(exit_code(&o), 0, "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(answers(&db), before + 1);

    // feedback runs without post_from.
    std::fs::write(
        root.join("config.toml"),
        format!(
            "[autobahn]\nurl = \"{}\"\ntoken_file = \"token\"\n",
            fake.url
        ),
    )
    .unwrap();
    let o = researcher(&root, &["match", "feedback"]);
    assert_eq!(exit_code(&o), 0, "{}", String::from_utf8_lossy(&o.stderr));
}

/// A profile named `flag` is refused, both by `profile check` and when
/// profiles are loaded for a run. `match post` labels every task it creates
/// `research-flag`, and a profile's own label is `research-<name>`. Every
/// task carries `research-flag`, so with a profile named `flag` every task
/// would carry another profile's label, and recovery for every other profile
/// would skip its own lost task and create a second one.
#[test]
fn a_profile_named_flag_is_refused() {
    let fake = Fake::start();
    let (_dir, root) = post_instance(&fake.url);
    let db = root.join("researcher.db");
    let valuecache = std::fs::read_to_string(root.join("profiles/valuecache.toml")).unwrap();
    let flag = valuecache.replacen("name = \"valuecache\"\n", "name = \"flag\"\n", 1);
    assert!(flag.contains("name = \"flag\"\n"));
    std::fs::write(root.join("profiles/flag.toml"), flag).unwrap();

    let o = researcher(&root, &["profile", "check"]);
    assert_eq!(exit_code(&o), 1);
    let out = format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(out.contains("\"flag\" is reserved"), "{out}");
    assert!(out.contains("research-flag"), "{out}");

    // Loading profiles for a run refuses it too, and posts nothing.
    cli_flag(&db, "2612.00001", "valuecache", "weak", "2026-12-15");
    let o = researcher(&root, &["match", "post"]);
    assert_eq!(exit_code(&o), 1);
    let out = format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(out.contains("\"flag\" is reserved"), "{out}");
    assert!(fake.tasks().is_empty());
}

/// What [`scripted`] does with one request.
#[derive(Clone, Copy)]
enum Reply {
    /// Succeed: an `initialize` result, a 202 for a notification.
    Ok,
    Status(u16),
    /// A JSON-RPC error for the request's id.
    RpcError,
    /// Read the request and never answer.
    Hang,
    /// Send the status line and headers, and never the body.
    StallBody(u16),
    /// Close the connection without a response.
    Close,
    /// A tool result that is a `not found` error.
    NotFound,
    /// A `create_task` result.
    Created,
    /// A `search_tasks` result with no tasks.
    NoTasks,
    /// A `get_task` result of an open task.
    OpenTask,
}

/// A server that gives request n the nth reply, one connection per request.
/// It stops listening before it sends the last reply, so a later request is
/// refused.
fn scripted(replies: &[Reply]) -> String {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let replies = replies.to_vec();
    std::thread::spawn(move || {
        let mut listener = Some(listener);
        for (i, reply) in replies.iter().enumerate() {
            let (stream, _) = listener.as_ref().unwrap().accept().unwrap();
            if i + 1 == replies.len() {
                listener = None;
            }
            let mut r = BufReader::new(stream);
            let mut length = 0;
            loop {
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = v.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; length];
            r.read_exact(&mut body).unwrap();
            let msg: Value = serde_json::from_slice(&body).unwrap();
            let mut stream = r.into_inner();
            let head = |status: u16, length: usize| {
                format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n\
                     Content-Length: {length}\r\nConnection: close\r\n\r\n"
                )
            };
            let (status, text) = match reply {
                Reply::Ok if msg.get("id").is_none() => (202, String::new()),
                Reply::Ok => (
                    200,
                    json!({"jsonrpc": "2.0", "id": msg["id"], "result": {}}).to_string(),
                ),
                Reply::Status(s) => (*s, "no".to_string()),
                Reply::NotFound => (
                    200,
                    json!({"jsonrpc": "2.0", "id": msg["id"],
                           "result": tool_error("not found: task \"SCHED-1\"")})
                    .to_string(),
                ),
                Reply::Created | Reply::NoTasks | Reply::OpenTask => {
                    let result = match reply {
                        Reply::Created => json!({"ref": "SCHED-1"}),
                        Reply::NoTasks => json!({"items": []}),
                        _ => json!({"task": {"state": "ready"}}),
                    };
                    let m = json!({"jsonrpc": "2.0", "id": msg["id"], "result": ok(result)});
                    (200, m.to_string())
                }
                Reply::RpcError => (
                    200,
                    json!({"jsonrpc": "2.0", "id": msg["id"],
                           "error": {"code": -32602, "message": "bad"}})
                    .to_string(),
                ),
                Reply::Hang => {
                    std::mem::forget(stream);
                    continue;
                }
                Reply::StallBody(s) => {
                    stream.write_all(head(*s, 10).as_bytes()).unwrap();
                    std::mem::forget(stream);
                    continue;
                }
                Reply::Close => continue,
            };
            let _ = stream.write_all((head(status, text.len()) + &text).as_bytes());
        }
    });
    url
}

/// Long enough for a loopback reply, short enough to wait out in a test.
const SHORT: std::time::Duration = std::time::Duration::from_secs(2);

/// The error of `connect` when request `replies.len()` of the handshake
/// (`initialize`, then `notifications/initialized`) gets the last reply.
fn connect_error(replies: &[Reply]) -> CallError {
    Client::connect_with_timeout(&scripted(replies), TOKEN, SHORT)
        .err()
        .unwrap()
}

/// The error of a tool call that gets `reply` on an open session.
fn call_error(reply: Reply) -> CallError {
    let url = scripted(&[Reply::Ok, Reply::Ok, reply]);
    let mut c = Client::connect_with_timeout(&url, TOKEN, SHORT).unwrap();
    c.call("get_task", json!({"task": "SCHED-1"})).unwrap_err()
}

/// The errors `reply` causes at each request: `initialize`,
/// `notifications/initialized` and a tool call. The notification's response
/// body is not read as JSON-RPC, so `RpcError` is not sent to it.
fn errors_at_each_request(reply: Reply) -> Vec<CallError> {
    let mut out = vec![connect_error(&[reply]), call_error(reply)];
    if !matches!(reply, Reply::RpcError) {
        out.push(connect_error(&[Reply::Ok, reply]));
    }
    out
}

#[test]
fn a_refused_connection_is_unreachable() {
    // Nothing listens on the port once the listener is dropped.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let e = Client::connect(&url, TOKEN).err().unwrap();
    assert!(matches!(e, CallError::Unreachable(_)), "{e:?}");

    // The server stops listening after the handshake.
    let mut c = Client::connect(&scripted(&[Reply::Ok, Reply::Ok]), TOKEN).unwrap();
    let e = c.call("get_task", json!({"task": "SCHED-1"})).unwrap_err();
    assert!(matches!(e, CallError::Unreachable(_)), "{e:?}");
}

#[test]
fn a_timeout_is_unreachable() {
    for reply in [Reply::Hang, Reply::StallBody(200)] {
        for e in errors_at_each_request(reply) {
            assert!(matches!(e, CallError::Unreachable(_)), "{e:?}");
        }
    }
}

#[test]
fn a_status_that_applies_to_every_call_is_unreachable() {
    for status in [500, 502, 503, 599, 401, 404, 429] {
        for e in errors_at_each_request(Reply::Status(status)) {
            assert!(matches!(e, CallError::Unreachable(_)), "{status}: {e:?}");
        }
    }
    // The status decides, even when the body never arrives.
    let e = call_error(Reply::StallBody(400));
    assert!(matches!(e, CallError::Http { status: 400, .. }), "{e:?}");
}

#[test]
fn any_other_error_status_is_an_http_error() {
    for status in [400, 403, 413, 422] {
        for e in errors_at_each_request(Reply::Status(status)) {
            assert!(
                matches!(e, CallError::Http { status: s, .. } if s == status),
                "{status}: {e:?}"
            );
        }
    }
}

#[test]
fn a_json_rpc_error_is_a_transport_error() {
    for e in errors_at_each_request(Reply::RpcError) {
        assert!(matches!(e, CallError::Transport(_)), "{e:?}");
    }
}

/// What a client sees of a server that is stopped with its request in
/// flight, or of a forwarder whose server is down.
#[test]
fn a_connection_closed_with_no_response_is_unreachable() {
    for e in errors_at_each_request(Reply::Close) {
        assert!(matches!(e, CallError::Unreachable(_)), "{e:?}");
    }
}

/// The message keeps the request and the status, both as a `CallError` and
/// inside an `anyhow::Error`.
#[test]
fn a_call_error_prints_its_context_and_cause() {
    let url = scripted(&[Reply::Ok, Reply::Ok, Reply::Status(400)]);
    let mut c = Client::connect(&url, TOKEN).unwrap();
    let e = c.call("get_task", json!({"task": "SCHED-1"})).unwrap_err();
    let want = format!("get_task at {url}/mcp: HTTP 400 Bad Request: no");
    assert_eq!(format!("{e:#}"), want);
    assert_eq!(format!("{e}"), format!("get_task at {url}/mcp"));
    assert_eq!(format!("{:#}", anyhow::Error::from(e)), want);

    let e = connect_error(&[Reply::Status(503)]);
    let e = format!("{:#}", anyhow::Error::from(e));
    assert!(
        e.starts_with("initializing an MCP session with http://")
            && e.ends_with("/mcp: HTTP 503 Service Unavailable: no"),
        "{e}"
    );
}

fn stamp(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Set the time of every judgement of `id`.
fn judged(db: &Path, id: &str, at: DateTime<Utc>) {
    Connection::open(db)
        .unwrap()
        .execute(
            "UPDATE judgements SET judged_at = ?2 WHERE paper_id = ?1",
            params![id, stamp(at)],
        )
        .unwrap();
}

/// Set `posted.posted_at` of `id`'s rows.
fn attempted(db: &Path, id: &str, at: DateTime<Utc>) {
    let n = Connection::open(db)
        .unwrap()
        .execute(
            "UPDATE posted SET posted_at = ?2 WHERE paper_id = ?1",
            params![id, stamp(at)],
        )
        .unwrap();
    assert!(n > 0, "no posted row for {id}");
}

fn posted_at(s: &Setup, id: &str, profile: &str) -> String {
    s.conn()
        .query_row(
            "SELECT posted_at FROM posted WHERE paper_id = ?1 AND profile = ?2",
            params![id, profile],
            |r| r.get(0),
        )
        .unwrap()
}

fn requests(fake: &Fake) -> usize {
    fake.state.lock().unwrap().requests
}

/// Run `match post` in a child process against a server that does not answer
/// create_task, kill it there, and check what later runs do.
fn a_killed_run_posts_once(create_first: bool) {
    let fake = Fake::start();
    let (_dir, root) = post_instance(&fake.url);
    let db = root.join("researcher.db");
    cli_flag(&db, "2612.00001", "valuecache", "weak", "2026-12-15");
    judged(&db, "2612.00001", Utc::now());
    fake.state.lock().unwrap().block_create = Some(create_first);
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_researcher"))
        .current_dir(&root)
        .arg("--instance")
        .arg(&root)
        .args(["match", "post"])
        .env_remove("RESEARCHER_INSTANCE")
        .env_remove("RESEARCHER_DB")
        .spawn()
        .unwrap();
    let started = std::time::Instant::now();
    while fake.calls("create_task").is_empty() {
        assert!(started.elapsed().as_secs() < 30, "no create_task");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    // SIGKILL.
    child.kill().unwrap();
    child.wait().unwrap();
    fake.state.lock().unwrap().block_create = None;
    assert_eq!(fake.tasks().len(), usize::from(create_first));

    let before = requests(&fake);
    let o = researcher(&root, &["match", "post"]);
    assert_eq!(exit_code(&o), 0, "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(requests(&fake), before);

    attempted(&db, "2612.00001", Utc::now() - TimeDelta::minutes(31));
    let o = researcher(&root, &["match", "post"]);
    assert_eq!(exit_code(&o), 0, "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(fake.calls("search_tasks").len(), 1);
    assert_eq!(fake.tasks().len(), 1);
    assert_eq!(
        fake.calls("create_task").len(),
        if create_first { 1 } else { 2 }
    );
}

#[test]
fn a_run_killed_before_the_task_is_created_posts_it_once() {
    a_killed_run_posts_once(false);
}

#[test]
fn a_run_killed_after_the_task_is_created_does_not_post_it_again() {
    a_killed_run_posts_once(true);
}

#[test]
fn a_failed_create_is_retried_30_minutes_after_the_last_attempt() {
    let s = Setup::new();
    let fake = Fake::start();
    let p = plan("2026-12-15");
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    fake.state.lock().unwrap().fail_create = true;
    post_at(&s, &fake, &p, minutes(0));
    for (at, attempts) in [(29, 1), (30, 2), (59, 2), (60, 3)] {
        let before = requests(&fake);
        post_at(&s, &fake, &p, minutes(at));
        assert_eq!(fake.calls("create_task").len(), attempts, "at {at}");
        if at == 29 || at == 59 {
            assert_eq!(requests(&fake), before, "a request at {at}");
        }
    }
    assert_eq!(posted_at(&s, "2612.00001", "scheduler"), stamp(minutes(60)));
}

#[test]
fn a_recovery_search_that_fails_is_retried_30_minutes_later() {
    let s = Setup::new();
    let fake = Fake::start();
    let p = plan("2026-12-15");
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    fake.state.lock().unwrap().fail_create = true;
    post_at(&s, &fake, &p, minutes(0));
    fake.state
        .lock()
        .unwrap()
        .hidden_projects
        .insert("SCHED".into());
    for (at, searches) in [(30, 1), (31, 1), (59, 1), (60, 2)] {
        let before = requests(&fake);
        post_at(&s, &fake, &p, minutes(at));
        assert_eq!(fake.calls("search_tasks").len(), searches, "at {at}");
        if at == 31 || at == 59 {
            assert_eq!(requests(&fake), before, "a request at {at}");
        }
    }
    assert_eq!(posted_at(&s, "2612.00001", "scheduler"), stamp(minutes(60)));
}

/// A clock a minute later at each reading, and the last reading.
fn ticking(from: DateTime<Utc>) -> (impl FnMut() -> DateTime<Utc>, Rc<Cell<DateTime<Utc>>>) {
    let last = Rc::new(Cell::new(from));
    let l = last.clone();
    let clock = move || {
        l.set(l.get() + TimeDelta::minutes(1));
        l.get()
    };
    (clock, last)
}

/// `posted_at` is read from the clock at each write: rows of one run differ,
/// and a recovery that creates the task again records the time of the
/// `create_task`, not of the search before it.
#[test]
fn posted_at_is_the_time_of_each_write() {
    let s = Setup::new();
    let fake = Fake::start();
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    s.flag("2612.00002", "scheduler", "weak", "2026-12-15");
    fake.state.lock().unwrap().fail_create = true;
    let (clock, _) = ticking(t0());
    post::run_post(
        &mut s.db(),
        || Ok(fake.client()),
        &plan("2026-12-15"),
        clock,
    )
    .unwrap();
    assert_ne!(
        posted_at(&s, "2612.00001", "scheduler"),
        posted_at(&s, "2612.00002", "scheduler")
    );

    s.conn()
        .execute("DELETE FROM posted WHERE paper_id = '2612.00002'", [])
        .unwrap();
    s.conn()
        .execute("DELETE FROM judgements WHERE paper_id = '2612.00002'", [])
        .unwrap();
    let (clock, last) = ticking(minutes(60));
    post::run_post(
        &mut s.db(),
        || Ok(fake.client()),
        &plan("2026-12-15"),
        clock,
    )
    .unwrap();
    assert_eq!(fake.calls("search_tasks").len(), 1);
    assert_eq!(posted_at(&s, "2612.00001", "scheduler"), stamp(last.get()));
}

/// A task found by the search carries the time of the search.
#[test]
fn a_recovered_row_records_the_time_of_the_search() {
    let s = Setup::new();
    let fake = Fake::start();
    let p = plan("2026-12-15");
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    fake.state.lock().unwrap().lose_create_response = true;
    post_at(&s, &fake, &p, minutes(0));
    let r = post_at(&s, &fake, &p, minutes(45));
    assert_eq!(r.recovered, 1);
    assert_eq!(posted_at(&s, "2612.00001", "scheduler"), stamp(minutes(45)));
}

#[test]
fn a_raise_waits_30_minutes_and_is_retried_30_minutes_after_it_fails() {
    let s = Setup::new();
    let fake = Fake::start();
    let p = plan("2026-12-15");
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    post_at(&s, &fake, &p, minutes(0));
    s.flag("2612.00001", "scheduler", "strong", "2026-12-16");
    fake.state.lock().unwrap().fail_get = true;

    let before = requests(&fake);
    post_at(&s, &fake, &p, minutes(29));
    assert_eq!(requests(&fake), before);
    let r = post_at(&s, &fake, &p, minutes(30));
    assert_eq!(r.raise_failed, 1);
    assert_eq!(posted_at(&s, "2612.00001", "scheduler"), stamp(minutes(30)));

    fake.state.lock().unwrap().fail_get = false;
    let before = requests(&fake);
    post_at(&s, &fake, &p, minutes(59));
    assert_eq!(requests(&fake), before);
    let r = post_at(&s, &fake, &p, minutes(60));
    assert_eq!(r.raised, 1);
    assert_eq!(posted_at(&s, "2612.00001", "scheduler"), stamp(minutes(60)));
}

/// When the old-row tests' judgements were made.
fn j() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 15, 0, 0, 0).unwrap()
}

/// Three rows whose next attempt fails: a NULL-ref row whose search gets a
/// tool error (2612.00001, gpukern), a NULL-ref row left by a create_task
/// that got HTTP 400 (2612.00002) and a raise that gets a tool error
/// (2612.00003). All judged at [`j`], last attempted at [`t0`].
fn three_failing_rows(s: &Setup, fake: &Fake) {
    let p = plan("2026-12-15");
    s.flag("2612.00001", "gpukern", "weak", "2026-12-15");
    fake.state.lock().unwrap().fail_create = true;
    post_at(s, fake, &p, t0());
    fake.state.lock().unwrap().fail_create = false;
    s.flag("2612.00002", "scheduler", "weak", "2026-12-15");
    fake.state.lock().unwrap().reject_create = true;
    post_at(s, fake, &p, t0());
    fake.state.lock().unwrap().reject_create = false;
    s.flag("2612.00003", "scheduler", "weak", "2026-12-15");
    post_at(s, fake, &p, t0());
    assert_eq!(s.task_ref("2612.00002", "scheduler"), None);
    s.flag("2612.00003", "scheduler", "strong", "2026-12-15");
    for id in ["2612.00001", "2612.00002", "2612.00003"] {
        judged(&s.path, id, j());
    }
    let mut f = fake.state.lock().unwrap();
    f.reject_create = true;
    f.fail_get = true;
    f.hidden_projects.insert("GPU".into());
}

#[test]
fn old_rows_do_not_fail_a_run_and_skip_old_leaves_them() {
    let s = Setup::new();
    let fake = Fake::start();
    three_failing_rows(&s, &fake);
    let all = plan("2026-12-15");
    let skip = PostPlan {
        skip_old: true,
        ..plan("2026-12-15")
    };

    // 6 days, and exactly 7, after the judgement the rows are not old.
    for at in [j() + TimeDelta::days(6), j() + TimeDelta::days(7)] {
        let r = post_at(&s, &fake, &skip, at);
        assert_eq!((r.failed, r.raise_failed), (2, 1), "{at}");
        assert_eq!((r.old, r.old_attempted, r.old_failed), (0, 0, 0));
    }

    let old = j() + TimeDelta::days(7) + TimeDelta::minutes(31);
    let before = requests(&fake);
    let r = post_at(&s, &fake, &skip, old);
    assert_eq!(requests(&fake), before);
    assert_eq!((r.failed, r.raise_failed), (0, 0));
    assert_eq!((r.old, r.old_attempted, r.old_failed), (3, 0, 0));

    let r = post_at(&s, &fake, &all, old);
    assert!(requests(&fake) > before);
    assert_eq!((r.failed, r.raise_failed), (0, 0));
    assert_eq!((r.old, r.old_attempted, r.old_failed), (3, 3, 3));

    // Attempted under 30 minutes ago: neither run makes a request.
    let before = requests(&fake);
    for p in [&skip, &all] {
        let r = post_at(&s, &fake, p, old + TimeDelta::minutes(29));
        assert_eq!((r.old, r.old_attempted, r.old_failed), (3, 0, 0));
    }
    assert_eq!(requests(&fake), before);
}

/// A NULL-ref row's age is the earliest judgement of the pair under the
/// prompt recorded in `posted`, by any model: a row with none is old, a
/// judgement under another prompt does not count, and a later judgement
/// under the row's prompt does not make it young while an earlier one is
/// there.
#[test]
fn a_null_ref_rows_age_is_its_earliest_judgement_under_its_prompt() {
    let s = Setup::new();
    let fake = Fake::start();
    let skip = PostPlan {
        skip_old: true,
        ..plan("2026-12-15")
    };
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    fake.state.lock().unwrap().fail_create = true;
    post_at(&s, &fake, &skip, t0());
    let judge = |model: &str, prompt: &str, verdict: &str, at: DateTime<Utc>| {
        judge_under(
            &s.path,
            "2612.00001",
            "scheduler",
            model,
            prompt,
            verdict,
            &stamp(at),
        );
    };
    s.conn().execute("DELETE FROM judgements", []).unwrap();
    let r = post_at(&s, &fake, &skip, minutes(60));
    assert_eq!((r.old, r.old_attempted), (1, 0));

    judge("m", "hash2", "weak", t0());
    let r = post_at(&s, &fake, &skip, minutes(60));
    assert_eq!((r.old, r.old_attempted), (1, 0));

    judge("other", "hash1", "none", t0() - TimeDelta::days(30));
    judge("m", "hash1", "weak", t0());
    let r = post_at(&s, &fake, &skip, minutes(60));
    assert_eq!((r.old, r.old_attempted), (1, 0));

    s.conn()
        .execute("DELETE FROM judgements WHERE model = 'other'", [])
        .unwrap();
    let r = post_at(&s, &fake, &skip, minutes(60));
    assert_eq!((r.old, r.failed), (0, 1));
}

/// A raise's age is that of the pair's strong judgement by the plan's model
/// under the current prompt.
#[test]
fn a_raises_age_is_its_strong_judgement_under_the_current_prompt() {
    let s = Setup::new();
    let fake = Fake::start();
    let skip = PostPlan {
        skip_old: true,
        ..plan("2026-12-15")
    };
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    post_at(&s, &fake, &skip, t0());
    assert_eq!(fake.tasks().len(), 1);
    // Strong 8 days before the run: old, and --skip-old leaves it.
    let run = t0() + TimeDelta::days(9);
    let judge = |verdict: &str, at: DateTime<Utc>| {
        judge_under(
            &s.path,
            "2612.00001",
            "scheduler",
            "m",
            "hash1",
            verdict,
            &stamp(at),
        );
    };
    judge("strong", run - TimeDelta::days(8));
    // An old judgement under another prompt does not count.
    judge_under(
        &s.path,
        "2612.00001",
        "scheduler",
        "m",
        "hash0",
        "weak",
        &stamp(run - TimeDelta::days(30)),
    );
    let before = requests(&fake);
    let r = post_at(&s, &fake, &skip, run);
    assert_eq!((r.old, r.raised), (1, 0));
    assert_eq!(requests(&fake), before);
    // Judged strong a day before the run: young, and raised.
    judge("strong", run - TimeDelta::days(1));
    let r = post_at(&s, &fake, &skip, run);
    assert_eq!((r.old, r.raised), (0, 1));
}

#[test]
fn a_first_attempt_of_an_old_pair_is_made_with_skip_old() {
    let s = Setup::new();
    let fake = Fake::start();
    let skip = PostPlan {
        skip_old: true,
        ..plan("2026-12-15")
    };
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    judged(&s.path, "2612.00001", j());
    let old = j() + TimeDelta::days(7) + TimeDelta::minutes(1);
    fake.state.lock().unwrap().reject_create = true;
    let r = post_at(&s, &fake, &skip, old);
    assert_eq!(fake.calls("create_task").len(), 1);
    assert_eq!(
        (r.failed, r.old, r.old_attempted, r.old_failed),
        (0, 1, 1, 1)
    );
    assert_eq!(
        post::posted_task(&s.db(), "2612.00001", "scheduler").unwrap(),
        Some(None)
    );

    let before = requests(&fake);
    post_at(&s, &fake, &skip, old + TimeDelta::hours(1));
    assert_eq!(requests(&fake), before);
    let r = post_at(&s, &fake, &plan("2026-12-15"), old + TimeDelta::hours(1));
    assert_eq!(fake.calls("create_task").len(), 2);
    assert_eq!((r.failed, r.old_failed), (0, 1));
}

/// A run against a server that answers the handshake and then as `replies`
/// say.
fn post_scripted(s: &Setup, plan: &PostPlan, replies: &[Reply]) -> post::PostReport {
    let mut all = vec![Reply::Ok, Reply::Ok];
    all.extend_from_slice(replies);
    let url = scripted(&all);
    let connect = || Client::connect_with_timeout(&url, TOKEN, SHORT);
    post::run_post(&mut s.db(), connect, plan, t0).unwrap()
}

/// An unreachable autobahn counts toward the exit status whatever the row's
/// age.
#[test]
fn an_old_row_that_cannot_reach_autobahn_fails_the_run() {
    let old = t0() - TimeDelta::days(30);
    // A NULL-ref row whose search times out.
    let s = Setup::new();
    let fake = Fake::start();
    fake.state.lock().unwrap().fail_create = true;
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    judged(&s.path, "2612.00001", old);
    post_at(&s, &fake, &plan("2026-12-15"), t0() - TimeDelta::hours(1));
    let r = post_scripted(&s, &plan("2026-12-15"), &[Reply::Hang]);
    assert_eq!((r.failed, r.old_failed, r.old_attempted), (1, 0, 1));

    // A first attempt, with skip_old.
    let s = Setup::new();
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    judged(&s.path, "2612.00001", old);
    let skip = PostPlan {
        skip_old: true,
        ..plan("2026-12-15")
    };
    let r = post_scripted(&s, &skip, &[Reply::Status(503)]);
    assert_eq!((r.failed, r.old_failed, r.old), (1, 0, 1));

    // A raise: the task is not found and the project's search gets a 503.
    let s = Setup::new();
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    post_at(
        &s,
        &Fake::start(),
        &plan("2026-12-15"),
        t0() - TimeDelta::hours(1),
    );
    s.flag("2612.00001", "scheduler", "strong", "2026-12-15");
    judged(&s.path, "2612.00001", old);
    let r = post_scripted(
        &s,
        &plan("2026-12-15"),
        &[Reply::NotFound, Reply::Status(503)],
    );
    assert_eq!((r.raise_failed, r.old_failed, r.missing), (1, 0, 0));
}

/// A run that cannot connect writes no `posted` row.
#[test]
fn a_failed_connect_ends_the_run_with_no_row() {
    let s = Setup::new();
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    let url = scripted(&[Reply::Status(503)]);
    let connect = || Client::connect_with_timeout(&url, TOKEN, SHORT);
    post::run_post(&mut s.db(), connect, &plan("2026-12-15"), t0).unwrap_err();
    assert_eq!(
        post::posted_task(&s.db(), "2612.00001", "scheduler").unwrap(),
        None
    );
}

/// Make every `INSERT INTO posted` for `id` fail, as a write to a full disk
/// does. [`let_posted_insert`] undoes it.
fn block_posted_insert(db: &Path, id: &str) {
    Connection::open(db)
        .unwrap()
        .execute_batch(&format!(
            "CREATE TRIGGER posted_insert_blocked BEFORE INSERT ON posted
             WHEN NEW.paper_id = '{id}'
             BEGIN SELECT RAISE(ABORT, 'the disk is full'); END;"
        ))
        .unwrap();
}

/// Let the writes [`block_posted_insert`] blocked work again.
fn let_posted_insert(db: &Path) {
    Connection::open(db)
        .unwrap()
        .execute_batch("DROP TRIGGER posted_insert_blocked")
        .unwrap();
}

/// How many `posted` rows `id` has.
fn posted_rows(db: &Path, id: &str) -> i64 {
    Connection::open(db)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM posted WHERE paper_id = ?1",
            params![id],
            |r| r.get(0),
        )
        .unwrap()
}

/// A `posted` insert that fails is a failure of that pair alone, like a
/// failed call (design realtime, section 2, "Old rows"): the pair gets no
/// task, because its row is what stops a second one, the pairs after it are
/// still posted, and a later run posts it once the write works.
#[test]
fn a_failed_posted_insert_skips_the_pair() {
    let s = Setup::new();
    let fake = Fake::start();
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    s.flag("2612.00002", "scheduler", "weak", "2026-12-15");
    // Judged the same minute, so the run takes them in id order and the pair
    // that cannot be written is the first.
    block_posted_insert(&s.path, "2612.00001");

    let r = post_once(&s, &fake, "2026-12-15");
    assert_eq!((r.created, r.failed, r.old, r.old_failed), (1, 1, 0, 0));
    assert!(
        r.last_error.as_deref().is_some_and(
            |e| e.contains("writing the pair's posted row") && e.contains("the disk is full")
        ),
        "{:?}",
        r.last_error
    );
    // Nothing was sent for the pair whose row failed, and it left no row.
    assert_eq!(fake.calls("create_task").len(), 1);
    assert_eq!(posted_rows(&s.path, "2612.00001"), 0);
    assert_eq!(
        s.task_ref("2612.00002", "scheduler").as_deref(),
        Some("SCHED-1")
    );

    // The next run posts the pair: with no row there is no 30 minutes to
    // wait, and the write works again.
    let_posted_insert(&s.path);
    let r = post_once(&s, &fake, "2026-12-15");
    assert_eq!((r.created, r.failed), (1, 0));
    assert_eq!(
        s.task_ref("2612.00001", "scheduler").as_deref(),
        Some("SCHED-2")
    );
}

/// The same through the command line: the run prints its summary with the
/// pair counted once failed, posts the pairs after it, and exits 1 as a run
/// with a failed pair does. A later run posts the pair and exits 0.
#[test]
fn the_cli_counts_a_failed_posted_insert_as_one_failed_pair() {
    let fake = Fake::start();
    let (_dir, root) = post_instance(&fake.url);
    let db = root.join("researcher.db");
    cli_flag(&db, "2612.00001", "valuecache", "weak", "2026-12-15");
    cli_flag(&db, "2612.00002", "valuecache", "weak", "2026-12-15");
    // Not old, whatever the date the test runs on, and in id order.
    let now = Utc::now();
    judged(&db, "2612.00001", now - TimeDelta::minutes(2));
    judged(&db, "2612.00002", now - TimeDelta::minutes(1));
    block_posted_insert(&db, "2612.00001");

    let o = researcher(&root, &["match", "post"]);
    let out = text(&o);
    assert_eq!(exit_code(&o), 1, "{out}");
    assert!(out.contains("created 1 tasks"), "{out}");
    assert!(out.contains("1 failed, 0 raises failed"), "{out}");
    assert!(out.contains("1 pairs failed against "), "{out}");
    assert!(
        out.contains("posting 2612.00001 valuecache: writing the pair's posted row:"),
        "{out}"
    );
    // Only the pair that could be written has a task.
    assert_eq!(fake.tasks().len(), 1);
    assert!(fake.tasks()[0].title.contains("2612.00002"));
    assert_eq!(posted_rows(&db, "2612.00001"), 0);

    let_posted_insert(&db);
    let o = researcher(&root, &["match", "post"]);
    let out = text(&o);
    assert_eq!(exit_code(&o), 0, "{out}");
    assert!(
        out.contains(
            "created 1 tasks, linked 0 pairs to another profile's task for the same paper, found 0"
        ),
        "{out}"
    );
    assert_eq!(fake.tasks().len(), 2);
    assert!(fake.tasks()[1].title.contains("2612.00001"));
}

/// A failed `posted` insert on a pair judged more than 7 days ago counts as
/// an old-pair failure (not `r.failed`, because it is not `Unreachable`), so
/// the CLI exits 0 and reports it in the old-pairs warning.
#[test]
fn an_old_pair_with_a_failed_posted_insert_counts_as_old_failed_and_exits_0() {
    let s = Setup::new();
    let fake = Fake::start();
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    s.flag("2612.00002", "scheduler", "weak", "2026-12-15");
    judged(&s.path, "2612.00001", t0() - TimeDelta::days(30));
    block_posted_insert(&s.path, "2612.00001");

    let r = post_once(&s, &fake, "2026-12-15");
    assert_eq!(
        (r.created, r.failed, r.old, r.old_attempted, r.old_failed),
        (1, 0, 1, 1, 1)
    );
    assert_eq!(r.last_error, None);
    assert_eq!(fake.calls("create_task").len(), 1);
    assert_eq!(posted_rows(&s.path, "2612.00001"), 0);

    // Through the CLI: exit 0 and old-pairs warning counts the failure.
    let cli_fake = Fake::start();
    let (_dir, root) = post_instance(&cli_fake.url);
    let db = root.join("researcher.db");
    cli_flag(&db, "2612.00001", "valuecache", "weak", "2026-12-15");
    judged(&db, "2612.00001", Utc::now() - TimeDelta::days(30));
    block_posted_insert(&db, "2612.00001");

    let o = researcher(&root, &["match", "post"]);
    let out = text(&o);
    assert_eq!(exit_code(&o), 0, "{out}");
    assert!(out.contains("0 failed, 0 raises failed"), "{out}");
    assert!(
        out.contains(
            "1 pairs to retry or raise were judged more than 7 days ago: 1 attempted, 1 failed"
        ),
        "{out}"
    );
    assert_eq!(cli_fake.tasks().len(), 0);
    assert_eq!(posted_rows(&db, "2612.00001"), 0);
}

#[test]
fn a_run_with_nothing_to_post_makes_no_request() {
    let fake = Fake::start();
    let (_dir, root) = post_instance(&fake.url);
    let o = researcher(&root, &["match", "post"]);
    assert_eq!(exit_code(&o), 0, "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(requests(&fake), 0);
}

#[test]
fn the_cli_skips_old_rows_with_skip_old_and_exits_0_when_they_fail() {
    let fake = Fake::start();
    let (_dir, root) = post_instance(&fake.url);
    let db = root.join("researcher.db");
    cli_flag(&db, "2612.00001", "valuecache", "weak", "2026-12-15");
    judged(&db, "2612.00001", Utc::now() - TimeDelta::days(30));
    fake.state.lock().unwrap().reject_create = true;
    let text = |o: &std::process::Output| {
        format!(
            "{}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        )
    };

    // The first attempt fails.
    let o = researcher(&root, &["match", "post", "--skip-old"]);
    assert_eq!(exit_code(&o), 0, "{}", text(&o));
    assert_eq!(fake.calls("create_task").len(), 1);
    attempted(&db, "2612.00001", Utc::now() - TimeDelta::minutes(31));

    let before = requests(&fake);
    let o = researcher(&root, &["match", "post", "--skip-old"]);
    assert_eq!(exit_code(&o), 0, "{}", text(&o));
    assert_eq!(requests(&fake), before);
    assert!(
        text(&o).contains("1 pairs to retry or raise were judged more than 7 days ago"),
        "{}",
        text(&o)
    );

    let o = researcher(&root, &["match", "post"]);
    assert_eq!(exit_code(&o), 0, "{}", text(&o));
    assert_eq!(fake.calls("create_task").len(), 2);
    assert!(text(&o).contains("1 attempted, 1 failed"), "{}", text(&o));
}

/// Wait for `n` create_task requests to be held.
fn wait_for_held(fake: &Fake, n: usize) {
    let started = std::time::Instant::now();
    while fake.state.lock().unwrap().holding < n {
        assert!(started.elapsed().as_secs() < 30, "no create_task held");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Start `researcher --instance <instance> <args>` with its output piped.
fn start_researcher(instance: &Path, args: &[&str]) -> std::process::Child {
    std::process::Command::new(env!("CARGO_BIN_EXE_researcher"))
        .current_dir(instance)
        .arg("--instance")
        .arg(instance)
        .args(args)
        .env_remove("RESEARCHER_INSTANCE")
        .env_remove("RESEARCHER_DB")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap()
}

fn text(o: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

#[test]
fn a_second_post_run_skips_or_fails_while_the_first_holds_the_lock() {
    let fake = Fake::start();
    let (_dir, root) = post_instance(&fake.url);
    let db = root.join("researcher.db");
    cli_flag(&db, "2612.00001", "valuecache", "weak", "2026-12-15");
    cli_flag(&db, "2612.00002", "valuecache", "weak", "2026-12-15");
    fake.state.lock().unwrap().hold_create = true;
    let first = start_researcher(&root, &["match", "post", "--if-free"]);
    wait_for_held(&fake, 1);

    let before = requests(&fake);
    let o = researcher(&root, &["match", "post", "--if-free"]);
    assert_eq!(exit_code(&o), 3, "{}", text(&o));
    let line = format!(
        "another post run is using this database ({}.post-lock is locked); skipping\n",
        db.display()
    );
    assert_eq!(text(&o), line);
    let o = researcher(&root, &["match", "post"]);
    assert_eq!(exit_code(&o), 1, "{}", text(&o));
    assert!(text(&o).contains("another post run"), "{}", text(&o));
    assert_eq!(requests(&fake), before);

    fake.state.lock().unwrap().hold_create = false;
    let o = first.wait_with_output().unwrap();
    assert_eq!(exit_code(&o), 0, "{}", text(&o));
    assert_eq!(fake.calls("create_task").len(), 2);
    assert_eq!(fake.tasks().len(), 2);
}

/// Set up an instance with one posted task that a lead has answered and one
/// flag not yet posted.
fn answered_and_unposted() -> (Fake, tempfile::TempDir, PathBuf) {
    let fake = Fake::start();
    let (dir, root) = post_instance(&fake.url);
    let db = root.join("researcher.db");
    cli_flag(&db, "2612.00001", "valuecache", "weak", "2026-12-15");
    let o = researcher(&root, &["match", "post"]);
    assert_eq!(exit_code(&o), 0, "{}", text(&o));
    fake.complete("SCHED-1", &["relevant"], "It applies.");
    cli_flag(&db, "2612.00002", "valuecache", "weak", "2026-12-15");
    (fake, dir, root)
}

fn answers(root: &Path) -> i64 {
    Connection::open(root.join("researcher.db"))
        .unwrap()
        .query_row("SELECT count(*) FROM feedback", [], |r| r.get(0))
        .unwrap()
}

#[test]
fn feedback_runs_while_a_post_holds_its_lock() {
    let (fake, _dir, root) = answered_and_unposted();
    fake.state.lock().unwrap().hold_create = true;
    let post = start_researcher(&root, &["match", "post", "--if-free"]);
    wait_for_held(&fake, 1);

    let o = researcher(&root, &["match", "feedback", "--if-free"]);
    assert_eq!(exit_code(&o), 0, "{}", text(&o));
    assert!(!text(&o).contains("is locked"), "{}", text(&o));
    assert_eq!(answers(&root), 1);

    fake.state.lock().unwrap().hold_create = false;
    let o = post.wait_with_output().unwrap();
    assert_eq!(exit_code(&o), 0, "{}", text(&o));
    assert!(!text(&o).contains("is locked"), "{}", text(&o));
    assert_eq!(fake.tasks().len(), 2);
}

#[test]
fn a_held_feedback_lock_skips_feedback_and_not_the_post() {
    let (fake, _dir, root) = answered_and_unposted();
    let _held = researcher::mirror::lock_runs(&root.join("researcher.db"), "feedback").unwrap();

    let before = requests(&fake);
    let o = researcher(&root, &["match", "feedback", "--if-free"]);
    assert_eq!(exit_code(&o), 3, "{}", text(&o));
    assert!(text(&o).contains("another feedback run"), "{}", text(&o));
    let o = researcher(&root, &["match", "feedback"]);
    assert_eq!(exit_code(&o), 1, "{}", text(&o));
    assert_eq!(requests(&fake), before);
    assert_eq!(answers(&root), 0);

    let o = researcher(&root, &["match", "post", "--if-free"]);
    assert_eq!(exit_code(&o), 0, "{}", text(&o));
    assert_eq!(fake.tasks().len(), 2);
}

/// Only a held lock is exit 3: a lock file that cannot be opened fails the
/// run, so a unit that can never post shows as failed.
#[test]
fn a_lock_file_that_cannot_be_opened_exits_1_with_if_free() {
    for command in ["post", "feedback"] {
        let fake = Fake::start();
        let (_dir, root) = post_instance(&fake.url);
        std::fs::create_dir(root.join(format!("researcher.db.{command}-lock"))).unwrap();
        let o = researcher(&root, &["match", command, "--if-free"]);
        assert_eq!(exit_code(&o), 1, "{command}: {}", text(&o));
        assert!(text(&o).contains("opening "), "{command}: {}", text(&o));
    }
}

// --- Candidates read from judgements (design-realtime.md, section 1) ------

/// The model and prompt of [`plan`], at `at`, not digested.
fn judge_now(s: &Setup, id: &str, verdict: &str, at: DateTime<Utc>) {
    flag_paper(&s.path, id);
    judge_under(&s.path, id, "scheduler", "m", "hash1", verdict, &stamp(at));
}

/// A paper row for `id`, as [`flag_at`] writes it.
fn flag_paper(db: &Path, id: &str) {
    Connection::open(db)
        .unwrap()
        .execute(
            "INSERT OR IGNORE INTO papers (id, datestamp, submitted, title, abstract, harvested_at)
             VALUES (?1, '2026-12-10', '2026-12-10T10:00:00Z', ?2, 'An abstract.', 'x')",
            params![id, format!("A paper on paging, {id}")],
        )
        .unwrap();
}

#[test]
fn a_flag_judged_and_never_digested_is_posted() {
    let s = Setup::new();
    let fake = Fake::start();
    judge_now(&s, "2612.00001", "strong", t0() - TimeDelta::minutes(2));
    let r = post_at(&s, &fake, &plan("2026-12-15"), t0());
    assert_eq!((r.created, r.failed), (1, 0));
    assert_eq!(fake.calls("create_task")[0]["priority"], 2);
    let c = s.conn();
    let (verdict, prompt): (String, String) = c
        .query_row(
            "SELECT verdict, prompt FROM posted WHERE paper_id = '2612.00001'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((verdict.as_str(), prompt.as_str()), ("strong", "hash1"));
}

/// After a profile edit the pair's flag under the old hash waits; judged
/// under the new hash, it is posted with the new verdict.
#[test]
fn a_flag_under_an_old_prompt_waits_for_the_current_one() {
    let s = Setup::new();
    let fake = Fake::start();
    flag_paper(&s.path, "2612.00001");
    judge_under(
        &s.path,
        "2612.00001",
        "scheduler",
        "m",
        "hash0",
        "weak",
        &stamp(t0()),
    );
    let r = post_at(&s, &fake, &plan("2026-12-15"), t0());
    assert_eq!(r.created, 0);
    assert_eq!(requests(&fake), 0);

    judge_now(&s, "2612.00001", "strong", t0());
    let r = post_at(&s, &fake, &plan("2026-12-15"), t0());
    assert_eq!(r.created, 1);
    assert_eq!(fake.calls("create_task")[0]["priority"], 2);
    assert_eq!(posted_verdict(&s, "2612.00001", "scheduler"), "strong");
}

/// A weak flag a digest reported before post_from is not posted; judged
/// strong later, it is posted strong.
#[test]
fn a_weak_flag_digested_before_post_from_is_posted_once_strong() {
    let s = Setup::new();
    let fake = Fake::start();
    s.flag("2612.00001", "scheduler", "weak", "2026-12-10");
    let r = post_at(&s, &fake, &plan("2026-12-15"), t0());
    assert_eq!(r.created, 0);

    judge_now(&s, "2612.00001", "strong", t0());
    let r = post_at(&s, &fake, &plan("2026-12-15"), t0());
    assert_eq!(r.created, 1);
    assert_eq!(fake.calls("create_task")[0]["priority"], 2);

    // A strong flag digested before post_from covers a later weak one.
    s.flag("2612.00002", "scheduler", "strong", "2026-12-10");
    judge_now(&s, "2612.00002", "weak", t0());
    let r = post_at(&s, &fake, &plan("2026-12-15"), t0());
    assert_eq!(r.created, 0);
}

/// A pair whose verdict under the current hash is none is not posted, even
/// with a flag under an earlier hash.
#[test]
fn a_pair_judged_none_under_the_current_prompt_is_not_posted() {
    let s = Setup::new();
    let fake = Fake::start();
    flag_paper(&s.path, "2612.00001");
    judge_under(
        &s.path,
        "2612.00001",
        "scheduler",
        "m",
        "hash0",
        "strong",
        &stamp(t0()),
    );
    judge_now(&s, "2612.00001", "none", t0());
    let r = post_at(&s, &fake, &plan("2026-12-15"), t0());
    assert_eq!(r.created, 0);
    assert_eq!(requests(&fake), 0);
}

/// No task is created before post_from, for a flag not digested at all.
#[test]
fn no_task_is_created_before_post_from() {
    let s = Setup::new();
    let fake = Fake::start();
    judge_now(&s, "2612.00001", "weak", t0());
    let tomorrow = (t0() + TimeDelta::days(1)).date_naive().to_string();
    let r = post_at(&s, &fake, &plan(&tomorrow), t0());
    assert_eq!(r.created, 0);
    assert_eq!(requests(&fake), 0);

    let today = t0().date_naive().to_string();
    let r = post_at(&s, &fake, &plan(&today), t0());
    assert_eq!(r.created, 1);
}

/// A posted weak pair judged strong under the current prompt is raised;
/// judged none, its task is left alone and no call is made.
#[test]
fn a_raise_follows_the_current_prompts_verdict() {
    let s = Setup::new();
    let fake = Fake::start();
    // 2612.00003 stays weak.
    for id in ["2612.00001", "2612.00002", "2612.00003"] {
        judge_now(&s, id, "weak", t0());
    }
    post_at(&s, &fake, &plan("2026-12-15"), t0());
    assert_eq!(fake.tasks().len(), 3);
    let later = t0() + TimeDelta::hours(1);

    judge_now(&s, "2612.00001", "strong", later);
    judge_now(&s, "2612.00002", "none", later);
    let r = post_at(&s, &fake, &plan("2026-12-15"), later);
    assert_eq!(
        (r.raised, r.created, r.failed, r.raise_failed),
        (1, 0, 0, 0)
    );
    let priorities: Vec<i64> = fake.tasks().iter().map(|t| t.priority).collect();
    assert_eq!(priorities, [2, 3, 3]);
    assert_eq!(fake.calls_for("get_task", "SCHED-1"), 1);
    assert_eq!(fake.calls_for("get_task", "SCHED-2"), 0);
    assert_eq!(fake.calls_for("get_task", "SCHED-3"), 0);

    // A strong flag under another hash raises nothing.
    flag_paper(&s.path, "2612.00002");
    judge_under(
        &s.path,
        "2612.00002",
        "scheduler",
        "m",
        "hash0",
        "strong",
        &stamp(later),
    );
    let before = requests(&fake);
    let r = post_at(&s, &fake, &plan("2026-12-15"), later + TimeDelta::hours(1));
    assert_eq!(r.raised, 0);
    assert_eq!(requests(&fake), before);
}

/// Only the plan's model's flags are posted; the others are counted.
#[test]
fn only_the_plans_models_flags_are_posted() {
    let s = Setup::new();
    let fake = Fake::start();
    judge_now(&s, "2612.00001", "weak", t0());
    flag_paper(&s.path, "2612.00002");
    judge_under(
        &s.path,
        "2612.00002",
        "scheduler",
        "other",
        "hash1",
        "strong",
        &stamp(t0()),
    );
    // A pair flagged by both is posted from the plan's model and not
    // counted.
    judge_under(
        &s.path,
        "2612.00001",
        "scheduler",
        "other",
        "hash1",
        "strong",
        &stamp(t0()),
    );
    let r = post_at(&s, &fake, &plan("2026-12-15"), t0());
    assert_eq!((r.created, r.other_model), (1, 1));
    assert_eq!(fake.calls("create_task")[0]["priority"], 3);
    assert_eq!(s.task_ref("2612.00002", "scheduler"), None);

    let other = PostPlan {
        model: "other".to_string(),
        ..plan("2026-12-15")
    };
    let r = post_at(&s, &fake, &other, t0());
    assert_eq!((r.created, r.other_model), (1, 0));
    assert_eq!(
        s.task_ref("2612.00002", "scheduler").as_deref(),
        Some("SCHED-2")
    );
}

/// `--dry-run` counts what a run would do and makes no request and no
/// write.
#[test]
fn a_dry_run_counts_and_changes_nothing() {
    let s = Setup::new();
    let fake = Fake::start();
    // Three weak tasks, then: 2612.00001's ref lost (to search for),
    // 2612.00003 judged strong (to raise), 2612.00004 new (to create).
    for id in ["2612.00001", "2612.00002", "2612.00003"] {
        judge_now(&s, id, "weak", t0());
    }
    let r = post_at(&s, &fake, &plan("2026-12-15"), t0());
    assert_eq!(r.created, 3);
    let later = t0() + TimeDelta::hours(1);
    judge_now(&s, "2612.00003", "strong", later);
    judge_now(&s, "2612.00004", "weak", later);
    s.conn()
        .execute(
            "UPDATE posted SET task_ref = NULL WHERE paper_id = '2612.00001'",
            [],
        )
        .unwrap();
    let dump = || -> Vec<(String, Option<String>, String, String)> {
        let c = s.conn();
        let mut st = c
            .prepare("SELECT paper_id, task_ref, verdict, posted_at FROM posted ORDER BY 1")
            .unwrap();
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    let rows = dump();
    let before = requests(&fake);
    let dry = PostPlan {
        dry_run: true,
        ..plan("2026-12-15")
    };
    let connect = || -> Result<Client, CallError> { panic!("a dry run connected") };
    let r = post::run_post(&mut s.db(), connect, &dry, || later).unwrap();
    assert_eq!((r.would_create, r.would_recover, r.would_raise), (1, 1, 1));
    assert_eq!(requests(&fake), before);
    assert_eq!(dump(), rows);
}

/// A NULL-ref row whose pair is then judged none is searched for and not
/// created again: found, its ref is recorded; not found, the row is kept and
/// searched for again 30 minutes after the attempt.
#[test]
fn a_lost_create_judged_none_is_searched_for_and_not_created() {
    let s = Setup::new();
    let fake = Fake::start();
    judge_now(&s, "2612.00001", "weak", t0());
    judge_now(&s, "2612.00002", "weak", t0());
    // 2612.00001's task exists and its response was lost; 2612.00002's
    // create failed, so no task exists.
    fake.state.lock().unwrap().lose_create_response = true;
    post_at(&s, &fake, &plan("2026-12-15"), t0());
    fake.state.lock().unwrap().lose_create_response = false;
    fake.state.lock().unwrap().gone.insert("SCHED-2".into());
    fake.edit("SCHED-2", |t| t.body = String::new());
    judge_now(&s, "2612.00001", "none", t0());
    judge_now(&s, "2612.00002", "none", t0());

    let r = post_at(&s, &fake, &plan("2026-12-15"), minutes(30));
    assert_eq!((r.recovered, r.created, r.failed), (1, 0, 1));
    assert_eq!(
        s.task_ref("2612.00001", "scheduler").as_deref(),
        Some("SCHED-1")
    );
    assert_eq!(s.task_ref("2612.00002", "scheduler"), None);
    assert_eq!(fake.calls("create_task").len(), 2);

    let searches = fake.calls("search_tasks").len();
    post_at(&s, &fake, &plan("2026-12-15"), minutes(59));
    assert_eq!(fake.calls("search_tasks").len(), searches);
    let r = post_at(&s, &fake, &plan("2026-12-15"), minutes(60));
    assert_eq!(fake.calls("search_tasks").len(), searches + 1);
    assert_eq!((r.created, r.failed), (0, 1));
    assert_eq!(fake.calls("create_task").len(), 2);
}

/// Without the judgements_flags index the run posts the same pairs, and
/// with it the candidate query searches the index.
#[test]
fn the_flags_index_changes_the_plan_and_not_the_result() {
    let run = |index: bool| {
        let s = Setup::new();
        let fake = Fake::start();
        judge_now(&s, "2612.00001", "weak", t0());
        judge_now(&s, "2612.00002", "strong", t0());
        judge_now(&s, "2612.00003", "none", t0());
        s.flag("2612.00004", "gpukern", "weak", "2026-12-15");
        // Dropped after the open the run uses, since every open creates it.
        let mut db = s.db();
        if !index {
            s.conn().execute("DROP INDEX judgements_flags", []).unwrap();
        }
        assert_eq!(db.has_flags_index().unwrap(), index);
        post::run_post(&mut db, || Ok(fake.client()), &plan("2026-12-15"), t0).unwrap();
        assert_eq!(db.has_flags_index().unwrap(), index);
        let c = s.conn();
        let mut st = c
            .prepare("SELECT paper_id, profile, verdict FROM posted ORDER BY 1, 2")
            .unwrap();
        let rows: Vec<(String, String, String)> = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let plan: Vec<String> = c
            .prepare(&format!("EXPLAIN QUERY PLAN {}", post::CANDIDATES))
            .unwrap()
            .query_map(params!["m", "scheduler", "hash1", "2026-12-15"], |r| {
                r.get::<_, String>(3)
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        (rows, plan.join("\n"))
    };
    let (with, plan_with) = run(true);
    let (without, plan_without) = run(false);
    assert_eq!(with.len(), 3);
    assert_eq!(with, without);
    assert!(
        plan_with.contains("USING INDEX judgements_flags"),
        "{plan_with}"
    );
    assert!(!plan_without.contains("judgements_flags"), "{plan_without}");
}

/// A fresh instance has the index and `match post` says nothing about it.
/// When it cannot be created, the CLI warns, naming the statement, and
/// still posts.
#[test]
fn the_cli_warns_when_the_flags_index_is_missing() {
    let fake = Fake::start();
    let (_dir, root) = post_instance(&fake.url);
    let db = root.join("researcher.db");
    cli_flag(&db, "2612.00001", "valuecache", "weak", "2026-12-15");
    let o = researcher(&root, &["match", "post"]);
    assert_eq!(exit_code(&o), 0, "{}", String::from_utf8_lossy(&o.stderr));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(!err.contains("judgements_flags"), "{err}");
    assert_eq!(fake.tasks().len(), 1);

    // A table of the index's name makes the build at open fail.
    Connection::open(&db)
        .unwrap()
        .execute_batch("DROP INDEX judgements_flags; CREATE TABLE judgements_flags (x)")
        .unwrap();
    cli_flag(&db, "2612.00002", "valuecache", "weak", "2026-12-15");
    let o = researcher(&root, &["match", "post"]);
    assert_eq!(exit_code(&o), 0, "{}", String::from_utf8_lossy(&o.stderr));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("judgements_flags index is missing"), "{err}");
    assert!(err.contains(post::FLAGS_INDEX), "{err}");
    assert_eq!(fake.tasks().len(), 2);
}

/// `match post --model M` posts M's flags only. Other models' flags judged
/// in the last 24 hours give a warning with their count; none give no
/// warning; only older ones are counted in the summary line, with no
/// warning.
#[test]
fn the_cli_counts_and_warns_about_other_models_flags() {
    let fake = Fake::start();
    let (_dir, root) = post_instance(&fake.url);
    let db = root.join("researcher.db");
    let hash = hash_of(&db, "valuecache");
    let now = Utc::now();
    let judge = |id: &str, model: &str, at: DateTime<Utc>| {
        flag_paper(&db, id);
        judge_under(&db, id, "valuecache", model, &hash, "weak", &stamp(at));
    };
    let post = |model: &str| {
        let o = researcher(&root, &["match", "post", "--model", model]);
        assert_eq!(exit_code(&o), 0, "{}", String::from_utf8_lossy(&o.stderr));
        (
            String::from_utf8_lossy(&o.stdout).to_string(),
            String::from_utf8_lossy(&o.stderr).to_string(),
        )
    };
    let warning = "from other models than";

    // No other model's flags: no warning.
    judge("2612.00001", "m2", now);
    let (out, err) = post("m2");
    assert!(
        out.contains("0 pairs flagged by models other than m2"),
        "{out}"
    );
    assert!(!err.contains(warning), "{err}");
    assert_eq!(fake.tasks().len(), 1);

    // Only flags older than 24 hours from another model: counted, no
    // warning.
    judge("2612.00002", "m3", now - TimeDelta::hours(25));
    let (out, err) = post("m2");
    assert!(
        out.contains("1 pairs flagged by models other than m2"),
        "{out}"
    );
    assert!(!err.contains(warning), "{err}");
    assert_eq!(fake.tasks().len(), 1);

    // One judged an hour ago: warned, naming the models.
    judge("2612.00003", "m4", now - TimeDelta::hours(1));
    let (out, err) = post("m2");
    assert!(
        out.contains("2 pairs flagged by models other than m2"),
        "{out}"
    );
    assert!(err.contains(warning), "{err}");
    assert!(err.contains("m3 (1)") && err.contains("m4 (1)"), "{err}");
    assert_eq!(fake.tasks().len(), 1);

    // The other model's run posts its flags.
    let (_, _) = post("m4");
    assert_eq!(fake.tasks().len(), 2);
}

/// A fake chat-completions server for `run_judge`: a paper whose title ends
/// in 0 is strong, in 1 or 2 weak, else none. Each reply waits `delay`, so
/// the judge's run overlaps the poster's.
fn fake_model(delay: std::time::Duration) -> String {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let mut len = 0;
                loop {
                    let mut h = String::new();
                    reader.read_line(&mut h).unwrap();
                    if h == "\r\n" || h.is_empty() {
                        break;
                    }
                    if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; len];
                reader.read_exact(&mut body).unwrap();
                let req: Value = serde_json::from_slice(&body).unwrap();
                let user = req["messages"][1]["content"].as_str().unwrap();
                let title = user.lines().next().unwrap();
                let verdict = match title.chars().last().unwrap() {
                    '0' => "strong",
                    '1' | '2' => "weak",
                    _ => "none",
                };
                std::thread::sleep(delay);
                let content = format!(
                    r#"{{"mechanism":"m","verdict":"{verdict}","matches":[],"reason":"r"}}"#
                );
                let reply = json!({"choices": [{"message": {"role": "assistant",
                    "content": content}, "finish_reason": "stop"}]})
                .to_string();
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n",
                    reply.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(reply.as_bytes());
            });
        }
    });
    base
}

/// A database at `path` with `n` papers submitted in November 2026, titled
/// `Paper <i>`.
fn judge_db(path: &Path, n: usize) {
    Db::open(path).unwrap();
    let c = Connection::open(path).unwrap();
    for i in 0..n {
        c.execute(
            "INSERT INTO papers (id, datestamp, submitted, title, abstract, harvested_at)
                 VALUES (?1, 'x', ?2, ?3, 'An abstract.', 'x')",
            params![
                format!("2611.{i:05}"),
                format!("2026-11-10T00:{:02}:{:02}Z", i / 60, i % 60),
                format!("Paper {i}")
            ],
        )
        .unwrap();
    }
}

/// `run_judge` and `match post` at once: every flag the judge stores is
/// posted exactly once, no poster run fails a pair, and the judge reports
/// what it reports with no poster.
#[test]
fn the_judge_and_the_poster_run_at_once() {
    use researcher::judge::{self, JudgePlan, Scope, Server};
    let papers = 60;
    let dir = tempfile::tempdir().unwrap();
    let profiles = dir.path().join("profiles");
    std::fs::create_dir(&profiles).unwrap();
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("profiles/examples/valuecache.toml"),
        profiles.join("valuecache.toml"),
    )
    .unwrap();
    let prompts = judge::load_prompts(&profiles, &[]).unwrap();
    let base = fake_model(std::time::Duration::from_millis(5));
    let judge_plan = JudgePlan {
        scope: Scope::Window {
            since: "2026-11-01".into(),
            until: "2026-12-01".into(),
        },
        jobs: 4,
        limit: None,
        profile_categories: false,
        writes: researcher::write::Target::Direct,
        lock: None,
        waits: researcher::judge::ClaimWaits::default(),
    };
    let judge_once = |path: &Path| {
        let server = Server::new(&base, "judge-model").unwrap();
        judge::run_judge(&mut Db::open(path).unwrap(), &server, &prompts, &judge_plan).unwrap()
    };

    // With no poster.
    let alone = dir.path().join("alone.db");
    judge_db(&alone, papers);
    let expected = judge_once(&alone);
    assert!(expected.strong > 0 && expected.weak > 0, "{expected:?}");

    let path = dir.path().join("r.db");
    judge_db(&path, papers);
    let fake = Fake::start();
    let plan = PostPlan {
        post_from: NaiveDate::from_ymd_opt(2026, 12, 1).unwrap(),
        projects: BTreeMap::from([("valuecache".to_string(), "SCHED".to_string())]),
        prompts: BTreeMap::from([("valuecache".to_string(), prompts[0].hash.clone())]),
        model: "judge-model".to_string(),
        skip_old: false,
        dry_run: false,
        writes: researcher::write::Target::Direct,
        deadline: None,
        ref_retry_for: post::REF_RETRY_FOR,
    };
    let done = std::sync::atomic::AtomicBool::new(false);
    let mut runs = 0;
    let report = std::thread::scope(|scope| {
        let judge = scope.spawn(|| {
            let r = judge_once(&path);
            done.store(true, std::sync::atomic::Ordering::SeqCst);
            r
        });
        loop {
            let last = done.load(std::sync::atomic::Ordering::SeqCst);
            let r = post::run_post(
                &mut Db::open(&path).unwrap(),
                || Ok(fake.client()),
                &plan,
                Utc::now,
            )
            .unwrap();
            runs += 1;
            assert_eq!((r.failed, r.raise_failed), (0, 0), "{r:?}");
            if last {
                break;
            }
        }
        judge.join().unwrap()
    });
    assert_eq!(report, expected);
    assert!(runs > 2, "the poster ran {runs} times");

    let flags: Vec<String> = {
        let c = Connection::open(&path).unwrap();
        let mut st = c
            .prepare(
                "SELECT paper_id FROM judgements WHERE verdict IN ('strong', 'weak')
                 ORDER BY paper_id",
            )
            .unwrap();
        st.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    assert_eq!(flags.len(), expected.strong + expected.weak);
    let mut posted: Vec<String> = fake
        .tasks()
        .iter()
        .map(|t| {
            t.body
                .split("https://arxiv.org/abs/")
                .nth(1)
                .unwrap()
                .chars()
                .take(10)
                .collect()
        })
        .collect();
    posted.sort();
    assert_eq!(posted, flags);
}

/// Flags `ids` for the scheduler, judged a minute apart from `from` on, so a
/// run takes them in this order.
fn flag_in_order(s: &Setup, ids: &[&str], from: DateTime<Utc>) {
    for (i, id) in ids.iter().enumerate() {
        s.flag(id, "scheduler", "weak", "2026-12-15");
        judged(&s.path, id, from + TimeDelta::minutes(i as i64));
    }
}

const FIVE: [&str; 5] = [
    "2612.00001",
    "2612.00002",
    "2612.00003",
    "2612.00004",
    "2612.00005",
];

/// `match post` at `now` with a client that waits [`IMPATIENT`] for a reply.
fn post_impatient(s: &Setup, fake: &Fake, plan: &PostPlan, now: DateTime<Utc>) -> post::PostReport {
    let connect = || Client::connect_with_timeout(&fake.url, TOKEN, IMPATIENT);
    post::run_post(&mut s.db(), connect, plan, || now).unwrap()
}

/// The client timeout of the tests that wait out several.
const IMPATIENT: std::time::Duration = std::time::Duration::from_secs(1);

/// A server that answers `initialize` and hangs on tool calls costs three
/// timeouts. The pairs not reached have no row and are posted by the next
/// run; the three that timed out are recovered 30 minutes later.
#[test]
fn a_hanging_autobahn_ends_the_run_after_three_pairs() {
    let s = Setup::new();
    let fake = Fake::start();
    let p = plan("2026-12-15");
    flag_in_order(&s, &FIVE, j());
    fake.state.lock().unwrap().outage = Some(Outage::Hang);
    let r = post_impatient(&s, &fake, &p, minutes(0));
    assert!(r.stopped);
    assert_eq!((r.created, r.failed), (0, 3));
    assert_eq!(fake.calls("create_task").len(), 3);
    let rows = FIVE.map(|id| posted_rows(&s.path, id));
    assert_eq!(rows, [1, 1, 1, 0, 0]);

    fake.state.lock().unwrap().outage = None;
    let r = post_at(&s, &fake, &p, minutes(2));
    assert!(!r.stopped);
    assert_eq!((r.created, r.failed), (2, 0));
    let r = post_at(&s, &fake, &p, minutes(30));
    assert_eq!((r.created, r.failed), (3, 0));
    assert_eq!(fake.calls("search_tasks").len(), 3);
    assert_eq!(fake.tasks().len(), 5);
}

/// The same when every pair is old, with and without `skip_old`: an outage
/// is not hidden by the old-row rule.
#[test]
fn a_hanging_autobahn_ends_a_run_of_only_old_pairs() {
    for skip_old in [false, true] {
        let s = Setup::new();
        let fake = Fake::start();
        flag_in_order(&s, &FIVE, t0() - TimeDelta::days(30));
        fake.state.lock().unwrap().outage = Some(Outage::Hang);
        let p = PostPlan {
            skip_old,
            ..plan("2026-12-15")
        };
        let r = post_impatient(&s, &fake, &p, t0());
        assert!(r.stopped, "skip_old {skip_old}");
        assert_eq!((r.failed, r.old_failed, r.old), (3, 0, 3));
        assert_eq!(fake.calls("create_task").len(), 3);
    }
}

/// The exit status and message of a run ended by the stop rule, through the
/// binary. Its client timeout is 60 s, so the outage is a 503.
#[test]
fn the_cli_exits_1_when_the_stop_rule_ends_a_run() {
    for (args, age) in [
        (&["match", "post"][..], 0),
        (&["match", "post"][..], 30),
        (&["match", "post", "--skip-old"][..], 30),
    ] {
        let fake = Fake::start();
        let (_dir, root) = post_instance(&fake.url);
        let db = root.join("researcher.db");
        for id in FIVE {
            cli_flag(&db, id, "valuecache", "weak", "2026-12-15");
            judged(&db, id, Utc::now() - TimeDelta::days(age));
        }
        fake.state.lock().unwrap().outage = Some(Outage::Status(503));
        let o = researcher(&root, args);
        let out = text(&o);
        assert_eq!(exit_code(&o), 1, "{args:?} {age}: {out}");
        assert!(out.contains("stopped after 3 consecutive pairs"), "{out}");
        assert_eq!(fake.calls("create_task").len(), 3);
    }

    let fake = Fake::start();
    let (_dir, root) = post_instance(&fake.url);
    let db = root.join("researcher.db");
    for id in FIVE {
        cli_flag(&db, id, "valuecache", "weak", "2026-12-15");
    }
    let o = researcher(&root, &["match", "post"]);
    assert_eq!(exit_code(&o), 0, "{}", text(&o));
    fake.state.lock().unwrap().outage = Some(Outage::Status(503));
    let o = researcher(&root, &["match", "feedback"]);
    let out = text(&o);
    assert_eq!(exit_code(&o), 1, "{out}");
    assert!(out.contains("stopped after 3 consecutive tasks"), "{out}");
    assert_eq!(fake.calls("get_task").len(), 3);
}

/// A refused connection ends the run at `connect`, with no row written, and
/// the next run posts every pair.
#[test]
fn a_refused_connection_ends_the_run_and_the_next_posts_every_pair() {
    let s = Setup::new();
    flag_in_order(&s, &FIVE, j());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let p = plan("2026-12-15");
    post::run_post(&mut s.db(), || Client::connect(&url, TOKEN), &p, t0).unwrap_err();
    assert_eq!(FIVE.map(|id| posted_rows(&s.path, id)), [0; 5]);
    let r = post_at(&s, &Fake::start(), &p, minutes(2));
    assert_eq!((r.created, r.failed), (5, 0));
}

/// A server that accepts and never answers costs one request, on
/// `initialize`, and leaves no row.
#[test]
fn a_hanging_initialize_ends_the_run_after_one_timeout() {
    let s = Setup::new();
    flag_in_order(&s, &FIVE, j());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let held = Arc::new(Mutex::new(Vec::new()));
    let h = held.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            h.lock().unwrap().push(stream);
        }
    });
    let connect = || Client::connect_with_timeout(&url, TOKEN, IMPATIENT);
    let e = post::run_post(&mut s.db(), connect, &plan("2026-12-15"), t0).unwrap_err();
    assert!(format!("{e:#}").contains("initializing"), "{e:#}");
    assert_eq!(held.lock().unwrap().len(), 1);
    assert_eq!(FIVE.map(|id| posted_rows(&s.path, id)), [0; 5]);
}

/// Three connections in a row closed with no response end the run, as
/// timeouts do.
#[test]
fn connections_closed_with_no_response_end_the_run() {
    let s = Setup::new();
    flag_in_order(&s, &FIVE, j());
    // The fourth pair would be answered: a run that went on would not stop.
    let mut replies = vec![Reply::Close; 3];
    replies.extend([Reply::RpcError; 2]);
    let r = post_scripted(&s, &plan("2026-12-15"), &replies);
    assert!(r.stopped);
    assert_eq!(r.failed, 3);
    assert_eq!(FIVE.map(|id| posted_rows(&s.path, id)), [1, 1, 1, 0, 0]);
}

/// Failures that belong to a pair or a project do not end the run: one paper
/// under three profiles whose create gets HTTP 400, and every pair of a
/// project the actor cannot see.
#[test]
fn failures_of_one_paper_or_project_skip_only_their_pairs() {
    let s = Setup::new();
    let fake = Fake::start();
    let mut p = plan("2026-12-15");
    p.projects.insert("telemetry".into(), "SCHED".into());
    for profile in ["gpukern", "scheduler", "telemetry"] {
        s.flag("2612.00001", profile, "weak", "2026-12-15");
    }
    // Three rows of project GPU whose recovery search is refused.
    let hidden = ["2612.00002", "2612.00003", "2612.00004"];
    for id in hidden {
        s.flag(id, "gpukern", "weak", "2026-12-15");
    }
    {
        let mut f = fake.state.lock().unwrap();
        f.fail_create = true;
        f.reject_papers.insert("2612.00001".into());
    }
    let r = post_at(&s, &fake, &p, minutes(0));
    // telemetry waits on scheduler's row in SCHED, tried a moment ago; its
    // retry 30 minutes later fails as the others do.
    assert_eq!((r.stopped, r.failed, r.waiting), (false, 5, 1), "{r:?}");
    {
        let mut f = fake.state.lock().unwrap();
        f.fail_create = false;
        f.hidden_projects.insert("GPU".into());
    }
    // Taken after the failing ones, by id.
    s.flag("2612.00005", "scheduler", "weak", "2026-12-15");
    let r = post_at(&s, &fake, &p, minutes(30));
    assert_eq!((r.stopped, r.created, r.failed), (false, 1, 6));
    s.flag("2612.00006", "scheduler", "weak", "2026-12-15");
    let r = post_at(&s, &fake, &p, minutes(60));
    assert_eq!((r.stopped, r.created, r.failed), (false, 1, 6));
}

/// How the failures of a run are counted: a pair that completes resets the
/// count, and a failure of the pair alone neither counts nor resets it.
#[test]
fn only_a_completed_pair_resets_the_unreachable_count() {
    use Reply::{RpcError, Status};
    let down = Status(503);
    let run = |replies: &[Reply]| {
        let s = Setup::new();
        let ids: Vec<String> = (1..=replies.len())
            .map(|i| format!("2612.{i:05}"))
            .collect();
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        flag_in_order(&s, &ids, j());
        let r = post_scripted(&s, &plan("2026-12-15"), replies);
        (r.stopped, r.created, r.failed)
    };
    let created = Reply::Created;
    assert_eq!(run(&[down, down, created, down, down]), (false, 1, 4));
    assert_eq!(
        run(&[down, RpcError, down, RpcError, down, created]),
        (true, 0, 5)
    );
    assert_eq!(run(&[RpcError, RpcError, RpcError, created]), (false, 1, 3));
}

/// A successful `search_tasks` does not reset the count: a server that
/// answers searches and fails creates still ends the run.
#[test]
fn a_search_that_answers_does_not_reset_the_unreachable_count() {
    let s = Setup::new();
    let fake = Fake::start();
    let p = plan("2026-12-15");
    flag_in_order(&s, &FIVE, j());
    fake.state.lock().unwrap().fail_create = true;
    post_at(&s, &fake, &p, t0() - TimeDelta::hours(1));
    let found = Reply::NoTasks;
    let down = Reply::Status(503);
    let r = post_scripted(
        &s,
        &p,
        &[found, down, found, down, found, down, found, down],
    );
    assert_eq!((r.stopped, r.failed), (true, 3));
}

/// Nor does a pair that only waits for another profile's task: with each
/// paper flagged by two profiles of one project, every failed create is
/// followed by a search that answers, and the third one ends the run.
#[test]
fn a_pair_that_waits_does_not_reset_the_unreachable_count() {
    let s = Setup::new();
    for (i, id) in FIVE.iter().enumerate() {
        for (profile, secs) in [("scheduler", 0), ("gpukern", 30)] {
            let at = stamp(j() + TimeDelta::seconds(60 * i as i64 + secs));
            judge_under(&s.path, id, profile, "m", "hash1", "weak", &at);
        }
    }
    let replies = [Reply::Status(503), Reply::NoTasks].repeat(FIVE.len());
    let r = post_scripted(&s, &plan_to("SCHED", "SCHED"), &replies);
    assert_eq!((r.stopped, r.failed, r.waiting), (true, 3, 2), "{r:?}");
}

/// A failed `posted` write is not an unreachable autobahn: three in a row do
/// not end the run, and one between two outages neither counts nor resets.
#[test]
fn failed_posted_writes_do_not_count_toward_the_stop() {
    let s = Setup::new();
    let fake = Fake::start();
    flag_in_order(&s, &FIVE, j());
    s.conn()
        .execute_batch(
            "CREATE TRIGGER posted_insert_blocked BEFORE INSERT ON posted
             WHEN NEW.paper_id < '2612.00004'
             BEGIN SELECT RAISE(ABORT, 'the disk is full'); END;",
        )
        .unwrap();
    let r = post_at(&s, &fake, &plan("2026-12-15"), t0());
    assert_eq!((r.stopped, r.created, r.failed), (false, 2, 3));

    let s = Setup::new();
    let fake = Fake::start();
    flag_in_order(&s, &FIVE, j());
    block_posted_insert(&s.path, "2612.00002");
    fake.state.lock().unwrap().outage = Some(Outage::Status(503));
    let r = post_at(&s, &fake, &plan("2026-12-15"), t0());
    assert_eq!((r.stopped, r.failed), (true, 4));
    assert_eq!(fake.calls("create_task").len(), 3);
    assert_eq!(FIVE.map(|id| posted_rows(&s.path, id)), [1, 0, 1, 1, 0]);
}

/// Five posted tasks, none answered.
fn five_posted() -> (Setup, Fake) {
    let s = Setup::new();
    let fake = Fake::start();
    flag_in_order(&s, &FIVE, j());
    assert_eq!(post_at(&s, &fake, &plan("2026-12-15"), t0()).created, 5);
    (s, fake)
}

#[test]
fn a_hanging_autobahn_ends_feedback_after_three_tasks() {
    let (s, fake) = five_posted();
    fake.state.lock().unwrap().outage = Some(Outage::Hang);
    let mut c = Client::connect_with_timeout(&fake.url, TOKEN, IMPATIENT).unwrap();
    let r = post::run_feedback(
        &mut s.db(),
        &mut c,
        t0(),
        researcher::write::Target::Direct,
        post::FEEDBACK_BUDGET,
    )
    .unwrap();
    assert_eq!((r.stopped, r.read, r.failed), (true, 0, 3));
    assert_eq!(fake.calls("get_task").len(), 3);

    fake.state.lock().unwrap().outage = None;
    let r = feedback_once(&s, &fake);
    assert_eq!((r.stopped, r.read, r.failed), (false, 5, 0));
}

/// `match feedback` counts as `match post` does.
#[test]
fn only_a_read_task_resets_the_unreachable_count_of_feedback() {
    let run = |replies: &[Reply]| {
        let (s, _fake) = five_posted();
        let mut all = vec![Reply::Ok, Reply::Ok];
        all.extend_from_slice(replies);
        let mut c = Client::connect_with_timeout(&scripted(&all), TOKEN, SHORT).unwrap();
        let r = post::run_feedback(
            &mut s.db(),
            &mut c,
            t0(),
            researcher::write::Target::Direct,
            post::FEEDBACK_BUDGET,
        )
        .unwrap();
        (r.stopped, r.read, r.failed)
    };
    let down = Reply::Status(503);
    let (open, bad) = (Reply::OpenTask, Reply::RpcError);
    assert_eq!(run(&[down, down, open, down, down]), (false, 1, 4));
    assert_eq!(run(&[down, bad, down, down, open]), (true, 0, 4));
    assert_eq!(run(&[bad, bad, bad, bad, open]), (false, 1, 4));
    // Tasks not found whose project cannot be searched because of one outage:
    // the search is sent again, so one failure is not counted three times.
    let gone = Reply::NotFound;
    let none = Reply::NoTasks;
    assert_eq!(
        run(&[gone, down, gone, none, gone, gone, gone]),
        (false, 0, 1)
    );
}

/// Every task of a project the actor cannot see fails, and the other
/// project's are read.
#[test]
fn feedback_skips_a_project_the_actor_cannot_see() {
    let s = Setup::new();
    let fake = Fake::start();
    for id in &FIVE[..4] {
        s.flag(id, "gpukern", "weak", "2026-12-15");
    }
    s.flag(FIVE[4], "scheduler", "weak", "2026-12-15");
    assert_eq!(post_at(&s, &fake, &plan("2026-12-15"), t0()).created, 5);
    {
        let mut f = fake.state.lock().unwrap();
        f.hidden_projects.insert("GPU".into());
        f.gone.extend((1..=4).map(|n| format!("GPU-{n}")));
    }
    for _ in 0..2 {
        let r = feedback_once(&s, &fake);
        assert_eq!((r.stopped, r.read, r.failed), (false, 1, 4));
    }
}

/// Make every `INSERT INTO feedback` for a paper in `ids` fail, as a write
/// to a full disk does. [`let_feedback_insert`] undoes it.
fn block_feedback_insert(db: &Path, ids: &[&str]) {
    let list = ids
        .iter()
        .map(|id| format!("'{id}'"))
        .collect::<Vec<_>>()
        .join(", ");
    Connection::open(db)
        .unwrap()
        .execute_batch(&format!(
            "CREATE TRIGGER feedback_insert_blocked BEFORE INSERT ON feedback
             WHEN NEW.paper_id IN ({list})
             BEGIN SELECT RAISE(ABORT, 'the disk is full'); END;"
        ))
        .unwrap();
}

fn let_feedback_insert(db: &Path) {
    Connection::open(db)
        .unwrap()
        .execute_batch("DROP TRIGGER feedback_insert_blocked")
        .unwrap();
}

/// A failed `feedback` insert neither resets nor adds to the count of
/// consecutive unreachable tasks.
#[test]
fn a_failed_feedback_insert_leaves_the_unreachable_count_alone() {
    let run = |blocked: &[&str], replies: &[Reply]| {
        let (s, _fake) = five_posted();
        block_feedback_insert(&s.path, blocked);
        let mut all = vec![Reply::Ok, Reply::Ok];
        all.extend_from_slice(replies);
        let mut c = Client::connect_with_timeout(&scripted(&all), TOKEN, SHORT).unwrap();
        let r = post::run_feedback(
            &mut s.db(),
            &mut c,
            t0(),
            researcher::write::Target::Direct,
            post::FEEDBACK_BUDGET,
        )
        .unwrap();
        (r.stopped, r.read, r.failed)
    };
    let (down, gone, none, open) = (
        Reply::Status(503),
        Reply::NotFound,
        Reply::NoTasks,
        Reply::OpenTask,
    );
    // Two unreachable, a task whose insert fails, one more unreachable: the
    // failed insert did not reset the count, so the run stops.
    assert_eq!(
        run(&[FIVE[2]], &[down, down, gone, none, down]),
        (true, 0, 4)
    );
    // Three failed inserts in a row are not three unreachable tasks.
    assert_eq!(
        run(
            &[FIVE[0], FIVE[1], FIVE[2]],
            &[gone, none, gone, gone, open, open]
        ),
        (false, 2, 3)
    );
}

/// A `feedback` insert that fails is a failure of that task alone, for an
/// answered task and for one recorded as `missing`: the tasks after it are
/// still read and recorded, and a later run records it.
#[test]
fn a_failed_feedback_insert_skips_the_task() {
    let s = Setup::new();
    let fake = Fake::start();
    flag_in_order(&s, &FIVE[..3], j());
    assert_eq!(post_at(&s, &fake, &plan("2026-12-15"), t0()).created, 3);
    fake.complete("SCHED-1", &["relevant"], "Bears on paging.");
    fake.state.lock().unwrap().gone.insert("SCHED-2".into());
    fake.complete("SCHED-3", &["not-relevant"], "Acts at the scheduler.");
    // The answered task and the missing one come first and cannot be written.
    block_feedback_insert(&s.path, &[FIVE[0], FIVE[1]]);

    let f = feedback_once(&s, &fake);
    assert_eq!(
        (
            f.read,
            f.relevant,
            f.not_relevant,
            f.missing,
            f.failed,
            f.stopped
        ),
        (2, 0, 1, 0, 2, false)
    );
    assert!(
        f.last_error.as_deref().is_some_and(
            |e| e.contains("writing the task's feedback row") && e.contains("the disk is full")
        ),
        "{:?}",
        f.last_error
    );
    // The task after them was still read, and is the only row.
    assert_eq!(fake.calls("get_task").len(), 3);
    let rows = s.feedback();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, FIVE[2]);

    // Nothing was recorded for the pairs, so the next run reads them again.
    let_feedback_insert(&s.path);
    let f = feedback_once(&s, &fake);
    assert_eq!((f.read, f.relevant, f.missing, f.failed), (1, 1, 1, 0));
    assert_eq!(s.feedback().len(), 3);
}

/// The same through the command line: the run prints its summary with the
/// failed tasks counted, records the tasks after them, and exits 1 with an
/// error that does not call a failed write a failed read. A later run records
/// them and exits 0.
#[test]
fn the_cli_counts_a_failed_feedback_insert_as_a_failed_task() {
    let fake = Fake::start();
    let (_dir, root) = post_instance(&fake.url);
    let db = root.join("researcher.db");
    for id in ["2612.00001", "2612.00002", "2612.00003"] {
        cli_flag(&db, id, "valuecache", "weak", "2026-12-15");
    }
    let o = researcher(&root, &["match", "post"]);
    assert_eq!(exit_code(&o), 0, "{}", text(&o));
    fake.complete("SCHED-1", &["relevant"], "It applies.");
    fake.state.lock().unwrap().gone.insert("SCHED-2".into());
    fake.complete("SCHED-3", &["relevant"], "It applies.");
    block_feedback_insert(&db, &["2612.00001", "2612.00002"]);

    let o = researcher(&root, &["match", "feedback"]);
    let out = text(&o);
    assert_eq!(exit_code(&o), 1, "{out}");
    assert!(out.contains("read 2 tasks: 1 relevant"), "{out}");
    assert!(
        out.contains("0 not found (recorded as no answer); 0 answers revised; 2 failed"),
        "{out}"
    );
    assert!(
        out.contains("2 tasks could not be read from ") && out.contains(" or recorded"),
        "{out}"
    );
    assert!(out.contains("writing the task's feedback row"), "{out}");
    assert_eq!(answers(&root), 1);

    let_feedback_insert(&db);
    let o = researcher(&root, &["match", "feedback"]);
    assert_eq!(exit_code(&o), 0, "{}", text(&o));
    assert_eq!(answers(&root), 3);
}

/// A write of the ref that finds the database locked past the busy timeout
/// is tried again until the lock is released.
#[test]
fn a_ref_write_blocked_past_the_busy_timeout_is_retried() {
    let s = Setup::new();
    let fake = Fake::start();
    flag_in_order(&s, &FIVE[..1], j());
    fake.state.lock().unwrap().hold_create = true;
    let busy = std::time::Duration::from_millis(50);
    let mut db = s.db();
    db.set_busy_timeout(busy).unwrap();
    let r = std::thread::scope(|scope| {
        let run =
            scope.spawn(|| post::run_post(&mut db, || Ok(fake.client()), &plan("2026-12-15"), t0));
        wait_for_held(&fake, 1);
        let lock = s.conn();
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        fake.state.lock().unwrap().hold_create = false;
        std::thread::sleep(20 * busy);
        assert!(!run.is_finished(), "the run did not wait for the lock");
        lock.execute_batch("ROLLBACK").unwrap();
        run.join().unwrap().unwrap()
    });
    assert_eq!((r.created, r.failed), (1, 0));
    assert_eq!(s.task_ref(FIVE[0], "scheduler").as_deref(), Some("SCHED-1"));
}

// --- Writes through serve (docs/design-serve-writes.md, task 4) ---

use researcher::write::{
    self as wr, Hook, Inserted, Listener, Retry, Sent, Serve, Settings, Target,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Retry timings for these tests: an attempt waits `reply` for its reply,
/// retries wait 50 ms doubling to 200 ms, and a write is retried for
/// `retry_for`.
fn retry(reply: Duration, retry_for: Duration) -> Retry {
    Retry {
        retry_for,
        reply_timeout: reply,
        first_wait: Duration::from_millis(50),
        max_wait: Duration::from_millis(200),
    }
}

fn through(listener: &Listener, retry: Retry) -> Target {
    Target::Serve(Serve {
        socket: listener.socket().to_path_buf(),
        retry,
    })
}

/// A listener on `s`'s database whose writes call `hook` before they
/// commit. Retried briefly after an earlier one stopped: a child process
/// another test is starting holds a copy of every open file until its exec,
/// and with it the `serve` lock.
fn listener(s: &Setup, hook: Option<Hook>) -> Listener {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let settings = Settings {
            before_commit: hook.clone(),
            ..Settings::default()
        };
        if let Some(l) = Listener::start_with(&s.path, settings).unwrap() {
            return l;
        }
        assert!(Instant::now() < deadline, "the serve lock is still held");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The operations a listener's hook saw, in order.
type Seen = Arc<Mutex<Vec<(String, Instant)>>>;

/// A hook that records each operation, and holds a write of `op` until
/// `release` is set.
fn holding(op: &'static str) -> (Hook, Seen, Arc<AtomicBool>) {
    let seen: Seen = Arc::default();
    let release = Arc::new(AtomicBool::new(false));
    let hook: Hook = {
        let (seen, release) = (seen.clone(), release.clone());
        Arc::new(move |o| {
            seen.lock().unwrap().push((o.to_string(), Instant::now()));
            if o == op {
                while !release.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            Ok(())
        })
    };
    (hook, seen, release)
}

fn ops(seen: &Seen) -> Vec<String> {
    seen.lock()
        .unwrap()
        .iter()
        .map(|(o, _)| o.clone())
        .collect()
}

fn posted_count(s: &Setup) -> i64 {
    s.conn()
        .query_row("SELECT count(*) FROM posted", [], |r| r.get(0))
        .unwrap()
}

fn post_plan(writes: Target, deadline: Option<Instant>, ref_retry_for: Duration) -> PostPlan {
    PostPlan {
        writes,
        deadline,
        ref_retry_for,
        ..plan("2026-12-15")
    }
}

/// Every `posted` row of a run is written by serve, and a second run
/// creates no task again. Red with `run_post`'s write client made
/// `Target::Direct`.
#[test]
fn match_post_writes_every_posted_row_through_serve() {
    let s = Setup::new();
    let fake = Fake::start();
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    s.flag("2612.00002", "gpukern", "strong", "2026-12-16");
    let (hook, seen, _release) = holding("none");
    let l = listener(&s, Some(hook));
    let plan = post_plan(
        through(&l, retry(Duration::from_secs(20), Duration::from_secs(60))),
        None,
        post::REF_RETRY_FOR,
    );
    let r = post_at(&s, &fake, &plan, t0());
    assert_eq!((r.created, r.failed), (2, 0));
    assert_eq!(r.writes.direct, 0, "{:?}", r.writes);
    assert_eq!(r.writes.via_serve, 6, "{:?}", r.writes);
    let mut seen = ops(&seen);
    seen.sort();
    assert_eq!(
        seen,
        [
            "posted.insert",
            "posted.insert",
            "posted.prepare",
            "posted.prepare",
            "posted.set_task_ref",
            "posted.set_task_ref"
        ]
    );
    assert!(s.task_ref("2612.00001", "scheduler").is_some());
    assert!(s.task_ref("2612.00002", "gpukern").is_some());
    // A later run creates nothing again.
    let r = post_at(&s, &fake, &plan, t0() + TimeDelta::hours(1));
    assert_eq!(r.created, 0);
    assert_eq!(fake.calls("create_task").len(), 2);
}

/// A listener that stops answering after `posted.prepare`: the pair whose
/// `create_task` ran gets its full `set_task_ref` retry, past the deadline,
/// and no other pair starts after the deadline. Red with the task ref's
/// write bounded by the deadline (it ends at about 1 s, not 3 s).
#[test]
fn the_task_ref_gets_its_full_retry_past_the_deadline() {
    let s = Setup::new();
    let fake = Fake::start();
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    s.flag("2612.00002", "scheduler", "weak", "2026-12-16");
    s.flag("2612.00003", "gpukern", "strong", "2026-12-16");
    let (hook, seen, release) = holding("posted.set_task_ref");
    let l = listener(&s, Some(hook));
    let ref_retry_for = Duration::from_secs(3);
    let start = Instant::now();
    let plan = post_plan(
        through(
            &l,
            retry(Duration::from_millis(300), Duration::from_secs(60)),
        ),
        Some(start + Duration::from_secs(1)),
        ref_retry_for,
    );
    let r = post::run_post(&mut s.db(), || Ok(fake.client()), &plan, t0).unwrap();
    let took = start.elapsed();
    release.store(true, Ordering::SeqCst);
    assert!(
        took >= ref_retry_for,
        "the task ref was retried for {took:?}"
    );
    assert!(
        took < ref_retry_for + Duration::from_secs(5),
        "the run took {took:?}"
    );
    assert_eq!(fake.calls("create_task").len(), 1);
    assert_eq!((r.created, r.failed, r.left), (0, 1, 2), "{r:?}");
    let seen = ops(&seen);
    assert_eq!(
        seen,
        ["posted.insert", "posted.prepare", "posted.set_task_ref"],
        "no write of another pair"
    );
    assert_eq!(posted_count(&s), 1, "no other pair started");
}

/// A deadline that passes while the first pair's `create_task` runs: that
/// pair is finished, no pair starts after it, and the run, on the direct
/// path, prints how many pairs it left and has no error, so `match post`
/// exits 0. Red with the pair-start check in `run_post` and the deadline
/// bound of `PostWrites::insert_row` both removed; either alone stops the
/// next pair before its first write.
#[test]
fn a_run_past_its_deadline_starts_no_pair_and_exits_0() {
    let s = Setup::new();
    let fake = Fake::start();
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    s.flag("2612.00002", "scheduler", "weak", "2026-12-16");
    s.flag("2612.00003", "gpukern", "strong", "2026-12-16");
    fake.state.lock().unwrap().hold_create = true;
    let held = fake.state.clone();
    let start = Instant::now();
    let deadline = start + Duration::from_millis(500);
    std::thread::spawn(move || {
        while held.lock().unwrap().holding == 0 || Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(200));
        held.lock().unwrap().hold_create = false;
    });
    let plan = post_plan(Target::Direct, Some(deadline), post::REF_RETRY_FOR);
    let r = post::run_post(&mut s.db(), || Ok(fake.client()), &plan, t0).unwrap();
    assert!(start.elapsed() >= Duration::from_millis(700));
    assert_eq!((r.created, r.failed, r.left), (1, 0, 2), "{r:?}");
    assert_eq!(fake.calls("create_task").len(), 1);
    assert!(s.task_ref("2612.00001", "scheduler").is_some());
    assert_eq!(posted_count(&s), 1, "no pair started after the deadline");
    let line = r.summary("m");
    assert!(
        line.ends_with("the run's deadline passed, leaving 2 pairs to a later run"),
        "{line}"
    );
    assert_eq!(r.error(&fake.url), None, "exits 0");
}

/// A `posted.insert` that ends after the deadline: no `posted.prepare` is
/// attempted after it, so the pair does not reach `create_task`, and it
/// counts as left, not failed. Red with `PostWrites::prepare` not bounded
/// by the deadline.
#[test]
fn no_prepare_is_attempted_after_the_deadline() {
    let s = Setup::new();
    let fake = Fake::start();
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    s.flag("2612.00002", "gpukern", "strong", "2026-12-16");
    let start = Instant::now();
    let deadline = start + Duration::from_millis(500);
    let seen: Seen = Arc::default();
    let hook: Hook = {
        let seen = seen.clone();
        Arc::new(move |o| {
            seen.lock().unwrap().push((o.to_string(), Instant::now()));
            if o == "posted.insert" {
                std::thread::sleep(Duration::from_millis(1000));
            }
            Ok(())
        })
    };
    let l = listener(&s, Some(hook));
    let plan = post_plan(
        through(&l, retry(Duration::from_secs(20), Duration::from_secs(60))),
        Some(deadline),
        post::REF_RETRY_FOR,
    );
    let r = post::run_post(&mut s.db(), || Ok(fake.client()), &plan, t0).unwrap();
    assert_eq!(ops(&seen), ["posted.insert"]);
    assert!(seen.lock().unwrap()[0].1 < deadline);
    assert_eq!(fake.calls("create_task").len(), 0);
    assert_eq!((r.created, r.failed, r.left), (0, 0, 2), "{r:?}");
    assert_eq!(r.error(&fake.url), None);
    // The pair's row is there with no task: a later run looks for it.
    assert_eq!(s.task_ref("2612.00001", "scheduler"), None);
    assert_eq!(posted_count(&s), 1);
}

/// A row for the pair that appears between the candidate read and
/// `posted.insert` is a conflict: no task is created, through serve or
/// directly. Red with `PostWrites::insert_row` taking a conflict as written.
#[test]
fn a_pair_another_run_inserted_gets_no_task() {
    for direct in [false, true] {
        let s = Setup::new();
        let fake = Fake::start();
        s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
        let l = listener(&s, None);
        let writes = if direct {
            Target::Direct
        } else {
            through(&l, retry(Duration::from_secs(20), Duration::from_secs(20)))
        };
        let plan = post_plan(writes, None, post::REF_RETRY_FOR);
        // `run_post` connects after it has read its candidates.
        let connect = || {
            s.conn()
                .execute(
                    "INSERT INTO posted (paper_id, profile, task_ref, kind, verdict, prompt,
                                         posted_at)
                     VALUES ('2612.00001', 'scheduler', NULL, 'flag', 'weak', 'hash1',
                             '2026-12-16T05:59:00Z')",
                    [],
                )
                .unwrap();
            Ok(fake.client())
        };
        let r = post::run_post(&mut s.db(), connect, &plan, t0).unwrap();
        assert_eq!((r.created, r.failed), (0, 1), "{r:?}");
        assert_eq!(fake.calls("create_task").len(), 0, "direct: {direct}");
    }
}

/// `serve` refuses every `posted.insert` with `database`: its retries end
/// with the run's deadline. Red with `PostWrites::bounded` returning the
/// target's own `retry_for`.
#[test]
fn retries_through_serve_end_with_the_deadline() {
    let s = Setup::new();
    let fake = Fake::start();
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    let hook: Hook = Arc::new(|_| {
        Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            None,
        ))
    });
    let l = listener(&s, Some(hook));
    let start = Instant::now();
    let deadline = start + Duration::from_secs(1);
    let plan = post_plan(
        through(&l, retry(Duration::from_secs(20), Duration::from_secs(15))),
        Some(deadline),
        post::REF_RETRY_FOR,
    );
    let r = post::run_post(&mut s.db(), || Ok(fake.client()), &plan, t0).unwrap();
    assert!(Instant::now() >= deadline);
    assert!(start.elapsed() < Duration::from_secs(10), "{r:?}");
    assert_eq!((r.created, r.failed), (0, 1), "{r:?}");
    assert_eq!(fake.calls("create_task").len(), 0);
}

/// A pair judged over 7 days ago that the deadline left was not attempted.
#[test]
fn an_old_pair_the_deadline_left_is_not_counted_as_attempted() {
    let s = Setup::new();
    let fake = Fake::start();
    s.flag("2612.00001", "scheduler", "weak", "2026-12-01");
    s.conn()
        .execute(
            "INSERT INTO posted (paper_id, profile, task_ref, kind, verdict, prompt, posted_at)
             VALUES ('2612.00001', 'scheduler', NULL, 'flag', 'weak', 'hash1',
                     '2026-12-02T00:00:00Z')",
            [],
        )
        .unwrap();
    let plan = post_plan(Target::Direct, Some(Instant::now()), post::REF_RETRY_FOR);
    let r = post::run_post(&mut s.db(), || Ok(fake.client()), &plan, t0).unwrap();
    assert_eq!((r.left, r.old, r.old_attempted), (1, 1, 0), "{r:?}");
}

/// `match feedback` against a listener that never answers: the run stops
/// once its budget is spent, after one task. Red with the budget unchecked
/// (the run then reads all five tasks, each write retried for 20 s).
#[test]
fn feedback_stops_once_its_budget_is_spent() {
    let (s, fake) = five_posted();
    for t in fake.tasks() {
        fake.complete(&t.reference, &["relevant"], "Bears on it.");
    }
    let (hook, seen, release) = holding("feedback.record");
    let l = listener(&s, Some(hook));
    let budget = Duration::from_millis(1500);
    let writes = through(
        &l,
        retry(Duration::from_millis(300), Duration::from_secs(20)),
    );
    let start = Instant::now();
    let r = post::run_feedback(&mut s.db(), &mut fake.client(), t0(), writes, budget).unwrap();
    let took = start.elapsed();
    release.store(true, Ordering::SeqCst);
    assert!(took >= budget, "{took:?}");
    assert!(took < budget + Duration::from_secs(3), "{took:?}");
    assert!(r.budget_spent, "{r:?}");
    assert_eq!((r.read, r.failed, r.relevant), (1, 1, 0), "{r:?}");
    assert_eq!(fake.calls("get_task").len(), 1);
    assert_eq!(ops(&seen), ["feedback.record"]);
    let e = r.error(&fake.url).unwrap();
    assert!(e.contains("writes took"), "{e}");
}

/// A `posted.insert` and a `feedback.record` sent again after `serve`
/// restarted, so its id cache is empty: the identical row is `same: true`
/// and nothing is written twice; a differing row is `conflict`. Red with
/// `posted_insert` or `feedback_record` answering a conflict for an
/// identical row.
#[test]
fn a_replay_after_a_restart_is_same_and_a_different_row_is_a_conflict() {
    let s = Setup::new();
    let insert = json!({"paper_id": "2612.00001", "profile": "scheduler", "verdict": "weak",
                        "prompt": "hash1", "posted_at": "2026-12-16T06:00:00Z"});
    let set_ref = json!({"paper_id": "2612.00001", "profile": "scheduler",
                         "task_ref": "SCHED-1", "verdict": "weak"});
    let answer = json!({"paper_id": "2612.00001", "profile": "scheduler",
                        "source": "lead", "answer": "relevant", "reason": "Bears on it.",
                        "task_ref": "SCHED-1", "answered_at": "2026-12-16T07:00:00Z"});
    let r = retry(Duration::from_secs(20), Duration::from_secs(20));
    let send =
        |l: &Listener, op: &str, args: &Value| wr::send(l.socket(), op, args, &r, &mut 0).unwrap();
    let written = |sent: Sent| match sent {
        Sent::Written(v) => Inserted::from_result(&v).unwrap(),
        other => panic!("{other:?}"),
    };
    let first = listener(&s, None);
    assert_eq!(
        written(send(&first, "posted.insert", &insert)),
        Inserted::New
    );
    assert!(matches!(
        send(&first, "posted.set_task_ref", &set_ref),
        Sent::Written(_)
    ));
    assert_eq!(
        written(send(&first, "feedback.record", &answer)),
        Inserted::New
    );
    first.stop();

    let second = listener(&s, None);
    // The insert's row now has a task ref: a replay of it is a conflict,
    // so no second task is created for the pair.
    assert!(matches!(
        send(&second, "posted.insert", &insert),
        Sent::Conflict(_)
    ));
    assert_eq!(
        written(send(&second, "feedback.record", &answer)),
        Inserted::Same
    );
    let mut other = answer.clone();
    other["answer"] = json!("not-relevant");
    match send(&second, "feedback.record", &other) {
        Sent::Conflict(e) => assert!(e.contains("SCHED-1 already has an answer"), "{e}"),
        o => panic!("{o:?}"),
    }
    // An insert replayed before its task ref was set is the same row.
    let insert2 = json!({"paper_id": "2612.00002", "profile": "scheduler", "verdict": "weak",
                         "prompt": "hash1", "posted_at": "2026-12-16T06:00:00Z"});
    assert_eq!(
        written(send(&second, "posted.insert", &insert2)),
        Inserted::New
    );
    second.stop();
    let third = listener(&s, None);
    assert_eq!(
        written(send(&third, "posted.insert", &insert2)),
        Inserted::Same
    );
    let mut later = insert2.clone();
    later["posted_at"] = json!("2026-12-16T06:30:00Z");
    assert!(matches!(
        send(&third, "posted.insert", &later),
        Sent::Conflict(_)
    ));
    // A task ref another pair has is a conflict.
    let taken = json!({"paper_id": "2612.00002", "profile": "scheduler",
                       "task_ref": "SCHED-1", "verdict": "weak"});
    assert!(matches!(
        send(&third, "posted.set_task_ref", &taken),
        Sent::Conflict(_)
    ));
    assert_eq!(posted_count(&s), 2);
    assert_eq!(s.feedback().len(), 1);
}

/// The new `match digest`, `match post` and `match feedback` against the
/// `serve` of an earlier release, whose path is in `RESEARCHER_OLD_BIN`.
/// Run by hand: `RESEARCHER_OLD_BIN=<path> cargo test -p researcher --test
/// autobahn -- --ignored against_an_older_serve`. Against 0.9.7, which has
/// protocol 2 but none of these operations, `serve` answers `protocol`, and
/// each command writes directly, warns once naming researcher-serve, and
/// exits 0.
#[test]
#[ignore]
fn against_an_older_serve() {
    let old = std::env::var("RESEARCHER_OLD_BIN").expect("RESEARCHER_OLD_BIN");
    let fake = Fake::start();
    let (_dir, root) = post_instance(&fake.url);
    let db = root.join("researcher.db");
    cli_flag(&db, "2612.00001", "valuecache", "weak", "2026-12-15");
    cli_flag(&db, "2612.00002", "valuecache", "strong", "2026-12-15");
    // Not reported yet, so the digest has a row to record.
    Connection::open(&db)
        .unwrap()
        .execute("DELETE FROM digested WHERE paper_id = '2612.00002'", [])
        .unwrap();
    let socket = wr::socket_path(&db).unwrap();
    /// Stops the serve this test started, by its process, on a panic too.
    struct Stop(std::process::Child);
    impl Drop for Stop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let _serve = Stop(
        std::process::Command::new(&old)
            .arg("--instance")
            .arg(&root)
            .args(["serve", "--listen", "127.0.0.1:0"])
            .env_remove("RESEARCHER_INSTANCE")
            .env_remove("RESEARCHER_DB")
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    while !socket.exists() {
        assert!(Instant::now() < deadline, "serve placed no socket");
        std::thread::sleep(Duration::from_millis(50));
    }
    let check = |o: &std::process::Output| {
        let err = String::from_utf8_lossy(&o.stderr);
        println!("{}{err}", String::from_utf8_lossy(&o.stdout));
        assert_eq!(exit_code(o), 0, "{err}");
        assert!(
            err.contains("serve cannot take this command's writes"),
            "{err}"
        );
        assert_eq!(err.matches("serve cannot take").count(), 1, "{err}");
    };
    // The digest first: `match post` leaves out a pair a digest dated
    // before post_from reported, and this digest is dated today.
    let out = root.join("digest/d.md");
    check(&researcher(
        &root,
        &["match", "digest", "--out", out.to_str().unwrap()],
    ));
    assert!(out.exists());
    let digested: i64 = Connection::open(&db)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM digested WHERE digest != '2026-12-15'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(digested, 1);
    check(&researcher(&root, &["match", "post"]));
    assert_eq!(fake.tasks().len(), 2);
    for t in fake.tasks() {
        fake.complete(&t.reference, &["relevant"], "Bears on it.");
    }
    check(&researcher(&root, &["match", "feedback"]));
    let answers: i64 = Connection::open(&db)
        .unwrap()
        .query_row("SELECT count(*) FROM feedback", [], |r| r.get(0))
        .unwrap();
    assert_eq!(answers, 2);
}

/// A plan with `scheduler` and `gpukern` posting to `sched` and `gpu` keys.
fn plan_to(scheduler: &str, gpukern: &str) -> PostPlan {
    PostPlan {
        projects: BTreeMap::from([
            ("scheduler".to_string(), scheduler.to_string()),
            ("gpukern".to_string(), gpukern.to_string()),
        ]),
        ..plan("2026-12-15")
    }
}

/// `posted.kind` and `posted.task_ref` of a pair.
fn posted_link(s: &Setup, id: &str, profile: &str) -> (String, Option<String>) {
    s.conn()
        .query_row(
            "SELECT kind, task_ref FROM posted WHERE paper_id = ?1 AND profile = ?2",
            params![id, profile],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
}

/// Two profiles posting to one project and flagging one paper get one task.
/// The second pair's row links to the first's task, a stronger verdict
/// raises it once, and later runs do nothing.
#[test]
fn two_profiles_flagging_one_paper_into_one_project_share_a_task() {
    let s = Setup::new();
    let fake = Fake::start();
    let both = plan_to("SCHED", "SCHED");
    // gpukern's flag is judged later, so scheduler's task is created first.
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    s.flag("2612.00001", "gpukern", "weak", "2026-12-16");
    s.flag("2612.00002", "scheduler", "weak", "2026-12-15");
    let r = post_with(&s, &fake, &both);
    assert_eq!((r.created, r.linked, r.raised), (2, 1, 0));
    assert_eq!(fake.calls("create_task").len(), 2);
    // The shared task names the second profile in a progress note.
    assert_eq!(
        fake.calls("log_progress"),
        vec![json!({"task": "SCHED-1", "note": post::link_note("gpukern")})]
    );
    let (kind, task_ref) = posted_link(&s, "2612.00001", "gpukern");
    assert_eq!((kind.as_str(), task_ref), ("link:scheduler", None));
    assert_eq!(
        s.task_ref("2612.00001", "scheduler").as_deref(),
        Some("SCHED-1")
    );
    // The link row keeps the prompt hash of the flag it stands for.
    let prompt: String = s
        .conn()
        .query_row(
            "SELECT prompt FROM posted WHERE profile = 'gpukern'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(prompt, "hash1");

    // The link is not tried again, and creates nothing.
    let r = post_with(&s, &fake, &both);
    assert_eq!((r.created, r.linked, r.raised, r.failed), (0, 0, 0, 0));
    assert_eq!(fake.calls("create_task").len(), 2);

    // The second profile's flag turns strong: the shared task is raised.
    s.flag("2612.00001", "gpukern", "strong", "2026-12-17");
    let r = post_with(&s, &fake, &both);
    assert_eq!((r.created, r.raised), (0, 1));
    assert_eq!(
        fake.calls("update_task"),
        vec![json!({"task": "SCHED-1", "priority": 2})]
    );
    assert_eq!(posted_verdict(&s, "2612.00001", "gpukern"), "strong");
    assert_eq!(posted_verdict(&s, "2612.00001", "scheduler"), "strong");
    // Neither pair's own weak-to-strong flag raises it a second time.
    s.flag("2612.00001", "scheduler", "strong", "2026-12-17");
    let r = post_with(&s, &fake, &both);
    assert_eq!(r.raised, 0);
    assert_eq!(fake.calls("update_task").len(), 1);
}

/// A flag that is already stronger than the shared task when the link is
/// made raises the task in the same run.
#[test]
fn a_stronger_second_profile_raises_the_existing_task_when_it_links() {
    let s = Setup::new();
    let fake = Fake::start();
    let both = plan_to("SCHED", "SCHED");
    // scheduler's judgement is older, so its task is created first.
    judge_under(
        &s.path,
        "2612.00001",
        "scheduler",
        "m",
        "hash1",
        "weak",
        "2026-12-15T00:00:00Z",
    );
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    s.flag("2612.00001", "gpukern", "strong", "2026-12-16");
    let r = post_with(&s, &fake, &both);
    assert_eq!((r.created, r.linked, r.raised), (1, 1, 1));
    assert_eq!(
        fake.calls("update_task"),
        vec![json!({"task": "SCHED-1", "priority": 2})]
    );
    assert_eq!(fake.calls("create_task").len(), 1);
    assert_eq!(posted_verdict(&s, "2612.00001", "gpukern"), "strong");
    assert_eq!(posted_verdict(&s, "2612.00001", "scheduler"), "strong");
}

/// Two profiles posting to different projects still get a task each.
#[test]
fn two_profiles_flagging_one_paper_into_different_projects_get_two_tasks() {
    let s = Setup::new();
    let fake = Fake::start();
    let split = plan_to("SCHED", "GPU");
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    s.flag("2612.00001", "gpukern", "weak", "2026-12-15");
    let r = post_with(&s, &fake, &split);
    assert_eq!((r.created, r.linked), (2, 0));
    assert_eq!(fake.calls("create_task").len(), 2);
    assert_eq!(
        s.task_ref("2612.00001", "scheduler").as_deref(),
        Some("SCHED-1")
    );
    assert_eq!(
        s.task_ref("2612.00001", "gpukern").as_deref(),
        Some("GPU-1")
    );
}

/// A plan with `scheduler`, `gpukern` and `telemetry` all posting to
/// `SCHED`.
fn plan_three() -> PostPlan {
    PostPlan {
        projects: BTreeMap::from([
            ("scheduler".to_string(), "SCHED".to_string()),
            ("gpukern".to_string(), "SCHED".to_string()),
            ("telemetry".to_string(), "SCHED".to_string()),
        ]),
        ..plan("2026-12-15")
    }
}

/// A task on the fake server, as an earlier run would have created it.
fn server_task(fake: &Fake, task_ref: &str, profile: &str, id: &str) {
    let (project, _) = task_ref.rsplit_once('-').unwrap();
    fake.state.lock().unwrap().tasks.push(Task {
        reference: task_ref.into(),
        project: project.into(),
        title: format!("research: A paper on paging, {id}"),
        body: format!("{}\n", post::arxiv_link(id)),
        labels: vec!["research-flag".into(), format!("research-{profile}")],
        priority: 3,
        state: "backlog".into(),
        proposed: false,
        updated_at: None,
    });
}

/// A `posted` row of kind `flag`.
fn posted_row(s: &Setup, id: &str, profile: &str, task_ref: Option<&str>, at: &str) {
    s.conn()
        .execute(
            "INSERT INTO posted VALUES (?1, ?2, ?3, 'flag', 'weak', 'hash1', ?4)",
            params![id, profile, task_ref, at],
        )
        .unwrap();
}

/// A feedback row for `task_ref` from `source`.
fn answered(s: &Setup, id: &str, profile: &str, task_ref: &str, source: &str, answer: &str) {
    s.conn()
        .execute(
            "INSERT INTO feedback (paper_id, profile, source, answer, task_ref, answered_at)
             VALUES (?1, ?2, ?3, ?4, ?5, '2026-12-16T00:00:00Z')",
            params![id, profile, source, answer, task_ref],
        )
        .unwrap();
}

/// The first profile's create_task created its task and the response was
/// lost: the second profile finds that task, records it for the first
/// pair, and links to it in the same run.
#[test]
fn a_lost_create_response_of_the_first_profile_gives_one_task() {
    let s = Setup::new();
    let fake = Fake::start();
    let both = plan_to("SCHED", "SCHED");
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    s.flag("2612.00001", "gpukern", "weak", "2026-12-16");
    fake.state.lock().unwrap().lose_create_response = true;
    let r = post_with(&s, &fake, &both);
    assert_eq!(
        (r.created, r.failed, r.recovered, r.linked),
        (0, 1, 1, 1),
        "{r:?}"
    );
    fake.state.lock().unwrap().lose_create_response = false;
    assert_eq!(fake.tasks().len(), 1);
    assert_eq!(
        s.task_ref("2612.00001", "scheduler").as_deref(),
        Some("SCHED-1")
    );
    assert_eq!(
        posted_link(&s, "2612.00001", "gpukern"),
        ("link:scheduler".to_string(), None)
    );
    // Later runs create nothing.
    let r = post_with(&s, &fake, &both);
    assert_eq!((r.created, r.linked, r.failed), (0, 0, 0), "{r:?}");
    assert_eq!(fake.calls("create_task").len(), 1);
}

/// A run stopped after the first profile's row was written and before its
/// create_task: the second profile creates the task, and the first pair,
/// retried later, links to it.
#[test]
fn a_run_stopped_halfway_gives_one_task() {
    let s = Setup::new();
    let fake = Fake::start();
    let both = plan_to("SCHED", "SCHED");
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    s.flag("2612.00001", "gpukern", "weak", "2026-12-16");
    posted_row(&s, "2612.00001", "scheduler", None, "2026-12-15T00:00:00Z");
    let r = post_with(&s, &fake, &both);
    assert_eq!((r.created, r.linked, r.failed), (1, 1, 0), "{r:?}");
    assert_eq!(fake.tasks().len(), 1);
    let rows = [
        posted_link(&s, "2612.00001", "scheduler"),
        posted_link(&s, "2612.00001", "gpukern"),
    ];
    // Whichever pair ran first holds the task; the other links to it.
    assert!(
        rows == [
            ("flag".to_string(), Some("SCHED-1".to_string())),
            ("link:scheduler".to_string(), None)
        ] || rows
            == [
                ("link:gpukern".to_string(), None),
                ("flag".to_string(), Some("SCHED-1".to_string()))
            ],
        "{rows:?}"
    );
    let r = post_with(&s, &fake, &both);
    assert_eq!((r.created, r.linked, r.failed), (0, 0, 0), "{r:?}");
    assert_eq!(fake.calls("create_task").len(), 1);
}

/// A strong second flag whose raise fails at the link: the link is
/// counted, the failure is a failed raise, and the next run raises.
#[test]
fn a_failed_raise_at_the_link_is_counted_and_retried() {
    let s = Setup::new();
    let fake = Fake::start();
    let both = plan_to("SCHED", "SCHED");
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    s.flag("2612.00001", "gpukern", "strong", "2026-12-16");
    fake.state.lock().unwrap().fail_get = true;
    let r = post_with(&s, &fake, &both);
    assert_eq!(
        (r.created, r.linked, r.raised, r.raise_failed, r.failed),
        (1, 1, 0, 1, 0),
        "{r:?}"
    );
    assert!(r.error("x").is_some());
    assert_eq!(posted_verdict(&s, "2612.00001", "gpukern"), "weak");
    fake.state.lock().unwrap().fail_get = false;
    let r = post_with(&s, &fake, &both);
    assert_eq!(
        (r.created, r.linked, r.raised, r.raise_failed),
        (0, 0, 1, 0),
        "{r:?}"
    );
    assert_eq!(
        fake.calls("update_task"),
        vec![json!({"task": "SCHED-1", "priority": 2})]
    );
    assert_eq!(posted_verdict(&s, "2612.00001", "gpukern"), "strong");
    assert_eq!(posted_verdict(&s, "2612.00001", "scheduler"), "strong");
    let r = post_with(&s, &fake, &both);
    assert_eq!((r.raised, r.raise_failed), (0, 0), "{r:?}");
}

/// A raise at the link that finds the task already at priority 2, or gone,
/// is counted.
#[test]
fn a_raise_at_the_link_counts_already_high_and_missing() {
    let s = Setup::new();
    let fake = Fake::start();
    let both = plan_to("SCHED", "SCHED");
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    s.flag("2612.00002", "scheduler", "weak", "2026-12-15");
    assert_eq!(post_with(&s, &fake, &both).created, 2);
    fake.edit("SCHED-1", |t| t.priority = 1);
    fake.state
        .lock()
        .unwrap()
        .gone_for_update
        .insert("SCHED-2".into());
    s.flag("2612.00001", "gpukern", "strong", "2026-12-16");
    s.flag("2612.00002", "gpukern", "strong", "2026-12-16");
    let r = post_with(&s, &fake, &both);
    assert_eq!(
        (r.created, r.linked, r.already_high, r.missing, r.raised),
        (0, 2, 1, 1, 0),
        "{r:?}"
    );
    assert_eq!(posted_verdict(&s, "2612.00001", "gpukern"), "strong");
    assert_eq!(posted_verdict(&s, "2612.00002", "gpukern"), "strong");
}

/// A holder whose answer is recorded is not raised by a stronger second
/// flag; the link is still made, and the second flag gets no task.
#[test]
fn an_answered_holder_takes_the_link_and_is_not_raised() {
    let s = Setup::new();
    let fake = Fake::start();
    let both = plan_to("SCHED", "SCHED");
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    assert_eq!(post_with(&s, &fake, &both).created, 1);
    answered(
        &s,
        "2612.00001",
        "scheduler",
        "SCHED-1",
        "lead",
        "not-relevant",
    );
    s.flag("2612.00001", "gpukern", "strong", "2026-12-16");
    let r = post_with(&s, &fake, &both);
    assert_eq!((r.created, r.linked, r.raised), (0, 1, 0), "{r:?}");
    assert!(fake.calls("update_task").is_empty());
    assert_eq!(fake.calls("create_task").len(), 1);
    assert_eq!(
        posted_link(&s, "2612.00001", "gpukern"),
        ("link:scheduler".to_string(), None)
    );
}

/// A holder whose task autobahn reports gone does not take the flag: at the
/// link (`not found` on the note) and later (feedback from `missing`) the
/// second profile gets a task of its own.
#[test]
fn a_missing_holder_does_not_swallow_the_flag() {
    let s = Setup::new();
    let fake = Fake::start();
    let both = plan_to("SCHED", "SCHED");
    // Gone at the link.
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    assert_eq!(post_with(&s, &fake, &both).created, 1);
    fake.state.lock().unwrap().gone.insert("SCHED-1".into());
    s.flag("2612.00001", "gpukern", "weak", "2026-12-16");
    let r = post_with(&s, &fake, &both);
    assert_eq!((r.created, r.linked, r.failed), (1, 0, 0), "{r:?}");
    assert_eq!(
        s.task_ref("2612.00001", "gpukern").as_deref(),
        Some("SCHED-2")
    );

    // Recorded missing after the link: the linked pair gets its own task.
    s.flag("2612.00002", "scheduler", "weak", "2026-12-15");
    s.flag("2612.00002", "gpukern", "weak", "2026-12-16");
    let r = post_with(&s, &fake, &both);
    assert_eq!((r.created, r.linked), (1, 1), "{r:?}");
    let holder = s.task_ref("2612.00002", "scheduler").unwrap();
    answered(&s, "2612.00002", "scheduler", &holder, "missing", "none");
    let r = post_with(&s, &fake, &both);
    assert_eq!((r.created, r.linked, r.failed), (1, 0, 0), "{r:?}");
    let (kind, own) = posted_link(&s, "2612.00002", "gpukern");
    assert_eq!(kind, "flag");
    assert!(own.is_some_and(|t| t != holder));
    // And it is settled.
    let r = post_with(&s, &fake, &both);
    assert_eq!((r.created, r.linked, r.failed), (0, 0, 0), "{r:?}");
}

/// Three profiles flagging one paper into one project get one task. With
/// two tasks already there (posted before links), the third links to the
/// oldest.
#[test]
fn three_profiles_get_one_task_and_link_to_the_oldest() {
    let s = Setup::new();
    let fake = Fake::start();
    let three = plan_three();
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    s.flag("2612.00001", "gpukern", "weak", "2026-12-16");
    s.flag("2612.00001", "telemetry", "weak", "2026-12-16");
    let r = post_with(&s, &fake, &three);
    assert_eq!((r.created, r.linked), (1, 2), "{r:?}");
    assert_eq!(fake.tasks().len(), 1);
    for p in ["gpukern", "telemetry"] {
        assert_eq!(
            posted_link(&s, "2612.00001", p),
            ("link:scheduler".to_string(), None)
        );
    }

    // Two tasks from before: telemetry's is the older, though gpukern sorts
    // first by name.
    server_task(&fake, "SCHED-2", "gpukern", "2612.00009");
    server_task(&fake, "SCHED-3", "telemetry", "2612.00009");
    posted_row(
        &s,
        "2612.00009",
        "gpukern",
        Some("SCHED-2"),
        "2026-12-15T02:00:00Z",
    );
    posted_row(
        &s,
        "2612.00009",
        "telemetry",
        Some("SCHED-3"),
        "2026-12-15T01:00:00Z",
    );
    s.flag("2612.00009", "scheduler", "weak", "2026-12-16");
    let r = post_with(&s, &fake, &three);
    assert_eq!((r.created, r.linked), (0, 1), "{r:?}");
    assert_eq!(
        posted_link(&s, "2612.00009", "scheduler"),
        ("link:telemetry".to_string(), None)
    );
}

/// `--dry-run` counts a pair that would link apart from the creates.
#[test]
fn a_dry_run_counts_a_link_apart_from_a_create() {
    let s = Setup::new();
    let fake = Fake::start();
    let both = plan_to("SCHED", "SCHED");
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    assert_eq!(post_with(&s, &fake, &both).created, 1);
    s.flag("2612.00001", "gpukern", "weak", "2026-12-16");
    s.flag("2612.00002", "gpukern", "weak", "2026-12-16");
    // Two new flags for one paper in one project: one create, one link.
    s.flag("2612.00003", "scheduler", "weak", "2026-12-16");
    s.flag("2612.00003", "gpukern", "weak", "2026-12-16");
    let dry = PostPlan {
        dry_run: true,
        ..plan_to("SCHED", "SCHED")
    };
    let r = post_with(&s, &fake, &dry);
    assert_eq!(
        (r.would_create, r.would_link, r.would_wait),
        (2, 2, 0),
        "{r:?}"
    );
    assert!(fake.calls("log_progress").is_empty());
    // The real run agrees.
    let r = post_with(&s, &fake, &both);
    assert_eq!((r.created, r.linked, r.waiting), (2, 2, 0), "{r:?}");
}

/// A dry run with a new flag behind another profile's due row with no ref,
/// whose pair is still a flag (the row's retry finds or creates a task, so
/// the new flag links) or no longer one (the retry only searches, so the
/// new flag counts as a create).
fn dry_run_behind_a_due_row(still_flagged: bool) -> post::PostReport {
    let s = Setup::new();
    let fake = Fake::start();
    let verdict = if still_flagged { "weak" } else { "none" };
    s.flag("2612.00001", "scheduler", verdict, "2026-12-15");
    posted_row(
        &s,
        "2612.00001",
        "scheduler",
        None,
        &stamp(t0() - TimeDelta::minutes(31)),
    );
    // Judged later, so it comes after the row.
    s.flag("2612.00001", "gpukern", "weak", "2026-12-16");
    let dry = PostPlan {
        dry_run: true,
        ..plan_to("SCHED", "SCHED")
    };
    post_at(&s, &fake, &dry, t0())
}

/// A new flag behind a due row whose pair is still a flag counts as a link.
#[test]
fn a_dry_run_counts_a_flag_behind_a_due_retry_as_a_link() {
    let r = dry_run_behind_a_due_row(true);
    assert_eq!(
        (r.would_recover, r.would_link, r.would_create, r.would_wait),
        (1, 1, 0, 0),
        "{r:?}"
    );
}

/// A new flag behind a due row whose pair is no longer a flag counts as a
/// create.
#[test]
fn a_dry_run_counts_a_flag_behind_a_search_only_row_as_a_create() {
    let r = dry_run_behind_a_due_row(false);
    assert_eq!(
        (r.would_recover, r.would_link, r.would_create, r.would_wait),
        (1, 0, 1, 0),
        "{r:?}"
    );
}

/// A project whose key was renamed: refs come back under the new key, and
/// the plan still names the old one. The holder is found by its profile's
/// project, so there is one task.
#[test]
fn a_renamed_project_key_gives_one_task() {
    let s = Setup::new();
    let fake = Fake::start();
    let both = plan_to("OLD", "OLD");
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    assert_eq!(post_with(&s, &fake, &both).created, 1);
    // The key was renamed: the task is NEW-1 now.
    fake.edit("OLD-1", |t| {
        t.reference = "NEW-1".into();
        t.project = "NEW".into();
    });
    s.conn()
        .execute("UPDATE posted SET task_ref = 'NEW-1'", [])
        .unwrap();
    s.flag("2612.00001", "gpukern", "weak", "2026-12-16");
    let r = post_with(&s, &fake, &both);
    assert_eq!((r.created, r.linked), (0, 1), "{r:?}");
    assert_eq!(
        fake.calls("log_progress"),
        vec![json!({"task": "NEW-1", "note": post::link_note("gpukern")})]
    );
}

/// Both flags strong: the link raises nothing and asks for nothing.
#[test]
fn two_strong_flags_link_without_a_raise() {
    let s = Setup::new();
    let fake = Fake::start();
    let both = plan_to("SCHED", "SCHED");
    s.flag("2612.00001", "scheduler", "strong", "2026-12-15");
    s.flag("2612.00001", "gpukern", "strong", "2026-12-16");
    let r = post_with(&s, &fake, &both);
    assert_eq!(
        (r.created, r.linked, r.raised, r.already_high),
        (1, 1, 0, 0),
        "{r:?}"
    );
    assert!(fake.calls("get_task").is_empty());
    assert!(fake.calls("update_task").is_empty());
    assert_eq!(posted_verdict(&s, "2612.00001", "gpukern"), "strong");
}

/// Three profiles with a task each recorded before links, then a link: the
/// linked pair raises its own holder's task, not the other one, and a
/// `missing` answer on the other task does not reopen the link.
#[test]
fn a_link_raises_its_holder_among_three_profiles() {
    let s = Setup::new();
    let fake = Fake::start();
    let three = plan_three();
    server_task(&fake, "SCHED-1", "scheduler", "2612.00001");
    server_task(&fake, "SCHED-2", "telemetry", "2612.00001");
    posted_row(
        &s,
        "2612.00001",
        "scheduler",
        Some("SCHED-1"),
        "2026-12-15T01:00:00Z",
    );
    posted_row(
        &s,
        "2612.00001",
        "telemetry",
        Some("SCHED-2"),
        "2026-12-15T02:00:00Z",
    );
    s.flag("2612.00001", "gpukern", "weak", "2026-12-16");
    let r = post_with(&s, &fake, &three);
    assert_eq!((r.created, r.linked), (0, 1), "{r:?}");
    assert_eq!(
        posted_link(&s, "2612.00001", "gpukern"),
        ("link:scheduler".to_string(), None)
    );
    s.flag("2612.00001", "gpukern", "strong", "2026-12-17");
    let r = post_with(&s, &fake, &three);
    assert_eq!((r.created, r.raised), (0, 1), "{r:?}");
    assert_eq!(
        fake.calls("update_task"),
        vec![json!({"task": "SCHED-1", "priority": 2})]
    );
    // telemetry's task is gone; gpukern's holder is not.
    answered(&s, "2612.00001", "telemetry", "SCHED-2", "missing", "none");
    let r = post_with(&s, &fake, &three);
    assert_eq!((r.created, r.linked, r.failed), (0, 0, 0), "{r:?}");
    assert_eq!(
        posted_link(&s, "2612.00001", "gpukern"),
        ("link:scheduler".to_string(), None)
    );
}

/// A holder whose profile is no longer in the plan is matched by the key
/// of its task's ref.
#[test]
fn a_holder_of_a_profile_left_out_of_the_plan_is_matched_by_its_key() {
    let s = Setup::new();
    let fake = Fake::start();
    server_task(&fake, "SCHED-1", "oldprof", "2612.00001");
    posted_row(
        &s,
        "2612.00001",
        "oldprof",
        Some("SCHED-1"),
        "2026-12-15T01:00:00Z",
    );
    s.flag("2612.00001", "scheduler", "weak", "2026-12-16");
    let r = post_with(&s, &fake, &plan_to("SCHED", "GPU"));
    assert_eq!((r.created, r.linked), (0, 1), "{r:?}");
    assert_eq!(
        posted_link(&s, "2612.00001", "scheduler"),
        ("link:oldprof".to_string(), None)
    );
}

/// A holder's task `not found` in a project the actor cannot see may be
/// there for another actor: the pair fails and nothing is created.
#[test]
fn a_holder_not_found_in_a_hidden_project_fails_the_pair() {
    let s = Setup::new();
    let fake = Fake::start();
    let both = plan_to("SCHED", "SCHED");
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    assert_eq!(post_with(&s, &fake, &both).created, 1);
    {
        let mut f = fake.state.lock().unwrap();
        f.gone.insert("SCHED-1".into());
        f.hidden_projects.insert("SCHED".into());
    }
    s.flag("2612.00001", "gpukern", "weak", "2026-12-16");
    let r = post_with(&s, &fake, &both);
    assert_eq!((r.created, r.linked, r.failed), (0, 0, 1), "{r:?}");
    assert_eq!(fake.calls("create_task").len(), 1);
}

/// The first profile's weak create was lost; a strong second flag finds
/// that task, links to it and raises it.
#[test]
fn a_lost_weak_create_found_by_a_strong_flag_is_raised() {
    let s = Setup::new();
    let fake = Fake::start();
    let both = plan_to("SCHED", "SCHED");
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    s.flag("2612.00001", "gpukern", "strong", "2026-12-16");
    fake.state.lock().unwrap().lose_create_response = true;
    let r = post_with(&s, &fake, &both);
    assert_eq!(
        (r.created, r.failed, r.recovered, r.linked, r.raised),
        (0, 1, 1, 1, 1),
        "{r:?}"
    );
    assert_eq!(
        fake.calls("update_task"),
        vec![json!({"task": "SCHED-1", "priority": 2})]
    );
    assert_eq!(posted_verdict(&s, "2612.00001", "scheduler"), "strong");
    assert_eq!(posted_verdict(&s, "2612.00001", "gpukern"), "strong");
}

/// Two other profiles' rows with no ref, tried minutes ago: the first has
/// no task, the second has one. The pair links to the second's.
#[test]
fn the_second_of_two_unrecorded_holders_takes_the_link() {
    let s = Setup::new();
    let fake = Fake::start();
    let three = plan_three();
    server_task(&fake, "SCHED-1", "telemetry", "2612.00001");
    posted_row(&s, "2612.00001", "scheduler", None, "2026-12-16T05:50:00Z");
    posted_row(&s, "2612.00001", "telemetry", None, "2026-12-16T05:55:00Z");
    s.flag("2612.00001", "gpukern", "weak", "2026-12-16");
    let r = post_at(&s, &fake, &three, t0());
    assert_eq!(
        (r.created, r.linked, r.recovered, r.waiting),
        (0, 1, 1, 0),
        "{r:?}"
    );
    assert_eq!(
        posted_link(&s, "2612.00001", "gpukern"),
        ("link:telemetry".to_string(), None)
    );
    assert_eq!(
        s.task_ref("2612.00001", "telemetry").as_deref(),
        Some("SCHED-1")
    );
}

/// A holder whose task is gone, not yet recorded `missing`, does not hide
/// another profile's task whose create response was lost: a third profile
/// links to that task and creates none.
#[test]
fn a_gone_holder_does_not_hide_a_lost_create() {
    let s = Setup::new();
    let fake = Fake::start();
    let three = plan_three();
    server_task(&fake, "SCHED-1", "scheduler", "2612.00001");
    fake.state.lock().unwrap().gone.insert("SCHED-1".into());
    posted_row(
        &s,
        "2612.00001",
        "scheduler",
        Some("SCHED-1"),
        "2026-12-15T01:00:00Z",
    );
    // gpukern's task was created and its ref lost; its retry is not due.
    server_task(&fake, "SCHED-2", "gpukern", "2612.00001");
    posted_row(&s, "2612.00001", "gpukern", None, "2026-12-16T05:50:00Z");
    s.flag("2612.00001", "telemetry", "weak", "2026-12-16");
    let r = post_at(&s, &fake, &three, t0());
    assert_eq!(
        (r.created, r.linked, r.recovered, r.failed),
        (0, 1, 1, 0),
        "{r:?}"
    );
    assert!(fake.calls("create_task").is_empty());
    assert_eq!(
        posted_link(&s, "2612.00001", "telemetry"),
        ("link:gpukern".to_string(), None)
    );
    assert_eq!(
        s.task_ref("2612.00001", "gpukern").as_deref(),
        Some("SCHED-2")
    );
}

/// Two holders recorded before links, the oldest one's task gone and not yet
/// recorded `missing`: the pair links to the second.
#[test]
fn a_gone_holder_does_not_hide_the_next_recorded_one() {
    let s = Setup::new();
    let fake = Fake::start();
    let three = plan_three();
    for (task_ref, profile, at) in [
        ("SCHED-1", "scheduler", "2026-12-15T01:00:00Z"),
        ("SCHED-2", "telemetry", "2026-12-15T02:00:00Z"),
    ] {
        server_task(&fake, task_ref, profile, "2612.00001");
        posted_row(&s, "2612.00001", profile, Some(task_ref), at);
    }
    fake.state.lock().unwrap().gone.insert("SCHED-1".into());
    s.flag("2612.00001", "gpukern", "weak", "2026-12-16");
    let r = post_at(&s, &fake, &three, t0());
    assert_eq!((r.created, r.linked, r.failed), (0, 1, 0), "{r:?}");
    assert!(fake.calls("create_task").is_empty());
    assert_eq!(
        posted_link(&s, "2612.00001", "gpukern"),
        ("link:telemetry".to_string(), None)
    );
}

/// The first profile's create_task failed at the client and commits on the
/// server later. The second profile, on its first attempt, finds no task
/// and does not create one: it waits for its own retry 30 minutes later,
/// which links to the first's task once it shows.
#[test]
fn a_create_that_commits_late_is_waited_for() {
    let s = Setup::new();
    let fake = Fake::start();
    let both = plan_to("SCHED", "SCHED");
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    s.flag("2612.00001", "gpukern", "weak", "2026-12-16");
    fake.state.lock().unwrap().fail_create = true;
    let r = post_at(&s, &fake, &both, t0());
    assert_eq!(
        (r.created, r.failed, r.linked, r.waiting),
        (0, 1, 0, 1),
        "{r:?}"
    );
    assert!(
        r.summary("m").contains("1 pairs wait 30 minutes"),
        "{}",
        r.summary("m")
    );
    assert_eq!(fake.calls("create_task").len(), 1);
    assert_eq!(
        posted_link(&s, "2612.00001", "gpukern"),
        ("flag".to_string(), None)
    );
    // A dry run agrees for a third profile's new flag; the two rows are
    // not due.
    s.flag("2612.00001", "telemetry", "weak", "2026-12-16");
    let dry = PostPlan {
        dry_run: true,
        ..plan_three()
    };
    let r = post_at(&s, &fake, &dry, minutes(5));
    assert_eq!(
        (r.would_create, r.would_link, r.would_wait, r.would_recover),
        (0, 0, 1, 0),
        "{r:?}"
    );
    // Within the 30 minutes nothing is tried again.
    let r = post_at(&s, &fake, &both, minutes(10));
    assert_eq!((r.created, r.linked, r.waiting), (0, 0, 0), "{r:?}");
    // The first create commits; both rows are retried and one task holds
    // both flags.
    fake.state.lock().unwrap().fail_create = false;
    server_task(&fake, "SCHED-1", "scheduler", "2612.00001");
    let r = post_at(&s, &fake, &both, minutes(60));
    assert_eq!(
        (r.created, r.recovered, r.linked, r.waiting, r.failed),
        (0, 1, 1, 0, 0),
        "{r:?}"
    );
    assert_eq!(fake.tasks().len(), 1);
    assert_eq!(
        posted_link(&s, "2612.00001", "gpukern"),
        ("link:scheduler".to_string(), None)
    );
}

/// As [`a_create_that_commits_late_is_waited_for`], but the first create
/// never commits: the retries create one task, and the waiting pair links
/// to it.
#[test]
fn a_wait_for_a_create_that_never_commits_gives_one_task() {
    let s = Setup::new();
    let fake = Fake::start();
    let both = plan_to("SCHED", "SCHED");
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    s.flag("2612.00001", "gpukern", "weak", "2026-12-16");
    fake.state.lock().unwrap().fail_create = true;
    let r = post_at(&s, &fake, &both, t0());
    assert_eq!((r.failed, r.waiting), (1, 1), "{r:?}");
    fake.state.lock().unwrap().fail_create = false;
    let r = post_at(&s, &fake, &both, minutes(60));
    assert_eq!(
        (r.created, r.linked, r.waiting, r.failed),
        (1, 1, 0, 0),
        "{r:?}"
    );
    assert_eq!(fake.tasks().len(), 1);
    let r = post_at(&s, &fake, &both, minutes(120));
    assert_eq!((r.created, r.linked, r.failed), (0, 0, 0), "{r:?}");
}

/// Another profile's row with no ref last tried over 30 minutes ago does not
/// hold up a first attempt: its create is not expected to commit any more,
/// so the pair creates its task at once. The row's own retry, later in the
/// run, links to it.
#[test]
fn a_first_attempt_does_not_wait_for_an_old_unrecorded_row() {
    let s = Setup::new();
    let fake = Fake::start();
    let both = plan_to("SCHED", "SCHED");
    // gpukern's flag is judged first, so it is taken before the row's retry.
    s.flag("2612.00001", "gpukern", "weak", "2026-12-15");
    s.flag("2612.00001", "scheduler", "weak", "2026-12-16");
    posted_row(
        &s,
        "2612.00001",
        "scheduler",
        None,
        &stamp(t0() - TimeDelta::minutes(31)),
    );
    let r = post_at(&s, &fake, &both, t0());
    assert_eq!(
        (r.created, r.linked, r.waiting, r.failed),
        (1, 1, 0, 0),
        "{r:?}"
    );
    assert_eq!(
        s.task_ref("2612.00001", "gpukern").as_deref(),
        Some("SCHED-1")
    );
    assert_eq!(
        posted_link(&s, "2612.00001", "scheduler"),
        ("link:gpukern".to_string(), None)
    );
}

/// (source, answer, reason, answered_at) of the row read from `task_ref`.
fn recorded(s: &Setup, task_ref: &str) -> (String, String, Option<String>, String) {
    s.conn()
        .query_row(
            "SELECT source, answer, reason, answered_at FROM feedback WHERE task_ref = ?1",
            params![task_ref],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap()
}

fn progress(text: &str) -> Value {
    json!({"note": text})
}

fn declined() -> Value {
    json!({"state": {"from": "backlog", "to": "canceled"}, "declined": true,
           "labels": {"from": ["research-flag"], "to": ["not-relevant", "research-flag"]}})
}

fn accepted() -> Value {
    json!({"proposed_by": "researcher", "state": {"from": "backlog", "to": "backlog"}})
}

fn relabelled(from: &[&str], to: &[&str]) -> Value {
    json!({"labels": {"from": from, "to": to}})
}

#[test]
fn a_declined_flag_revised_relevant_replaces_its_recorded_answer() {
    let s = Setup::new();
    let fake = Fake::start();
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    s.flag("2612.00002", "scheduler", "weak", "2026-12-15");
    post_once(&s, &fake, "2026-12-15");
    let decline = [
        (
            "2026-12-16T01:00:00Z",
            "lead",
            "progress",
            progress("Acts at the scheduler."),
        ),
        ("2026-12-16T01:00:01Z", "lead", "task_updated", declined()),
    ];
    fake.history(
        "SCHED-1",
        "canceled",
        true,
        &["not-relevant", "research-flag"],
        &decline,
    );
    // SCHED-2 is declined too and never revised.
    fake.history(
        "SCHED-2",
        "canceled",
        true,
        &["not-relevant", "research-flag"],
        &decline,
    );
    let f = feedback_once(&s, &fake);
    assert_eq!((f.read, f.not_relevant, f.revised, f.failed), (2, 2, 0, 0));
    assert_eq!(recorded(&s, "SCHED-1").1, "not-relevant");

    // The owner disagrees, and a full reading says it is relevant.
    let mut revised = decline.to_vec();
    revised.push((
        "2026-12-18T09:00:00Z",
        "owner",
        "progress",
        progress("The full reading shows its cache bears on paging."),
    ));
    revised.push((
        "2026-12-18T09:00:01Z",
        "owner",
        "task_updated",
        relabelled(
            &["not-relevant", "research-flag"],
            &["relevant", "research-flag", "verdict-revised"],
        ),
    ));
    fake.history(
        "SCHED-1",
        "canceled",
        true,
        &["relevant", "research-flag", "verdict-revised"],
        &revised,
    );
    let before = fake.calls("get_task").len();
    let f = feedback_once(&s, &fake);
    assert_eq!((f.read, f.revised, f.failed), (0, 1, 0));
    // Only the revised task is read again, found by its label.
    assert_eq!(fake.calls("get_task").len(), before + 1);
    assert_eq!(fake.calls("get_task").last().unwrap()["task"], "SCHED-1");
    let search = fake.calls("search_tasks").last().unwrap().clone();
    assert_eq!(
        (&search["project"], &search["label"], &search["open_only"]),
        (&json!("SCHED"), &json!("verdict-revised"), &json!(false))
    );
    assert_eq!(
        recorded(&s, "SCHED-1"),
        (
            "owner".into(),
            "relevant".into(),
            Some("The full reading shows its cache bears on paging.".into()),
            "2026-12-18T09:00:01Z".into()
        )
    );
    assert_eq!(recorded(&s, "SCHED-2").1, "not-relevant");
    // One row per task still, and the hand label follows the revision.
    assert_eq!(s.feedback().len(), 2);
    let labels = post::answered_labels(&s.db()).unwrap();
    assert!(labels[0].relevant && !labels[1].relevant, "{labels:?}");

    // Recorded, it is not read again until it changes.
    let before = fake.calls("get_task").len();
    let f = feedback_once(&s, &fake);
    assert_eq!((f.revised, f.failed), (0, 0));
    assert_eq!(fake.calls("get_task").len(), before);
}

#[test]
fn an_accepted_flag_revised_not_relevant_replaces_its_recorded_answer() {
    let s = Setup::new();
    let fake = Fake::start();
    s.flag("2612.00001", "scheduler", "strong", "2026-12-15");
    post_once(&s, &fake, "2026-12-15");
    let mut events = vec![
        (
            "2026-12-16T01:00:00Z",
            "lead",
            "progress",
            progress("Bears on paging."),
        ),
        ("2026-12-16T01:00:01Z", "lead", "task_accepted", accepted()),
    ];
    fake.history("SCHED-1", "backlog", false, &["research-flag"], &events);
    let f = feedback_once(&s, &fake);
    assert_eq!(f.relevant, 1);
    assert_eq!(recorded(&s, "SCHED-1").1, "relevant");

    // The flag is completed, then a later review revises it.
    events.push((
        "2026-12-16T02:00:00Z",
        "lead",
        "task_completed",
        json!({"state": "done", "summary": "Read in SCHED-9."}),
    ));
    events.push((
        "2026-12-20T00:00:00Z",
        "lead",
        "progress",
        progress("Its cache needs hardware the project does not run on."),
    ));
    events.push((
        "2026-12-20T00:00:01Z",
        "lead",
        "task_updated",
        relabelled(
            &["research-flag"],
            &["not-relevant", "research-flag", "verdict-revised"],
        ),
    ));
    fake.history(
        "SCHED-1",
        "done",
        false,
        &["not-relevant", "research-flag", "verdict-revised"],
        &events,
    );
    let f = feedback_once(&s, &fake);
    assert_eq!((f.revised, f.failed), (1, 0));
    assert_eq!(
        recorded(&s, "SCHED-1"),
        (
            "lead".into(),
            "not-relevant".into(),
            Some("Its cache needs hardware the project does not run on.".into()),
            "2026-12-20T00:00:01Z".into()
        )
    );
    assert!(!post::answered_labels(&s.db()).unwrap()[0].relevant);
}

#[test]
fn a_revision_of_a_shared_task_changes_only_its_holders_answer() {
    let s = Setup::new();
    let fake = Fake::start();
    let both = plan_to("SCHED", "SCHED");
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    s.flag("2612.00001", "gpukern", "weak", "2026-12-16");
    let r = post_with(&s, &fake, &both);
    assert_eq!((r.created, r.linked), (1, 1));
    let mut events = vec![
        (
            "2026-12-16T01:00:00Z",
            "lead",
            "progress",
            progress("Acts at the scheduler."),
        ),
        ("2026-12-16T01:00:01Z", "lead", "task_updated", declined()),
    ];
    fake.history(
        "SCHED-1",
        "canceled",
        true,
        &["not-relevant", "research-flag"],
        &events,
    );
    feedback_once(&s, &fake);
    events.push((
        "2026-12-18T00:00:00Z",
        "owner",
        "task_updated",
        relabelled(
            &["not-relevant", "research-flag"],
            &["relevant", "research-flag", "verdict-revised"],
        ),
    ));
    fake.history(
        "SCHED-1",
        "canceled",
        true,
        &["relevant", "research-flag", "verdict-revised"],
        &events,
    );
    let f = feedback_once(&s, &fake);
    assert_eq!((f.revised, f.failed), (1, 0));
    // The holder's row is revised; the linked pair still has none, and no
    // hand label.
    let rows: Vec<(String, String)> = s.feedback().into_iter().map(|r| (r.1, r.3)).collect();
    assert_eq!(rows, vec![("scheduler".into(), "relevant".into())]);
    let labels = post::answered_labels(&s.db()).unwrap();
    assert_eq!(labels.len(), 1);
    assert_eq!(labels[0].profile, "scheduler");
    assert_eq!(
        posted_link(&s, "2612.00001", "gpukern"),
        ("link:scheduler".into(), None)
    );
}

#[test]
fn a_revised_label_on_a_task_with_no_recorded_answer_is_not_read_twice() {
    let s = Setup::new();
    let fake = Fake::start();
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    post_once(&s, &fake, "2026-12-15");
    // Declined, then revised, before match feedback first reads it.
    fake.history(
        "SCHED-1",
        "canceled",
        true,
        &["relevant", "research-flag", "verdict-revised"],
        &[
            ("2026-12-16T01:00:01Z", "lead", "task_updated", declined()),
            (
                "2026-12-16T02:00:00Z",
                "owner",
                "task_updated",
                relabelled(
                    &["not-relevant", "research-flag"],
                    &["relevant", "research-flag", "verdict-revised"],
                ),
            ),
        ],
    );
    let f = feedback_once(&s, &fake);
    assert_eq!((f.read, f.relevant, f.revised), (1, 1, 0));
    assert_eq!(fake.calls("get_task").len(), 1);
    assert_eq!(recorded(&s, "SCHED-1").0, "owner");
}

#[test]
fn a_web_answer_and_a_missing_task_are_not_revised() {
    let s = Setup::new();
    let fake = Fake::start();
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    post_once(&s, &fake, "2026-12-15");
    fake.state.lock().unwrap().gone.insert("SCHED-1".into());
    let f = feedback_once(&s, &fake);
    assert_eq!(f.missing, 1);
    s.conn()
        .execute(
            "INSERT INTO feedback (paper_id, profile, source, answer, reason, task_ref, client, answered_at)
             VALUES ('2612.00001', 'scheduler', 'web', 'not-relevant', NULL, NULL, '192.0.2.5', '2026-12-16T00:00:00Z')",
            [],
        )
        .unwrap();
    fake.state.lock().unwrap().gone.clear();
    fake.history(
        "SCHED-1",
        "canceled",
        true,
        &["relevant", "verdict-revised"],
        &[(
            "2026-12-18T00:00:00Z",
            "owner",
            "task_updated",
            relabelled(&["not-relevant"], &["relevant", "verdict-revised"]),
        )],
    );
    let searches = fake.calls("search_tasks").len();
    let f = feedback_once(&s, &fake);
    assert_eq!((f.revised, f.failed), (0, 0));
    // No row is read from a task, so no project is searched.
    assert_eq!(fake.calls("search_tasks").len(), searches);
    let answers: Vec<(String, String)> = s.feedback().into_iter().map(|r| (r.2, r.3)).collect();
    assert_eq!(
        answers,
        vec![
            ("missing".into(), "none".into()),
            ("web".into(), "not-relevant".into())
        ]
    );
}

#[test]
fn a_failed_read_of_a_revised_flag_is_counted_and_tried_again() {
    let s = Setup::new();
    let fake = Fake::start();
    s.flag("2612.00001", "scheduler", "weak", "2026-12-15");
    post_once(&s, &fake, "2026-12-15");
    let mut events = vec![("2026-12-16T01:00:01Z", "lead", "task_updated", declined())];
    fake.history("SCHED-1", "canceled", true, &["not-relevant"], &events);
    feedback_once(&s, &fake);
    events.push((
        "2026-12-18T00:00:00Z",
        "owner",
        "task_updated",
        relabelled(&["not-relevant"], &["relevant", "verdict-revised"]),
    ));
    fake.history(
        "SCHED-1",
        "canceled",
        true,
        &["relevant", "verdict-revised"],
        &events,
    );
    fake.state.lock().unwrap().fail_get = true;
    let f = feedback_once(&s, &fake);
    assert_eq!((f.revised, f.failed), (0, 1));
    assert!(f.error("x").is_some());
    assert_eq!(recorded(&s, "SCHED-1").1, "not-relevant");
    fake.state.lock().unwrap().fail_get = false;
    let f = feedback_once(&s, &fake);
    assert_eq!((f.revised, f.failed), (1, 0));
    assert_eq!(recorded(&s, "SCHED-1").1, "relevant");
}

/// The search for revised flags reads every page, and asks for full tasks:
/// a brief has no `updated_at`, and without it each revised flag would be
/// read on every run.
#[test]
fn revised_flags_are_read_from_every_page() {
    let s = Setup::new();
    let fake = Fake::start();
    fake.state.lock().unwrap().page_size = Some(1);
    for id in ["2612.00001", "2612.00002", "2612.00003"] {
        s.flag(id, "scheduler", "weak", "2026-12-15");
    }
    post_once(&s, &fake, "2026-12-15");
    let decline = ("2026-12-16T01:00:01Z", "lead", "task_updated", declined());
    for r in ["SCHED-1", "SCHED-2", "SCHED-3"] {
        fake.history(
            r,
            "canceled",
            true,
            &["not-relevant", "research-flag"],
            std::slice::from_ref(&decline),
        );
    }
    let f = feedback_once(&s, &fake);
    assert_eq!((f.read, f.not_relevant, f.failed), (3, 3, 0));
    // SCHED-1 and SCHED-3 are revised: two pages of one task.
    for r in ["SCHED-1", "SCHED-3"] {
        fake.history(
            r,
            "canceled",
            true,
            &["relevant", "research-flag", "verdict-revised"],
            &[
                decline.clone(),
                (
                    "2026-12-18T00:00:00Z",
                    "owner",
                    "task_updated",
                    relabelled(
                        &["not-relevant", "research-flag"],
                        &["relevant", "research-flag", "verdict-revised"],
                    ),
                ),
            ],
        );
    }
    let searches = fake.calls("search_tasks").len();
    let f = feedback_once(&s, &fake);
    assert_eq!((f.revised, f.failed), (2, 0));
    let pages = &fake.calls("search_tasks")[searches..];
    assert_eq!(pages.len(), 2, "{pages:?}");
    assert!(pages.iter().all(|p| p["detail"] == "full"), "{pages:?}");
    assert_eq!(recorded(&s, "SCHED-1").1, "relevant");
    assert_eq!(recorded(&s, "SCHED-2").1, "not-relevant");
    assert_eq!(recorded(&s, "SCHED-3").1, "relevant");
    // Recorded, neither is read again.
    let reads = fake.calls("get_task").len();
    let f = feedback_once(&s, &fake);
    assert_eq!((f.revised, f.failed), (0, 0));
    assert_eq!(fake.calls("get_task").len(), reads);
}
