//! The judge's verdicts written through `serve`'s write socket
//! (docs/design-write-api.md), against a fake model server.

use researcher::db::{Db, SCHEMA_VERSION};
use researcher::judge::{self, ClaimWaits, JudgePlan, JudgeReport, Prompt, Scope, Server};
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
        profile_categories: false,
        writes,
        lock: None,
        waits: short_waits(),
    }
}

/// The judge's waits, shortened: a refused connect is retried for 200 ms,
/// held pairs are waited for 5 s and looked at again every 50 ms.
fn short_waits() -> ClaimWaits {
    ClaimWaits {
        probe_for: Duration::from_millis(200),
        claim_wait: Duration::from_secs(5),
        recheck_every: Duration::from_millis(50),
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
    // While only one subscriber exists, tracing asks the thread that first
    // reaches a log call whether it is wanted, and a test with no subscriber
    // then turns it off for this one. A second, kept for good, prevents that.
    static SECOND: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
    SECOND.get_or_init(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()));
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

/// A hook that fails `op` with `code` while `fail(n)` is true for the
/// `n`th call (from 0), and counts the calls.
fn failing_hook(
    op: &'static str,
    code: std::os::raw::c_int,
    fail: impl Fn(usize) -> bool + Send + Sync + 'static,
) -> (
    researcher::write::Hook,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let calls = Arc::new(AtomicUsize::new(0));
    let hook: researcher::write::Hook = {
        let calls = calls.clone();
        Arc::new(move |o| {
            if o != op {
                return Ok(());
            }
            let n = calls.fetch_add(1, Ordering::SeqCst);
            if fail(n) {
                Err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(code),
                    Some("refused by the test".into()),
                ))
            } else {
                Ok(())
            }
        })
    };
    (hook, calls)
}

fn listener_with(db: &Path, hook: researcher::write::Hook) -> Listener {
    Listener::start_with(
        db,
        Settings {
            before_commit: Some(hook),
            ..Settings::default()
        },
    )
    .unwrap()
    .unwrap()
}

#[test]
fn a_serve_that_answers_database_twice_takes_every_verdict() {
    use std::sync::atomic::Ordering;
    let dir = short_dir();
    let db = judge_db(dir.path(), 100);
    let (hook, calls) = failing_hook("judgements.upsert", rusqlite::ffi::SQLITE_BUSY, |n| n < 2);
    let listener = listener_with(&db, hook);
    let base = fake_model(Duration::ZERO, 0);
    let r = judge(&db, &base, &plan(via(socket_of(&db)), 4));
    assert_eq!(
        (r.via_serve, r.direct, r.direct_writes),
        (100, 0, 0),
        "{r:?}"
    );
    assert_eq!(r.retries, 2, "{r:?}");
    assert_eq!(listener.written(), 100);
    // Two refused, then two batches of 64 and 36.
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    assert_eq!(verdicts(&db), 100);
    assert_eq!(runs(&db)[0].3, "ok");
}

#[test]
fn a_serve_that_stops_and_starts_again_takes_the_batches_after_the_gap() {
    use std::sync::{Arc, Mutex};
    let dir = short_dir();
    let n = 600;
    let db = judge_db(dir.path(), n);
    let first = Listener::start(&db).unwrap().unwrap();
    // A batch of 64 every 320 ms.
    let base = fake_model(Duration::from_millis(10), 0);
    let second: Arc<Mutex<Option<Listener>>> = Arc::default();
    let restarter = {
        let (db, second) = (db.clone(), second.clone());
        std::thread::spawn(move || {
            while first.written() == 0 {
                std::thread::sleep(Duration::from_millis(1));
            }
            std::thread::sleep(Duration::from_millis(50));
            let before = first.written();
            first.stop();
            // Wait for a batch written directly, then start serve again.
            while verdicts(&db) == before {
                std::thread::sleep(Duration::from_millis(1));
            }
            *second.lock().unwrap() = Some(Listener::start(&db).unwrap().unwrap());
            before
        })
    };
    let r = judge(&db, &base, &plan(via(socket_of(&db)), 2));
    let before = restarter.join().unwrap();
    let after = second.lock().unwrap().take().unwrap().written();
    assert!(
        r.direct > 0,
        "the gap's batches are written directly: {r:?}"
    );
    assert!(
        after > 0,
        "the batches after the gap go through serve: {r:?}"
    );
    assert_eq!(r.via_serve, before + after, "{r:?}");
    assert_eq!(r.via_serve + r.direct, n);
    assert_eq!(verdicts(&db), n);
    assert_eq!(runs(&db)[0].3, "ok");
}

#[test]
fn a_reply_after_the_reply_timeout_is_answered_from_memory_on_the_retry() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = short_dir();
    let db = judge_db(dir.path(), 10);
    // The first runs.start is held past the client's reply timeout.
    let held = Arc::new(AtomicUsize::new(0));
    let hook: researcher::write::Hook = {
        let held = held.clone();
        Arc::new(move |op| {
            if op == "runs.start" && held.fetch_add(1, Ordering::SeqCst) == 0 {
                std::thread::sleep(Duration::from_millis(1500));
            }
            Ok(())
        })
    };
    let _listener = listener_with(&db, hook);
    let retry = Retry {
        reply_timeout: Duration::from_millis(300),
        ..short_retry()
    };
    let base = fake_model(Duration::ZERO, 0);
    let r = judge(&db, &base, &plan(via_with(socket_of(&db), retry), 2));
    assert!(r.retries > 0, "{r:?}");
    assert_eq!(held.load(Ordering::SeqCst), 1, "written once");
    let rows = runs(&db);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].3, "ok");
    assert_eq!((r.via_serve, r.direct), (10, 0), "{r:?}");
}

/// A fake `serve` on `socket`: each request's `op` is recorded, and
/// `answer` gives its reply line, or `None` to hold the connection open
/// with no reply until the client closes it.
struct FakeServe {
    ops: std::sync::Arc<std::sync::Mutex<Vec<(String, std::time::Instant)>>>,
    connections: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl FakeServe {
    fn count(&self, op: &str) -> usize {
        self.ops
            .lock()
            .unwrap()
            .iter()
            .filter(|(o, _)| o == op)
            .count()
    }
}

fn fake_serve(
    socket: &Path,
    answer: impl Fn(&Value) -> Option<String> + Send + Sync + 'static,
) -> FakeServe {
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    let _ = std::fs::remove_file(socket);
    let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
    let fake = FakeServe {
        ops: Arc::default(),
        connections: Arc::default(),
    };
    let (ops, connections) = (fake.ops.clone(), fake.connections.clone());
    let answer = Arc::new(answer);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            connections.fetch_add(1, Ordering::SeqCst);
            let (ops, answer) = (ops.clone(), answer.clone());
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    return;
                }
                let req: Value = serde_json::from_str(&line).unwrap();
                let op = req["op"].as_str().unwrap_or("").to_string();
                ops.lock().unwrap().push((op, std::time::Instant::now()));
                match answer(&req) {
                    Some(reply) => {
                        let _ = stream.write_all(format!("{reply}\n").as_bytes());
                    }
                    // Read until the client gives up and closes.
                    None => {
                        let _ = std::io::copy(&mut reader, &mut std::io::sink());
                    }
                }
            });
        }
    });
    fake
}

/// `runs.start` answered with id 1; the judge's start probe refused with
/// `protocol`, as a `serve` without claims refuses it, so the run takes no
/// claims; everything else answered by `rest`.
fn start_then(
    rest: impl Fn(&Value) -> Option<String> + Send + Sync + 'static,
) -> impl Fn(&Value) -> Option<String> + Send + Sync + 'static {
    move |req| {
        if req["op"] == "runs.start" {
            Some(r#"{"ok":true,"result":{"id":1}}"#.to_string())
        } else if req["op"] == "claims.take" {
            Some(r#"{"ok":false,"kind":"protocol","error":"no claims here"}"#.to_string())
        } else {
            rest(req)
        }
    }
}

#[test]
fn a_serve_that_never_answers_fails_the_write_after_retry_for() {
    let dir = short_dir();
    // 80 pairs: the batch of 64 fails in the run, and the 16 after it are
    // not sent.
    let db = judge_db(dir.path(), 80);
    let fake = fake_serve(&socket_of(&db), start_then(|_| None));
    let retry = Retry {
        retry_for: Duration::from_secs(1),
        reply_timeout: Duration::from_millis(300),
        ..short_retry()
    };
    let base = fake_model(Duration::ZERO, 0);
    let t = std::time::Instant::now();
    let r = judge_within(&db, &base, plan(via_with(socket_of(&db), retry), 2))
        .expect("run_judge returned");
    let took = t.elapsed();
    let e = format!("{:#}", r.expect_err("the write fails"));
    assert!(e.contains("no reply within 300 ms"), "{e}");
    // The verdict write: no attempt starts after retry_for, and the last
    // takes at most one reply_timeout. Then one runs.finish attempt of at
    // most one reply_timeout.
    let ops = fake.ops.lock().unwrap().clone();
    let upserts: Vec<_> = ops
        .iter()
        .filter(|(o, _)| o == "judgements.upsert")
        .map(|(_, t)| *t)
        .collect();
    assert!(upserts.len() > 1, "retried: {ops:?}");
    assert!(
        // The times are the fake's, so allow for a slow thread.
        *upserts.last().unwrap() - upserts[0] <= retry.retry_for + Duration::from_millis(200),
        "{ops:?}"
    );
    assert!(
        took < retry.retry_for + retry.reply_timeout * 2 + Duration::from_millis(700),
        "took {took:?}"
    );
    assert_eq!(fake.count("runs.finish"), 1, "{ops:?}");
    assert_eq!(fake.count("judgements.upsert"), upserts.len());
    // Nothing written directly.
    assert_eq!(verdicts(&db), 0);
    assert!(runs(&db).is_empty());
}

#[test]
fn a_serve_that_cannot_take_a_write_gets_it_written_directly_with_one_warning() {
    let refusals = [
        r#"{"ok":false,"kind":"schema","error":"the writer has schema version 99"}"#,
        r#"{"ok":false,"kind":"protocol","error":"protocol version 2; serve speaks 3"}"#,
        // A version 1 serve, in its own reply shape.
        r#"{"ok":false,"written":0,"kind":"invalid","error":"protocol version 2, not 1"}"#,
    ];
    for refusal in refusals {
        let dir = short_dir();
        let db = judge_db(dir.path(), 150);
        let fake = fake_serve(&socket_of(&db), move |_| Some(refusal.to_string()));
        let base = fake_model(Duration::ZERO, 0);
        let (r, text) = logged(|| judge(&db, &base, &plan(via(socket_of(&db)), 2)));
        assert_eq!((r.via_serve, r.direct), (0, 150), "{refusal}: {r:?}");
        assert_eq!(r.retries, 0, "{refusal}: {r:?}");
        assert_eq!(verdicts(&db), 150);
        // The start probe got the same refusal, so the run took no claims.
        assert_eq!(fake.count("claims.take"), 1, "{refusal}");
        assert!(!r.claims, "{refusal}: {r:?}");
        // Every write asked serve: runs.start, three batches, one progress
        // update and runs.finish.
        assert_eq!(fake.ops.lock().unwrap().len(), 1 + 6, "{refusal}");
        let warnings: Vec<_> = text.lines().filter(|l| l.contains("WARN")).collect();
        assert_eq!(warnings.len(), 1, "{refusal}: {text}");
        assert!(warnings[0].contains("researcher-serve"), "{text}");
        assert_eq!(runs(&db)[0].3, "ok");
    }
}

#[test]
fn an_invalid_or_storage_refusal_fails_the_write_and_nothing_is_written_directly() {
    for refusal in [
        r#"{"ok":false,"kind":"invalid","error":"unknown verdict"}"#,
        r#"{"ok":false,"kind":"storage","error":"database or disk is full"}"#,
        r#"{"ok":false,"kind":"frobnicated","error":"a kind from a later serve"}"#,
    ] {
        let dir = short_dir();
        let db = judge_db(dir.path(), 20);
        let fake = fake_serve(
            &socket_of(&db),
            start_then(move |_| Some(refusal.to_string())),
        );
        let base = fake_model(Duration::ZERO, 0);
        let r = judge_within(&db, &base, plan(via(socket_of(&db)), 2)).expect("returned");
        let e = format!("{:#}", r.expect_err("the write fails"));
        assert!(e.contains("judgements.upsert through serve"), "{e}");
        assert_eq!(fake.count("judgements.upsert"), 1, "not retried");
        assert_eq!(verdicts(&db), 0);
        assert!(runs(&db).is_empty());
    }
}

#[test]
fn a_socket_path_too_long_for_a_socket_is_written_directly_at_info_level() {
    let dir = short_dir();
    let db = judge_db(dir.path(), 20);
    let socket = dir.path().join(format!("{}.write.sock", "x".repeat(200)));
    let base = fake_model(Duration::ZERO, 0);
    let (r, text) = logged(|| judge(&db, &base, &plan(via(socket), 2)));
    assert_eq!((r.via_serve, r.direct), (0, 20), "{r:?}");
    // runs.start, the batch and runs.finish.
    assert_eq!(r.no_serve, 3, "{r:?}");
    assert_eq!(verdicts(&db), 20);
    assert!(
        text.lines()
            .any(|l| l.contains("INFO") && l.contains("no serve listening")),
        "{text}"
    );
    assert!(!text.contains("WARN"), "{text}");
}

#[test]
fn a_failed_progress_update_is_sent_once_and_the_run_goes_on() {
    use std::sync::atomic::Ordering;
    let dir = short_dir();
    // One progress update, at 100 pairs.
    let db = judge_db(dir.path(), 150);
    let (hook, calls) = failing_hook("runs.progress", rusqlite::ffi::SQLITE_BUSY, |_| true);
    let _listener = listener_with(&db, hook);
    let base = fake_model(Duration::ZERO, 0);
    let (r, text) = logged(|| judge(&db, &base, &plan(via(socket_of(&db)), 2)));
    assert_eq!(calls.load(Ordering::SeqCst), 1, "sent once: {r:?}");
    assert_eq!(r.retries, 0, "{r:?}");
    assert_eq!((r.via_serve, r.direct), (150, 0), "{r:?}");
    assert!(
        text.lines()
            .any(|l| l.contains("WARN") && l.contains("updating the run's progress")),
        "{text}"
    );
    let rows = runs(&db);
    assert_eq!((rows[0].2, rows[0].3.as_str()), (Some(150), "ok"));
}

/// The binary, with none of the environment variables that choose where it
/// writes set.
fn researcher(db: &Path) -> std::process::Command {
    let mut c = std::process::Command::new(env!("CARGO_BIN_EXE_researcher"));
    for v in [
        "RESEARCHER_INSTANCE",
        "RESEARCHER_DB",
        "RESEARCHER_LLM_MODEL",
        "RESEARCHER_LLM_URL",
        "RESEARCHER_LLM_TOKEN",
        "RESEARCHER_WRITES",
        "RESEARCHER_JUDGE_WRITES",
    ] {
        c.env_remove(v);
    }
    c.arg("--db").arg(db);
    c
}

fn succeeded(o: &std::process::Output) -> String {
    assert!(
        o.status.success(),
        "failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8(o.stdout.clone()).unwrap()
}

#[test]
fn researcher_writes_direct_reaches_the_judge_and_writes_serve_wins_over_it() {
    use std::sync::atomic::Ordering;
    let dir = short_dir();
    let db = judge_db(dir.path(), 20);
    let profiles = dir.path().join("profiles");
    std::fs::create_dir(&profiles).unwrap();
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("profiles/examples/valuecache.toml"),
        profiles.join("valuecache.toml"),
    )
    .unwrap();
    let base = fake_model(Duration::ZERO, 0);
    let judge_cmd = |extra: &[&str]| {
        let mut c = researcher(&db);
        c.arg("--profiles").arg(&profiles).args([
            "match",
            "judge",
            "--url",
            &base,
            "--model",
            "judge-model",
            "--since",
            "2026-11-01",
            "--until",
            "2026-12-01",
        ]);
        c.args(extra).env(researcher::write::WRITES_ENV, "direct");
        c
    };

    // RESEARCHER_WRITES=direct: no connect at all. A write sent to this
    // serve would fail the run.
    let fake = fake_serve(&socket_of(&db), |_| {
        Some(r#"{"ok":false,"kind":"storage","error":"not here"}"#.into())
    });
    let out = succeeded(&judge_cmd(&[]).output().unwrap());
    assert!(
        out.contains("verdicts written: 0 through serve, 20 directly"),
        "{out}"
    );
    assert_eq!(fake.connections.load(Ordering::SeqCst), 0);
    assert_eq!(verdicts(&db), 20);

    // --writes serve wins over it.
    Connection::open(&db)
        .unwrap()
        .execute_batch("DELETE FROM judgements")
        .unwrap();
    let listener = Listener::start(&db).unwrap().unwrap();
    let out = succeeded(&judge_cmd(&["--writes", "serve"]).output().unwrap());
    assert!(
        out.contains("verdicts written: 20 through serve, 0 directly"),
        "{out}"
    );
    assert_eq!(listener.written(), 20);
}

#[test]
fn run_start_through_serve_prints_the_id_serve_wrote() {
    use std::sync::atomic::Ordering;
    let dir = short_dir();
    let db = judge_db(dir.path(), 0);
    // Rows before serve's, so its id is not 1.
    let c = Connection::open(&db).unwrap();
    for _ in 0..3 {
        c.execute(
            "INSERT INTO runs (kind, started_at, updated_at, status)
             VALUES ('mirror', 'x', 'x', 'ok')",
            [],
        )
        .unwrap();
    }
    let (hook, starts) = failing_hook("runs.start", rusqlite::ffi::SQLITE_BUSY, |_| false);
    let (finish_hook, finishes) =
        failing_hook("runs.finish", rusqlite::ffi::SQLITE_BUSY, |_| false);
    let listener = listener_with(
        &db,
        std::sync::Arc::new(move |op| {
            hook(op)?;
            finish_hook(op)
        }),
    );
    let out = succeeded(
        &researcher(&db)
            .args(["run", "start", "daily"])
            .output()
            .unwrap(),
    );
    assert_eq!(starts.load(Ordering::SeqCst), 1, "serve wrote it");
    let id: i64 = out
        .trim()
        .parse()
        .unwrap_or_else(|e| panic!("{e}: {out:?}"));
    assert_eq!(id, 4);
    let rows = runs(&db);
    assert_eq!(
        rows.last().unwrap(),
        &(id, "daily".into(), None, "running".into(), None)
    );

    let o = researcher(&db)
        .args(["run", "finish", &id.to_string(), "--status", "ok"])
        .output()
        .unwrap();
    succeeded(&o);
    assert_eq!(finishes.load(Ordering::SeqCst), 1, "serve wrote it");
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert!(
        stderr.contains("writes: 1 through serve, 0 directly, 0 retries"),
        "{stderr}"
    );
    assert_eq!(runs(&db).last().unwrap().3, "ok");
    drop(listener);
}

/// `write::send` of a `runs.start` padded to over `pad` bytes, to a peer
/// that runs `peer` on each connection; the result, the retries and the time
/// it took.
fn send_to(
    pad: usize,
    retry: Retry,
    mut peer: impl FnMut(UnixStream) + Send + 'static,
) -> (
    std::result::Result<researcher::write::Sent, researcher::write::Failed>,
    usize,
    Duration,
) {
    let dir = short_dir();
    let socket = dir.path().join("s");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            peer(stream.unwrap());
        }
    });
    let mut args = start_args("judge");
    args["url"] = json!("x".repeat(pad));
    let mut retries = 0;
    let t = std::time::Instant::now();
    let r = researcher::write::send(&socket, "runs.start", &args, &retry, &mut retries);
    (r, retries, t.elapsed())
}

#[test]
fn a_connection_closed_without_a_reply_is_retried_with_the_same_request() {
    use std::sync::{Arc, Mutex};
    let lines: Arc<Mutex<Vec<String>>> = Arc::default();
    let (r, retries, _) = send_to(0, short_retry(), {
        let lines = lines.clone();
        move |mut s| {
            let mut line = String::new();
            BufReader::new(s.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            let mut lines = lines.lock().unwrap();
            lines.push(line);
            if lines.len() == 3 {
                s.write_all(b"{\"ok\":true,\"result\":{\"id\":1}}\n")
                    .unwrap();
            }
        }
    });
    assert!(
        matches!(r, Ok(researcher::write::Sent::Written(_))),
        "{:?}",
        r.err().map(|e| e.error)
    );
    assert_eq!(retries, 2);
    let lines = lines.lock().unwrap();
    assert!(lines.iter().all(|l| *l == lines[0]), "{lines:?}");
}

/// The peer replies and closes at once, which macOS reports as an error
/// when the client sets its read timeout. The client has to lose a short
/// race for that, so on macOS it sends many times: with the fault, 19 runs
/// of this test alone in 20 failed there. Other systems do not have the
/// race, and 100 sends keep the test quick in CI.
#[test]
fn a_reply_is_read_when_the_peer_has_already_closed() {
    let dir = short_dir();
    let socket = dir.path().join("s");
    // One listener for every send, each connection closed before the next:
    // the test process has a limited number of open files, shared by every
    // test in it, and CI has run out.
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut s = stream.unwrap();
            let mut line = String::new();
            BufReader::new(s.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            let _ = s.write_all(b"{\"ok\":true,\"result\":{\"id\":1}}\n");
        }
    });
    let sends = if cfg!(target_os = "macos") {
        10_000
    } else {
        100
    };
    for _ in 0..sends {
        let r = researcher::write::send(
            &socket,
            "runs.start",
            &start_args("judge"),
            &short_retry().once(),
            &mut 0,
        );
        assert!(r.is_ok(), "{:?}", r.err().map(|e| e.error));
    }
}

#[test]
fn the_reply_timeout_bounds_a_slow_send_and_a_slow_reply() {
    let once = Retry {
        reply_timeout: Duration::from_millis(300),
        ..short_retry().once()
    };
    // Reads 4 KiB of a 1 MB request every 20 ms.
    let (r, _, took) = send_to(1 << 20, once, |mut s| {
        let mut buf = [0u8; 4096];
        while s.read(&mut buf).unwrap_or(0) > 0 {
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    let e = r.expect_err("the send runs out of time").error;
    assert!(e.contains("sending the request"), "{e}");
    assert!(took < Duration::from_millis(1500), "took {took:?}");
    // Sends a byte of a reply that never ends every 20 ms.
    let (r, _, took) = send_to(0, once, |mut s| {
        while s.write_all(b" ").is_ok() {
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    let e = r.expect_err("the reply runs out of time").error;
    assert!(e.contains("no reply within 300 ms"), "{e}");
    assert!(took < Duration::from_millis(1500), "took {took:?}");
}

#[test]
fn a_connect_error_other_than_no_serve_fails_the_write() {
    let dir = short_dir();
    let file = dir.path().join("file");
    std::fs::write(&file, "").unwrap();
    // ENOTDIR. EACCES takes the same path, but a test run as root does not
    // get it.
    let r = researcher::write::send(
        &file.join("s"),
        "runs.start",
        &start_args("judge"),
        &short_retry(),
        &mut 0,
    );
    let e = r.expect_err("not a direct write");
    assert!(e.error.contains("connecting to"), "{}", e.error);
}

#[test]
fn a_busy_runs_finish_is_retried_and_the_log_names_only_the_kind() {
    use std::sync::atomic::Ordering;
    let dir = short_dir();
    let db = judge_db(dir.path(), 10);
    let (hook, calls) = failing_hook("runs.finish", rusqlite::ffi::SQLITE_BUSY, |n| n < 1);
    let _listener = listener_with(&db, hook);
    let base = fake_model(Duration::ZERO, 0);
    let (r, text) = logged(|| judge(&db, &base, &plan(via(socket_of(&db)), 2)));
    assert_eq!(r.retries, 1, "{r:?}");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(runs(&db)[0].3, "ok");
    assert!(text.contains("database"), "the retry is logged: {text}");
    assert!(!text.contains("refused by the test"), "{text}");
}

// Judge claims (docs/design-serve-writes.md, "Judge claims").

/// Requests a fake model received, by model name and paper number.
type Asked = std::sync::Arc<std::sync::Mutex<std::collections::HashMap<(String, usize), usize>>>;

/// A fake chat-completions server that counts its requests by model and
/// paper (`Paper <i>`) and answers each with `verdict(i)`, which may block.
fn counting_model(
    verdict: impl Fn(usize) -> &'static str + Send + Sync + 'static,
) -> (String, Asked) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let asked = Asked::default();
    let verdict = std::sync::Arc::new(verdict);
    let counts = asked.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let (counts, verdict) = (counts.clone(), verdict.clone());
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
                let model = req["model"].as_str().unwrap().to_string();
                *counts.lock().unwrap().entry((model, i)).or_default() += 1;
                let content = format!(
                    r#"{{"mechanism":"m","verdict":"{}","matches":[],"reason":"r"}}"#,
                    verdict(i)
                );
                let reply = json!({"choices": [{"message": {"role": "assistant",
                    "content": content}, "finish_reason": "stop"}]})
                .to_string();
                let head = format!(
                    "HTTP/1.1 200 X\r\ncontent-length: {}\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n",
                    reply.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(reply.as_bytes());
            });
        }
    });
    (base, asked)
}

/// Requests `asked` counted for `model`.
fn asked_of(asked: &Asked, model: &str) -> usize {
    asked
        .lock()
        .unwrap()
        .iter()
        .filter(|((m, _), _)| m == model)
        .map(|(_, n)| n)
        .sum()
}

/// Papers `asked` counted more than once for `model`.
fn asked_twice(asked: &Asked, model: &str) -> Vec<usize> {
    let mut twice: Vec<usize> = asked
        .lock()
        .unwrap()
        .iter()
        .filter(|((m, _), n)| m == model && **n > 1)
        .map(|((_, i), _)| *i)
        .collect();
    twice.sort();
    twice
}

/// A plan over the window of [`judge_db`] that holds the database's judge
/// lock, with [`short_waits`].
fn locked(db: &Path, writes: Target, jobs: usize) -> JudgePlan {
    JudgePlan {
        lock: Some(db.to_path_buf()),
        ..plan(writes, jobs)
    }
}

/// `run_judge` with model `model` on another thread.
fn judge_thread(
    db: &Path,
    base: &str,
    model: &str,
    plan: JudgePlan,
) -> std::thread::JoinHandle<anyhow::Result<JudgeReport>> {
    let (db, base, model) = (db.to_path_buf(), base.to_string(), model.to_string());
    std::thread::spawn(move || {
        let server = Server::new(&base, &model)
            .unwrap()
            .with_retry_base(Duration::from_millis(1));
        let mut db = Db::open(&db).unwrap();
        judge::run_judge(&mut db, &server, &prompts(), &plan)
    })
}

/// A judge run that ended with no error, nothing held and nothing failed.
fn ok(r: anyhow::Result<JudgeReport>) -> JudgeReport {
    let r = r.expect("run_judge");
    assert_eq!(r.error("model"), None, "{r:?}");
    r
}

/// Wait up to 20 s for `cond`.
fn wait_for(what: &str, cond: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !cond() {
        assert!(
            std::time::Instant::now() < deadline,
            "waited 20 s for {what}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The verdict stored for paper `i`.
fn verdict_of(db: &Path, i: usize) -> String {
    Connection::open(db)
        .unwrap()
        .query_row(
            "SELECT verdict FROM judgements WHERE paper_id = ?1",
            params![format!("2611.{i:05}")],
            |r| r.get(0),
        )
        .unwrap()
}

/// A claims connection the test holds itself, as another judge would.
struct Holder {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
}

impl Holder {
    fn open(socket: &Path) -> Self {
        let stream = UnixStream::connect(socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let reader = BufReader::new(stream.try_clone().unwrap());
        Holder { stream, reader }
    }

    /// Send `op` for the pairs of papers `papers` with [`prompts`] and
    /// model `judge-model`; the reply.
    fn send(&mut self, op: &str, papers: &[usize]) -> Reply {
        let p = &prompts()[0];
        let args = json!({
            "model": "judge-model",
            "prompts": [{"profile": p.profile, "prompt": p.hash}],
            "papers": papers.iter().map(|i| format!("2611.{i:05}")).collect::<Vec<_>>(),
            "pairs": (0..papers.len()).map(|k| [k, 0]).collect::<Vec<_>>(),
        });
        let line = json!({"v": PROTOCOL, "schema": SCHEMA_VERSION, "op": op,
                          "args": args, "judgements": []});
        self.stream
            .write_all(format!("{line}\n").as_bytes())
            .unwrap();
        let mut reply = String::new();
        self.reader.read_line(&mut reply).unwrap();
        serde_json::from_str(&reply).unwrap_or_else(|e| panic!("{e}: {reply:?}"))
    }

    /// `claims.take`; the granted indexes.
    fn take(&mut self, papers: &[usize]) -> Vec<usize> {
        let r = self.send("claims.take", papers);
        assert!(r.ok, "{r:?}");
        serde_json::from_value(r.result.unwrap()["granted"].clone()).unwrap()
    }
}

#[test]
fn two_judges_on_one_window_and_model_request_each_pair_once() {
    let dir = short_dir();
    // Three chunks of a window: 500, 500 and 100 pairs.
    let n = 1100;
    let db = judge_db(dir.path(), n);
    let _listener = Listener::start(&db).unwrap().unwrap();
    let (base, asked) = counting_model(|_| {
        std::thread::sleep(Duration::from_millis(1));
        "none"
    });
    let a = judge_thread(
        &db,
        &base,
        "judge-model",
        locked(&db, via(socket_of(&db)), 4),
    );
    let b = judge_thread(
        &db,
        &base,
        "judge-model",
        locked(&db, via(socket_of(&db)), 4),
    );
    let (a, b) = (ok(a.join().unwrap()), ok(b.join().unwrap()));
    assert!(a.claims && b.claims, "{a:?} {b:?}");
    assert_eq!(verdicts(&db), n);
    assert_eq!(asked_twice(&asked, "judge-model"), Vec::<usize>::new());
    assert_eq!(asked_of(&asked, "judge-model"), n);
    assert_eq!(a.strong + a.weak + a.none + b.strong + b.weak + b.none, n);
    // Each run's row counts the pairs it judged.
    let rows = runs(&db);
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|r| r.3 == "ok"), "{rows:?}");
    let uneven: i64 = Connection::open(&db)
        .unwrap()
        .query_row("SELECT count(*) FROM runs WHERE done != total", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(uneven, 0, "done is total on both rows");
}

#[test]
fn two_judges_with_different_models_both_judge_every_pair_without_waiting() {
    let dir = short_dir();
    let n = 600;
    let db = judge_db(dir.path(), n);
    let _listener = Listener::start(&db).unwrap().unwrap();
    let (base, asked) = counting_model(|_| "none");
    let a = judge_thread(&db, &base, "model-a", locked(&db, via(socket_of(&db)), 4));
    let b = judge_thread(&db, &base, "model-b", locked(&db, via(socket_of(&db)), 4));
    let (a, b) = (ok(a.join().unwrap()), ok(b.join().unwrap()));
    assert_eq!((a.deferred, b.deferred), (0, 0), "{a:?} {b:?}");
    assert_eq!(
        (asked_of(&asked, "model-a"), asked_of(&asked, "model-b")),
        (n, n)
    );
    assert_eq!(verdicts(&db), 2 * n);
}

#[test]
fn pairs_whose_holder_dies_are_judged_at_the_next_pass() {
    let dir = short_dir();
    let n = 50;
    let db = judge_db(dir.path(), n);
    let listener = Listener::start(&db).unwrap().unwrap();
    let mut holder = Holder::open(listener.socket());
    let held: Vec<usize> = (0..10).collect();
    assert_eq!(holder.take(&held), held);
    let (base, asked) = counting_model(|_| "none");
    let plan = JudgePlan {
        waits: ClaimWaits {
            claim_wait: Duration::from_secs(20),
            ..short_waits()
        },
        ..locked(&db, via(socket_of(&db)), 2)
    };
    let judge = judge_thread(&db, &base, "judge-model", plan);
    wait_for("the unheld pairs", || {
        asked_of(&asked, "judge-model") == n - 10
    });
    std::thread::sleep(Duration::from_millis(200));
    assert!(!judge.is_finished(), "waits for the held pairs");
    drop(holder);
    let r = ok(judge.join().unwrap());
    assert_eq!((r.deferred, r.held), (10, 0), "{r:?}");
    assert_eq!(verdicts(&db), n);
    assert_eq!(asked_of(&asked, "judge-model"), n);
    assert_eq!(runs(&db)[0].3, "ok");
}

#[test]
fn pairs_held_past_claim_wait_fail_the_run_unless_the_holder_moves() {
    let dir = short_dir();
    let n = 50;
    let db = judge_db(dir.path(), n);
    let listener = Listener::start(&db).unwrap().unwrap();
    let (base, asked) = counting_model(|_| "none");
    let waits = ClaimWaits {
        claim_wait: Duration::from_millis(1500),
        ..short_waits()
    };

    // A holder that never judges: the run gives up after claim_wait.
    let mut holder = Holder::open(listener.socket());
    holder.take(&(0..10).collect::<Vec<_>>());
    let plan = JudgePlan {
        waits,
        ..locked(&db, via(socket_of(&db)), 2)
    };
    let r = judge_thread(&db, &base, "judge-model", plan.clone())
        .join()
        .unwrap()
        .expect("the report");
    assert_eq!(r.held, 10, "{r:?}");
    let e = r.error("u").expect("an error");
    assert!(
        e.contains("10 pairs not judged: another judge run holds them"),
        "{e}"
    );
    assert_eq!(verdicts(&db), n - 10);
    let rows = runs(&db);
    assert_eq!((rows[0].2, rows[0].3.as_str()), (Some(40), "failed"));
    drop(holder);

    // A holder that releases a slice within each claim_wait: the run waits
    // longer than claim_wait in all, and succeeds.
    Connection::open(&db)
        .unwrap()
        .execute_batch("DELETE FROM judgements")
        .unwrap();
    let mut holder = Holder::open(listener.socket());
    let slices: Vec<Vec<usize>> = (0..3).map(|s| (s * 10..s * 10 + 10).collect()).collect();
    for slice in &slices {
        assert_eq!(holder.take(slice).len(), 10);
    }
    let t = std::time::Instant::now();
    let judge = judge_thread(&db, &base, "judge-model", plan);
    // Its claims request comes before its first model request, so every held
    // pair is deferred before the first release. The first run asked for 40.
    wait_for("the unheld pairs", || {
        asked_of(&asked, "judge-model") == 40 + 20
    });
    for slice in &slices {
        std::thread::sleep(Duration::from_millis(1000));
        let r = holder.send("claims.release", slice);
        assert_eq!(r.result.unwrap()["released"], 10);
    }
    let r = ok(judge.join().unwrap());
    assert!(
        t.elapsed() > Duration::from_millis(3000),
        "{:?}",
        t.elapsed()
    );
    assert_eq!((r.deferred, r.held), (30, 0), "{r:?}");
    assert_eq!(verdicts(&db), n);
}

#[test]
fn a_claims_connection_idle_past_the_idle_timeout_keeps_its_claims() {
    let dir = short_dir();
    let db = judge_db(dir.path(), 1);
    let listener = Listener::start_with(
        &db,
        Settings {
            idle_timeout: Duration::from_millis(200),
            ..Settings::default()
        },
    )
    .unwrap()
    .unwrap();
    let mut first = Holder::open(listener.socket());
    assert_eq!(first.take(&[0]), vec![0]);
    // A write connection idle as long is closed: the control.
    let mut idle = UnixStream::connect(listener.socket()).unwrap();
    idle.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(idle.read(&mut [0u8; 1]).unwrap(), 0, "closed when idle");
    let mut second = Holder::open(listener.socket());
    assert_eq!(second.take(&[0]), Vec::<usize>::new(), "still held");
    assert_eq!(first.take(&[0]), vec![0], "the holder's connection is open");
    // A claims connection takes no writes.
    let r = first.send("runs.start", &[]);
    assert_eq!(r.kind.as_deref(), Some("invalid"), "{r:?}");
}

#[test]
fn serve_restarted_while_two_judges_run_keeps_the_first_verdict() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = short_dir();
    // Two chunks: 500 pairs and 100.
    let n = 600;
    let db = judge_db(dir.path(), n);
    let listener = Listener::start(&db).unwrap().unwrap();
    // Judge A's model answers strong, once the gate opens; judge B's
    // answers none at once.
    let gate = Arc::new(AtomicBool::new(false));
    let (slow, slow_asked) = counting_model({
        let gate = gate.clone();
        move |_| {
            while !gate.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
            "strong"
        }
    });
    let (fast, fast_asked) = counting_model(|_| "none");
    let plan = JudgePlan {
        waits: ClaimWaits {
            claim_wait: Duration::from_secs(20),
            ..short_waits()
        },
        ..locked(&db, via(socket_of(&db)), 4)
    };
    // A takes the first chunk's claims and waits on its model.
    let a = judge_thread(&db, &slow, "judge-model", plan.clone());
    wait_for("A's first request", || {
        asked_of(&slow_asked, "judge-model") > 0
    });
    // B finds the first chunk held, judges the second and waits.
    let b = judge_thread(&db, &fast, "judge-model", plan);
    wait_for("B's second chunk", || {
        asked_of(&fast_asked, "judge-model") == 100
    });
    std::thread::sleep(Duration::from_millis(200));
    assert!(!b.is_finished());
    // The restart drops A's claims; B takes the first chunk from the new
    // serve and judges it while A still is.
    listener.stop();
    let _listener = Listener::start(&db).unwrap().unwrap();
    let b = ok(b.join().unwrap());
    assert_eq!(b.held, 0, "{b:?}");
    assert_eq!(asked_of(&fast_asked, "judge-model"), n);
    gate.store(true, Ordering::SeqCst);
    let a = ok(a.join().unwrap());
    assert_eq!(a.held, 0, "{a:?}");
    // A judged the first chunk too, and B's verdicts, written first, are
    // kept.
    assert_eq!(asked_of(&slow_asked, "judge-model"), 500);
    assert_eq!(verdicts(&db), n);
    let strong: usize = (0..n).filter(|&i| verdict_of(&db, i) == "strong").count();
    assert_eq!(strong, 0, "the first verdict for each pair is kept");
}

#[test]
fn a_claims_run_whose_serve_stops_judges_every_pair_with_one_warning() {
    let dir = short_dir();
    // Three chunks: after the first, the takes of two find no serve.
    let n = 1100;
    let db = judge_db(dir.path(), n);
    let listener = Listener::start(&db).unwrap().unwrap();
    let (base, asked) = counting_model(|_| "none");
    // Bounded, so a serve that never writes fails the test rather than
    // hanging it.
    let stopper = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while listener.written() == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        listener.stop();
    });
    let plan = locked(&db, via(socket_of(&db)), 4);
    let (r, text) = logged(|| {
        let server = Server::new(&base, "judge-model").unwrap();
        judge::run_judge(&mut Db::open(&db).unwrap(), &server, &prompts(), &plan)
    });
    stopper.join().unwrap();
    let r = ok(r);
    assert!(r.claims, "{r:?}");
    assert_eq!(r.without_claims, 2, "{r:?}");
    assert_eq!(verdicts(&db), n);
    assert_eq!(asked_of(&asked, "judge-model"), n);
    assert_eq!(
        text.matches("serve took no claims; judging without them")
            .count(),
        1,
        "{text}"
    );
}

#[test]
fn a_take_with_no_reply_is_sent_again_on_a_new_connection() {
    use std::sync::{Arc, Mutex};
    let dir = short_dir();
    let db = judge_db(dir.path(), 20);
    let socket = socket_of(&db);
    // A fake serve that reads every request of a connection. It grants the
    // probe and every take but the first with pairs, which it never
    // answers; it refuses writes with `protocol`, so they go directly.
    // Each event: (connection, what).
    let events: Arc<Mutex<Vec<(usize, String)>>> = Arc::default();
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    {
        let events = events.clone();
        std::thread::spawn(move || {
            for (conn, stream) in listener.incoming().enumerate() {
                let Ok(mut stream) = stream else { return };
                let events = events.clone();
                std::thread::spawn(move || {
                    let reader = BufReader::new(stream.try_clone().unwrap());
                    let mut silent = false;
                    for line in reader.lines() {
                        let Ok(line) = line else { break };
                        if silent {
                            continue;
                        }
                        let req: Value = serde_json::from_str(&line).unwrap();
                        let pairs = req["args"]["pairs"].as_array().map_or(0, Vec::len);
                        let op = req["op"].as_str().unwrap_or("").to_string();
                        let reply = {
                            let mut events = events.lock().unwrap();
                            let first_take = op == "claims.take"
                                && pairs > 0
                                && !events
                                    .iter()
                                    .any(|(_, e)| e.starts_with("take ") && e != "take 0");
                            events.push((
                                conn,
                                format!("{} {pairs}", op.trim_start_matches("claims.")),
                            ));
                            if first_take {
                                None
                            } else if op == "claims.take" {
                                Some(json!({"ok": true, "result":
                                    {"granted": (0..pairs).collect::<Vec<_>>(), "held": []}}))
                            } else if op == "claims.release" {
                                Some(json!({"ok": true, "result": {"released": pairs}}))
                            } else {
                                Some(json!({"ok": false, "kind": "protocol", "error": "no"}))
                            }
                        };
                        match reply {
                            Some(r) => {
                                let _ = stream.write_all(format!("{r}\n").as_bytes());
                            }
                            None => silent = true,
                        }
                    }
                    events.lock().unwrap().push((conn, "eof".into()));
                });
            }
        });
    }
    let retry = Retry {
        reply_timeout: Duration::from_millis(300),
        ..short_retry()
    };
    let base = fake_model(Duration::ZERO, 0);
    let r = ok(
        judge_within(&db, &base, locked(&db, via_with(socket.clone(), retry), 2))
            .expect("run_judge returned"),
    );
    assert!(r.claims, "{r:?}");
    assert_eq!(r.without_claims, 0, "{r:?}");
    assert_eq!(verdicts(&db), 20);
    let events = events.lock().unwrap().clone();
    // The probe and the unanswered take on the first connection, which the
    // judge closed; then the take again on another.
    let first = events
        .iter()
        .find(|(_, e)| e == "take 20")
        .expect("a take")
        .0;
    assert_eq!(
        events.iter().find(|(_, e)| e == "take 0").map(|e| e.0),
        Some(first),
        "{events:?}"
    );
    assert!(events.contains(&(first, "eof".into())), "{events:?}");
    let again = events
        .iter()
        .filter(|(c, e)| *c != first && e == "take 20")
        .count();
    assert_eq!(again, 1, "{events:?}");
}

#[test]
fn a_version_1_serve_gives_the_judge_the_exclusive_lock() {
    let dir = short_dir();
    let db = judge_db(dir.path(), 20);
    let fake = fake_serve(&socket_of(&db), |_| {
        Some(
            r#"{"ok":false,"written":0,"kind":"invalid","error":"protocol version 2, not 1"}"#
                .into(),
        )
    });
    let (base, asked) = counting_model(|_| {
        std::thread::sleep(Duration::from_millis(20));
        "none"
    });
    let judge = judge_thread(
        &db,
        &base,
        "judge-model",
        locked(&db, via(socket_of(&db)), 1),
    );
    // The lock is taken before the first request.
    wait_for("the first request", || asked_of(&asked, "judge-model") > 0);
    let e = researcher::mirror::lock_runs_shared(&db, "judge").unwrap_err();
    assert!(
        e.to_string()
            .starts_with("another judge run is using this database"),
        "{e}"
    );
    let r = ok(judge.join().unwrap());
    assert!(!r.claims, "{r:?}");
    assert_eq!(fake.count("claims.take"), 1, "the probe");
    assert_eq!(verdicts(&db), 20);
}

#[test]
fn with_no_serve_a_judge_excludes_every_other_judge() {
    let dir = short_dir();
    let db = judge_db(dir.path(), 20);
    let (slow, slow_asked) = counting_model(|_| {
        std::thread::sleep(Duration::from_millis(20));
        "none"
    });
    let (fast, _) = counting_model(|_| "none");
    let second = |writes: Target| {
        let server = Server::new(&fast, "judge-model").unwrap();
        let mut db_ = Db::open(&db).unwrap();
        let e = judge::run_judge(&mut db_, &server, &prompts(), &locked(&db, writes, 1))
            .expect_err("the lock is held");
        let e = format!("{e:#}");
        assert!(
            e.starts_with("another judge run is using this database"),
            "{e}"
        );
    };

    // No serve: the first judge holds the lock exclusive, and a second one,
    // which would take it exclusive too, fails.
    assert!(!socket_of(&db).exists());
    let first = judge_thread(
        &db,
        &slow,
        "judge-model",
        locked(&db, via(socket_of(&db)), 1),
    );
    wait_for("the first request", || {
        asked_of(&slow_asked, "judge-model") > 0
    });
    second(via(socket_of(&db)));
    let r = ok(first.join().unwrap());
    assert!(!r.claims, "{r:?}");

    // A claims judge holds the lock shared, which excludes a judge with no
    // serve.
    Connection::open(&db)
        .unwrap()
        .execute_batch("DELETE FROM judgements")
        .unwrap();
    let _listener = Listener::start(&db).unwrap().unwrap();
    let before = asked_of(&slow_asked, "judge-model");
    let first = judge_thread(
        &db,
        &slow,
        "judge-model",
        locked(&db, via(socket_of(&db)), 1),
    );
    wait_for("the first request", || {
        asked_of(&slow_asked, "judge-model") > before
    });
    second(Target::Direct);
    let r = ok(first.join().unwrap());
    assert!(r.claims, "{r:?}");
    assert_eq!(runs(&db).len(), 2, "the judges that failed wrote no row");
}

#[test]
fn a_judge_started_while_the_socket_refuses_takes_claims_once_serve_starts() {
    let dir = short_dir();
    let db = judge_db(dir.path(), 20);
    let socket = socket_of(&db);
    // A socket file left by a killed serve: connects are refused.
    drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
    let (base, _) = counting_model(|_| "none");
    let plan = JudgePlan {
        waits: ClaimWaits {
            probe_for: Duration::from_secs(10),
            ..short_waits()
        },
        ..locked(&db, via(socket.clone()), 2)
    };
    let t = std::time::Instant::now();
    let judge = judge_thread(&db, &base, "judge-model", plan);
    std::thread::sleep(Duration::from_millis(300));
    let listener = Listener::start(&db).unwrap().unwrap();
    let r = ok(judge.join().unwrap());
    assert!(t.elapsed() >= Duration::from_millis(300));
    assert!(r.claims, "took the lock shared: {r:?}");
    assert_eq!((r.via_serve, r.direct), (20, 0), "{r:?}");
    assert_eq!(listener.written(), 20);
}

#[test]
fn a_labels_run_beside_a_window_run_requests_no_pair_twice() {
    let dir = short_dir();
    let n = 600;
    let db = judge_db(dir.path(), n);
    let _listener = Listener::start(&db).unwrap().unwrap();
    let (base, asked) = counting_model(|_| {
        std::thread::sleep(Duration::from_millis(1));
        "none"
    });
    let profile = prompts()[0].profile.clone();
    // The labels file lists the papers oldest first, the window reads them
    // newest first, so the two meet in the middle.
    let labels = JudgePlan {
        scope: Scope::Pairs(
            (0..n)
                .map(|i| (format!("2611.{i:05}"), profile.clone()))
                .collect(),
        ),
        ..locked(&db, via(socket_of(&db)), 4)
    };
    let a = judge_thread(&db, &base, "judge-model", labels);
    let b = judge_thread(
        &db,
        &base,
        "judge-model",
        locked(&db, via(socket_of(&db)), 4),
    );
    let (a, b) = (ok(a.join().unwrap()), ok(b.join().unwrap()));
    assert!(a.claims && b.claims);
    assert_eq!(asked_twice(&asked, "judge-model"), Vec::<usize>::new());
    assert_eq!(asked_of(&asked, "judge-model"), n);
    assert_eq!(verdicts(&db), n);
}

/// `id` must be in a `claims.*` request: 0.9.7's `serve` requires it to
/// parse one, and only then says it does not know the operation.
#[test]
fn a_serve_with_protocol_2_and_no_claims_gives_the_judge_the_exclusive_lock() {
    let dir = short_dir();
    let db = judge_db(dir.path(), 20);
    let fake = fake_serve(&socket_of(&db), |req| {
        Some(if req.get("id").is_none() {
            r#"{"ok":false,"kind":"invalid","error":"not a request: missing field `id`"}"#.into()
        } else {
            r#"{"ok":false,"kind":"protocol","error":"unknown operation"}"#.into()
        })
    });
    let (base, _) = counting_model(|_| "none");
    let r = ok(judge_thread(
        &db,
        &base,
        "judge-model",
        locked(&db, via(socket_of(&db)), 2),
    )
    .join()
    .unwrap());
    assert!(!r.claims, "{r:?}");
    assert_eq!(fake.count("claims.take"), 1, "the probe");
    assert_eq!(verdicts(&db), 20);
}

#[test]
fn a_probe_refused_for_another_reason_fails_the_run() {
    let dir = short_dir();
    let db = judge_db(dir.path(), 1);
    let _fake = fake_serve(&socket_of(&db), |_| {
        Some(r#"{"ok":false,"kind":"invalid","error":"too many pairs"}"#.into())
    });
    let (base, _) = counting_model(|_| "none");
    let plan = locked(&db, via(socket_of(&db)), 1);
    let e = judge_thread(&db, &base, "judge-model", plan)
        .join()
        .unwrap()
        .unwrap_err();
    assert!(
        format!("{e:#}").contains("the start probe (invalid)"),
        "{e:#}"
    );
    assert_eq!(verdicts(&db), 0);
}

#[test]
fn a_slice_is_released_when_its_verdicts_are_written() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = short_dir();
    // Two chunks, newest paper first: 599 to 100, then 99 to 0.
    let db = judge_db(dir.path(), 600);
    let _listener = Listener::start(&db).unwrap().unwrap();
    let open = Arc::new(AtomicBool::new(false));
    let (base, asked) = counting_model({
        let open = open.clone();
        move |i| {
            while i < 100 && !open.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
            "none"
        }
    });
    let judge = judge_thread(
        &db,
        &base,
        "judge-model",
        locked(&db, via(socket_of(&db)), 4),
    );
    wait_for("the second chunk", || asked_of(&asked, "judge-model") > 500);
    let mut other = Holder::open(&socket_of(&db));
    assert_eq!(other.take(&[599, 50]), [0], "599 is free, 50 is held");
    drop(other);
    open.store(true, Ordering::SeqCst);
    ok(judge.join().unwrap());
}

#[test]
fn claims_on_a_connection_that_carried_a_write_are_invalid() {
    let dir = short_dir();
    let db = judge_db(dir.path(), 1);
    let listener = Listener::start(&db).unwrap().unwrap();
    let mut c = Holder::open(listener.socket());
    let line = request(&id(1), "runs.start", start_args("judge"));
    c.stream.write_all(format!("{line}\n").as_bytes()).unwrap();
    let mut reply = String::new();
    c.reader.read_line(&mut reply).unwrap();
    assert!(reply.contains(r#""ok":true"#), "{reply}");
    let r = c.send("claims.take", &[0]);
    assert_eq!(kind_of(&r), Some("invalid"), "{r:?}");
}

#[test]
fn a_stop_in_a_pass_over_held_pairs_reports_those_left() {
    let dir = short_dir();
    // More held pairs than one slice of 512.
    let n = 1100;
    let db = judge_db(dir.path(), n);
    let _listener = Listener::start(&db).unwrap().unwrap();
    let mut holder = Holder::open(&socket_of(&db));
    let all: Vec<usize> = (0..n).collect();
    for part in all.chunks(500) {
        assert_eq!(holder.take(part).len(), part.len());
    }
    // A model server that is gone: every request is refused.
    let dead = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}/v1", l.local_addr().unwrap())
    };
    let judge = judge_thread(
        &db,
        &dead,
        "judge-model",
        locked(&db, via(socket_of(&db)), 2),
    );
    wait_for("the run to defer every pair", || !runs(&db).is_empty());
    std::thread::sleep(Duration::from_secs(1));
    drop(holder);
    let r = judge.join().unwrap().expect("run_judge");
    assert!(r.stopped, "{r:?}");
    assert!(r.held >= n - 512, "the slices not tried are held: {r:?}");
}

/// The refused window starts at the first refused connect, so a `serve`
/// that hung before it was restarted does not use it up.
#[test]
fn a_probe_that_got_no_reply_still_waits_out_a_restart() {
    let dir = short_dir();
    let db = judge_db(dir.path(), 5);
    let socket = socket_of(&db);
    let hung = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let (base, _) = counting_model(|_| "none");
    let retry = Retry {
        reply_timeout: Duration::from_secs(4),
        retry_for: Duration::from_secs(20),
        ..short_retry()
    };
    let plan = JudgePlan {
        waits: ClaimWaits {
            probe_for: Duration::from_secs(3),
            ..short_waits()
        },
        ..locked(&db, via_with(socket.clone(), retry), 1)
    };
    let judge = judge_thread(&db, &base, "judge-model", plan);
    // Takes the probe and never answers it; later connects are refused.
    let (mut held, _) = hung.accept().unwrap();
    drop(hung);
    // Until the judge gives up on the reply and closes.
    let _ = std::io::copy(&mut held, &mut std::io::sink());
    std::thread::sleep(Duration::from_millis(300));
    let _listener = Listener::start(&db).unwrap().unwrap();
    assert!(ok(judge.join().unwrap()).claims);
}

fn count(db_path: &Path, table: &str) -> i64 {
    Connection::open(db_path)
        .unwrap()
        .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
        .unwrap()
}

fn posted_row(paper: &str, posted_at: &str) -> Value {
    json!({"paper_id": paper, "profile": "valuecache", "verdict": "weak",
           "prompt": "h", "posted_at": posted_at})
}

/// `posted.link` through serve: a pair's row with no task becomes a link to
/// another profile's task; a row that has a task is not changed, and a link
/// to a profile name that is not one is refused.
#[test]
fn posted_link_is_written_through_serve() {
    let dir = short_dir();
    let db = judge_db(dir.path(), 2);
    let listener = Listener::start(&db).unwrap().unwrap();
    let socket = listener.socket().to_path_buf();
    let c = || Connection::open(&db).unwrap();
    c().execute(
        "INSERT INTO posted VALUES ('2611.00000', 'holder', 'NET-1', 'flag', 'weak', 'h',
                                    '2026-12-18T11:00:00Z')",
        [],
    )
    .unwrap();
    let r = send_op(
        &socket,
        &id(1),
        "posted.insert",
        posted_row("2611.00000", "2026-12-18T12:00:00Z"),
    );
    assert_eq!(
        r.result,
        Some(json!({"inserted": true, "same": false})),
        "{r:?}"
    );
    let link = json!({"paper_id": "2611.00000", "profile": "valuecache",
                      "link_of": "holder", "verdict": "strong", "prompt": "h2",
                      "posted_at": "2026-12-18T12:01:00Z"});
    let r = send_op(&socket, &id(2), "posted.link", link.clone());
    assert_eq!(r.result, Some(json!({"changed": 1})), "{r:?}");
    let row: (Option<String>, String, String, String, String) = c()
        .query_row(
            "SELECT task_ref, kind, verdict, prompt, posted_at FROM posted
             WHERE paper_id = '2611.00000' AND profile = 'valuecache'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .unwrap();
    assert_eq!(
        row,
        (
            None,
            "link:holder".into(),
            "strong".into(),
            "h2".into(),
            "2026-12-18T12:01:00Z".into()
        )
    );
    // The holder's row has a task: a link never overwrites it.
    let mut onto_task = link.clone();
    onto_task["profile"] = json!("holder");
    onto_task["link_of"] = json!("valuecache");
    let r = send_op(&socket, &id(3), "posted.link", onto_task);
    assert_eq!(r.result, Some(json!({"changed": 0})), "{r:?}");
    let mut bad = link;
    bad["link_of"] = json!("");
    assert_eq!(
        kind_of(&send_op(&socket, &id(4), "posted.link", bad)),
        Some("invalid")
    );
}

/// `feedback.revise` through `serve` replaces the answer read from a task,
/// and leaves a web answer and a `missing` row alone; an answer that is not
/// a verdict is refused.
#[test]
fn feedback_revise_is_written_through_serve() {
    let dir = short_dir();
    let db = judge_db(dir.path(), 2);
    let listener = Listener::start(&db).unwrap().unwrap();
    let socket = listener.socket().to_path_buf();
    let c = || Connection::open(&db).unwrap();
    c().execute_batch(
        "INSERT INTO feedback VALUES ('2611.00000', 'p', 'lead', 'not-relevant', 'no', 'WEB-12',
                                      NULL, '2026-12-18T11:00:00Z');
         INSERT INTO feedback VALUES ('2611.00001', 'p', 'missing', 'none', NULL, 'WEB-13',
                                      NULL, '2026-12-18T11:00:00Z');
         INSERT INTO feedback VALUES ('2611.00000', 'p', 'web', 'not-relevant', NULL, NULL,
                                      '192.0.2.5', '2026-12-18T11:00:00Z');",
    )
    .unwrap();
    let revise = |task_ref: &str| {
        json!({"task_ref": task_ref, "source": "owner", "answer": "relevant",
               "reason": "yes", "answered_at": "2026-12-19T00:00:00Z"})
    };
    let r = send_op(&socket, &id(1), "feedback.revise", revise("WEB-12"));
    assert_eq!(r.result, Some(json!({"changed": 1})), "{r:?}");
    let r = send_op(&socket, &id(2), "feedback.revise", revise("WEB-13"));
    assert_eq!(r.result, Some(json!({"changed": 0})), "{r:?}");
    let rows: Vec<(String, String, Option<String>, String)> = c()
        .prepare("SELECT source, answer, reason, answered_at FROM feedback ORDER BY rowid")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        rows,
        vec![
            (
                "owner".into(),
                "relevant".into(),
                Some("yes".into()),
                "2026-12-19T00:00:00Z".into()
            ),
            (
                "missing".into(),
                "none".into(),
                None,
                "2026-12-18T11:00:00Z".into()
            ),
            (
                "web".into(),
                "not-relevant".into(),
                None,
                "2026-12-18T11:00:00Z".into()
            ),
        ]
    );
    let mut none = revise("WEB-12");
    none["answer"] = json!("none");
    assert_eq!(
        kind_of(&send_op(&socket, &id(3), "feedback.revise", none)),
        Some("invalid")
    );
}

/// The operations of `match post`, `match feedback` and `match digest`,
/// each written and answered with its result.
#[test]
fn the_post_feedback_and_digest_operations_are_written_and_answered() {
    let dir = short_dir();
    let db = judge_db(dir.path(), 2);
    let listener = Listener::start(&db).unwrap().unwrap();
    let socket = listener.socket().to_path_buf();
    let c = || Connection::open(&db).unwrap();
    let posted = || -> (Option<String>, String, String) {
        c().query_row(
            "SELECT task_ref, verdict, posted_at FROM posted WHERE paper_id = '2611.00000'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap()
    };

    let r = send_op(
        &socket,
        &id(1),
        "posted.insert",
        posted_row("2611.00000", "2026-12-18T12:00:00Z"),
    );
    assert_eq!(
        r.result,
        Some(json!({"inserted": true, "same": false})),
        "{r:?}"
    );
    let r = send_op(
        &socket,
        &id(2),
        "posted.stamp",
        json!({"paper_id": "2611.00000", "profile": "valuecache",
               "posted_at": "2026-12-18T12:30:00Z"}),
    );
    assert_eq!(r.result, Some(json!({"changed": 1})), "{r:?}");
    let mut prepare = posted_row("2611.00000", "2026-12-18T13:00:00Z");
    prepare["verdict"] = json!("strong");
    let r = send_op(&socket, &id(3), "posted.prepare", prepare);
    assert_eq!(r.result, Some(json!({"changed": 1})), "{r:?}");
    assert_eq!(
        posted(),
        (None, "strong".into(), "2026-12-18T13:00:00Z".into())
    );
    let r = send_op(
        &socket,
        &id(4),
        "posted.set_task_ref",
        json!({"paper_id": "2611.00000", "profile": "valuecache",
               "task_ref": "NET-1", "verdict": "weak"}),
    );
    assert_eq!(r.result, Some(json!({"changed": 1})), "{r:?}");
    let r = send_op(
        &socket,
        &id(5),
        "posted.raise",
        json!({"paper_id": "2611.00000", "profile": "valuecache"}),
    );
    assert_eq!(r.result, Some(json!({"changed": 1})), "{r:?}");
    assert_eq!(
        posted(),
        (
            Some("NET-1".into()),
            "strong".into(),
            "2026-12-18T13:00:00Z".into()
        )
    );

    let answer = json!({"paper_id": "2611.00000", "profile": "valuecache",
                        "source": "lead", "answer": "relevant", "reason": null,
                        "task_ref": "NET-1", "answered_at": "2026-12-18T14:00:00Z"});
    let r = send_op(&socket, &id(6), "feedback.record", answer.clone());
    assert_eq!(
        r.result,
        Some(json!({"inserted": true, "same": false})),
        "{r:?}"
    );
    let r = send_op(&socket, &id(7), "feedback.record", answer);
    assert_eq!(
        r.result,
        Some(json!({"inserted": false, "same": true})),
        "{r:?}"
    );
    assert_eq!(count(&db, "feedback"), 1);

    let rows = json!([{"paper_id": "2611.00000", "profile": "valuecache", "verdict": "weak"},
                      {"paper_id": "2611.00001", "profile": "valuecache", "verdict": "strong"}]);
    let r = send_op(
        &socket,
        &id(8),
        "digested.record",
        json!({"digest": "2026-12-18", "rows": rows}),
    );
    assert_eq!(r.result, Some(json!({"written": 2})), "{r:?}");
    assert_eq!(count(&db, "digested"), 2);

    // Checks: a verdict that is not a flag, an unknown answer, more rows
    // than a digest may send.
    let mut bad = posted_row("2611.00001", "2026-12-18T12:00:00Z");
    bad["verdict"] = json!("none");
    assert_eq!(
        kind_of(&send_op(&socket, &id(9), "posted.insert", bad)),
        Some("invalid")
    );
    let r = send_op(
        &socket,
        &id(10),
        "feedback.record",
        json!({"paper_id": "2611.00001", "profile": "valuecache", "source": "lead",
               "answer": "maybe", "reason": null, "task_ref": "NET-2",
               "answered_at": "2026-12-18T14:00:00Z"}),
    );
    assert_eq!(kind_of(&r), Some("invalid"));
    let many: Vec<Value> = (0..=researcher::write::MAX_DIGEST_ROWS)
        .map(|i| json!({"paper_id": format!("2612.{i:05}"), "profile": "p", "verdict": "weak"}))
        .collect();
    let r = send_op(
        &socket,
        &id(11),
        "digested.record",
        json!({"digest": "2026-12-18", "rows": many}),
    );
    assert_eq!(kind_of(&r), Some("invalid"));
    assert_eq!(count(&db, "digested"), 2);
}

/// A `conflict` reply is kept for its id like an `ok`: a retry of the
/// request gets it again and nothing is written, even once the row that
/// caused it is gone. Red with `Replays::end` keeping only `ok`.
#[test]
fn a_conflict_is_kept_for_its_id() {
    let dir = short_dir();
    let db = judge_db(dir.path(), 1);
    let listener = Listener::start(&db).unwrap().unwrap();
    let socket = listener.socket().to_path_buf();
    let r = send_op(
        &socket,
        &id(1),
        "posted.insert",
        posted_row("2611.00000", "2026-12-18T12:00:00Z"),
    );
    assert!(r.ok, "{r:?}");
    let later = posted_row("2611.00000", "2026-12-18T12:30:00Z");
    let first = send_op(&socket, &id(2), "posted.insert", later.clone());
    assert_eq!(kind_of(&first), Some("conflict"));
    Connection::open(&db)
        .unwrap()
        .execute("DELETE FROM posted", [])
        .unwrap();
    let again = send_op(&socket, &id(2), "posted.insert", later.clone());
    assert_eq!(again, first, "answered from memory");
    assert_eq!(count(&db, "posted"), 0, "nothing written by the retry");
    // A new id is written as new.
    let r = send_op(&socket, &id(3), "posted.insert", later);
    assert!(r.ok, "{r:?}");
    assert_eq!(count(&db, "posted"), 1);
}

/// A version 2 request whose line ends at the connection's close, with no
/// newline, is refused and not written: its client may have run out of
/// time before the newline and counted the attempt as not sent. Red with
/// the `unterminated` check in `handle` removed.
#[test]
fn a_version_2_line_with_no_newline_is_not_written() {
    let dir = short_dir();
    let db = judge_db(dir.path(), 1);
    let listener = Listener::start(&db).unwrap().unwrap();
    let mut s = UnixStream::connect(listener.socket()).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    s.write_all(request(&id(1), "runs.start", start_args("judge")).as_bytes())
        .unwrap();
    s.shutdown(std::net::Shutdown::Write).unwrap();
    let mut reply = String::new();
    BufReader::new(s).read_line(&mut reply).unwrap();
    let reply: Reply = serde_json::from_str(&reply).unwrap();
    assert_eq!(kind_of(&reply), Some("invalid"), "{reply:?}");
    assert!(runs(&db).is_empty());
    // The same request with its newline is written.
    let r = send_op(listener.socket(), &id(1), "runs.start", start_args("judge"));
    assert!(r.ok, "{r:?}");
    assert_eq!(runs(&db).len(), 1);
}

/// A write refused `database` on every attempt is retried until its
/// `retry_for` has passed, not until the next doubled wait would pass it,
/// which ends it early. Red with the old check (`elapsed + wait >
/// retry_for`): it gives up at about 1.5 s of 2 s.
#[test]
fn a_write_is_retried_for_its_whole_retry_for() {
    let dir = short_dir();
    let db = judge_db(dir.path(), 1);
    let (hook, calls) = failing_hook("runs.start", rusqlite::ffi::SQLITE_BUSY, |_| true);
    let listener = listener_with(&db, hook);
    let retry_for = Duration::from_secs(2);
    let retry = Retry {
        retry_for,
        reply_timeout: Duration::from_secs(20),
        first_wait: Duration::from_millis(100),
        max_wait: Duration::from_secs(10),
    };
    let t = std::time::Instant::now();
    let e = researcher::write::send(
        listener.socket(),
        "runs.start",
        &start_args("judge"),
        &retry,
        &mut 0,
    )
    .unwrap_err();
    let took = t.elapsed();
    assert!(e.retries_used_up && !e.unknown_outcome, "{e}");
    assert!(took >= retry_for, "gave up after {took:?}");
    assert!(took < retry_for + Duration::from_secs(2), "{took:?}");
    assert!(calls.load(std::sync::atomic::Ordering::SeqCst) >= 2);
}

// fetch through serve (docs/design-serve-writes.md, task 5).

/// An empty database at the current schema, with a `serve` on it whose
/// hook is `hook`.
fn fetch_db(dir: &Path, hook: Option<researcher::write::Hook>) -> (PathBuf, Listener) {
    let path = dir.join("f.db");
    Db::open(&path).unwrap();
    let listener = Listener::start_with(
        &path,
        Settings {
            before_commit: hook,
            ..Settings::default()
        },
    )
    .unwrap()
    .unwrap();
    (path, listener)
}

/// A hook that calls `f` with the call's number (from 0) for each write of
/// `op`, and lets every other operation through.
fn hook_on(
    op: &'static str,
    f: impl Fn(usize) -> rusqlite::Result<()> + Send + Sync + 'static,
) -> researcher::write::Hook {
    let calls = std::sync::atomic::AtomicUsize::new(0);
    std::sync::Arc::new(move |o| {
        if o != op {
            return Ok(());
        }
        f(calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst))
    })
}

fn sqlite_error(code: std::os::raw::c_int) -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(code),
        Some("refused by the test".into()),
    )
}

fn scalar(path: &Path, sql: &str) -> i64 {
    Connection::open(path)
        .unwrap()
        .query_row(sql, [], |r| r.get(0))
        .unwrap()
}

/// The stream cursor stored for `source`, if any.
fn stream_cursor(path: &Path, source: &str) -> Option<i64> {
    let db = Db::open(path).unwrap();
    researcher::stream::stored_cursor(&db, source)
        .unwrap()
        .map(|(after, _)| after)
}

/// A producer database with `n` papers, served on a free port; its base
/// URL.
fn stream_producer(dir: &Path, n: usize) -> (researcher::stream::Server, String) {
    use chrono::{NaiveDate, TimeZone, Utc};
    use researcher::oai::{Metadata, Record, Version};
    let path = dir.join("producer.db");
    let mut db = Db::open(&path).unwrap();
    let records: Vec<Record> = (0..n)
        .map(|i| Record {
            id: format!("2612.{i:05}"),
            datestamp: NaiveDate::from_ymd_opt(2026, 12, 1).unwrap(),
            sets: vec![],
            metadata: Some(Metadata {
                title: format!("Title {i}"),
                authors: "A".into(),
                abstract_text: "Abstract".into(),
                categories: vec!["cs.DC".into()],
                comments: None,
                license: None,
                versions: vec![Version {
                    label: "v1".into(),
                    date: Utc.with_ymd_and_hms(2026, 11, 30, 10, 0, 0).unwrap(),
                }],
            }),
        })
        .collect();
    db.upsert_records(&records, Utc::now()).unwrap();
    let server = researcher::stream::Server::start(&path, "127.0.0.1:0").unwrap();
    let url = format!("http://{}", server.addr());
    (server, url)
}

fn pull_plan(source: &str, writes: Target) -> researcher::stream::PullPlan {
    researcher::stream::PullPlan {
        source: source.to_string(),
        limit: researcher::stream::MAX_LIMIT,
        max_pages: None,
        writes,
    }
}

/// A stream page of 2,500 papers goes in three requests of at most 1,000,
/// and the cursor is written by the last: before each request commits, a
/// reader sees the papers of the requests before it and no cursor.
#[test]
fn a_stream_page_of_2500_papers_goes_in_three_requests_with_the_cursor_last() {
    let dir = short_dir();
    let (_producer, url) = stream_producer(dir.path(), 2500);
    let path = dir.path().join("f.db");
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let hook = {
        let (path, url, seen) = (path.clone(), url.clone(), seen.clone());
        hook_on("stream.apply", move |_| {
            let papers = scalar(&path, "SELECT count(*) FROM papers");
            seen.lock()
                .unwrap()
                .push((papers, stream_cursor(&path, &url)));
            Ok(())
        })
    };
    let (path, listener) = fetch_db(dir.path(), Some(hook));
    let mut db = Db::open(&path).unwrap();
    let r = researcher::stream::pull(&mut db, &pull_plan(&url, via(socket_of(&path)))).unwrap();
    assert_eq!((r.pages, r.papers), (1, 2500));
    assert_eq!((r.writes.via_serve, r.writes.direct), (3, 0));
    assert_eq!(
        *seen.lock().unwrap(),
        [(0, None), (1000, None), (2000, None)]
    );
    assert_eq!(scalar(&path, "SELECT count(*) FROM papers"), 2500);
    assert_eq!(stream_cursor(&path, &url), Some(r.to));
    assert_eq!(r.to, 2500);
    drop(listener);
}

/// A second request refused until `retry_for` has passed fails the pull
/// after `retry_for`, with the cursor where it was; the next pull writes
/// the page again.
#[test]
fn a_stream_request_refused_until_retry_for_leaves_the_cursor_and_is_pulled_again() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = short_dir();
    let (_producer, url) = stream_producer(dir.path(), 2500);
    let refuse = std::sync::Arc::new(AtomicBool::new(true));
    let hook = {
        let refuse = refuse.clone();
        hook_on("stream.apply", move |n| {
            if n >= 1 && refuse.load(Ordering::SeqCst) {
                return Err(sqlite_error(rusqlite::ffi::SQLITE_BUSY));
            }
            Ok(())
        })
    };
    let (path, _listener) = fetch_db(dir.path(), Some(hook));
    // A reply timeout well past retry_for, so that on a loaded machine an
    // attempt that is slow to be answered still ends with serve's refusal,
    // not with no reply; either way the write fails.
    let retry_for = Duration::from_secs(1);
    let retry = Retry {
        retry_for,
        reply_timeout: Duration::from_secs(30),
        ..short_retry()
    };
    let mut db = Db::open(&path).unwrap();
    let plan = pull_plan(&url, via_with(socket_of(&path), retry));
    let t = std::time::Instant::now();
    let e = researcher::stream::pull(&mut db, &plan).unwrap_err();
    let took = t.elapsed();
    assert!(format!("{e:#}").contains("stream.apply"), "{e:#}");
    assert!(took >= retry_for, "gave up after {took:?}");
    // The first request's papers are stored; the cursor is not.
    assert_eq!(scalar(&path, "SELECT count(*) FROM papers"), 1000);
    assert_eq!(stream_cursor(&path, &url), None);

    refuse.store(false, Ordering::SeqCst);
    let r = researcher::stream::pull(&mut db, &plan).unwrap();
    assert_eq!((r.from, r.to, r.papers), (0, 2500, 2500));
    assert_eq!(scalar(&path, "SELECT count(*) FROM papers"), 2500);
    assert_eq!(stream_cursor(&path, &url), Some(2500));
}

/// An attempt whose outcome is unknown (no reply, then the socket gone) is
/// followed by a direct write of the same request, which stores its papers
/// and, in the last request, the cursor; `serve` wrote nothing of it.
#[test]
fn a_direct_write_after_an_attempt_with_an_unknown_outcome_stores_the_page() {
    let dir = short_dir();
    let (_producer, url) = stream_producer(dir.path(), 2500);
    let path = dir.path().join("f.db");
    let socket = socket_of_new(&path);
    let reply_timeout = Duration::from_millis(300);
    let hook = {
        let socket = socket.clone();
        hook_on("stream.apply", move |n| {
            if n == 1 {
                // The client's attempt times out while this holds the
                // write; its retry then finds no socket and writes directly.
                let _ = std::fs::remove_file(&socket);
                std::thread::sleep(reply_timeout * 3);
                return Err(sqlite_error(rusqlite::ffi::SQLITE_IOERR));
            }
            Ok(())
        })
    };
    let (path, _listener) = fetch_db(dir.path(), Some(hook));
    // Until the hook removes the socket, the client's retries are answered
    // `pending`. On a loaded machine `serve` can take seconds to reach the
    // hook, so the retries must outlast that.
    let retry = Retry {
        reply_timeout,
        retry_for: Duration::from_secs(60),
        ..short_retry()
    };
    let mut db = Db::open(&path).unwrap();
    let r = researcher::stream::pull(&mut db, &pull_plan(&url, via_with(socket, retry))).unwrap();
    assert_eq!((r.writes.via_serve, r.writes.direct), (1, 2));
    assert!(r.writes.retries >= 1);
    assert_eq!(scalar(&path, "SELECT count(*) FROM papers"), 2500);
    assert_eq!(stream_cursor(&path, &url), Some(2500));
}

/// `<db>.write.sock` for a database not yet created.
fn socket_of_new(db_path: &Path) -> PathBuf {
    Db::open(db_path).unwrap();
    socket_of(db_path)
}

/// An OAI-PMH record with an older datestamp than the stored one, written
/// through `serve`, leaves the stored row, as `Db::upsert_records` does.
#[test]
fn an_older_oai_record_through_serve_keeps_the_stored_row() {
    use chrono::{NaiveDate, Utc};
    use researcher::fetch_write::FetchWriter;
    use researcher::oai::{Metadata, Record};
    let dir = short_dir();
    let (path, listener) = fetch_db(dir.path(), None);
    let record = |day: u32, title: &str| Record {
        id: "2612.00001".into(),
        datestamp: NaiveDate::from_ymd_opt(2026, 12, day).unwrap(),
        sets: vec![],
        metadata: Some(Metadata {
            title: title.into(),
            authors: "A".into(),
            abstract_text: "B".into(),
            categories: vec!["cs.DC".into()],
            comments: None,
            license: None,
            versions: vec![],
        }),
    };
    let mut db = Db::open(&path).unwrap();
    let mut w = FetchWriter::new(via(listener.socket().to_path_buf()));
    w.upsert_records(&mut db, &[record(10, "newer")], Utc::now())
        .unwrap();
    w.upsert_records(&mut db, &[record(5, "older")], Utc::now())
        .unwrap();
    assert_eq!(w.counts().via_serve, 2);
    let (title, datestamp): (String, String) = Connection::open(&path)
        .unwrap()
        .query_row("SELECT title, datestamp FROM papers", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(
        (title.as_str(), datestamp.as_str()),
        ("newer", "2026-12-10")
    );
}

/// A request over `MAX_LINE` is not sent and fails at once, not after
/// `retry_for`; with no `serve` listening it is written directly.
#[test]
fn a_request_over_max_line_fails_at_once_or_goes_direct_with_no_serve() {
    use chrono::{NaiveDate, Utc};
    use researcher::db::PaperUpsert;
    use researcher::fetch_write::FetchWriter;
    let dir = short_dir();
    let (path, listener) = fetch_db(dir.path(), None);
    let paper = PaperUpsert {
        id: "2612.00001".into(),
        datestamp: NaiveDate::from_ymd_opt(2026, 12, 1).unwrap(),
        submitted: None,
        submitted_is_fallback: false,
        latest_version: None,
        latest_posted: None,
        categories: vec!["cs.DC".into()],
        title: "T".into(),
        authors: "A".into(),
        // Twice the limit: serve answers `invalid` after MAX_LINE bytes and
        // closes while the client is still sending, which the client sees
        // as a broken pipe, not as the reply.
        abstract_text: "x".repeat(2 * researcher::write::MAX_LINE),
        comments: None,
        license: None,
    };
    let mut db = Db::open(&path).unwrap();
    let mut w = FetchWriter::new(via(listener.socket().to_path_buf()));
    let e = w
        .upsert_papers(&mut db, std::slice::from_ref(&paper), Utc::now())
        .unwrap_err();
    assert!(format!("{e:#}").contains("not sent"), "{e:#}");
    assert_eq!(w.counts().retries, 0);
    assert_eq!(scalar(&path, "SELECT count(*) FROM papers"), 0);

    listener.stop();
    let mut w = FetchWriter::new(via(socket_of(&path)));
    w.upsert_papers(&mut db, &[paper], Utc::now()).unwrap();
    assert_eq!(w.counts().direct, 1);
    assert_eq!(scalar(&path, "SELECT count(*) FROM papers"), 1);
}

/// An HTTP server on a free port answering every request with `answer` of
/// its request target: a status and a body.
fn http_server(answer: impl Fn(&str) -> (u16, String) + Send + Sync + 'static) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let answer = std::sync::Arc::new(answer);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let answer = answer.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                if reader.read_line(&mut first).is_err() {
                    return;
                }
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                }
                let target = first.split_whitespace().nth(1).unwrap_or("/").to_string();
                let (status, body) = answer(&target);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/xml\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    url
}

/// An abstract large enough that two papers do not fit in one request.
fn big_abstract() -> String {
    "a".repeat(600 << 10)
}

/// The harvest row of `set` on `day`: its `as_of` and `error`, if there is
/// one.
fn harvest_of(path: &Path, set: &str, day: &str) -> Option<(Option<String>, Option<String>)> {
    use rusqlite::OptionalExtension;
    Connection::open(path)
        .unwrap()
        .query_row(
            "SELECT as_of, error FROM harvests WHERE set_spec = ?1 AND day = ?2",
            params![set, day],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .unwrap()
}

/// A failing second request of an OAI-PMH page: the day is recorded
/// incomplete, not complete, and the first request's paper is stored.
#[test]
fn an_oai_page_whose_second_request_fails_leaves_the_day_incomplete() {
    use chrono::{NaiveDate, Utc};
    use researcher::harvest::{FetchPlan, Harvester, run_fetch};
    let dir = short_dir();
    let hook = hook_on("papers.upsert_records", |n| match n {
        1 => Err(sqlite_error(rusqlite::ffi::SQLITE_CONSTRAINT)),
        _ => Ok(()),
    });
    let (path, listener) = fetch_db(dir.path(), Some(hook));
    let record = |id: &str| {
        format!(
            r#"<record><header><identifier>oai:arXiv.org:{id}</identifier>
<datestamp>2026-12-01</datestamp><setSpec>cs</setSpec></header>
<metadata><arXivRaw xmlns="http://arxiv.org/OAI/arXivRaw/"><id>{id}</id>
<version version="v1"><date>Mon, 30 Nov 2026 10:00:00 GMT</date></version>
<title>Paper {id}</title><authors>A</authors><categories>cs.DC</categories>
<abstract>{}</abstract></arXivRaw></metadata></record>"#,
            big_abstract()
        )
    };
    let page = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<OAI-PMH xmlns="http://www.openarchives.org/OAI/2.0/">
<responseDate>{}</responseDate><ListRecords>{}{}</ListRecords></OAI-PMH>"#,
        Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        record("2612.00001"),
        record("2612.00002")
    );
    let url = http_server(move |_| (200, page.clone()));
    let mut db = Db::open(&path).unwrap();
    db.store_listed_sets(&url, &["cs".to_string()], Utc::now())
        .unwrap();
    let day = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
    let plan = FetchPlan {
        sets: vec!["cs".into()],
        from: Some(day),
        until: day,
        refresh_days: 3,
        accept_skipped: false,
        writes: via(listener.socket().to_path_buf()),
    };
    let harvester = Harvester::new(&url, Duration::ZERO).unwrap();
    let r = run_fetch(&mut db, &harvester, &plan, day).unwrap();
    assert_eq!(r.incomplete.len(), 1, "{:?}", r.incomplete);
    let (as_of, error) = harvest_of(&path, "cs", "2026-12-01").expect("a row");
    assert_eq!(as_of, None);
    assert!(error.unwrap().contains("invalid"));
    assert_eq!(scalar(&path, "SELECT count(*) FROM papers"), 1);
}

/// An Atom feed of `entries` (id, summary) for one page.
fn atom_feed(entries: &[(&str, String)]) -> String {
    let mut xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom" xmlns:arxiv="http://arxiv.org/schemas/atom" xmlns:opensearch="http://a9.com/-/spec/opensearch/1.1/">
<updated>2026-12-02T00:00:00Z</updated>
<opensearch:totalResults>{n}</opensearch:totalResults>
<opensearch:startIndex>0</opensearch:startIndex>
<opensearch:itemsPerPage>{n}</opensearch:itemsPerPage>
"#,
        n = entries.len()
    );
    for (id, summary) in entries {
        xml.push_str(&format!(
            r#"<entry><id>http://arxiv.org/abs/{id}v1</id>
<published>2026-12-01T10:00:00Z</published><updated>2026-12-01T10:00:00Z</updated>
<title>Paper {id}</title><summary>{summary}</summary>
<author><name>A</name></author>
<arxiv:primary_category term="cs.DC"/><category term="cs.DC"/></entry>
"#
        ));
    }
    xml.push_str("</feed>\n");
    xml
}

/// A failing second request of an Atom page: the day is recorded
/// incomplete, not complete.
#[test]
fn an_atom_page_whose_second_request_fails_leaves_the_day_incomplete() {
    use chrono::NaiveDate;
    use researcher::atom_fetch::{AtomFetchPlan, AtomHarvester, run_atom_fetch};
    let dir = short_dir();
    let hook = hook_on("papers.upsert", |n| match n {
        1 => Err(sqlite_error(rusqlite::ffi::SQLITE_CONSTRAINT)),
        _ => Ok(()),
    });
    let (path, listener) = fetch_db(dir.path(), Some(hook));
    let feed = atom_feed(&[
        ("2612.00001", big_abstract()),
        ("2612.00002", big_abstract()),
    ]);
    let url = http_server(move |_| (200, feed.clone()));
    let mut db = Db::open(&path).unwrap();
    let day = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
    let plan = AtomFetchPlan {
        sets: vec!["cs".into()],
        from: Some(day),
        until: day,
        refresh_days: 3,
        accept_skipped: false,
        skip_days: Default::default(),
        writes: via(listener.socket().to_path_buf()),
    };
    let harvester = AtomHarvester::new(&url, Duration::ZERO).unwrap();
    let r = run_atom_fetch(&mut db, &harvester, &plan, day).unwrap();
    assert_eq!(r.incomplete.len(), 1, "{:?}", r.incomplete);
    let (as_of, error) = harvest_of(&path, "cs", "2026-12-01").expect("a row");
    assert_eq!(as_of, None);
    assert!(error.unwrap().contains("invalid"));
    assert_eq!(scalar(&path, "SELECT count(*) FROM papers"), 1);
}

/// A failing second request of an RSS fetch's papers: the fetch fails and
/// writes no harvest row, though the Atom enrichment worked and the row
/// would otherwise be complete.
#[test]
fn an_rss_fetch_whose_second_request_fails_writes_no_harvest_row() {
    use chrono::Utc;
    use researcher::rss_fetch::{RssFetchPlan, RssFetcher, run_rss_fetch};
    let dir = short_dir();
    let hook = hook_on("papers.upsert", |n| match n {
        1 => Err(sqlite_error(rusqlite::ffi::SQLITE_CONSTRAINT)),
        _ => Ok(()),
    });
    let (path, listener) = fetch_db(dir.path(), Some(hook));
    let item = |id: &str| {
        format!(
            r#"<item><title>Paper {id}</title><link>https://arxiv.org/abs/{id}</link>
<description>arXiv:{id}v1 Announce Type: new
Abstract: short</description>
<guid isPermaLink="false">oai:arXiv.org:{id}v1</guid><category>cs.DC</category>
<pubDate>Wed, 02 Dec 2026 00:00:00 -0500</pubDate>
<arxiv:announce_type>new</arxiv:announce_type><dc:creator>A</dc:creator></item>"#
        )
    };
    let rss = format!(
        r#"<?xml version='1.0' encoding='UTF-8'?>
<rss xmlns:arxiv="http://arxiv.org/schemas/atom" xmlns:dc="http://purl.org/dc/elements/1.1/" version="2.0">
<channel><title>cs</title><lastBuildDate>Wed, 02 Dec 2026 05:00:00 +0000</lastBuildDate>
<pubDate>Wed, 02 Dec 2026 00:00:00 -0500</pubDate>{}{}</channel></rss>"#,
        item("2612.00001"),
        item("2612.00002")
    );
    let atom = atom_feed(&[
        ("2612.00001", big_abstract()),
        ("2612.00002", big_abstract()),
    ]);
    let url = http_server(move |target| {
        if target.contains("id_list") {
            (200, atom.clone())
        } else {
            (200, rss.clone())
        }
    });
    let mut db = Db::open(&path).unwrap();
    let fetcher =
        RssFetcher::new(&format!("{url}/rss"), &format!("{url}/api"), Duration::ZERO).unwrap();
    let plan = RssFetchPlan {
        sets: vec!["cs".into()],
        atom_batch_size: 10,
        accept_skipped: false,
        writes: via(listener.socket().to_path_buf()),
    };
    let e = run_rss_fetch(&mut db, &fetcher, &plan, Utc::now()).unwrap_err();
    assert!(format!("{e:#}").contains("invalid"), "{e:#}");
    assert_eq!(scalar(&path, "SELECT count(*) FROM harvests"), 0);
    assert_eq!(scalar(&path, "SELECT count(*) FROM papers"), 1);
}

/// An OAI-PMH `ListRecords` page dated now with one record of `id` per
/// entry of `ids`, and no resumption token.
fn oai_page(ids: &[&str]) -> String {
    let records: String = ids
        .iter()
        .map(|id| {
            format!(
                r#"<record><header><identifier>oai:arXiv.org:{id}</identifier>
<datestamp>2026-12-01</datestamp><setSpec>cs</setSpec></header>
<metadata><arXivRaw xmlns="http://arxiv.org/OAI/arXivRaw/"><id>{id}</id>
<version version="v1"><date>Mon, 30 Nov 2026 10:00:00 GMT</date></version>
<title>Paper {id}</title><authors>A</authors><categories>cs.DC</categories>
<abstract>Abstract of {id}</abstract></arXivRaw></metadata></record>"#
            )
        })
        .collect();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<OAI-PMH xmlns="http://www.openarchives.org/OAI/2.0/">
<responseDate>{}</responseDate><ListRecords>{records}</ListRecords></OAI-PMH>"#,
        chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    )
}

/// The timings of a stalled-`serve` run: a write is retried for 2 s and an
/// attempt waits 200 ms for its reply.
fn stall_retry() -> Retry {
    Retry {
        retry_for: Duration::from_secs(2),
        reply_timeout: Duration::from_millis(200),
        ..short_retry()
    }
}

/// Check a run against a `serve` that never answers: it failed with the
/// stop, took at least one `retry_for` and less than two, and after the
/// write that used up its retries sent each later write once.
fn check_stalled_run(
    e: anyhow::Error,
    took: Duration,
    fake: &FakeServe,
    papers_op: &str,
    retry: Retry,
) {
    let e = format!("{e:#}");
    assert!(e.contains("used up its retries"), "{e}");
    assert!(took >= retry.retry_for, "took {took:?}");
    assert!(took < retry.retry_for * 2, "took {took:?}");
    let ops = fake.ops.lock().unwrap().clone();
    // Only the first day's papers were sent: the walk stopped there.
    assert!(fake.count(papers_op) > 1, "retried: {ops:?}");
    // The day's incomplete row, then the rows of the days not attempted,
    // one attempt each.
    assert_eq!(fake.count("harvests.put"), 1, "{ops:?}");
    assert_eq!(fake.count("harvests.not_attempted"), 1, "{ops:?}");
}

/// An OAI-PMH fetch of three days whose `serve` never answers stops at the
/// first day whose write used up its retries, and fails within two
/// `retry_for`.
#[test]
fn an_oai_fetch_against_a_serve_that_never_answers_stops_after_one_retry_for() {
    use chrono::{NaiveDate, Utc};
    use researcher::harvest::{FetchPlan, Harvester, run_fetch};
    let dir = short_dir();
    let path = dir.path().join("f.db");
    let socket = socket_of_new(&path);
    let fake = fake_serve(&socket, |_| None);
    let page = oai_page(&["2612.00001"]);
    let url = http_server(move |_| (200, page.clone()));
    let mut db = Db::open(&path).unwrap();
    db.store_listed_sets(&url, &["cs".to_string()], Utc::now())
        .unwrap();
    let day = |d| NaiveDate::from_ymd_opt(2026, 12, d).unwrap();
    let retry = stall_retry();
    let plan = FetchPlan {
        sets: vec!["cs".into()],
        from: Some(day(1)),
        until: day(3),
        refresh_days: 3,
        accept_skipped: false,
        writes: via_with(socket, retry),
    };
    let harvester = Harvester::new(&url, Duration::ZERO).unwrap();
    let t = std::time::Instant::now();
    let e = run_fetch(&mut db, &harvester, &plan, day(3)).unwrap_err();
    check_stalled_run(e, t.elapsed(), &fake, "papers.upsert_records", retry);
}

/// How [`oai_walk`] sets up the database and the OAI-PMH server.
struct OaiWalk {
    /// The status and body of every `ListRecords` answer.
    status: u16,
    page: String,
    /// Whether the set list is stored before the run; without it, the run
    /// asks for it and writes it.
    sets_stored: bool,
    /// Whether both subsets of each day are stored complete, with records,
    /// so the run requests nothing and writes only each set-day's row.
    subsets_done: bool,
    /// The timings of the run's writes.
    retry: Retry,
}

/// An OAI-PMH fetch of `cs` (two subsets) for 2026-12-01 to 2026-12-03,
/// through a fake `serve` that answers each request with `answer`: the
/// run's error and the fake.
fn oai_walk(
    walk: OaiWalk,
    answer: impl Fn(&Value) -> Option<String> + Send + Sync + 'static,
) -> (anyhow::Error, FakeServe) {
    use chrono::{NaiveDate, SecondsFormat, Utc};
    use researcher::db::Slot;
    use researcher::harvest::{FetchPlan, Harvester, run_fetch};
    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
    let sets = ["cs", "cs:cs:AI", "cs:cs:PF"].map(String::from);
    let list = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<OAI-PMH xmlns="http://www.openarchives.org/OAI/2.0/">
<responseDate>{now}</responseDate><ListSets>{}</ListSets></OAI-PMH>"#,
        sets.iter()
            .map(|s| format!("<set><setSpec>{s}</setSpec><setName>n</setName></set>"))
            .collect::<String>()
    );
    let dir = short_dir();
    let path = dir.path().join("f.db");
    let socket = socket_of_new(&path);
    let fake = fake_serve(&socket, answer);
    let OaiWalk {
        status,
        page,
        sets_stored,
        subsets_done,
        retry,
    } = walk;
    let url = http_server(move |target| {
        if target.contains("verb=ListSets") {
            (200, list.clone())
        } else {
            (status, page.clone())
        }
    });
    let mut db = Db::open(&path).unwrap();
    if sets_stored {
        db.store_listed_sets(&url, &sets, Utc::now()).unwrap();
    }
    let day = |d| NaiveDate::from_ymd_opt(2026, 12, d).unwrap();
    if subsets_done {
        for d in 1..=3 {
            for subset in ["cs:cs:AI", "cs:cs:PF"] {
                let slot = Slot::Subset { set: "cs", subset };
                let t = Utc::now();
                db.put_harvest(slot, day(d), 1, 0, Some(t), None, t)
                    .unwrap();
            }
        }
    }
    let plan = FetchPlan {
        sets: vec!["cs".into()],
        from: Some(day(1)),
        until: day(3),
        refresh_days: 3,
        accept_skipped: false,
        writes: via_with(socket, retry),
    };
    let harvester = Harvester::new(&url, Duration::ZERO).unwrap();
    let e = run_fetch(&mut db, &harvester, &plan, day(3)).unwrap_err();
    (e, fake)
}

/// A `serve` that stalls on one operation and answers the others: whichever
/// write of the OAI-PMH walk uses up its retries, the walk stops and the
/// days not attempted are recorded. The cases: the row of a set-day with no
/// records; the rows of a set-day's subsets and then its own; the row of a
/// set-day whose whole-set first page answered 404; the row of a set-day
/// whose subsets were complete already; and the set list.
#[test]
fn an_oai_walk_stopped_by_any_write_records_the_days_not_attempted() {
    use chrono::{SecondsFormat, Utc};
    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
    let empty = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<OAI-PMH xmlns="http://www.openarchives.org/OAI/2.0/">
<responseDate>{now}</responseDate><error code="noRecordsMatch">none</error></OAI-PMH>"#
    );
    let walk = |status, page: &str, sets_stored, subsets_done| OaiWalk {
        status,
        page: page.to_string(),
        sets_stored,
        subsets_done,
        retry: stall_retry(),
    };
    for (stalls, walk) in [
        ("harvests.put", walk(200, &empty, true, false)),
        (
            "harvests.put",
            walk(200, &oai_page(&["2612.00001"]), true, false),
        ),
        ("harvests.put", walk(404, "not here", true, false)),
        ("harvests.put", walk(200, &empty, true, true)),
        ("oai_sets.replace", walk(200, &empty, false, false)),
    ] {
        let (status, done) = (walk.status, walk.subsets_done);
        let (e, fake) = oai_walk(walk, move |req| {
            if req["op"] == stalls {
                return None;
            }
            let n = |k: &str| req["args"][k].as_array().map_or(0, Vec::len);
            let written = n("records") + n("sets");
            Some(json!({"ok": true, "result": {"written": written, "inserted": 1}}).to_string())
        });
        let ops = fake.ops.lock().unwrap().clone();
        let case = format!("{stalls}, status {status}, subsets done {done}");
        assert!(
            format!("{e:#}").contains("stopped early: a write used up its retries"),
            "{case}: {e:#}"
        );
        assert!(fake.count(stalls) > 1, "{case}: {ops:?}");
        assert_eq!(fake.count("harvests.not_attempted"), 1, "{case}: {ops:?}");
    }
}

/// A row of the OAI-PMH walk that `serve` refuses ends the run at once with
/// that refusal: it is not retried, it is not taken as a stall, and no days
/// are recorded as not attempted.
#[test]
fn an_oai_walk_whose_row_is_refused_fails_without_recording_days() {
    use chrono::{SecondsFormat, Utc};
    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
    let empty = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<OAI-PMH xmlns="http://www.openarchives.org/OAI/2.0/">
<responseDate>{now}</responseDate><error code="noRecordsMatch">none</error></OAI-PMH>"#
    );
    let walk = OaiWalk {
        status: 200,
        page: empty,
        sets_stored: true,
        subsets_done: false,
        // Long, so that a slow fake `serve` is not sent a retry.
        retry: Retry {
            retry_for: Duration::from_secs(60),
            reply_timeout: Duration::from_secs(60),
            ..short_retry()
        },
    };
    let (e, fake) = oai_walk(walk, |req| {
        if req["op"] == "harvests.put" {
            return Some(r#"{"ok":false,"kind":"invalid","error":"a refused row"}"#.into());
        }
        Some(json!({"ok": true, "result": {"written": 0, "inserted": 0}}).to_string())
    });
    let ops = fake.ops.lock().unwrap().clone();
    let e = format!("{e:#}");
    assert!(e.contains("a refused row"), "{e}");
    assert!(!e.contains("stopped early"), "{e}");
    assert_eq!(fake.count("harvests.put"), 1, "{ops:?}");
    assert_eq!(fake.count("harvests.not_attempted"), 0, "{ops:?}");
}

/// An Atom fetch of three days whose `serve` never answers stops and fails
/// as the OAI-PMH one does.
#[test]
fn an_atom_fetch_against_a_serve_that_never_answers_stops_after_one_retry_for() {
    use chrono::NaiveDate;
    use researcher::atom_fetch::{AtomFetchPlan, AtomHarvester, run_atom_fetch};
    let dir = short_dir();
    let path = dir.path().join("f.db");
    let socket = socket_of_new(&path);
    let fake = fake_serve(&socket, |_| None);
    let feed = atom_feed(&[("2612.00001", "short".to_string())]);
    let url = http_server(move |_| (200, feed.clone()));
    let mut db = Db::open(&path).unwrap();
    let day = |d| NaiveDate::from_ymd_opt(2026, 12, d).unwrap();
    let retry = stall_retry();
    let plan = AtomFetchPlan {
        sets: vec!["cs".into()],
        from: Some(day(1)),
        until: day(3),
        refresh_days: 3,
        accept_skipped: false,
        skip_days: Default::default(),
        writes: via_with(socket, retry),
    };
    let harvester = AtomHarvester::new(&url, Duration::ZERO).unwrap();
    let t = std::time::Instant::now();
    let e = run_atom_fetch(&mut db, &harvester, &plan, day(3)).unwrap_err();
    check_stalled_run(e, t.elapsed(), &fake, "papers.upsert", retry);
}

/// Every row of every table of the database at `path`, by table, with the
/// columns whose name ends in `_at` and `seq` left out, in a fixed order.
/// `papers_seq` is left out: it names the database's own producer id.
fn tables_of(path: &Path) -> std::collections::BTreeMap<String, Vec<String>> {
    let c = Connection::open(path).unwrap();
    let names: Vec<String> = c
        .prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table'
             AND name NOT LIKE 'sqlite_%' AND name <> 'papers_seq' ORDER BY name",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let mut out = std::collections::BTreeMap::new();
    for t in names {
        let cols: Vec<String> = c
            .prepare(&format!("SELECT name FROM pragma_table_info('{t}')"))
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .filter(|n: &String| !n.ends_with("_at") && n != "seq")
            .collect();
        let list = cols.join(", ");
        let mut stmt = c
            .prepare(&format!("SELECT {list} FROM {t} ORDER BY {list}"))
            .unwrap();
        let rows = stmt
            .query_map([], |r| {
                let vals: Vec<rusqlite::types::Value> =
                    (0..cols.len()).map(|i| r.get(i).unwrap()).collect();
                Ok(format!("{vals:?}"))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect();
        out.insert(t, rows);
    }
    out
}

/// Check every value of a column whose name ends in `_at`, in every table
/// of the database at `path`, is a time between `from` and `to`, to the
/// second.
fn times_within(
    path: &Path,
    from: chrono::DateTime<chrono::Utc>,
    to: chrono::DateTime<chrono::Utc>,
) {
    let c = Connection::open(path).unwrap();
    let cols: Vec<(String, String)> = c
        .prepare(
            "SELECT m.name, p.name FROM sqlite_master m, pragma_table_info(m.name) p
             WHERE m.type = 'table' AND p.name LIKE '%\\_at' ESCAPE '\\'",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let (from, to) = (
        from - chrono::Duration::seconds(1),
        to + chrono::Duration::seconds(1),
    );
    for (t, col) in cols {
        let mut stmt = c
            .prepare(&format!("SELECT {col} FROM {t} WHERE {col} IS NOT NULL"))
            .unwrap();
        for v in stmt.query_map([], |r| r.get::<_, String>(0)).unwrap() {
            let v = v.unwrap();
            let at = chrono::DateTime::parse_from_rfc3339(&v)
                .unwrap_or_else(|e| panic!("{t}.{col} {v:?}: {e}"));
            assert!(at >= from && at <= to, "{t}.{col} {v} not in {from}..{to}");
        }
    }
}

/// Run `fetch` into a new database in `dir` directly, and into another
/// through a `serve` on it; check the second went through `serve`, that its
/// times are between `since` (or the run's start) and the run's end, and
/// that every table matches the first's. `fetch` gets the database and the
/// target, and returns the run's counts.
fn same_tables_direct_and_through_serve(
    dir: &Path,
    since: Option<chrono::DateTime<chrono::Utc>>,
    fetch: impl Fn(&mut Db, Target) -> researcher::write::Counts,
) {
    let direct = dir.join("direct.db");
    let mut db = Db::open(&direct).unwrap();
    let c = fetch(&mut db, Target::Direct);
    assert_eq!(c.via_serve, 0);

    let sub = dir.join("serve");
    std::fs::create_dir(&sub).unwrap();
    let (path, listener) = fetch_db(&sub, None);
    let mut db = Db::open(&path).unwrap();
    let from = chrono::Utc::now();
    let c = fetch(&mut db, via(listener.socket().to_path_buf()));
    let to = chrono::Utc::now();
    let from = since.unwrap_or(from);
    assert!(c.via_serve > 0, "{c:?}");
    assert_eq!(c.direct, 0, "{c:?}");
    times_within(&path, from, to);
    let (a, b) = (tables_of(&direct), tables_of(&path));
    for (t, rows) in &a {
        assert_eq!(Some(rows), b.get(t), "table {t}");
    }
    assert_eq!(a.keys().collect::<Vec<_>>(), b.keys().collect::<Vec<_>>());
}

/// An OAI-PMH record of `id` for a page; with no title when `title` is
/// false, which the parser skips.
fn oai_record(id: &str, title: bool) -> String {
    let title = if title {
        format!("Paper {id}")
    } else {
        String::new()
    };
    format!(
        r#"<record><header><identifier>oai:arXiv.org:{id}</identifier>
<datestamp>2026-12-03</datestamp><setSpec>cs</setSpec></header>
<metadata><arXivRaw xmlns="http://arxiv.org/OAI/arXivRaw/"><id>{id}</id>
<version version="v1"><date>Tue, 01 Dec 2026 10:00:00 GMT</date></version>
<version version="v2"><date>Wed, 02 Dec 2026 10:00:00 GMT</date></version>
<title>{title}</title><authors>A and B</authors><categories>cs.DC cs.AI</categories>
<comments>5 pages</comments><license>http://creativecommons.org/licenses/by/4.0/</license>
<abstract>Abstract of {id}</abstract></arXivRaw></metadata></record>"#
    )
}

/// An OAI-PMH fetch of two sets, one harvested as its two subsets with a
/// skipped record and one whole, that stops at the next day on a 404 with
/// 600 days before it not attempted: through `serve` it leaves every table
/// as a direct fetch does. The 1,200 rows not attempted go in more than one
/// `harvests.not_attempted` request.
#[test]
fn an_oai_fetch_through_serve_leaves_the_tables_a_direct_fetch_leaves() {
    use chrono::NaiveDate;
    use researcher::harvest::{FetchPlan, Harvester, run_fetch};
    let dir = short_dir();
    let page = |records: String| {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<OAI-PMH xmlns="http://www.openarchives.org/OAI/2.0/">
<responseDate>2026-12-10T00:00:00Z</responseDate><ListRecords>{records}</ListRecords></OAI-PMH>"#
        )
    };
    let url = http_server(move |target| {
        if target.contains("verb=ListSets") {
            let sets: String = ["cs", "cs:cs:AI", "cs:cs:DC", "physics"]
                .iter()
                .map(|s| format!("<set><setSpec>{s}</setSpec><setName>{s}</setName></set>"))
                .collect();
            return (
                200,
                format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<OAI-PMH xmlns="http://www.openarchives.org/OAI/2.0/">
<responseDate>2026-12-10T00:00:00Z</responseDate><ListSets>{sets}</ListSets></OAI-PMH>"#
                ),
            );
        }
        if !target.contains("2026-12-03") {
            return (404, String::new());
        }
        let records = if target.contains("cs%3Acs%3AAI") {
            oai_record("2612.00001", true)
                + &oai_record("2612.00002", true)
                + &oai_record("2612.00009", false)
        } else if target.contains("cs%3Acs%3ADC") {
            oai_record("2612.00003", true)
        } else if target.contains("physics") {
            oai_record("2612.00004", true) + &oai_record("2612.00005", true)
        } else {
            // The whole set's first page: records, so the subsets are
            // requested.
            oai_record("2612.00001", true)
        };
        (200, page(records))
    });
    let until = NaiveDate::from_ymd_opt(2026, 12, 3).unwrap();
    same_tables_direct_and_through_serve(dir.path(), None, |db, writes| {
        let plan = FetchPlan {
            sets: vec!["cs".into(), "physics".into()],
            from: Some(until - chrono::Duration::days(600)),
            until,
            refresh_days: 3,
            accept_skipped: true,
            writes,
        };
        let h = Harvester::new(&url, Duration::ZERO)
            .unwrap()
            .with_retry_base(Duration::from_millis(1));
        let r = run_fetch(db, &h, &plan, until).unwrap();
        assert!(r.aborted.is_some(), "{r:?}");
        r.writes
    });
    let path = dir.path().join("direct.db");
    // The rows this is meant to cover are there: two sets on 600 days not
    // attempted, less `cs` on the stop day, whose probe has its row.
    assert_eq!(
        scalar(&path, "SELECT count(*) FROM harvests WHERE attempts = 0"),
        2 * 600 - 1
    );
    assert_eq!(
        scalar(
            &path,
            "SELECT count(*) FROM harvest_subsets WHERE records = 2 AND skipped = 1"
        ),
        1
    );
    assert_eq!(scalar(&path, "SELECT count(*) FROM oai_sets"), 4);
}

/// An Atom fetch that harvests one day and stops at the next on a 404:
/// through `serve` it leaves every table as a direct fetch does.
#[test]
fn an_atom_fetch_through_serve_leaves_the_tables_a_direct_fetch_leaves() {
    use chrono::NaiveDate;
    use researcher::atom_fetch::{AtomFetchPlan, AtomHarvester, run_atom_fetch};
    let dir = short_dir();
    let feed = atom_feed(&[
        ("2612.00001", "one".to_string()),
        ("2612.00002", "two".to_string()),
    ]);
    let url = http_server(move |target| {
        if target.contains("202612030000") {
            (200, feed.clone())
        } else {
            (404, String::new())
        }
    });
    let until = NaiveDate::from_ymd_opt(2026, 12, 3).unwrap();
    same_tables_direct_and_through_serve(dir.path(), None, |db, writes| {
        let plan = AtomFetchPlan {
            sets: vec!["cs".into(), "math".into()],
            from: Some(until - chrono::Duration::days(3)),
            until,
            refresh_days: 3,
            accept_skipped: false,
            skip_days: Default::default(),
            writes,
        };
        let h = AtomHarvester::new(&url, Duration::ZERO)
            .unwrap()
            .with_retry_base(Duration::from_millis(1));
        let r = run_atom_fetch(db, &h, &plan, until).unwrap();
        assert!(r.aborted.is_some(), "{r:?}");
        r.writes
    });
    let path = dir.path().join("direct.db");
    assert_eq!(scalar(&path, "SELECT count(*) FROM papers"), 2);
    assert_eq!(
        scalar(
            &path,
            "SELECT count(*) FROM harvests WHERE as_of IS NOT NULL"
        ),
        2
    );
    assert!(scalar(&path, "SELECT count(*) FROM harvests WHERE attempts = 0") > 0);
}

/// An RSS day: through `serve` it leaves every table as a direct fetch
/// does.
#[test]
fn an_rss_fetch_through_serve_leaves_the_tables_a_direct_fetch_leaves() {
    use researcher::rss_fetch::{RssFetchPlan, RssFetcher, run_rss_fetch};
    let dir = short_dir();
    let item = |id: &str| {
        format!(
            r#"<item><title>Paper {id}</title><link>https://arxiv.org/abs/{id}</link>
<description>arXiv:{id}v1 Announce Type: new
Abstract: short</description>
<guid isPermaLink="false">oai:arXiv.org:{id}v1</guid><category>cs.DC</category>
<pubDate>Wed, 02 Dec 2026 00:00:00 -0500</pubDate>
<arxiv:announce_type>new</arxiv:announce_type><dc:creator>A</dc:creator></item>"#
        )
    };
    let rss = format!(
        r#"<?xml version='1.0' encoding='UTF-8'?>
<rss xmlns:arxiv="http://arxiv.org/schemas/atom" xmlns:dc="http://purl.org/dc/elements/1.1/" version="2.0">
<channel><title>cs</title><lastBuildDate>Wed, 02 Dec 2026 05:00:00 +0000</lastBuildDate>
<pubDate>Wed, 02 Dec 2026 00:00:00 -0500</pubDate>{}{}</channel></rss>"#,
        item("2612.00001"),
        item("2612.00002")
    );
    // Only the first paper is enriched over Atom; the second keeps its RSS
    // metadata.
    let atom = atom_feed(&[("2612.00001", "enriched".to_string())]);
    let url = http_server(move |target| {
        if target.contains("id_list") {
            (200, atom.clone())
        } else {
            (200, rss.clone())
        }
    });
    // The second paper's stored submission date is kept: RSS has only an
    // approximate one.
    let stored = researcher::db::PaperUpsert {
        id: "2612.00002".into(),
        datestamp: chrono::NaiveDate::from_ymd_opt(2026, 12, 1).unwrap(),
        submitted: Some("2026-11-20T10:00:00Z".parse().unwrap()),
        submitted_is_fallback: false,
        latest_version: None,
        latest_posted: None,
        categories: vec!["cs.DC".into()],
        title: "Stored".into(),
        authors: "A".into(),
        abstract_text: "B".into(),
        comments: None,
        license: None,
    };
    same_tables_direct_and_through_serve(dir.path(), None, |db, writes| {
        db.upsert_papers(std::slice::from_ref(&stored), chrono::Utc::now())
            .unwrap();
        let fetcher =
            RssFetcher::new(&format!("{url}/rss"), &format!("{url}/api"), Duration::ZERO).unwrap();
        let plan = RssFetchPlan {
            sets: vec!["cs".into()],
            atom_batch_size: 10,
            accept_skipped: false,
            writes,
        };
        run_rss_fetch(db, &fetcher, &plan, chrono::Utc::now())
            .unwrap()
            .writes
    });
    let path = dir.path().join("direct.db");
    assert_eq!(scalar(&path, "SELECT count(*) FROM papers"), 2);
    assert_eq!(scalar(&path, "SELECT count(*) FROM harvests"), 1);
    let kept = "SELECT count(*) FROM papers WHERE submitted LIKE '2026-11-20%'";
    assert_eq!(scalar(&path, kept), 1);
}

/// Two pulls of one producer under two URLs, then the first URL's cursor
/// forgotten: through `serve` this leaves every table as it does directly.
#[test]
fn a_pull_and_a_forget_through_serve_leave_the_tables_a_direct_pull_leaves() {
    use researcher::fetch_write::FetchWriter;
    let dir = short_dir();
    // A pulled paper's `harvested_at` is the producer's: one was deleted
    // there an hour ago.
    let since = chrono::Utc::now() - chrono::Duration::hours(1);
    let (_producer, url) = stream_producer(dir.path(), 1500);
    let producer = dir.path().join("producer.db");
    let deleted = researcher::oai::Record {
        id: "2612.00003".into(),
        datestamp: chrono::NaiveDate::from_ymd_opt(2026, 12, 2).unwrap(),
        sets: vec![],
        metadata: None,
    };
    Db::open(&producer)
        .unwrap()
        .upsert_records(&[deleted], since)
        .unwrap();
    let other = url.replace("127.0.0.1", "localhost");
    // `since` lets the producer's older `harvested_at` through
    // `times_within`; the cursor's `pulled_at` is checked against the run's
    // own start below.
    let start = chrono::Utc::now();
    same_tables_direct_and_through_serve(dir.path(), Some(since), |db, writes| {
        let mut w = FetchWriter::new(writes.clone());
        for source in [&url, &other] {
            let r = researcher::stream::pull_to(db, &mut w, &pull_plan(source, writes.clone()))
                .unwrap();
            assert_eq!(r.to, 1501);
        }
        assert!(w.stream_forget(db, &url).unwrap());
        w.counts()
    });
    let end = chrono::Utc::now();
    let path = dir.path().join("direct.db");
    let served = dir.path().join("serve").join("f.db");
    for db in [&path, &served] {
        let pulled: String = Connection::open(db)
            .unwrap()
            .query_row("SELECT pulled_at FROM stream_cursors", [], |r| r.get(0))
            .unwrap();
        let at = chrono::DateTime::parse_from_rfc3339(&pulled).unwrap();
        let slack = chrono::Duration::seconds(1);
        assert!(
            at >= start - slack && at <= end + slack,
            "{}: pulled_at {pulled} not in {start}..{end}",
            db.display()
        );
    }
    assert_eq!(scalar(&path, "SELECT count(*) FROM papers"), 1500);
    assert_eq!(scalar(&path, "SELECT count(*) FROM stream_cursors"), 1);
    assert_eq!(
        scalar(&path, "SELECT count(*) FROM papers WHERE deleted"),
        1
    );
    let harvested = |path: &Path| -> String {
        Connection::open(path)
            .unwrap()
            .query_row(
                "SELECT group_concat(id || ' ' || harvested_at, ',')
                 FROM (SELECT id, harvested_at FROM papers ORDER BY id)",
                [],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(harvested(&path), harvested(&producer));
    assert_eq!(harvested(&served), harvested(&producer));
}

/// `serve` refuses a fetch write it must not store, as `invalid`, and
/// stores nothing: a `harvests.put` with both or neither of `as_of` and
/// `error`, more than `MAX_ROWS` rows or set days, and a datestamp that is
/// not `YYYY-MM-DD`.
#[test]
fn serve_refuses_a_fetch_write_that_breaks_its_checks() {
    use researcher::write::{MAX_ROWS, PaperRow, RecordRow, StreamRow};
    let dir = short_dir();
    let (path, listener) = fetch_db(dir.path(), None);
    let socket = listener.socket().to_path_buf();
    let at = "2026-12-18T12:00:00Z";
    let record = |id: usize, datestamp: &str| RecordRow {
        id: format!("2612.{id:05}"),
        datestamp: datestamp.into(),
        deleted: false,
        submitted: None,
        latest_version: None,
        latest_posted: None,
        title: Some("T".into()),
        authors: Some("A".into()),
        abstract_text: None,
        comments: None,
        license: None,
        categories: vec!["cs.DC".into()],
    };
    let paper = |id: usize, datestamp: &str| PaperRow {
        id: format!("2612.{id:05}"),
        datestamp: datestamp.into(),
        submitted: None,
        submitted_is_fallback: false,
        latest_version: None,
        latest_posted: None,
        categories: vec!["cs.DC".into()],
        title: "T".into(),
        authors: "A".into(),
        abstract_text: "B".into(),
        comments: None,
        license: None,
    };
    let row = |id: usize| StreamRow {
        id: format!("2612.{id:05}"),
        datestamp: "2026-12-01".into(),
        submitted: None,
        latest_version: None,
        latest_posted: None,
        primary_category: None,
        title: Some("T".into()),
        authors: Some("A".into()),
        abstract_text: None,
        comments: None,
        license: None,
        deleted: 0,
        harvested_at: at.into(),
        categories: vec![],
    };
    let harvest = |as_of: Option<&str>, error: Option<&str>| {
        json!({"set": "cs", "subset": null, "day": "2026-12-01", "records": 1,
               "skipped": 0, "as_of": as_of, "error": error, "at": at})
    };
    let over = MAX_ROWS + 1;
    let refused = [
        ("harvests.put", harvest(Some(at), Some("x"))),
        ("harvests.put", harvest(None, None)),
        (
            "papers.upsert_records",
            json!({"records": (0..over).map(|i| record(i, "2026-12-01")).collect::<Vec<_>>(),
                   "at": at}),
        ),
        (
            "papers.upsert_records",
            json!({"records": [record(1, "2026-12-1")], "at": at}),
        ),
        (
            "papers.upsert",
            json!({"papers": (0..over).map(|i| paper(i, "2026-12-01")).collect::<Vec<_>>(),
                   "at": at}),
        ),
        (
            "papers.upsert",
            json!({"papers": [paper(1, "2026-13-01")], "at": at}),
        ),
        (
            "stream.apply",
            json!({"source": "http://p", "papers": (0..over).map(row).collect::<Vec<_>>(),
                   "end": null, "at": at}),
        ),
        (
            "harvests.not_attempted",
            json!({"sets": ["cs", "math"], "days": (0..(MAX_ROWS / 2 + 1))
                       .map(|d| (chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap()
                                 + chrono::Duration::days(d as i64)).to_string())
                       .collect::<Vec<_>>(),
                   "error": "not attempted", "at": at}),
        ),
    ];
    for (n, (op, args)) in refused.into_iter().enumerate() {
        let reply = send_op(&socket, &id(n as u32 + 1), op, args);
        assert_eq!(kind_of(&reply), Some("invalid"), "{op} {n}: {reply:?}");
    }
    for t in ["papers", "harvests", "harvest_subsets", "stream_cursors"] {
        assert_eq!(
            scalar(&path, &format!("SELECT count(*) FROM {t}")),
            0,
            "{t}"
        );
    }
    // The same requests within the limits are written: the checks above
    // refused them for the reason named, not for their form.
    let ok = [
        ("harvests.put", harvest(Some(at), None)),
        ("harvests.put", harvest(None, Some("x"))),
        (
            "papers.upsert_records",
            json!({"records": (0..MAX_ROWS).map(|i| record(i, "2026-12-01")).collect::<Vec<_>>(),
                   "at": at}),
        ),
        (
            "papers.upsert",
            json!({"papers": [paper(1, "2026-12-01")], "at": at}),
        ),
        (
            "stream.apply",
            json!({"source": "http://p", "papers": (0..MAX_ROWS).map(row).collect::<Vec<_>>(),
                   "end": null, "at": at}),
        ),
        (
            "harvests.not_attempted",
            json!({"sets": ["cs", "math"], "days": (0..(MAX_ROWS / 2))
                       .map(|d| (chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap()
                                 + chrono::Duration::days(d as i64)).to_string())
                       .collect::<Vec<_>>(),
                   "error": "not attempted", "at": at}),
        ),
    ];
    for (n, (op, args)) in ok.into_iter().enumerate() {
        let reply = send_op(&socket, &id(n as u32 + 100), op, args);
        assert!(reply.ok, "{op} {n}: {reply:?}");
    }
}

/// A `harvests.put` that `serve` refuses fails the day, for OAI-PMH and
/// Atom, and fails an RSS fetch: no day is reported complete and no row
/// says it is.
#[test]
fn a_refused_harvest_row_fails_the_day_for_each_source() {
    use chrono::{NaiveDate, Utc};
    use researcher::atom_fetch::{AtomFetchPlan, AtomHarvester, run_atom_fetch};
    use researcher::harvest::{FetchPlan, Harvester, run_fetch};
    use researcher::rss_fetch::{RssFetchPlan, RssFetcher, run_rss_fetch};
    let refuse = || {
        hook_on("harvests.put", |_| {
            Err(sqlite_error(rusqlite::ffi::SQLITE_CONSTRAINT))
        })
    };
    let day = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();

    // OAI-PMH.
    let dir = short_dir();
    let (path, listener) = fetch_db(dir.path(), Some(refuse()));
    let page = oai_page(&["2612.00001"]);
    let url = http_server(move |_| (200, page.clone()));
    let mut db = Db::open(&path).unwrap();
    db.store_listed_sets(&url, &["cs".to_string()], Utc::now())
        .unwrap();
    let plan = FetchPlan {
        sets: vec!["cs".into()],
        from: Some(day),
        until: day,
        refresh_days: 3,
        accept_skipped: false,
        writes: via(listener.socket().to_path_buf()),
    };
    let r = run_fetch(
        &mut db,
        &Harvester::new(&url, Duration::ZERO).unwrap(),
        &plan,
        day,
    )
    .unwrap();
    assert_eq!(r.incomplete.len(), 1, "{r:?}");
    assert!(r.completed.is_empty(), "{r:?}");
    assert_eq!(harvest_of(&path, "cs", "2026-12-01"), None);
    drop(listener);

    // Atom.
    let dir = short_dir();
    let (path, listener) = fetch_db(dir.path(), Some(refuse()));
    let feed = atom_feed(&[("2612.00001", "one".to_string())]);
    let url = http_server(move |_| (200, feed.clone()));
    let mut db = Db::open(&path).unwrap();
    let plan = AtomFetchPlan {
        sets: vec!["cs".into()],
        from: Some(day),
        until: day,
        refresh_days: 3,
        accept_skipped: false,
        skip_days: Default::default(),
        writes: via(listener.socket().to_path_buf()),
    };
    let h = AtomHarvester::new(&url, Duration::ZERO).unwrap();
    let r = run_atom_fetch(&mut db, &h, &plan, day).unwrap();
    assert_eq!(r.incomplete.len(), 1, "{r:?}");
    assert_eq!(harvest_of(&path, "cs", "2026-12-01"), None);
    drop(listener);

    // RSS.
    let dir = short_dir();
    let (path, listener) = fetch_db(dir.path(), Some(refuse()));
    let rss = r#"<?xml version='1.0' encoding='UTF-8'?>
<rss xmlns:arxiv="http://arxiv.org/schemas/atom" xmlns:dc="http://purl.org/dc/elements/1.1/" version="2.0">
<channel><title>cs</title><lastBuildDate>Wed, 02 Dec 2026 05:00:00 +0000</lastBuildDate>
<pubDate>Wed, 02 Dec 2026 00:00:00 -0500</pubDate><item><title>Paper</title>
<link>https://arxiv.org/abs/2612.00001</link><description>arXiv:2612.00001v1 Announce Type: new
Abstract: short</description><guid isPermaLink="false">oai:arXiv.org:2612.00001v1</guid>
<category>cs.DC</category><pubDate>Wed, 02 Dec 2026 00:00:00 -0500</pubDate>
<arxiv:announce_type>new</arxiv:announce_type><dc:creator>A</dc:creator></item></channel></rss>"#;
    let atom = atom_feed(&[("2612.00001", "one".to_string())]);
    let url = http_server(move |target| {
        if target.contains("id_list") {
            (200, atom.clone())
        } else {
            (200, rss.to_string())
        }
    });
    let mut db = Db::open(&path).unwrap();
    let fetcher =
        RssFetcher::new(&format!("{url}/rss"), &format!("{url}/api"), Duration::ZERO).unwrap();
    let plan = RssFetchPlan {
        sets: vec!["cs".into()],
        atom_batch_size: 10,
        accept_skipped: false,
        writes: via(listener.socket().to_path_buf()),
    };
    let e = run_rss_fetch(&mut db, &fetcher, &plan, Utc::now()).unwrap_err();
    assert!(format!("{e:#}").contains("harvests.put"), "{e:#}");
    assert_eq!(scalar(&path, "SELECT count(*) FROM harvests"), 0);
}

/// A reply whose `written` is not the number of rows sent fails the write,
/// for each operation that answers `written`.
#[test]
fn a_reply_with_the_wrong_written_fails_the_write() {
    use chrono::{NaiveDate, Utc};
    use researcher::db::PaperUpsert;
    use researcher::fetch_write::FetchWriter;
    let dir = short_dir();
    let path = dir.path().join("f.db");
    let socket = socket_of_new(&path);
    // Parses the request as `serve` does, and answers one row fewer than
    // it was sent.
    let _fake = fake_serve(&socket, |req| {
        let args = &req["args"];
        let n = ["records", "papers", "sets"]
            .iter()
            .find_map(|k| args[k].as_array().map(Vec::len))
            .expect("rows");
        assert_eq!(req["v"], PROTOCOL);
        Some(format!(
            r#"{{"ok":true,"result":{{"written":{}}}}}"#,
            n.saturating_sub(1)
        ))
    });
    let mut db = Db::open(&path).unwrap();
    let mut w = FetchWriter::new(via(socket));
    let paper = PaperUpsert {
        id: "2612.00001".into(),
        datestamp: NaiveDate::from_ymd_opt(2026, 12, 1).unwrap(),
        submitted: None,
        submitted_is_fallback: false,
        latest_version: None,
        latest_posted: None,
        categories: vec!["cs.DC".into()],
        title: "T".into(),
        authors: "A".into(),
        abstract_text: "B".into(),
        comments: None,
        license: None,
    };
    let e = w.upsert_papers(&mut db, &[paper], Utc::now()).unwrap_err();
    assert!(format!("{e:#}").contains("for 1 rows"), "{e:#}");
    let e = w
        .store_listed_sets(
            &mut db,
            "http://x",
            &["cs".into(), "math".into()],
            Utc::now(),
        )
        .unwrap_err();
    assert!(format!("{e:#}").contains("for 2 rows"), "{e:#}");
}

/// `fetch` on the command line writes through the `serve` listening on its
/// database, and directly with `RESEARCHER_WRITES=direct`.
#[test]
fn the_fetch_command_writes_through_serve() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = short_dir();
    let (_producer, url) = stream_producer(dir.path(), 10);
    let sub = dir.path().join("consumer");
    std::fs::create_dir(&sub).unwrap();
    let applied = std::sync::Arc::new(AtomicUsize::new(0));
    let hook = {
        let applied = applied.clone();
        hook_on("stream.apply", move |_| {
            applied.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    };
    let (path, _listener) = fetch_db(&sub, Some(hook));
    succeeded(
        &researcher(&path)
            .args(["fetch", "--from", &url])
            .output()
            .unwrap(),
    );
    assert_eq!(applied.load(Ordering::SeqCst), 1);
    assert_eq!(scalar(&path, "SELECT count(*) FROM papers"), 10);

    succeeded(
        &researcher(&path)
            .args(["fetch", "--from", &url, "--restart"])
            .env(researcher::write::WRITES_ENV, "direct")
            .output()
            .unwrap(),
    );
    assert_eq!(applied.load(Ordering::SeqCst), 1);
    assert_eq!(stream_cursor(&path, &url), Some(10));
}

/// A refused write of the papers on the whole set's first page is the
/// probe's failure: it is logged as one, and the subsets are requested.
#[test]
fn a_refused_write_of_the_probe_page_is_logged_and_the_subsets_are_requested() {
    use chrono::{NaiveDate, Utc};
    use researcher::harvest::{FetchPlan, Harvester, run_fetch};
    let dir = short_dir();
    // The probe's write is the first; the subsets' are let through.
    let hook = hook_on("papers.upsert_records", |n| match n {
        0 => Err(sqlite_error(rusqlite::ffi::SQLITE_CONSTRAINT)),
        _ => Ok(()),
    });
    let (path, listener) = fetch_db(dir.path(), Some(hook));
    let page = oai_page(&["2612.00001"]);
    let url = http_server(move |_| (200, page.clone()));
    let mut db = Db::open(&path).unwrap();
    db.store_listed_sets(
        &url,
        &["cs".to_string(), "cs:cs:AI".to_string()],
        Utc::now(),
    )
    .unwrap();
    let day = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
    let plan = FetchPlan {
        sets: vec!["cs".into()],
        from: Some(day),
        until: day,
        refresh_days: 3,
        accept_skipped: false,
        writes: via(listener.socket().to_path_buf()),
    };
    let h = Harvester::new(&url, Duration::ZERO).unwrap();
    let (r, log) = logged(|| run_fetch(&mut db, &h, &plan, day));
    let r = r.unwrap();
    assert!(
        log.contains("first page of the whole set failed; requesting the subsets"),
        "{log}"
    );
    assert!(log.contains("refused by the test"), "{log}");
    assert_eq!(r.completed, [("cs".to_string(), day)], "{r:?}");
    assert_eq!(
        scalar(
            &path,
            "SELECT count(*) FROM harvest_subsets WHERE subset = 'cs:cs:AI'"
        ),
        1
    );
}
