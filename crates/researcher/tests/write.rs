//! The judge's verdicts written through `serve`'s write socket
//! (docs/design-write-api.md), against a fake model server.

use researcher::db::{Db, SCHEMA_VERSION};
use researcher::judge::{self, JudgePlan, JudgeReport, Prompt, Scope, Server};
use researcher::write::{
    Listener, MAX_CONNECTIONS, PROTOCOL, PROTOCOL_V1, Reply, ReplyV1, Retry, Serve, Settings,
    Target,
};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A directory with a short path: macOS limits a socket path to 104 bytes,
/// and its default temporary directory is long.
fn short_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("rw")
        .tempdir_in("/tmp")
        .unwrap()
}

/// A fake chat-completions server. A paper titled `Paper <i>` gets a 500
/// when `i < fail_below`; otherwise a verdict: strong when `i` ends in 0,
/// weak in 1 or 2, else none. Each reply waits `delay`.
fn fake_model(delay: Duration, fail_below: usize) -> String {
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
                let i: usize = title.rsplit(' ').next().unwrap().parse().unwrap();
                std::thread::sleep(delay);
                let (status, reply) = if i < fail_below {
                    (500, r#"{"error":"down"}"#.to_string())
                } else {
                    let verdict = match i % 10 {
                        0 => "strong",
                        1 | 2 => "weak",
                        _ => "none",
                    };
                    let content = format!(
                        r#"{{"mechanism":"m","verdict":"{verdict}","matches":[],"reason":"r"}}"#
                    );
                    (
                        200,
                        json!({"choices": [{"message": {"role": "assistant",
                            "content": content}, "finish_reason": "stop"}]})
                        .to_string(),
                    )
                };
                let head = format!(
                    "HTTP/1.1 {status} X\r\ncontent-length: {}\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n",
                    reply.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(reply.as_bytes());
            });
        }
    });
    base
}

/// A database at `<dir>/r.db` with `n` papers submitted in November 2026,
/// titled `Paper <i>`; paper `i` is submitted after paper `i - 1`.
fn judge_db(dir: &Path, n: usize) -> PathBuf {
    let path = dir.join("r.db");
    Db::open(&path).unwrap();
    let c = Connection::open(&path).unwrap();
    for i in 0..n {
        c.execute(
            "INSERT INTO papers (id, datestamp, submitted, title, abstract, harvested_at)
                 VALUES (?1, 'x', ?2, ?3, 'An abstract.', 'x')",
            params![
                format!("2611.{i:05}"),
                format!("2026-11-10T{:02}:{:02}:00Z", i / 60, i % 60),
                format!("Paper {i}")
            ],
        )
        .unwrap();
    }
    path
}

fn prompts() -> Vec<Prompt> {
    let p = researcher::profile::load(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("profiles/examples/valuecache.toml"),
    )
    .unwrap();
    vec![Prompt::new(&p)]
}

fn plan(writes: Target, jobs: usize) -> JudgePlan {
    JudgePlan {
        scope: Scope::Window {
            since: "2026-11-01".into(),
            until: "2026-12-01".into(),
        },
        jobs,
        limit: None,
        writes,
    }
}

fn judge(db_path: &Path, base: &str, plan: &JudgePlan) -> JudgeReport {
    let server = Server::new(base, "judge-model")
        .unwrap()
        .with_retry_base(Duration::from_millis(1));
    let mut db = Db::open(db_path).unwrap();
    judge::run_judge(&mut db, &server, &prompts(), plan).unwrap()
}

fn verdicts(db_path: &Path) -> usize {
    let c = Connection::open(db_path).unwrap();
    c.query_row("SELECT count(*) FROM judgements", [], |r| {
        r.get::<_, i64>(0)
    })
    .unwrap() as usize
}

fn socket_of(db_path: &Path) -> PathBuf {
    researcher::write::socket_path(db_path).unwrap()
}

/// The retry rule's timings, shortened: a write is retried for 5 s, an
/// attempt waits 1 s for its reply, and retries wait 10 ms doubling to
/// 100 ms.
fn short_retry() -> Retry {
    Retry {
        retry_for: Duration::from_secs(5),
        reply_timeout: Duration::from_secs(1),
        first_wait: Duration::from_millis(10),
        max_wait: Duration::from_millis(100),
    }
}

/// Writes through the `serve` on `socket`, with [`short_retry`].
fn via(socket: PathBuf) -> Target {
    via_with(socket, short_retry())
}

fn via_with(socket: PathBuf, retry: Retry) -> Target {
    Target::Serve(Serve { socket, retry })
}

#[test]
fn a_judge_run_writes_its_verdicts_through_serve() {
    let dir = short_dir();
    let db = judge_db(dir.path(), 100);
    let listener = Listener::start(&db).unwrap().expect("no other serve");
    let base = fake_model(Duration::ZERO, 0);
    let r = judge(&db, &base, &plan(via(socket_of(&db)), 4));
    assert_eq!(r.strong + r.weak + r.none, 100);
    assert_eq!((r.via_serve, r.direct), (100, 0));
    assert_eq!(listener.written(), 100, "serve wrote every verdict");
    assert_eq!(verdicts(&db), 100);
    // Stored as the direct path stores them.
    let c = Connection::open(&db).unwrap();
    let (verdict, model, mechanism): (String, String, Option<String>) = c
        .query_row(
            "SELECT verdict, model, mechanism FROM judgements WHERE paper_id = '2611.00010'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        (verdict.as_str(), model.as_str(), mechanism.as_deref()),
        ("strong", "judge-model", Some("m"))
    );
}

#[test]
fn direct_writes_never_use_serve() {
    let dir = short_dir();
    let db = judge_db(dir.path(), 20);
    let listener = Listener::start(&db).unwrap().unwrap();
    let base = fake_model(Duration::ZERO, 0);
    let r = judge(&db, &base, &plan(Target::Direct, 2));
    assert_eq!((r.via_serve, r.direct), (0, 20));
    assert_eq!(listener.written(), 0);
    assert_eq!(verdicts(&db), 20);
}

/// Send one raw request line to the socket and read the version 1 reply.
fn send_raw(socket: &Path, line: &str) -> ReplyV1 {
    let mut s = UnixStream::connect(socket).unwrap();
    s.write_all(line.as_bytes()).unwrap();
    s.write_all(b"\n").unwrap();
    let mut reply = String::new();
    BufReader::new(s).read_line(&mut reply).unwrap();
    serde_json::from_str(&reply).unwrap()
}

/// A version 1 request, as a 0.9.6 judge sends it.
fn one_row_request(schema: i64) -> String {
    json!({"v": PROTOCOL_V1, "schema": schema, "judgements": [{
        "paper_id": "2611.00001", "profile": "valuecache", "model": "m",
        "prompt": "h", "verdict": "weak", "matches": "[]", "reason": "r",
        "mechanism": "m", "secs": 1.0, "judged_at": "2026-12-17T00:00:00Z"}]})
    .to_string()
}

#[test]
fn the_lan_listener_refuses_a_write_and_the_socket_is_private() {
    let dir = short_dir();
    let db = judge_db(dir.path(), 1);
    let listener = Listener::start(&db).unwrap().unwrap();
    let mode = std::fs::metadata(listener.socket())
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600, "only serve's user may connect");

    // The LAN listener of the same serve: the write request, sent there
    // with any method but GET, is refused and writes nothing.
    let http = researcher::stream::Server::start(&db, "127.0.0.1:0").unwrap();
    let client = reqwest::blocking::Client::new();
    let body = one_row_request(SCHEMA_VERSION);
    for path in ["/", "/write", "/stream", "/api/v1/judgements"] {
        for method in [reqwest::Method::POST, reqwest::Method::PUT] {
            let status = client
                .request(method.clone(), format!("http://{}{path}", http.addr()))
                .header("content-type", "application/json")
                .body(body.clone())
                .send()
                .unwrap()
                .status();
            assert!(
                status.is_client_error(),
                "{method} {path} answered {status}"
            );
        }
    }
    assert_eq!(verdicts(&db), 0);
    // The same request on the socket is written.
    let reply = send_raw(listener.socket(), &body);
    assert!(reply.ok, "{reply:?}");
    assert_eq!(verdicts(&db), 1);
    http.stop();
}

#[test]
fn a_judge_run_with_no_serve_keeps_every_verdict() {
    let dir = short_dir();
    let db = judge_db(dir.path(), 100);
    let base = fake_model(Duration::ZERO, 0);
    assert!(!socket_of(&db).exists());
    let r = judge(&db, &base, &plan(via(socket_of(&db)), 4));
    assert_eq!((r.via_serve, r.direct), (0, 100));
    assert_eq!(verdicts(&db), 100);
}

#[test]
fn a_judge_run_whose_serve_stops_partway_keeps_every_verdict() {
    let dir = short_dir();
    let n = 400;
    let db = judge_db(dir.path(), n);
    let listener = Listener::start(&db).unwrap().unwrap();
    // A batch of 64 every 160 ms.
    let base = fake_model(Duration::from_millis(10), 0);
    // Stop serve once it has written its first batch, and the judge has
    // had its reply.
    let stopper = std::thread::spawn(move || {
        while listener.written() == 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
        std::thread::sleep(Duration::from_millis(50));
        listener.stop();
    });
    let r = judge(&db, &base, &plan(via(socket_of(&db)), 4));
    stopper.join().unwrap();
    assert!(r.via_serve > 0, "{r:?}");
    assert!(r.direct > 0, "{r:?}");
    assert_eq!(r.via_serve + r.direct, n);
    // With no serve, each batch of up to 64 is still one direct write: the
    // judge does not drop to a verdict per write.
    assert!(r.direct_writes <= r.direct.div_ceil(64) + 1, "{r:?}");
    // Each write tried serve, and found it gone: the batches, the progress
    // updates and runs.finish.
    assert!(r.no_serve > r.direct_writes, "{r:?}");
    assert_eq!(verdicts(&db), n);
    assert!(
        !socket_of(&db).exists(),
        "a stopped serve removes its socket"
    );
}

#[test]
fn a_stopped_judge_run_writes_the_verdicts_it_buffered() {
    let dir = short_dir();
    // Papers 0 to 49 fail. The window is judged newest first, so papers
    // 199 down to 50 get verdicts, then 10 failures stop the run with
    // 150 % 64 = 22 verdicts buffered.
    let db = judge_db(dir.path(), 200);
    let listener = Listener::start(&db).unwrap().unwrap();
    let base = fake_model(Duration::ZERO, 50);
    let r = judge(&db, &base, &plan(via(socket_of(&db)), 1));
    assert!(r.stopped, "{r:?}");
    assert_eq!(r.strong + r.weak + r.none, 150);
    assert_eq!((r.via_serve, r.direct), (150, 0));
    assert_eq!(listener.written(), 150);
    assert_eq!(verdicts(&db), 150);
}

#[test]
fn a_batch_under_another_schema_is_refused_and_written_directly() {
    let dir = short_dir();
    let db = judge_db(dir.path(), 30);
    let listener = Listener::start(&db).unwrap().unwrap();

    // A writer built for another schema version.
    let reply = send_raw(listener.socket(), &one_row_request(SCHEMA_VERSION + 1));
    assert_eq!(
        (reply.ok, reply.kind.as_deref()),
        (false, Some("schema")),
        "{reply:?}"
    );
    // An unknown protocol version.
    let unknown = one_row_request(SCHEMA_VERSION).replacen(
        &format!("\"v\":{PROTOCOL_V1}"),
        &format!("\"v\":{}", PROTOCOL + 1),
        1,
    );
    let reply = send_raw(listener.socket(), &unknown);
    assert_eq!((reply.ok, reply.kind.as_deref()), (false, Some("protocol")));
    assert_eq!(verdicts(&db), 0);

    // A database migrated under a running serve: serve refuses, and the
    // judge writes every verdict itself.
    let c = Connection::open(&db).unwrap();
    c.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
        .unwrap();
    let base = fake_model(Duration::ZERO, 0);
    let server = Server::new(&base, "judge-model").unwrap();
    // Db::open refuses a newer schema, so the judge's connection is opened
    // at the current version and the version raised after.
    c.pragma_update(None, "user_version", SCHEMA_VERSION)
        .unwrap();
    let mut judge_db = Db::open(&db).unwrap();
    c.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
        .unwrap();
    let r = judge::run_judge(
        &mut judge_db,
        &server,
        &prompts(),
        &plan(via(socket_of(&db)), 2),
    )
    .unwrap();
    assert_eq!((r.via_serve, r.direct), (0, 30));
    assert_eq!(listener.written(), 0);
    assert_eq!(verdicts(&db), 30);
}

#[test]
fn a_second_serve_runs_without_a_write_socket() {
    let dir = short_dir();
    let db = judge_db(dir.path(), 1);
    let first = Listener::start(&db).unwrap().unwrap();
    assert!(Listener::start(&db).unwrap().is_none());
    let reply = send_raw(first.socket(), &one_row_request(SCHEMA_VERSION));
    assert!(reply.ok, "the first serve's socket is still in place");
    first.stop();
    // A socket file left behind (a serve killed by SIGKILL) is replaced.
    std::os::unix::net::UnixListener::bind(socket_of(&db)).unwrap();
    let again = Listener::start(&db).unwrap().unwrap();
    assert!(send_raw(again.socket(), &one_row_request(SCHEMA_VERSION)).ok);
}

/// A database whose `judgements` inserts all fail, as on a full disk.
fn failing_inserts(db_path: &Path) {
    Connection::open(db_path)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER fail BEFORE INSERT ON judgements
             BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
        )
        .unwrap();
}

/// `run_judge` on another thread; its result, or `None` after 20 s.
fn judge_within(
    db_path: &Path,
    base: &str,
    plan: JudgePlan,
) -> Option<anyhow::Result<JudgeReport>> {
    let (db_path, base) = (db_path.to_path_buf(), base.to_string());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let server = Server::new(&base, "judge-model").unwrap();
        let mut db = Db::open(&db_path).unwrap();
        let _ = tx.send(judge::run_judge(&mut db, &server, &prompts(), &plan));
    });
    rx.recv_timeout(Duration::from_secs(20)).ok()
}

#[test]
fn a_failed_write_ends_the_run_with_an_error() {
    let base = fake_model(Duration::ZERO, 0);
    // Direct writes, and serve writes whose fallback fails too.
    for serve in [false, true] {
        let dir = short_dir();
        let db = judge_db(dir.path(), 200);
        failing_inserts(&db);
        let listener = serve.then(|| Listener::start(&db).unwrap().unwrap());
        let target = if serve {
            via(socket_of(&db))
        } else {
            Target::Direct
        };
        let r = judge_within(&db, &base, plan(target, 2))
            .unwrap_or_else(|| panic!("serve {serve}: run_judge did not return in 20 s"));
        let e = format!("{:#}", r.expect_err("a failed write is an error"));
        assert!(e.contains("disk full"), "{e}");
        // Through serve, the trigger is `invalid`: the write fails there
        // and is not written directly.
        if serve {
            assert!(e.contains("judgements.upsert through serve"), "{e}");
            assert!(!e.contains("directly"), "{e}");
        }
        assert_eq!(verdicts(&db), 0);
        drop(listener);
    }
}

#[test]
fn stop_closes_idle_connections_without_the_socket_file() {
    let dir = short_dir();
    let db = judge_db(dir.path(), 1);
    let listener = Listener::start(&db).unwrap().unwrap();
    // Every slot taken by a connection that sends nothing.
    let idle: Vec<UnixStream> = (0..researcher::write::MAX_CONNECTIONS)
        .map(|_| {
            let s = UnixStream::connect(listener.socket()).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            s
        })
        .collect();
    // Let the accept loop, which polls every 50 ms, take them.
    std::thread::sleep(Duration::from_millis(300));
    // Stopping does not wait for them, or for the socket file.
    std::fs::remove_file(listener.socket()).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        listener.stop();
        let _ = tx.send(());
    });
    rx.recv_timeout(Duration::from_secs(10))
        .expect("stop returned");
    for mut s in idle {
        let mut buf = [0u8; 1];
        assert_eq!(s.read(&mut buf).unwrap(), 0, "closed by the stop");
    }
}

/// `f`'s result and what it logged on this thread.
fn logged<T>(f: impl FnOnce() -> T) -> (T, String) {
    use std::sync::{Arc, Mutex};
    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);
    impl Write for Log {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let t = tracing::subscriber::with_default(subscriber, f);
    let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    (t, text)
}

/// A `serve` that was killed leaves its socket file behind, so the judge
/// gets ECONNREFUSED. That is the same as no serve: direct writes, logged
/// once at info level and not as a warning. Each write tries serve again.
#[test]
fn a_stale_socket_file_gives_direct_writes_at_info_level() {
    let dir = short_dir();
    // 150 verdicts: batches of 64, 64 and 22, and a progress update at 100.
    let db = judge_db(dir.path(), 150);
    let socket = socket_of(&db);
    // Bind and drop: the file stays and nothing listens on it.
    drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
    assert!(socket.exists());

    let base = fake_model(Duration::ZERO, 0);
    let (r, text) = logged(|| judge(&db, &base, &plan(via(socket.clone()), 1)));
    assert_eq!((r.via_serve, r.direct), (0, 150), "{r:?}");
    assert_eq!(r.direct_writes, 3, "{r:?}");
    // runs.start, three batches, one progress update and runs.finish.
    assert_eq!(r.no_serve, 6, "{r:?}");
    assert_eq!(verdicts(&db), 150);
    assert_eq!(runs(&db).len(), 1);
    assert_eq!(
        text.matches("no serve listening").count(),
        1,
        "logged once a run: {text}"
    );
    assert!(
        text.lines()
            .any(|l| l.contains("INFO") && l.contains("no serve listening")),
        "{text}"
    );
    assert!(!text.contains("WARN"), "{text}");
}

/// Send one raw line to the socket and read the reply line as it is.
fn send_line(socket: &Path, line: &str) -> String {
    let mut s = UnixStream::connect(socket).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    s.write_all(line.as_bytes()).unwrap();
    s.write_all(b"\n").unwrap();
    let mut reply = String::new();
    BufReader::new(s).read_line(&mut reply).unwrap();
    reply.trim_end().to_string()
}

/// A version 2 request line.
fn request(id: &str, op: &str, args: Value) -> String {
    json!({"v": PROTOCOL, "schema": SCHEMA_VERSION, "id": id, "op": op,
           "args": args, "judgements": []})
    .to_string()
}

/// Send a version 2 request and read its reply.
fn send_op(socket: &Path, id: &str, op: &str, args: Value) -> Reply {
    let reply = send_line(socket, &request(id, op, args));
    serde_json::from_str(&reply).unwrap_or_else(|e| panic!("{e}: {reply}"))
}

/// A request id: 32 hex digits ending in `n`.
fn id(n: u32) -> String {
    format!("{n:032x}")
}

fn start_args(kind: &str) -> Value {
    json!({"kind": kind, "done": 0, "total": 10,
           "url": "http://127.0.0.1:8090/v1", "at": "2026-12-18T12:00:00Z"})
}

/// A `runs` row: id, kind, done, status, finished_at.
type RunRow = (i64, String, Option<i64>, String, Option<String>);

fn runs(db_path: &Path) -> Vec<RunRow> {
    let c = Connection::open(db_path).unwrap();
    let mut stmt = c
        .prepare("SELECT id, kind, done, status, finished_at FROM runs ORDER BY id")
        .unwrap();
    stmt.query_map([], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
    })
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

fn kind_of(reply: &Reply) -> Option<&str> {
    assert!(!reply.ok, "{reply:?}");
    reply.kind.as_deref()
}

#[test]
fn each_operation_is_written_and_answered_with_its_result() {
    let dir = short_dir();
    let db = judge_db(dir.path(), 2);
    let listener = Listener::start(&db).unwrap().unwrap();
    let socket = listener.socket().to_path_buf();

    let r = send_op(&socket, &id(1), "runs.start", start_args("judge"));
    assert!(r.ok, "{r:?}");
    let run = r.result.as_ref().unwrap()["id"].as_i64().unwrap();
    assert_eq!(
        runs(&db),
        vec![(run, "judge".into(), Some(0), "running".into(), None)]
    );

    let r = send_op(
        &socket,
        &id(2),
        "runs.progress",
        json!({"id": run, "done": 5, "total": null, "at": "2026-12-18T12:01:00Z"}),
    );
    assert_eq!(r.result, Some(json!({"changed": 1})), "{r:?}");
    assert_eq!(runs(&db)[0].2, Some(5));
    // No such row: nothing changed, and that is not an error.
    let r = send_op(
        &socket,
        &id(3),
        "runs.progress",
        json!({"id": run + 1, "done": 5, "total": null, "at": "2026-12-18T12:01:00Z"}),
    );
    assert_eq!(r.result, Some(json!({"changed": 0})), "{r:?}");

    let r = send_op(
        &socket,
        &id(4),
        "runs.finish",
        json!({"id": run, "done": 10, "total": 10, "status": "ok",
               "at": "2026-12-18T12:02:00Z"}),
    );
    assert_eq!(r.result, Some(json!({"changed": 1})), "{r:?}");
    assert_eq!(
        runs(&db),
        vec![(
            run,
            "judge".into(),
            Some(10),
            "ok".into(),
            Some("2026-12-18T12:02:00Z".into())
        )]
    );
    // A missing run is invalid, as `run finish` fails on it today.
    let r = send_op(
        &socket,
        &id(5),
        "runs.finish",
        json!({"id": run + 1, "done": null, "total": null, "status": "ok",
               "at": "2026-12-18T12:02:00Z"}),
    );
    assert_eq!(kind_of(&r), Some("invalid"));

    let row = |paper: &str| {
        json!({"paper_id": paper, "profile": "valuecache", "model": "m",
               "prompt": "h", "verdict": "weak", "matches": "[]", "reason": "r",
               "mechanism": null, "secs": 1.0, "judged_at": "2026-12-17T00:00:00Z"})
    };
    let r = send_op(
        &socket,
        &id(6),
        "judgements.upsert",
        json!({"rows": [row("2611.00000"), row("2611.00001")]}),
    );
    assert_eq!(r.result, Some(json!({"written": 2})), "{r:?}");
    assert_eq!(verdicts(&db), 2);
    assert_eq!(listener.written(), 2);
    // A row that fails serve's checks.
    let mut bad = row("2611.00000");
    bad["verdict"] = json!("maybe");
    let r = send_op(&socket, &id(7), "judgements.upsert", json!({"rows": [bad]}));
    assert_eq!(kind_of(&r), Some("invalid"));
}

#[test]
fn a_version_1_request_is_answered_as_version_1() {
    let dir = short_dir();
    let db = judge_db(dir.path(), 2);
    let listener = Listener::start(&db).unwrap().unwrap();
    let reply = send_line(listener.socket(), &one_row_request(SCHEMA_VERSION));
    assert_eq!(reply, r#"{"ok":true,"written":1}"#);
    assert_eq!(verdicts(&db), 1);
    // Its refusals keep version 1's shape and kinds.
    let reply = send_line(listener.socket(), &one_row_request(SCHEMA_VERSION + 1));
    let reply: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(
        (&reply["ok"], &reply["written"], &reply["kind"]),
        (&json!(false), &json!(0), &json!("schema"))
    );
}

#[test]
fn the_same_id_twice_is_written_once() {
    let dir = short_dir();
    let db = judge_db(dir.path(), 1);
    let listener = Listener::start(&db).unwrap().unwrap();
    let first = send_op(listener.socket(), &id(9), "runs.start", start_args("judge"));
    assert!(first.ok, "{first:?}");
    let second = send_op(listener.socket(), &id(9), "runs.start", start_args("judge"));
    assert_eq!(second, first);
    assert_eq!(runs(&db).len(), 1);
    // Another id is another request.
    let third = send_op(
        listener.socket(),
        &id(10),
        "runs.start",
        start_args("judge"),
    );
    assert!(third.ok && third != first, "{third:?}");
    assert_eq!(runs(&db).len(), 2);
}

#[test]
fn a_database_refusal_is_not_kept_and_the_retry_is_written() {
    let dir = short_dir();
    let db = judge_db(dir.path(), 1);
    let listener = Listener::start_with(
        &db,
        Settings {
            busy_timeout: Duration::from_millis(200),
            ..Settings::default()
        },
    )
    .unwrap()
    .unwrap();
    let blocker = Connection::open(&db).unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
    let r = send_op(listener.socket(), &id(1), "runs.start", start_args("judge"));
    assert_eq!(kind_of(&r), Some("database"));
    blocker.execute_batch("ROLLBACK").unwrap();
    let r = send_op(listener.socket(), &id(1), "runs.start", start_args("judge"));
    assert!(r.ok, "the retry is written: {r:?}");
    assert_eq!(runs(&db).len(), 1);
}

#[test]
fn a_retry_while_the_first_attempt_writes_is_pending() {
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};
    let dir = short_dir();
    let db = judge_db(dir.path(), 1);
    let (entered_tx, entered) = mpsc::channel::<()>();
    let (release, release_rx) = mpsc::channel::<()>();
    let (entered_tx, release_rx) = (Mutex::new(entered_tx), Mutex::new(release_rx));
    let hook: researcher::write::Hook = Arc::new(move |op| {
        if op == "runs.start" {
            entered_tx.lock().unwrap().send(()).unwrap();
            release_rx.lock().unwrap().recv().unwrap();
        }
        Ok(())
    });
    let listener = Listener::start_with(
        &db,
        Settings {
            before_commit: Some(hook),
            ..Settings::default()
        },
    )
    .unwrap()
    .unwrap();
    let socket = listener.socket().to_path_buf();
    let first = {
        let socket = socket.clone();
        std::thread::spawn(move || send_op(&socket, &id(1), "runs.start", start_args("judge")))
    };
    entered.recv_timeout(Duration::from_secs(10)).unwrap();
    let t = std::time::Instant::now();
    let r = send_op(&socket, &id(1), "runs.start", start_args("judge"));
    assert_eq!(kind_of(&r), Some("pending"));
    assert!(t.elapsed() < Duration::from_secs(2), "answered at once");
    release.send(()).unwrap();
    let first = first.join().unwrap();
    assert!(first.ok, "{first:?}");
    let third = send_op(&socket, &id(1), "runs.start", start_args("judge"));
    assert_eq!(third, first);
    assert_eq!(runs(&db).len(), 1);
}

#[test]
fn constraint_and_storage_errors_are_not_retried() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = short_dir();
    let db = judge_db(dir.path(), 1);
    let full = Arc::new(AtomicBool::new(false));
    let hook: researcher::write::Hook = {
        let full = full.clone();
        Arc::new(move |_| {
            if full.load(Ordering::SeqCst) {
                Err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL),
                    Some("database or disk is full".into()),
                ))
            } else {
                Ok(())
            }
        })
    };
    let listener = Listener::start_with(
        &db,
        Settings {
            before_commit: Some(hook),
            ..Settings::default()
        },
    )
    .unwrap()
    .unwrap();
    let socket = listener.socket().to_path_buf();

    // A unique index the second run breaks.
    Connection::open(&db)
        .unwrap()
        .execute_batch("CREATE UNIQUE INDEX one_run_per_kind ON runs (kind)")
        .unwrap();
    assert!(send_op(&socket, &id(1), "runs.start", start_args("judge")).ok);
    let r = send_op(&socket, &id(2), "runs.start", start_args("judge"));
    assert_eq!(kind_of(&r), Some("invalid"), "{r:?}");

    // A trigger that aborts every insert, as failing_inserts does.
    failing_inserts(&db);
    let r = send_line(&socket, &one_row_request(SCHEMA_VERSION));
    assert!(
        r.contains(r#""kind":"database""#),
        "version 1 as before: {r}"
    );
    let rows = json!({"rows": [{"paper_id": "2611.00000", "profile": "valuecache",
        "model": "m", "prompt": "h", "verdict": "weak", "matches": "[]",
        "reason": "r", "mechanism": null, "secs": 1.0,
        "judged_at": "2026-12-17T00:00:00Z"}]});
    let r = send_op(&socket, &id(3), "judgements.upsert", rows);
    assert_eq!(kind_of(&r), Some("invalid"), "{r:?}");
    assert!(r.error.unwrap().contains("disk full"));

    // A full disk, and serve writes again once it is cleared.
    full.store(true, Ordering::SeqCst);
    let r = send_op(&socket, &id(4), "runs.start", start_args("daily"));
    assert_eq!(kind_of(&r), Some("storage"), "{r:?}");
    full.store(false, Ordering::SeqCst);
    let r = send_op(&socket, &id(4), "runs.start", start_args("daily"));
    assert!(r.ok, "{r:?}");
    assert_eq!(runs(&db).len(), 2);
}

#[test]
fn an_unknown_operation_or_version_is_protocol() {
    let dir = short_dir();
    let db = judge_db(dir.path(), 1);
    let listener = Listener::start(&db).unwrap().unwrap();
    let r = send_op(listener.socket(), &id(1), "papers.frobnicate", json!({}));
    assert_eq!(kind_of(&r), Some("protocol"), "{r:?}");
    let line = request(&id(2), "runs.start", start_args("judge")).replacen(
        &format!("\"v\":{PROTOCOL}"),
        "\"v\":3",
        1,
    );
    let r: Reply = serde_json::from_str(&send_line(listener.socket(), &line)).unwrap();
    assert_eq!(kind_of(&r), Some("protocol"), "{r:?}");
    // A version 2 request with no id or op is malformed.
    let line = json!({"v": PROTOCOL, "schema": SCHEMA_VERSION, "judgements": []}).to_string();
    let r: Reply = serde_json::from_str(&send_line(listener.socket(), &line)).unwrap();
    assert_eq!(kind_of(&r), Some("invalid"), "{r:?}");
    assert!(runs(&db).is_empty());
}

#[test]
fn another_schema_version_is_refused_and_nothing_is_written() {
    let dir = short_dir();
    let db = judge_db(dir.path(), 1);
    let listener = Listener::start(&db).unwrap().unwrap();
    let start = request(&id(1), "runs.start", start_args("judge"));
    let newer = start.replacen(
        &format!("\"schema\":{SCHEMA_VERSION}"),
        &format!("\"schema\":{}", SCHEMA_VERSION + 1),
        1,
    );
    assert_ne!(newer, start);
    let r: Reply = serde_json::from_str(&send_line(listener.socket(), &newer)).unwrap();
    assert_eq!(kind_of(&r), Some("schema"), "{r:?}");

    // The database migrated under a running serve.
    let c = Connection::open(&db).unwrap();
    c.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
        .unwrap();
    let r = send_op(listener.socket(), &id(1), "runs.start", start_args("judge"));
    assert_eq!(kind_of(&r), Some("schema"), "{r:?}");
    assert!(runs(&db).is_empty());

    // Nothing was written, so the id is free once the versions agree.
    c.pragma_update(None, "user_version", SCHEMA_VERSION)
        .unwrap();
    let r = send_op(listener.socket(), &id(1), "runs.start", start_args("judge"));
    assert!(r.ok, "{r:?}");
    assert_eq!(runs(&db).len(), 1);
}

#[test]
fn a_panic_in_a_write_frees_its_id_and_its_connection() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicIsize, Ordering};
    let dir = short_dir();
    let db = judge_db(dir.path(), 1);
    let left = Arc::new(AtomicIsize::new(MAX_CONNECTIONS as isize));
    let hook: researcher::write::Hook = {
        let left = left.clone();
        Arc::new(move |_| {
            let panics = left.fetch_sub(1, Ordering::SeqCst) > 0;
            assert!(!panics, "a panic this test asked for");
            Ok(())
        })
    };
    let listener = Listener::start_with(
        &db,
        Settings {
            before_commit: Some(hook),
            ..Settings::default()
        },
    )
    .unwrap()
    .unwrap();
    let line = request(&id(1), "runs.start", start_args("judge"));
    for _ in 0..MAX_CONNECTIONS {
        assert_eq!(
            send_line(listener.socket(), &line),
            "",
            "closed with no reply"
        );
    }
    let r: Reply = serde_json::from_str(&send_line(listener.socket(), &line)).unwrap();
    assert!(r.ok, "{r:?}");
    assert_eq!(runs(&db).len(), 1);
}

#[test]
fn a_connection_over_the_limit_is_closed() {
    let dir = short_dir();
    let db = judge_db(dir.path(), 1);
    let listener = Listener::start(&db).unwrap().unwrap();
    let connect = || {
        let s = UnixStream::connect(listener.socket()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        s
    };
    // A reply shows that the connection was accepted and is held open.
    let open: Vec<UnixStream> = (0..32)
        .map(|_| {
            let mut s = connect();
            s.write_all(b"{}\n").unwrap();
            let mut reply = String::new();
            BufReader::new(s.try_clone().unwrap())
                .read_line(&mut reply)
                .unwrap();
            assert!(reply.contains("invalid"), "{reply}");
            s
        })
        .collect();
    let mut byte = [0u8; 1];
    assert_eq!(connect().read(&mut byte).unwrap(), 0, "the 33rd is closed");
    drop(open);
}
