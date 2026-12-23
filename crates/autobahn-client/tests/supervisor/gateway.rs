//! The job-end call to the inference gateway (docs/inference-gateway.md, A1
//! item 10; AB-2347): when a `gateway = true` worker's job ends, the
//! supervisor, or the recovery of a lost one, sends
//! `DELETE /gateway/v1/jobs/{job_id}` with the gateway token, after the
//! job-end sweep.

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
    /// [`Answer::Never`] for the first request, then
    /// [`Answer::NoContent`].
    NeverFirst,
}

/// One DELETE the stub received.
#[derive(Debug, Clone)]
struct Seen {
    job: String,
    auth: Option<String>,
    /// Whether the job's worker process was alive when the call arrived.
    worker_alive: bool,
    /// The process in `session.pid` of the job's directory, if there is
    /// one, and whether it was alive when the call arrived.
    session: Option<(i32, bool)>,
    /// `released` and `phase` in state.json when the call arrived.
    released: bool,
    phase: String,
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
    jobs_dir: PathBuf,
    seen: Arc<Mutex<Vec<Seen>>>,
}

async fn on_delete(
    AxState(st): AxState<StubState>,
    AxPath(job): AxPath<String>,
    headers: HeaderMap,
) -> StatusCode {
    let state = std::fs::read(st.ctl_dir.join(&job).join("state.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .unwrap_or(Value::Null);
    let pid = state["worker"]["pid"].as_i64();
    let worker_alive = pid.is_some_and(|p| alive(p as i32));
    let session = std::fs::read_to_string(st.jobs_dir.join(&job).join("session.pid"))
        .ok()
        .and_then(|t| t.trim().parse::<i32>().ok())
        .map(|p| (p, alive(p)));
    let first = {
        let mut seen = st.seen.lock().unwrap();
        seen.push(Seen {
            job,
            auth: headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string),
            worker_alive,
            session,
            released: state["released"].as_bool().unwrap_or(false),
            phase: state["phase"].as_str().unwrap_or("").to_string(),
        });
        seen.len() == 1
    };
    let answer = match st.answer {
        Answer::NeverFirst if first => Answer::Never,
        Answer::NeverFirst => Answer::NoContent,
        a => a,
    };
    match answer {
        Answer::NoContent => StatusCode::NO_CONTENT,
        Answer::NotFound => StatusCode::NOT_FOUND,
        Answer::ServerError => StatusCode::INTERNAL_SERVER_ERROR,
        Answer::Never | Answer::NeverFirst => {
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
            jobs_dir: s.tmp.path().join("state/jobs"),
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

/// Wait up to `secs` for the stub to have received `n` calls.
async fn wait_calls(stub: &Stub, n: usize, secs: u64) {
    let t0 = Instant::now();
    while seen(stub).len() < n {
        assert!(
            t0.elapsed() < Duration::from_secs(secs),
            "{} calls after {secs} s, not {n}",
            seen(stub).len()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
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
        let mut b = gw(&s, &st, quick(&s), true);
        // Tries of 600 ms, 100 ms apart, in place of 3 s and 0.5 s.
        b.hooks.gateway_try_ms = Some(600);
        let d = b.build(&s);
        let t0 = Instant::now();
        let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
        let j = wait_done(&d, &job.id, 60).await;
        let took = t0.elapsed();
        assert_eq!(j.end.as_deref(), Some("succeeded"), "{j:?}");
        assert_eq!(task(&s, "WEB-1").await["task"]["state"], "review");
        // Three tries of 0.6 s and two waits of 0.1 s, plus the job itself.
        assert!(took < Duration::from_secs(15), "took {took:?}");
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

/// The call comes after the job-end sweep: a process the worker started in
/// a session of its own, outside its group, is gone when it arrives.
#[tokio::test]
async fn the_gateway_job_end_comes_after_the_sweep() {
    let s = setup().await;
    let st = stub(&s, Answer::NoContent);
    let body = r#"
( AUTOBAHN_TEST_SETSID=1 SLEEPER & echo $! > "$AUTOBAHN_JOB_DIR/session.pid" )
while [ ! -s "$AUTOBAHN_JOB_DIR/session.pid" ]; do sleep 0.05; done
printf '## Goal\nx\n## Done\nsession\n' > "$AUTOBAHN_HANDOFF_PATH"
"#
    .replace("SLEEPER", &sleeper_sh());
    let mut b = gw(&s, &st, worker(&script(&s, "session.sh", &body)), true);
    b.hooks.sweep_scope = Some(s.tmp.path().to_path_buf());
    let d = b.build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let j = wait_done(&d, &job.id, 60).await;
    assert_eq!(j.end.as_deref(), Some("succeeded"), "{j:?}");
    assert_one_call(&st, &job.id, "sweep");
    let Some((session, alive_then)) = seen(&st)[0].session else {
        panic!("no session.pid when the call arrived");
    };
    assert!(!alive(session), "the sweep left {session} running");
    assert!(!alive_then, "the call came before the sweep");
}

/// SIGTERM to the supervisor while the worker runs: the call arrives once,
/// after the task is released.
#[tokio::test]
async fn a_sigterm_sends_the_gateway_job_end_after_the_release() {
    let s = setup().await;
    let st = stub(&s, Answer::NoContent);
    let d = gw(&s, &st, gated(&s), true).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_file(&job_dir(&s, &job.id).join("started"), 30).await;
    kill(owner_pid(&s, &job.id), libc::SIGTERM);
    let j = wait_done(&d, &job.id, 60).await;
    assert_eq!(j.end.as_deref(), Some("terminated"), "{j:?}");
    assert_one_call(&st, &job.id, "sigterm");
    assert!(seen(&st)[0].released, "the call came before the release");
}

/// A supervisor lost while its job-end call waits for an answer leaves the
/// job in `finishing`; the recovery keeps the outcome the worker had and
/// makes the call again.
#[tokio::test]
async fn a_supervisor_lost_during_the_gateway_job_end_keeps_the_outcome() {
    for how in ["succeeded", "failed", "timed_out"] {
        let s = setup().await;
        let st = stub(&s, Answer::NeverFirst);
        let w = match how {
            "succeeded" => quick(&s),
            "failed" => worker(&script(
                &s,
                "bad.sh",
                "printf '## Goal\\nx\\n## Done\\nbad\\n' > \"$AUTOBAHN_HANDOFF_PATH\"\nexit 3",
            )),
            _ => gated(&s),
        };
        let mut b = gw(&s, &st, w, true);
        if how == "timed_out" {
            b.hooks.timeout_ms = Some(1000);
        }
        let d = b.build(&s);
        let d2 = gw(&s, &st, gated(&s), true).build(&s);
        let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
        wait_calls(&st, 1, 60).await;
        assert_eq!(seen(&st)[0].phase, "finishing", "{how}");
        let pid = owner_pid(&s, &job.id);
        kill(pid, libc::SIGKILL);
        assert!(wait_gone(pid, 5).await, "supervisor {pid} survived SIGKILL");
        d2.job(&job.id).await.unwrap();
        let j = wait_done(&d2, &job.id, 60).await;
        assert_eq!(j.end.as_deref(), Some(how), "{how}: {j:?}");
        let task_state = task(&s, "WEB-1").await["task"]["state"].clone();
        let want = if how == "succeeded" {
            "review"
        } else {
            "ready"
        };
        assert_eq!(task_state, want, "{how}");
        let v = seen(&st);
        assert_eq!(v.len(), 2, "{how}: {v:?}");
        assert_eq!(v[1].job, job.id, "{how}");
        assert_eq!(state(&s, &job.id)["gateway_ended"], true, "{how}");
    }
}

/// A supervisor lost after `stopping` was written: its recovery releases
/// the task before it makes the call, so an endpoint that never answers
/// does not delay the release.
#[tokio::test]
async fn recovery_from_stopping_sends_the_gateway_job_end_after_the_release() {
    let s = setup().await;
    let st = stub(&s, Answer::NoContent);
    let mut b = gw(&s, &st, gated(&s), true);
    b.hooks.exit_after = Some("after_stopping".into());
    let d = b.build(&s);
    let d2 = gw(&s, &st, gated(&s), true).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_file(&job_dir(&s, &job.id).join("started"), 30).await;
    let pid = owner_pid(&s, &job.id);
    kill(pid, libc::SIGTERM);
    assert!(wait_gone(pid, 20).await, "supervisor {pid} did not exit");
    assert!(seen(&st).is_empty(), "the lost supervisor sent it");
    d2.job(&job.id).await.unwrap();
    wait_done(&d2, &job.id, 60).await;
    assert_one_call(&st, &job.id, "stopping");
    assert!(seen(&st)[0].released, "the call came before the release");
}

/// The autobahn server does not answer a recovery from `stopping`: the
/// recovery makes the call before it gives up, and the next one, with the
/// server back, does not repeat it.
#[tokio::test]
async fn an_unreachable_server_does_not_hold_back_the_gateway_job_end() {
    let s = setup().await;
    let st = stub(&s, Answer::NoContent);
    let mut b = gw(&s, &st, gated(&s), true);
    b.hooks.exit_after = Some("after_stopping".into());
    let d = b.build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_file(&job_dir(&s, &job.id).join("started"), 30).await;
    let pid = owner_pid(&s, &job.id);
    kill(pid, libc::SIGTERM);
    assert!(wait_gone(pid, 20).await, "supervisor {pid} did not exit");
    let gone = s.tmp.path().join("unreachable");
    std::fs::write(&gone, "").unwrap();
    let mut b = gw(&s, &st, gated(&s), true);
    b.hooks.retry_budget_ms = Some(2000);
    b.hooks.retry_first_delay_ms = Some(50);
    b.hooks.server_unreachable_while = Some(gone.clone());
    let d2 = b.build(&s);
    d2.job(&job.id).await.unwrap();
    wait_lock_free(&s, &job.id, 30).await;
    assert_ne!(state(&s, &job.id)["phase"], "done");
    assert_one_call(&st, &job.id, "server unreachable");
    std::fs::remove_file(&gone).unwrap();
    let d3 = gw(&s, &st, gated(&s), true).build(&s);
    d3.job(&job.id).await.unwrap();
    wait_done(&d3, &job.id, 60).await;
    assert_one_call(&st, &job.id, "server back");
}

/// A supervisor lost after its job-end call was answered: the recovery
/// reads `gateway_ended` and does not make the call again.
#[tokio::test]
async fn a_recovery_after_the_gateway_job_end_does_not_send_it_again() {
    let s = setup().await;
    let st = stub(&s, Answer::NoContent);
    let mut b = gw(&s, &st, quick(&s), true);
    b.hooks.exit_after = Some("after_handoff_removed".into());
    let d = b.build(&s);
    let d2 = gw(&s, &st, quick(&s), true).build(&s);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_calls(&st, 1, 60).await;
    let pid = owner_pid(&s, &job.id);
    assert!(wait_gone(pid, 20).await, "supervisor {pid} did not exit");
    assert_eq!(state(&s, &job.id)["phase"], "finishing");
    d2.job(&job.id).await.unwrap();
    let j = wait_done(&d2, &job.id, 60).await;
    assert_eq!(j.end.as_deref(), Some("succeeded"), "{j:?}");
    assert_one_call(&st, &job.id, "after the call");
}

/// The worker slot is free while the job-end call waits for an answer: a
/// second job of a `max_jobs = 1` worker starts during it.
#[tokio::test]
async fn the_gateway_job_end_does_not_hold_the_worker_slot() {
    let s = setup().await;
    let st = stub(&s, Answer::NeverFirst);
    let mut w = gated(&s);
    w.max_jobs = Some(1);
    let mut b = gw(&s, &st, w, true);
    b.hooks.gateway_try_ms = Some(60_000);
    let d = b.build(&s);
    let one = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    wait_file(&job_dir(&s, &one.id).join("started"), 30).await;
    let two = d.dispatch("WEB-2", "pi-local", &s.repo).await.unwrap();
    assert_eq!(state(&s, &two.id)["phase"], "queued");
    std::fs::write(job_dir(&s, &one.id).join("go"), "").unwrap();
    wait_calls(&st, 1, 60).await;
    wait_file(&job_dir(&s, &two.id).join("started"), 50).await;
    assert_ne!(
        state(&s, &one.id)["gateway_ended"],
        true,
        "the call had ended before the second worker started"
    );
    let pid = owner_pid(&s, &one.id);
    kill(pid, libc::SIGKILL);
    assert!(wait_gone(pid, 5).await, "supervisor {pid} survived SIGKILL");
    std::fs::write(job_dir(&s, &two.id).join("go"), "").unwrap();
    wait_done(&d, &two.id, 60).await;
}
