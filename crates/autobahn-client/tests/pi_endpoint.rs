//! How pi behaves against an endpoint that holds a streaming request or ends
//! a 200 stream with an SSE `error` event (`docs/inference-gateway.md`, A1
//! items 4 and 7, A5, and task 5, AB-84).
//!
//! The stub is a raw HTTP/1.1 server so the test controls every byte and
//! every pause. For most scripts it answers `POST /v1/chat/completions` with
//! 200 and SSE headers at once, then follows the script (comment pings while
//! it holds, then content or an `error` event). `Ending::Status` instead
//! sends that status with a JSON body and no stream. The stub records when
//! each request arrived and whether the client closed the connection before
//! the script finished.
//!
//! Each test runs the real `pi` from PATH with its own agent directory
//! (`PI_CODING_AGENT_DIR`) holding a `models.json` that points one model at
//! the stub, and skips with a printed reason when `pi` is not on PATH. The
//! full-scale tests run for about 15.5 and 5 minutes, so they are
//! `#[ignore]`d:
//!
//! ```text
//! cargo test -p autobahn-client --test pi_endpoint -- --ignored --nocapture
//! ```

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const MODEL: &str = "stub-model";
const PROVIDER: &str = "stub";

/// What the stub sends after the response headers.
#[derive(Clone)]
struct Script {
    /// Send `: ping` every this often while holding; `None` holds silently.
    ping_every: Option<Duration>,
    /// How long to hold before `ending`.
    hold: Duration,
    ending: Ending,
}

#[derive(Clone)]
enum Ending {
    /// A content chunk, a `finish_reason: "stop"` chunk, then `[DONE]`.
    Content(String),
    /// A content chunk with this text, then the error event.
    PartialThenError(String, Value),
    /// The error event as llama-server writes it in an OpenAI-compatible
    /// stream: `data: {"error": {...}}`, then the connection closes.
    Error(Value),
    /// No stream: this status with `Retry-After: 1` and the JSON body, as
    /// the endpoint answers a request that waited too long (A1 item 4).
    /// `hold` and `ping_every` are not used.
    Status(u16, Value),
}

#[derive(Debug, Clone, Default)]
struct RequestLog {
    /// Time from the stub's start to the request's arrival.
    arrived: Duration,
    /// Time from the stub's start to the client closing the connection
    /// before the script finished; `None` if it did not.
    client_closed: Option<Duration>,
    /// Whether the script ran to its end.
    finished: bool,
    /// The request's headers as they arrived, in order; undici sends the
    /// names lower-cased.
    headers: Vec<(String, String)>,
}

struct Stub {
    url: String,
    log: Arc<Mutex<Vec<RequestLog>>>,
    start: Instant,
}

impl Stub {
    /// A running stub; `script(n)` is the script for the n-th chat request,
    /// counting from 0.
    async fn start(script: impl Fn(usize) -> Script + Send + Sync + 'static) -> Stub {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let log = Arc::new(Mutex::new(Vec::new()));
        let start = Instant::now();
        let script = Arc::new(script);
        let l = log.clone();
        tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else {
                    return;
                };
                let (l, script) = (l.clone(), script.clone());
                tokio::spawn(async move { serve(sock, l, start, &*script).await });
            }
        });
        Stub { url, log, start }
    }

    fn requests(&self) -> Vec<RequestLog> {
        self.log.lock().unwrap().clone()
    }
}

/// Read one request's head and body. Returns the request line and the
/// request headers, or `None` if the client closed first.
async fn read_request(sock: &mut TcpStream) -> Option<(String, Vec<(String, String)>)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        let n = sock.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let len: usize = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse().ok())?
        })
        .unwrap_or(0);
    while buf.len() < head_end + len {
        let n = sock.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let headers = head
        .lines()
        .skip(1)
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    Some((head.lines().next().unwrap_or_default().to_string(), headers))
}

fn chunk(delta: Value, finish: Value) -> String {
    let c = json!({
        "id": "chatcmpl-stub",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": MODEL,
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
    });
    format!("data: {c}\n\n")
}

async fn serve(
    mut sock: TcpStream,
    log: Arc<Mutex<Vec<RequestLog>>>,
    start: Instant,
    script: &(dyn Fn(usize) -> Script + Send + Sync),
) {
    let Some((line, headers)) = read_request(&mut sock).await else {
        return;
    };
    if !line.starts_with("POST ") || !line.contains("/chat/completions") {
        let _ = sock
            .write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
            .await;
        return;
    }
    let (n, s) = {
        let mut log = log.lock().unwrap();
        log.push(RequestLog {
            arrived: start.elapsed(),
            headers,
            ..Default::default()
        });
        (log.len() - 1, script(log.len() - 1))
    };
    let (mut rd, mut wr) = sock.into_split();
    // The client sends nothing more on this connection, so a read returns
    // only when it closes.
    let (closed_tx, mut closed_rx) = tokio::sync::oneshot::channel::<Duration>();
    tokio::spawn(async move {
        let mut b = [0u8; 64];
        while let Ok(k) = rd.read(&mut b).await {
            if k == 0 {
                break;
            }
        }
        let _ = closed_tx.send(start.elapsed());
    });
    // No content-length and no chunked encoding: the body ends when the
    // connection closes, which HTTP/1.1 allows (RFC 9112, section 6.3).
    let mut head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n".to_string();
    let mut hold = s.hold;
    let mut out: Vec<String> = Vec::new();
    match &s.ending {
        Ending::Content(text) => {
            out.push(chunk(
                json!({"role": "assistant", "content": text}),
                Value::Null,
            ));
            out.push(chunk(json!({}), json!("stop")));
            out.push("data: [DONE]\n\n".into());
        }
        Ending::PartialThenError(text, err) => {
            out.push(chunk(
                json!({"role": "assistant", "content": text}),
                Value::Null,
            ));
            out.push(format!("data: {}\n\n", json!({ "error": err })));
        }
        Ending::Error(err) => out.push(format!("data: {}\n\n", json!({ "error": err }))),
        Ending::Status(code, body) => {
            let body = body.to_string();
            head = format!(
                "HTTP/1.1 {code} Status\r\ncontent-type: application/json\r\nretry-after: 1\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            hold = Duration::ZERO;
        }
    }
    let run = async {
        wr.write_all(head.as_bytes()).await?;
        wr.flush().await?;
        let held = Instant::now();
        while held.elapsed() < hold {
            let left = hold - held.elapsed();
            match s.ping_every {
                Some(p) => {
                    tokio::time::sleep(p.min(left)).await;
                    if held.elapsed() < hold {
                        wr.write_all(b": ping\n\n").await?;
                        wr.flush().await?;
                    }
                }
                None => tokio::time::sleep(left).await,
            }
        }
        for o in &out {
            wr.write_all(o.as_bytes()).await?;
        }
        wr.flush().await?;
        wr.shutdown().await
    };
    let finished = tokio::select! {
        r = run => r.is_ok(),
        at = &mut closed_rx => {
            log.lock().unwrap()[n].client_closed = at.ok();
            false
        }
    };
    log.lock().unwrap()[n].finished = finished;
}

/// `pi` on PATH, or `None` after printing why the test is skipped. A `pi`
/// whose `--version` does not print a version (another program of that
/// name) is skipped too; a version other than 1.5.x, the one the results in
/// `docs/inference-gateway.md` were measured with, gets a printed warning.
fn pi_or_skip() -> Option<PathBuf> {
    let Some(path) = std::env::var_os("PATH") else {
        eprintln!("skipped: PATH is not set");
        return None;
    };
    let Some(pi) = std::env::split_paths(&path)
        .map(|d| d.join("pi"))
        .find(|p| p.is_file())
    else {
        eprintln!("skipped: `pi` is not on PATH");
        return None;
    };
    // Node writes a compile cache under TMPDIR, and pi may create its agent
    // directory; keep both in a directory removed after the call.
    let dir = tempfile::tempdir().unwrap();
    let version = std::process::Command::new(&pi)
        .arg("--version")
        .env("PI_CODING_AGENT_DIR", dir.path().join("agent"))
        .env("PI_OFFLINE", "1")
        .env("TMPDIR", dir.path())
        .stdin(Stdio::null())
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    let is_version = !version.is_empty()
        && version.split('.').count() == 3
        && version.split('.').all(|p| p.parse::<u32>().is_ok());
    if !is_version {
        eprintln!(
            "skipped: {} --version printed {version:?}, not a version",
            pi.display()
        );
        return None;
    }
    if !version.starts_with("1.5.") {
        eprintln!("warning: pi {version}; the recorded results are for pi 1.5.0");
    }
    Some(pi)
}

/// Proxy variables pi reads: undici's `EnvHttpProxyAgent` reads the HTTP
/// and HTTPS ones, and pi-ai's `node-http-proxy.js` also reads `ALL_PROXY`.
/// A proxy in the test's environment would send pi's requests to it instead
/// of the stub, so each pi run removes them.
const PROXY_VARS: [&str; 6] = [
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
];

struct PiRun {
    status: std::process::ExitStatus,
    elapsed: Duration,
    version: String,
    /// stdout of `--mode json`, one JSON event per line.
    events: Vec<Value>,
    stderr: String,
    /// The session JSONL pi wrote, one entry per line.
    session: Vec<Value>,
}

impl PiRun {
    fn events_of(&self, ty: &str) -> Vec<&Value> {
        self.events.iter().filter(|e| e["type"] == ty).collect()
    }

    fn assistant_messages(&self) -> Vec<&Value> {
        self.session
            .iter()
            .filter(|e| e["type"] == "message" && e["message"]["role"] == "assistant")
            .map(|e| &e["message"])
            .collect()
    }
}

fn jsonl_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() {
            jsonl_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "jsonl") {
            out.push(p);
        }
    }
}

/// The `models.json` provider entry of a run: one model at the stub. With
/// `headers` given, the entry is A2's: they are merged in and the api key is
/// read from `AUTOBAHN_GATEWAY_TOKEN`, which the caller sets.
fn provider_entry(stub: &Stub, headers: Option<&Value>) -> Value {
    let mut entry = json!({
        "api": "openai-completions",
        "baseUrl": stub.url,
        "apiKey": "stub",
        "models": [{"id": MODEL, "contextWindow": 32768, "maxTokens": 1024}],
    });
    if let Some(h) = headers {
        entry["headers"] = h.clone();
        entry["apiKey"] = json!("${AUTOBAHN_GATEWAY_TOKEN}");
    }
    entry
}

/// Run `pi -p --mode json` once against `stub` with the dispatch worker's
/// flags (`config.rs`'s example pi command) plus `--offline` (no startup
/// network calls) and `--no-tools`, and `settings` as the agent directory's
/// `settings.json`.
async fn run_pi(pi: &Path, stub: &Stub, settings: Value) -> PiRun {
    run_pi_mode_with(pi, stub, settings, "json", None, &[]).await
}

/// As `run_pi`, with `--mode <mode>`; dispatch runs pi in the default
/// `text` mode, where `events` is empty.
async fn run_pi_mode(pi: &Path, stub: &Stub, settings: Value, mode: &str) -> PiRun {
    run_pi_mode_with(pi, stub, settings, mode, None, &[]).await
}

/// As `run_pi_mode`, with `headers` set on the `models.json` provider
/// entry and each entry of `extra_env` set (`None` removes) in the pi
/// process's environment.
async fn run_pi_mode_with(
    pi: &Path,
    stub: &Stub,
    settings: Value,
    mode: &str,
    headers: Option<&Value>,
    extra_env: &[(&str, Option<&str>)],
) -> PiRun {
    let dir = tempfile::tempdir().unwrap();
    let agent = dir.path().join("agent");
    let sessions = dir.path().join("sessions");
    let work = dir.path().join("work");
    // Node writes its compile cache under TMPDIR; keep it in this run's
    // directory so it is removed with it.
    let tmp = dir.path().join("tmp");
    for d in [&agent, &sessions, &work, &tmp] {
        std::fs::create_dir_all(d).unwrap();
    }
    let models = json!({
        "providers": {
            PROVIDER: provider_entry(stub, headers),
        }
    });
    std::fs::write(agent.join("models.json"), models.to_string()).unwrap();
    std::fs::write(agent.join("settings.json"), settings.to_string()).unwrap();

    let version = std::process::Command::new(pi)
        .arg("--version")
        .env("PI_CODING_AGENT_DIR", &agent)
        .env("PI_OFFLINE", "1")
        .env("TMPDIR", &tmp)
        .stdin(Stdio::null())
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();

    let started = Instant::now();
    let mut cmd = tokio::process::Command::new(pi);
    for v in PROXY_VARS {
        cmd.env_remove(v);
    }
    for (k, v) in extra_env {
        match v {
            Some(v) => {
                cmd.env(k, v);
            }
            None => {
                cmd.env_remove(k);
            }
        }
    }
    let out = cmd
        .args([
            "-p",
            "--mode",
            mode,
            "--offline",
            "--no-skills",
            "--no-extensions",
            "--no-mcp",
            "--no-prompt-templates",
            "--no-context-files",
            "--no-tools",
            "--session-dir",
        ])
        .arg(&sessions)
        .args([
            "--model",
            &format!("{PROVIDER}/{MODEL}"),
            "Reply with one word.",
        ])
        .current_dir(&work)
        .env("PI_CODING_AGENT_DIR", &agent)
        .env("TMPDIR", &tmp)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .expect("running pi");
    let elapsed = started.elapsed();

    let mut files = Vec::new();
    jsonl_files(&sessions, &mut files);
    let session = files
        .iter()
        .flat_map(|f| {
            std::fs::read_to_string(f)
                .unwrap()
                .lines()
                .filter_map(|l| serde_json::from_str(l).ok())
                .collect::<Vec<Value>>()
        })
        .collect();
    PiRun {
        status: out.status,
        elapsed,
        version,
        events: String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect(),
        stderr: String::from_utf8_lossy(&out.stderr).to_string(),
        session,
    }
}

/// Print what the run did, for the record in `docs/inference-gateway.md`.
fn report(name: &str, stub: &Stub, run: &PiRun) {
    eprintln!("== {name}: pi {}", run.version);
    eprintln!(
        "exit {:?} after {:.1} s",
        run.status.code(),
        run.elapsed.as_secs_f64()
    );
    for (i, r) in stub.requests().iter().enumerate() {
        eprintln!(
            "request {i}: arrived {:.1} s, client closed {:?}, finished {}",
            r.arrived.as_secs_f64(),
            r.client_closed.map(|d| format!("{:.1} s", d.as_secs_f64())),
            r.finished
        );
    }
    for e in &run.events {
        let ty = e["type"].as_str().unwrap_or_default();
        if ty.starts_with("auto_retry") {
            eprintln!("event: {e}");
        }
    }
    for m in run.assistant_messages() {
        eprintln!(
            "session assistant message: stopReason {} errorMessage {} content {}",
            m["stopReason"], m["errorMessage"], m["content"]
        );
    }
    if !run.stderr.trim().is_empty() {
        eprintln!("stderr: {}", run.stderr.trim());
    }
    let _ = stub.start;
}

fn llama_error(code: u16, message: &str, ty: &str) -> Value {
    json!({"code": code, "message": message, "type": ty})
}

fn content(hold: Duration, ping_every: Option<Duration>) -> Script {
    Script {
        ping_every,
        hold,
        ending: Ending::Content("done".into()),
    }
}

// ---------------------------------------------------------------------------
// Request timeout while a request is held (A5)
// ---------------------------------------------------------------------------

/// The A5 reading at full scale: with pi's defaults (`httpIdleTimeoutMs`
/// 300,000 and `retry.provider.timeoutMs` defaulting to it), a request whose
/// headers arrive at once and which then gets a comment line every 30 s for
/// 930 s (past a `long_hold_s` of 900) completes on its first attempt.
/// Mutation: set `ping_every` to `None`; pi closes the request at 300 s and
/// the test fails (`a_silent_hold_ends_at_the_idle_timeout` is that run).
#[tokio::test]
#[ignore = "runs for more than 15 minutes; run by hand with --ignored"]
async fn pi_waits_through_a_pinged_hold_longer_than_its_timeouts() {
    let Some(pi) = pi_or_skip() else { return };
    let stub =
        Stub::start(|_| content(Duration::from_secs(930), Some(Duration::from_secs(30)))).await;
    let run = run_pi(&pi, &stub, json!({})).await;
    report("pinged 930 s hold, pi defaults", &stub, &run);
    let reqs = stub.requests();
    assert_eq!(reqs.len(), 1, "pi retried: {reqs:?}");
    assert!(
        reqs[0].finished && reqs[0].client_closed.is_none(),
        "{reqs:?}"
    );
    assert!(run.status.success(), "{}", run.stderr);
    assert!(run.elapsed >= Duration::from_secs(930));
    assert!(run.events_of("auto_retry_start").is_empty());
    let msgs = run.assistant_messages();
    assert_eq!(msgs.last().unwrap()["stopReason"], "stop");
}

/// Control for the test above, with the comment lines dropped: the first
/// request is held silently for 420 s, and pi closes it at its 300 s idle
/// timeout and retries. Later requests answer at once, so the run ends after
/// one retry instead of four silent holds.
#[tokio::test]
#[ignore = "runs for more than 5 minutes; run by hand with --ignored"]
async fn a_silent_hold_ends_at_the_idle_timeout() {
    let Some(pi) = pi_or_skip() else { return };
    let stub = Stub::start(|n| {
        content(
            if n == 0 {
                Duration::from_secs(420)
            } else {
                Duration::ZERO
            },
            None,
        )
    })
    .await;
    let run = run_pi(&pi, &stub, json!({})).await;
    report("silent 420 s hold, pi defaults", &stub, &run);
    let reqs = stub.requests();
    let closed = reqs[0]
        .client_closed
        .expect("pi kept the silent request open");
    let held = closed - reqs[0].arrived;
    assert!(
        (Duration::from_secs(295)..Duration::from_secs(320)).contains(&held),
        "closed after {held:?}"
    );
    let starts = run.events_of("auto_retry_start");
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0]["errorMessage"], "terminated");
    assert!(reqs.len() == 2 && reqs[1].finished, "{reqs:?}");
}

/// Settings for the scaled-down tests: both timeouts 10 s. Each is set, so
/// the tests do not depend on `retry.provider.timeoutMs` defaulting to
/// `httpIdleTimeoutMs`.
fn ten_second_timeouts() -> Value {
    json!({"httpIdleTimeoutMs": 10_000, "retry": {"provider": {"timeoutMs": 10_000}}})
}

/// The same reading scaled down so it runs with the gates: the timeouts and
/// the hold at about a thirtieth (both timeouts 10 s, a 31 s hold), the ping
/// interval at a tenth (every 3 s). If either
/// timeout bounded the whole request, pi would close it at 10 s.
/// Mutation: set `ping_every` to `None`; pi closes each request about 10 s
/// after its headers with `errorMessage: "terminated"`, retries 3 times and
/// the test fails.
#[tokio::test]
async fn pi_waits_through_a_pinged_hold_scaled_down() {
    let Some(pi) = pi_or_skip() else { return };
    let stub =
        Stub::start(|_| content(Duration::from_secs(31), Some(Duration::from_secs(3)))).await;
    let run = run_pi(&pi, &stub, ten_second_timeouts()).await;
    report("pinged 31 s hold, idle timeout 10 s", &stub, &run);
    let reqs = stub.requests();
    assert_eq!(reqs.len(), 1, "pi retried: {reqs:?}");
    assert!(
        reqs[0].finished && reqs[0].client_closed.is_none(),
        "{reqs:?}"
    );
    assert!(run.status.success(), "{}", run.stderr);
    assert_eq!(
        run.assistant_messages().last().unwrap()["stopReason"],
        "stop"
    );
}

/// Control for the scaled test: the same settings with a silent first
/// request, which pi closes about 10 s after its headers.
#[tokio::test]
async fn a_silent_hold_ends_at_the_idle_timeout_scaled_down() {
    let Some(pi) = pi_or_skip() else { return };
    let stub = Stub::start(|n| {
        content(
            if n == 0 {
                Duration::from_secs(31)
            } else {
                Duration::ZERO
            },
            None,
        )
    })
    .await;
    let run = run_pi(&pi, &stub, ten_second_timeouts()).await;
    report("silent 31 s hold, idle timeout 10 s", &stub, &run);
    let reqs = stub.requests();
    let closed = reqs[0]
        .client_closed
        .expect("pi kept the silent request open");
    let held = closed - reqs[0].arrived;
    assert!(
        (Duration::from_secs(9)..Duration::from_secs(15)).contains(&held),
        "closed after {held:?}"
    );
    let starts = run.events_of("auto_retry_start");
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0]["errorMessage"], "terminated");
    assert!(reqs.len() == 2 && reqs[1].finished, "{reqs:?}");
}

// ---------------------------------------------------------------------------
// SSE `error` event inside a 200 stream (A1 item 7)
// ---------------------------------------------------------------------------

/// Settings that keep the retry backoff short; the retry count and the
/// decision to retry are pi's defaults.
fn fast_retry() -> Value {
    json!({"retry": {"baseDelayMs": 100}})
}

/// One pi run in each mode against a fresh stub serving `script` to every
/// request: `--mode json` for the retry events, and the default text mode
/// that dispatch uses for the exit status and the session JSONL it uploads.
struct BothRuns {
    json: PiRun,
    json_requests: usize,
    /// When each request of the `--mode json` run arrived at the stub.
    json_arrivals: Vec<Duration>,
    text: PiRun,
    text_requests: usize,
}

async fn run_both(pi: &Path, name: &str, script: Script) -> BothRuns {
    let s = script.clone();
    let stub = Stub::start(move |_| s.clone()).await;
    let json = run_pi(pi, &stub, fast_retry()).await;
    report(&format!("{name}, --mode json"), &stub, &json);
    let json_arrivals: Vec<Duration> = stub.requests().iter().map(|r| r.arrived).collect();
    let json_requests = json_arrivals.len();
    let stub = Stub::start(move |_| script.clone()).await;
    let text = run_pi_mode(pi, &stub, fast_retry(), "text").await;
    report(&format!("{name}, text mode"), &stub, &text);
    let text_requests = stub.requests().len();
    BothRuns {
        json,
        json_requests,
        json_arrivals,
        text,
        text_requests,
    }
}

fn sse_error(message: &str) -> Script {
    Script {
        ping_every: Some(Duration::from_millis(200)),
        hold: Duration::from_millis(300),
        ending: Ending::Error(llama_error(503, message, "unavailable_error")),
    }
}

/// An SSE `error` event after a ping, with no content, as the endpoint sends
/// it when a held request passes its deadline. pi records it as an assistant
/// message with `stopReason: "error"` and `errorMessage` set to the event's
/// `message` alone (the `code` and `type` are dropped), does not retry it
/// because the text matches none of pi's retryable patterns, and exits 1 in
/// text mode (0 in `--mode json`). The text starts with the
/// `inference_unavailable: ` prefix A1 item 7 asks of the endpoint, so this
/// also shows that the prefix alone does not make pi retry.
#[tokio::test]
async fn an_sse_error_is_recorded_by_its_message_and_not_retried() {
    let Some(pi) = pi_or_skip() else { return };
    let r = run_both(
        &pi,
        "SSE error, text pi does not retry",
        sse_error("inference_unavailable: hold limit of 900 s passed"),
    )
    .await;
    assert_eq!((r.json_requests, r.text_requests), (1, 1));
    assert!(r.json.events_of("auto_retry_start").is_empty());
    assert!(r.json.events_of("auto_retry_end").is_empty());
    assert_eq!(r.json.status.code(), Some(0));
    assert_eq!(r.text.status.code(), Some(1));
    assert!(
        r.text
            .stderr
            .lines()
            .any(|l| l.trim() == "inference_unavailable: hold limit of 900 s passed"),
        "stderr: {}",
        r.text.stderr
    );
    let msgs = r.text.assistant_messages();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0]["stopReason"], "error");
    assert_eq!(
        msgs[0]["errorMessage"],
        "inference_unavailable: hold limit of 900 s passed"
    );
    assert_eq!(msgs[0]["content"], json!([]));
}

/// The same event whose message matches pi's retryable patterns ("service
/// unavailable", in `pi-ai/dist/utils/retry.js`) is retried
/// `retry.maxRetries` (3) times. Each attempt is its own assistant error
/// message in the session JSONL; the retry events appear only in
/// `--mode json`.
#[tokio::test]
async fn an_sse_error_whose_message_pi_counts_as_transient_is_retried() {
    let Some(pi) = pi_or_skip() else { return };
    let msg = "inference_unavailable: service unavailable, hold limit passed";
    let r = run_both(&pi, "SSE error, retryable text", sse_error(msg)).await;
    assert_eq!((r.json_requests, r.text_requests), (4, 4));
    let starts = r.json.events_of("auto_retry_start");
    assert_eq!(starts.len(), 3);
    assert!(starts.iter().all(|e| e["errorMessage"] == msg));
    let ends = r.json.events_of("auto_retry_end");
    assert_eq!(ends.len(), 1);
    assert_eq!(ends[0]["success"], false);
    assert_eq!(ends[0]["finalError"], msg);
    assert_eq!(r.text.status.code(), Some(1));
    let msgs = r.text.assistant_messages();
    assert_eq!(msgs.len(), 4);
    assert!(
        msgs.iter()
            .all(|m| m["stopReason"] == "error" && m["errorMessage"] == msg)
    );
    assert!(
        !r.text.session.iter().any(|e| e["type"]
            .as_str()
            .unwrap_or_default()
            .starts_with("auto_retry")),
        "retry events reached the session JSONL"
    );
}

/// An SSE `error` event after some content, as when an engine stops
/// mid-response (A1 item 7): the partial content stays in the assistant
/// message alongside `stopReason: "error"`.
#[tokio::test]
async fn an_sse_error_after_content_keeps_the_content() {
    let Some(pi) = pi_or_skip() else { return };
    let r = run_both(
        &pi,
        "SSE error after content",
        Script {
            ping_every: None,
            hold: Duration::ZERO,
            ending: Ending::PartialThenError(
                "do".into(),
                llama_error(500, "engine stopped mid-response", "server_error"),
            ),
        },
    )
    .await;
    assert_eq!((r.json_requests, r.text_requests), (1, 1));
    assert_eq!(r.text.status.code(), Some(1));
    let msgs = r.text.assistant_messages();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0]["stopReason"], "error");
    assert_eq!(msgs[0]["errorMessage"], "engine stopped mid-response");
    assert_eq!(msgs[0]["content"], json!([{"type": "text", "text": "do"}]));
}

/// An HTTP 503 with `Retry-After` and a JSON error body, the endpoint's
/// answer to a request that waited 240 s for capacity (A1 item 4). Recorded
/// for task 4's `inference_unavailable` match: `errorMessage` is
/// `"<status>: <the body's error object as JSON>"`. pi retries it as a 5xx
/// after 100, 200 and 400 ms, doubling from the `retry.baseDelayMs` 100
/// that `fast_retry` sets (per pi's source, its default of 2000 gives 2, 4
/// and 8 s), not after the 1 s in `Retry-After`.
#[tokio::test]
async fn an_http_503_is_retried_and_recorded_with_its_status() {
    let Some(pi) = pi_or_skip() else { return };
    let r = run_both(
        &pi,
        "HTTP 503",
        Script {
            ping_every: None,
            hold: Duration::ZERO,
            ending: Ending::Status(
                503,
                json!({"error": llama_error(503, "no capacity", "unavailable_error")}),
            ),
        },
    )
    .await;
    let msg = r#"503: {"code":503,"message":"no capacity","type":"unavailable_error"}"#;
    assert_eq!((r.json_requests, r.text_requests), (4, 4));
    let delays: Vec<_> = r
        .json
        .events_of("auto_retry_start")
        .iter()
        .map(|e| e["delayMs"].as_u64())
        .collect();
    assert_eq!(delays, [Some(100), Some(200), Some(400)]);
    // The announced delays are what pi waited: each retry arrived at least
    // its announced delay, and less than the 1 s `Retry-After`, after the
    // previous request.
    assert_eq!(r.json_arrivals.len(), delays.len() + 1);
    for (w, d) in r.json_arrivals.windows(2).zip(&delays) {
        let gap = w[1] - w[0];
        let announced = Duration::from_millis(d.unwrap());
        assert!(
            gap >= announced && gap < Duration::from_secs(1),
            "gap {gap:?}, announced {announced:?}: {:?}",
            r.json_arrivals
        );
    }
    assert_eq!(r.json.events_of("auto_retry_end")[0]["finalError"], msg);
    assert_eq!(r.text.status.code(), Some(1));
    let msgs = r.text.assistant_messages();
    assert_eq!(msgs.len(), 4);
    assert!(
        msgs.iter()
            .all(|m| m["stopReason"] == "error" && m["errorMessage"] == msg)
    );
}

/// The value of request header `name` the stub recorded on request `n`.
fn recorded_header(req: &RequestLog, name: &str) -> Option<String> {
    req.headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.clone())
}

/// A3 tagging headers (docs/inference-gateway.md A3; task 2, AB-81): a pi
/// run whose `models.json` provider sets the tagging headers the way A3
/// prescribes carries them to the endpoint. With `AUTOBAHN_WORKER` and
/// `AUTOBAHN_TASK` set — what dispatch sets in a worker's environment — the
/// headers carry the job id and the task ref; with both unset and the token
/// exported, an interactive pi session, the request succeeds and `X-Autobahn-Job` is
/// recorded as `interactive`, the header's command fallback at work. pi
/// 1.5.0 interpolates `$NAME`/`${NAME}` but not `${NAME:-fallback}` — that
/// form fails its name regex and is sent literally — so A3 writes the
/// fallback into a `!command` value, which the shell expands.
/// Mutation: drop the `:-interactive` fallback from the job header; the
/// interactive run then fails with pi's header-resolution error and the
/// test fails.
#[tokio::test]
async fn a_pi_request_carries_the_tagging_headers() {
    let Some(pi) = pi_or_skip() else { return };
    let headers = json!({
        "X-Autobahn-Job": "!printf %s \"${AUTOBAHN_WORKER:-interactive}\"",
        "X-Autobahn-Task": "!printf %s \"${AUTOBAHN_TASK:-none}\"",
    });

    // A dispatched worker: dispatch sets both variables after the allowlist.
    let stub = Stub::start(|_| content(Duration::ZERO, None)).await;
    let run = run_pi_mode_with(
        &pi,
        &stub,
        json!({}),
        "text",
        Some(&headers),
        &[
            ("AUTOBAHN_WORKER", Some("job-123")),
            ("AUTOBAHN_TASK", Some("AB-81")),
            ("AUTOBAHN_GATEWAY_TOKEN", Some("gw-token")),
        ],
    )
    .await;
    report("tagging headers, worker environment", &stub, &run);
    assert!(run.status.success(), "{}", run.stderr);
    let reqs = stub.requests();
    assert_eq!(reqs.len(), 1, "{reqs:?}");
    assert_eq!(
        recorded_header(&reqs[0], "x-autobahn-job").as_deref(),
        Some("job-123")
    );
    assert_eq!(
        recorded_header(&reqs[0], "x-autobahn-task").as_deref(),
        Some("AB-81")
    );
    assert_eq!(
        recorded_header(&reqs[0], "authorization").as_deref(),
        Some("Bearer gw-token")
    );

    // An interactive session: neither dispatch variable is set, even if this
    // machine exports them, and the person's shell exports the token.
    let stub = Stub::start(|_| content(Duration::ZERO, None)).await;
    let run = run_pi_mode_with(
        &pi,
        &stub,
        json!({}),
        "text",
        Some(&headers),
        &[
            ("AUTOBAHN_WORKER", None),
            ("AUTOBAHN_TASK", None),
            ("AUTOBAHN_GATEWAY_TOKEN", Some("shell-token")),
        ],
    )
    .await;
    report("tagging headers, interactive environment", &stub, &run);
    assert!(run.status.success(), "{}", run.stderr);
    let reqs = stub.requests();
    assert_eq!(reqs.len(), 1, "{reqs:?}");
    assert_eq!(
        recorded_header(&reqs[0], "x-autobahn-job").as_deref(),
        Some("interactive")
    );
    assert_eq!(
        recorded_header(&reqs[0], "x-autobahn-task").as_deref(),
        Some("none")
    );
    assert_eq!(
        recorded_header(&reqs[0], "authorization").as_deref(),
        Some("Bearer shell-token")
    );
}

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;
