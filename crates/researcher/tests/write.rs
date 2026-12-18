//! The judge's verdicts written through `serve`'s write socket
//! (docs/design-write-api.md), against a fake model server.

use researcher::db::{Db, SCHEMA_VERSION};
use researcher::judge::{self, JudgePlan, JudgeReport, Prompt, Scope, Server};
use researcher::write::{Listener, PROTOCOL, Reply, Target};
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

#[test]
fn a_judge_run_writes_its_verdicts_through_serve() {
    let dir = short_dir();
    let db = judge_db(dir.path(), 100);
    let listener = Listener::start(&db).unwrap().expect("no other serve");
    let base = fake_model(Duration::ZERO, 0);
    let r = judge(&db, &base, &plan(Target::Serve(socket_of(&db)), 4));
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

/// Send one raw request line to the socket and read the reply.
fn send_raw(socket: &Path, line: &str) -> Reply {
    let mut s = UnixStream::connect(socket).unwrap();
    s.write_all(line.as_bytes()).unwrap();
    s.write_all(b"\n").unwrap();
    let mut reply = String::new();
    BufReader::new(s).read_line(&mut reply).unwrap();
    serde_json::from_str(&reply).unwrap()
}

fn one_row_request(schema: i64) -> String {
    json!({"v": PROTOCOL, "schema": schema, "judgements": [{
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
    let r = judge(&db, &base, &plan(Target::Serve(socket_of(&db)), 4));
    assert_eq!((r.via_serve, r.direct), (0, 100));
    assert_eq!(verdicts(&db), 100);
}

#[test]
fn a_judge_run_whose_serve_stops_partway_keeps_every_verdict() {
    let dir = short_dir();
    let n = 400;
    let db = judge_db(dir.path(), n);
    let listener = Listener::start(&db).unwrap().unwrap();
    let base = fake_model(Duration::from_millis(2), 0);
    // Stop serve once it has written its first batch.
    let stopper = std::thread::spawn(move || {
        while listener.written() == 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
        listener.stop();
    });
    let r = judge(&db, &base, &plan(Target::Serve(socket_of(&db)), 4));
    stopper.join().unwrap();
    assert!(r.via_serve > 0, "{r:?}");
    assert!(r.direct > 0, "{r:?}");
    assert_eq!(r.via_serve + r.direct, n);
    // After the batch that fell back (at most 64 rows), each verdict is
    // written as it arrives.
    assert!(r.direct_writes + 63 >= r.direct, "{r:?}");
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
    let r = judge(&db, &base, &plan(Target::Serve(socket_of(&db)), 1));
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
        &format!("\"v\":{PROTOCOL}"),
        &format!("\"v\":{}", PROTOCOL + 1),
        1,
    );
    let reply = send_raw(listener.socket(), &unknown);
    assert_eq!((reply.ok, reply.kind.as_deref()), (false, Some("invalid")));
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
        &plan(Target::Serve(socket_of(&db)), 2),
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
            Target::Serve(socket_of(&db))
        } else {
            Target::Direct
        };
        let r = judge_within(&db, &base, plan(target, 2))
            .unwrap_or_else(|| panic!("serve {serve}: run_judge did not return in 20 s"));
        let e = r.expect_err("a failed write is an error");
        assert!(format!("{e:#}").contains("disk full"), "{e:#}");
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

/// A `serve` that was killed leaves its socket file behind, so the judge
/// gets ECONNREFUSED. That is the same as no serve: direct writes, logged
/// at info level and not as a warning.
#[test]
fn a_stale_socket_file_gives_direct_writes_at_info_level() {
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

    let dir = short_dir();
    let db = judge_db(dir.path(), 20);
    let socket = socket_of(&db);
    // Bind and drop: the file stays and nothing listens on it.
    drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
    assert!(socket.exists());

    let base = fake_model(Duration::ZERO, 0);
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let r = tracing::subscriber::with_default(subscriber, || {
        judge(&db, &base, &plan(Target::Serve(socket.clone()), 1))
    });
    assert_eq!((r.via_serve, r.direct), (0, 20), "{r:?}");
    assert_eq!(verdicts(&db), 20);
    let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(
        text.contains("INFO") && text.contains("no serve to take the verdicts"),
        "{text}"
    );
    assert!(!text.contains("WARN"), "{text}");
}
