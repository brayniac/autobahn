//! The job-end call to the inference gateway (docs/inference-gateway.md, A1
//! item 10; AB-2347): when a `gateway = true` worker's job ends, the
//! supervisor, or the recovery of a lost one, sends
//! `DELETE /gateway/v1/jobs/{job_id}` with the gateway token, once the
//! worker's processes have ended.

use std::sync::Mutex;
use std::time::Instant;

use axum::extract::{Path as AxPath, State as AxState};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::delete;

use super::*;

const GW_TOKEN: &str = "gw-secret-token";

/// How the stub answers.
#[derive(Clone, Copy, PartialEq)]
enum Answer {
    NoContent,
    NotFound,
    ServerError,
    /// Holds the request open for longer than any test waits.
    Never,
}

/// One DELETE the stub received.
#[derive(Debug, Clone)]
struct Seen {
    job: String,
    auth: Option<String>,
    /// Whether the job's worker process was alive when the call arrived.
    worker_alive: bool,
}

struct Stub {
    _server: ServerThread,
    url: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

#[derive(Clone)]
struct StubState {
    answer: Answer,
    ctl_dir: PathBuf,
    seen: Arc<Mutex<Vec<Seen>>>,
}

async fn on_delete(
    AxState(st): AxState<StubState>,
    AxPath(job): AxPath<String>,
    headers: HeaderMap,
) -> StatusCode {
    let pid = std::fs::read(st.ctl_dir.join(&job).join("state.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v["worker"]["pid"].as_i64());
    let worker_alive = pid.is_some_and(|p| alive(p as i32));
    st.seen.lock().unwrap().push(Seen {
        job,
        auth: headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string),
        worker_alive,
    });
    match st.answer {
        Answer::NoContent => StatusCode::NO_CONTENT,
        Answer::NotFound => StatusCode::NOT_FOUND,
        Answer::ServerError => StatusCode::INTERNAL_SERVER_ERROR,
        Answer::Never => {
            tokio::time::sleep(Duration::from_secs(300)).await;
            StatusCode::NO_CONTENT
        }
    }
}

fn stub(s: &Setup, answer: Answer) -> Stub {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let app = axum::Router::new()
        .route("/gateway/v1/jobs/{job}", delete(on_delete))
        .with_state(StubState {
            answer,
            ctl_dir: s.tmp.path().join("state/supervisors"),
            seen: seen.clone(),
        });
    let server = ServerThread::start(app);
    Stub {
        url: server.base.clone(),
        _server: server,
        seen,
    }
}

/// A dispatcher builder for `w` with `[gateway]` pointing at `stub`, and
/// `w`'s `gateway` set as given.
fn gw(s: &Setup, stub: &Stub, mut w: WorkerConfig, on: bool) -> D {
    w.gateway = on;
    let token_file = s.tmp.path().join("gateway-token");
    std::fs::write(&token_file, format!("{GW_TOKEN}\n")).unwrap();
    let mut b = D::new(w);
    b.gateway = GatewayConfig {
        url: Some(stub.url.clone()),
        token_file: Some(token_file),
        ..GatewayConfig::default()
    };
    b
}

fn seen(stub: &Stub) -> Vec<Seen> {
    stub.seen.lock().unwrap().clone()
}

/// The call arrived once, for `id`, with the token, after the worker exited.
fn assert_one_call(stub: &Stub, id: &str, how: &str) {
    let v = seen(stub);
    assert_eq!(v.len(), 1, "{how}: {v:?}");
    assert_eq!(v[0].job, id, "{how}");
    assert_eq!(
        v[0].auth.as_deref(),
        Some(format!("Bearer {GW_TOKEN}").as_str()),
        "{how}"
    );
    assert!(
        !v[0].worker_alive,
        "{how}: the call came before the worker exited"
    );
}

/// The call arrives once, with the job's id and the token, after the worker
/// exited, when a job succeeds, fails, times out or is canceled.
#[tokio::test]
async fn a_gateway_job_end_is_sent_for_every_end() {
    for how in ["succeeded", "failed", "timed_out", "canceled"] {
        let s = setup().await;
        let st = stub(&s, Answer::NoContent);
        let w = match how {
            "succeeded" => quick(&s),
            "failed" => worker(&script(&s, "bad.sh", "echo boom\nexit 3")),
            _ => gated(&s),
        };
        let mut b = gw(&s, &st, w, true);
        if how == "timed_out" {
            b.hooks.timeout_ms = Some(1000);
        }
        let d = b.build(&s);
        let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
        if how == "canceled" {
            wait_file(&job_dir(&s, &job.id).join("started"), 30).await;
            d.cancel(&job.id).await.unwrap();
        }
        let j = wait_done(&d, &job.id, 60).await;
        assert_eq!(j.end.as_deref(), Some(how), "{how}: {j:?}");
        assert_one_call(&st, &job.id, how);
        assert_eq!(state(&s, &job.id)["gateway_ended"], true, "{how}");
        assert!(
            !j.warnings.iter().any(|w| w.contains("gateway")),
            "{how}: {:?}",
            j.warnings
        );
    }
}

/// The recovery of a job whose supervisor was lost sends the call, once,
/// whether the worker exited before the recovery or the recovery watched it
/// finish.
#[tokio::test]
async fn recovery_of_a_lost_gateway_job_sends_the_job_end() {
    for live in [false, true] {
        let s = setup().await;
        let st = stub(&s, Answer::NoContent);
        let d = gw(&s, &st, gated(&s), true).build(&s);
        let d2 = gw(&s, &st, gated(&s), true).build(&s);
        let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
        if live {
            kill_supervisor(&s, &job.id).await;
            d2.job(&job.id).await.unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert!(seen(&st).is_empty(), "sent while the worker ran");
            std::fs::write(job_dir(&s, &job.id).join("go"), "").unwrap();
        } else {
            kill_supervisor_and_finish(&s, &job.id).await;
            assert!(seen(&st).is_empty(), "the dead supervisor sent it");
            d2.job(&job.id).await.unwrap();
        }
        let j = wait_done(&d2, &job.id, 60).await;
        assert_eq!(j.end.as_deref(), Some("supervisor_lost"), "{j:?}");
        assert_one_call(&st, &job.id, if live { "live" } else { "exited" });
    }
}

/// A 404, a 500 or no answer does not change the job's outcome, and the
/// delay it adds is bounded. A 404 adds no warning; the others do, without
/// the token.
#[tokio::test]
async fn a_failed_gateway_job_end_does_not_change_the_outcome() {
    for answer in [Answer::NotFound, Answer::ServerError, Answer::Never] {
        let s = setup().await;
        let st = stub(&s, answer);
        let d = gw(&s, &st, quick(&s), true).build(&s);
        let t0 = Instant::now();
        let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
        let j = wait_done(&d, &job.id, 60).await;
        let took = t0.elapsed();
        assert_eq!(j.end.as_deref(), Some("succeeded"), "{j:?}");
        assert_eq!(task(&s, "WEB-1").await["task"]["state"], "review");
        // Three tries of 3 s and two waits of 0.5 s, plus the job itself.
        assert!(took < Duration::from_secs(30), "took {took:?}");
        let calls = seen(&st);
        let warned: Vec<&String> = j
            .warnings
            .iter()
            .filter(|w| w.contains("gateway"))
            .collect();
        match answer {
            Answer::NotFound => {
                assert_eq!(calls.len(), 1, "{calls:?}");
                assert!(warned.is_empty(), "{warned:?}");
            }
            _ => {
                assert_eq!(calls.len(), 3, "{calls:?}");
                assert_eq!(warned.len(), 1, "{:?}", j.warnings);
            }
        }
        let log = std::fs::read_to_string(ctl(&s, &job.id).join("supervisor.log")).unwrap();
        assert!(!log.contains(GW_TOKEN), "the token is in the log");
        assert!(
            !j.warnings.iter().any(|w| w.contains(GW_TOKEN)),
            "the token is in a warning"
        );
    }
}

/// A worker without `gateway = true` sends nothing, with `[gateway]` set.
#[tokio::test]
async fn a_worker_without_gateway_sends_no_job_end() {
    let s = setup().await;
    let st = stub(&s, Answer::NoContent);
    let d = gw(&s, &st, quick(&s), false).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let j = wait_done(&d, &job.id, 60).await;
    assert_eq!(j.end.as_deref(), Some("succeeded"), "{j:?}");
    assert!(seen(&st).is_empty(), "{:?}", seen(&st));
}
