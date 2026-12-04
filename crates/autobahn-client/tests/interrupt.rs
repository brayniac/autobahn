//! Interrupted tool calls (docs/design.md, "Interrupted tool calls"): each
//! test starts `autobahn-client` as an MCP server over stdio, stops it at a
//! pause point inside a tool call (`AUTOBAHN_TEST_PAUSE`, honoured only in
//! debug builds), kills it or closes its stdin, and checks that the next
//! client start, or a retry of the same call from a new client, leaves a
//! consistent state.

use std::path::{Path, PathBuf};
use std::time::Duration;

use autobahn_server::api;
use autobahn_server::model::{Actor, TaskState};
use autobahn_server::service::{NewTask, Service};
use serde_json::{Value, json};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = hygiene::git_command(dir, args).output().unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct Setup {
    svc: Service,
    admin: Actor,
    tmp: tempfile::TempDir,
    remote: PathBuf,
    repo: PathBuf,
    base: String,
    token: String,
}

async fn setup() -> Setup {
    let tmp = tempfile::tempdir().unwrap();
    // A file database: these tests kill clients mid-request.
    let svc = Service::open(&format!(
        "sqlite://{}",
        tmp.path().join("db.sqlite").display()
    ))
    .await
    .unwrap();
    let app = api::router(
        svc.clone(),
        api::Config {
            allowed_hosts: vec![],
            metrics_exclude_projects: vec![],
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let admin = svc.create_user("root", "Root", true).await.unwrap();
    svc.create_user("alice", "Alice", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.create_project(&admin, "acme", "WEB", "Website", "", None)
        .await
        .unwrap();
    for title in ["First", "Second", "Third"] {
        svc.create_task(
            &admin,
            NewTask {
                project: "WEB".into(),
                title: title.into(),
                body: "Do it.".into(),
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }
    let (_, token) = svc
        .create_token("alice", Some("pi-local"), "")
        .await
        .unwrap();
    let remote = tmp.path().join("remote.git");
    let repo = tmp.path().join("repo");
    git(
        tmp.path(),
        &[
            "init",
            "-q",
            "--bare",
            "-b",
            "main",
            remote.to_str().unwrap(),
        ],
    );
    git(
        tmp.path(),
        &["init", "-q", "-b", "main", repo.to_str().unwrap()],
    );
    git(&repo, &["config", "user.name", "alice"]);
    git(&repo, &["config", "user.email", "alice@example.com"]);
    std::fs::write(repo.join("README.md"), "web\n").unwrap();
    git(&repo, &["add", "README.md"]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    git(
        &repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&repo, &["push", "-q", "-u", "origin", "main"]);
    Setup {
        svc,
        admin,
        tmp,
        remote,
        repo,
        base,
        token,
    }
}

/// The gated worker: `started`, then a wait for `go`, then the handoff.
/// `extra` runs first, in the worktree.
fn gated(extra: &str) -> String {
    format!(
        r#"{extra}
echo work > work.txt
touch "$AUTOBAHN_JOB_DIR/started"
while [ ! -f "$AUTOBAHN_JOB_DIR/go" ]; do sleep 0.1; done
printf '## Goal\nx\n## Done\nwork\n' > "$AUTOBAHN_HANDOFF_PATH"
"#
    )
}

fn client_toml(s: &Setup, worker: &str) -> PathBuf {
    let script = s.tmp.path().join("worker.sh");
    std::fs::write(&script, format!("#!/bin/sh\n{worker}\n")).unwrap();
    let p = s.tmp.path().join("client.toml");
    std::fs::write(
        &p,
        format!(
            "[workers.pi-local]\nagent = \"pi\"\nmodel = \"qwen3-coder\"\nbilling = \"local\"\n\
             headless = true\ncommand = [\"sh\", {:?}, \"{{prompt}}\"]\ntoken_env = \"WORKER_TOKEN\"\n",
            script.display().to_string()
        ),
    )
    .unwrap();
    p
}

fn state_dir(s: &Setup) -> PathBuf {
    s.tmp.path().join("state")
}

fn job_dir(s: &Setup, id: &str) -> PathBuf {
    state_dir(s).join("jobs").join(id)
}

fn job_state(s: &Setup, id: &str) -> Value {
    let p = state_dir(s).join("supervisors").join(id).join("state.json");
    serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap()
}

fn job_ids(s: &Setup) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(state_dir(s).join("supervisors"))
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().to_string())
                .filter(|n| !n.starts_with('.'))
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

async fn wait_for(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let t = std::time::Instant::now();
    while !f() {
        assert!(
            t.elapsed() < Duration::from_secs(secs),
            "{what}: not within {secs} s"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_file(p: &Path, secs: u64) {
    wait_for(&format!("{} to appear", p.display()), secs, || p.exists()).await;
}

async fn task(s: &Setup, t: &str) -> Value {
    serde_json::to_value(s.svc.get_task(&s.admin, t).await.unwrap()).unwrap()
}

async fn handoffs(s: &Setup, t: &str) -> Vec<Value> {
    let v = s.svc.list_handoffs(&s.admin, t, 100).await.unwrap();
    serde_json::to_value(v)
        .unwrap()
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn remote_tip(s: &Setup, branch: &str) -> Option<String> {
    let out = hygiene::git_command(&s.remote, &["rev-parse", &format!("refs/heads/{branch}")])
        .output()
        .unwrap();
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Worktrees of the repository other than the main one.
fn linked_worktrees(s: &Setup) -> Vec<String> {
    git(&s.repo, &["worktree", "list", "--porcelain"])
        .lines()
        .filter_map(|l| l.strip_prefix("worktree "))
        .skip(1)
        .map(String::from)
        .collect()
}

fn local_branches(s: &Setup) -> Vec<String> {
    git(
        &s.repo,
        &["for-each-ref", "--format=%(refname:short)", "refs/heads/"],
    )
    .lines()
    .map(String::from)
    .collect()
}

// ---------------------------------------------------------------------------
// An MCP client process over stdio, as in tests/supervisor.rs rows 1 and 2.

struct McpProc {
    child: tokio::process::Child,
    stdin: Option<tokio::process::ChildStdin>,
    stdout: tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>,
    next: u64,
}

/// How a test stops a client.
#[derive(Clone, Copy, Debug)]
enum Stop {
    /// SIGKILL to the client's process group.
    KillGroup,
    /// Close its stdin, so it exits with the tool call in flight.
    CloseStdin,
}

impl McpProc {
    async fn start(s: &Setup, config: &Path, pause: Option<(&str, &Path)>) -> Self {
        use tokio::io::AsyncBufReadExt;
        let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_autobahn-client"));
        cmd.args(["--agent", "test", "--token", &s.token])
            .args(["--server", &s.base])
            .arg("--config")
            .arg(config)
            .arg("--state-dir")
            .arg(state_dir(s))
            .arg("--repo")
            .arg(&s.repo)
            .env_remove("AUTOBAHN_WORKER")
            .env("WORKER_TOKEN", &s.token)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .process_group(0);
        if let Some((name, path)) = pause {
            cmd.env("AUTOBAHN_TEST_PAUSE", format!("{name}={}", path.display()));
        }
        let mut child = cmd.spawn().unwrap();
        let stdin = child.stdin.take();
        let stdout = tokio::io::BufReader::new(child.stdout.take().unwrap()).lines();
        let mut p = Self {
            child,
            stdin,
            stdout,
            next: 1,
        };
        p.send(
            json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{
            "protocolVersion":"2025-03-26","capabilities":{},
            "clientInfo":{"name":"test","version":"0"}}}),
        )
        .await;
        p.recv(0).await;
        p.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .await;
        p
    }

    async fn send(&mut self, v: Value) {
        use tokio::io::AsyncWriteExt;
        let si = self.stdin.as_mut().unwrap();
        si.write_all(format!("{v}\n").as_bytes()).await.unwrap();
        si.flush().await.unwrap();
    }

    async fn recv(&mut self, id: u64) -> Value {
        loop {
            let line = self
                .stdout
                .next_line()
                .await
                .unwrap()
                .expect("client exited");
            let v: Value = serde_json::from_str(&line).unwrap();
            if v["id"] == id {
                return v["result"].clone();
            }
        }
    }

    /// Send a tool call without waiting for its answer.
    async fn start_call(&mut self, tool: &str, args: Value) {
        let id = self.next;
        self.next += 1;
        self.send(json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
            "params":{"name":tool,"arguments":args}}))
            .await;
    }

    async fn call_raw(&mut self, tool: &str, args: Value) -> Value {
        let id = self.next;
        self.start_call(tool, args).await;
        self.recv(id).await
    }

    async fn call(&mut self, tool: &str, args: Value) -> Value {
        let r = self.call_raw(tool, args).await;
        assert_ne!(r["isError"], true, "{tool}: {r}");
        r["structuredContent"].clone()
    }

    async fn stop(mut self, how: Stop) {
        match how {
            Stop::KillGroup => {
                let pg = self.child.id().unwrap() as i32;
                // SAFETY: killpg has no memory-safety preconditions.
                unsafe {
                    libc::killpg(pg, libc::SIGKILL);
                }
            }
            Stop::CloseStdin => self.stdin = None,
        }
        let _ = tokio::time::timeout(Duration::from_secs(30), self.child.wait())
            .await
            .expect("the client did not exit");
    }

    async fn close(self) {
        self.stop(Stop::CloseStdin).await;
    }
}

fn pause_file(s: &Setup) -> PathBuf {
    s.tmp.path().join("pause")
}

async fn wait_paused(s: &Setup) {
    let mut p = pause_file(s).into_os_string();
    p.push(".paused");
    wait_file(Path::new(&p), 60).await;
}

// ---------------------------------------------------------------------------
// dispatch

/// Window 1, with no retry: a dispatch killed after its claim leaves a job
/// in `dispatching`. The next client start recovers it: the claim is
/// released, the job directory removed, and no worktree or branch exists.
/// A dispatch after that makes one job.
#[tokio::test]
async fn a_dispatch_killed_after_its_claim_is_released_by_the_next_client() {
    let s = setup().await;
    let cfg = client_toml(&s, &gated(""));
    let mut first = McpProc::start(&s, &cfg, Some(("dispatch_after_claim", &pause_file(&s)))).await;
    first
        .start_call(
            "dispatch",
            json!({ "task": "WEB-1", "worker": "pi-local", "repo_path": s.repo }),
        )
        .await;
    wait_paused(&s).await;
    first.stop(Stop::KillGroup).await;
    // The window: the task is leased to the worker's actor and no
    // supervisor runs.
    assert!(task(&s, "WEB-1").await["task"]["lease_holder"].is_string());
    let ids = job_ids(&s);
    assert_eq!(ids.len(), 1, "{ids:?}");
    let old = ids[0].clone();
    assert_eq!(job_state(&s, &old)["phase"], "dispatching");

    // The next client's start recovers it.
    let mut second = McpProc::start(&s, &cfg, None).await;
    wait_for("the interrupted dispatch to be recovered", 60, || {
        job_state(&s, &old)["phase"] == "done"
    })
    .await;
    let t = task(&s, "WEB-1").await;
    assert!(t["task"]["lease_holder"].is_null(), "{t}");
    assert_eq!(t["task"]["state"], "ready");
    assert!(!job_dir(&s, &old).exists());
    assert!(linked_worktrees(&s).is_empty());
    assert_eq!(local_branches(&s), vec!["main".to_string()]);

    // A dispatch now makes one job.
    let job = second
        .call(
            "dispatch",
            json!({ "task": "WEB-1", "worker": "pi-local", "repo_path": s.repo }),
        )
        .await;
    let id = job["id"].as_str().unwrap().to_string();
    assert_ne!(id, old);
    wait_file(&job_dir(&s, &id).join("started"), 30).await;
    std::fs::write(job_dir(&s, &id).join("go"), "").unwrap();
    let done = second
        .call("wait_job", json!({ "job": id, "timeout_seconds": 60 }))
        .await;
    assert_eq!(done["state"], "succeeded", "{done}");
    assert_eq!(
        s.svc.list_attempts(&s.admin, "WEB-1").await.unwrap().len(),
        1
    );
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "review");
    second.close().await;
}

/// Window 1, retried: a dispatch whose client exits after it wrote the job's
/// spec, just before the supervisor would start. A retry of the same
/// dispatch from a new client finishes the interrupted one's recovery and
/// makes exactly one job.
#[tokio::test]
async fn a_retried_dispatch_after_an_interrupted_one_makes_one_job() {
    let s = setup().await;
    let cfg = client_toml(&s, &gated(""));
    let mut first =
        McpProc::start(&s, &cfg, Some(("dispatch_before_start", &pause_file(&s)))).await;
    first
        .start_call(
            "dispatch",
            json!({ "task": "WEB-1", "worker": "pi-local", "repo_path": s.repo }),
        )
        .await;
    wait_paused(&s).await;
    first.stop(Stop::CloseStdin).await;
    let old = job_ids(&s)[0].clone();
    assert!(job_dir(&s, &old).exists());

    let mut second = McpProc::start(&s, &cfg, None).await;
    let job = second
        .call(
            "dispatch",
            json!({ "task": "WEB-1", "worker": "pi-local", "repo_path": s.repo }),
        )
        .await;
    let id = job["id"].as_str().unwrap().to_string();
    assert_ne!(id, old);
    assert_eq!(job_state(&s, &old)["phase"], "done");
    assert_eq!(job_state(&s, &old)["end"], "supervisor_lost");
    assert!(!job_dir(&s, &old).exists());
    let ids = job_ids(&s);
    assert_eq!(ids.len(), 2, "{ids:?}");
    wait_file(&job_dir(&s, &id).join("started"), 30).await;
    assert_eq!(linked_worktrees(&s).len(), 1);
    std::fs::write(job_dir(&s, &id).join("go"), "").unwrap();
    let done = second
        .call("wait_job", json!({ "job": id, "timeout_seconds": 60 }))
        .await;
    assert_eq!(done["state"], "succeeded", "{done}");
    assert_eq!(
        s.svc.list_attempts(&s.admin, "WEB-1").await.unwrap().len(),
        1
    );
    second.close().await;
}

// ---------------------------------------------------------------------------
// pickup

/// Window 2: a pickup killed after its claim and before the checkout leaves
/// the task leased to the caller with the code not checked out. A retry
/// from a new client claims again (the same actor's claim renews its
/// lease) and checks out the task branch.
#[tokio::test]
async fn a_retried_pickup_after_an_interrupted_one_checks_out() {
    let s = setup().await;
    let cfg = client_toml(&s, &gated(""));
    let mut first = McpProc::start(&s, &cfg, Some(("pickup_after_claim", &pause_file(&s)))).await;
    first
        .start_call("pickup", json!({ "task": "WEB-2", "repo_path": s.repo }))
        .await;
    wait_paused(&s).await;
    first.stop(Stop::KillGroup).await;
    let t = task(&s, "WEB-2").await;
    let holder = t["task"]["lease_holder"].as_str().unwrap().to_string();
    assert_eq!(git(&s.repo, &["branch", "--show-current"]), "main");

    let mut second = McpProc::start(&s, &cfg, None).await;
    let r = second
        .call("pickup", json!({ "task": "WEB-2", "repo_path": s.repo }))
        .await;
    assert!(r["checkout_skipped"].is_null(), "{r}");
    assert_eq!(r["checked_out"]["branch"], "task/web-2", "{r}");
    assert_eq!(git(&s.repo, &["branch", "--show-current"]), "task/web-2");
    let t = task(&s, "WEB-2").await;
    assert_eq!(t["task"]["lease_holder"], holder.as_str());
    let kinds: Vec<&str> = t["history"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["kind"].as_str())
        .collect();
    assert_eq!(
        kinds.iter().filter(|k| **k == "task_claimed").count(),
        1,
        "{kinds:?}"
    );
    second.close().await;
}

// ---------------------------------------------------------------------------
// checkpoint

/// Pick up `t` and leave an uncommitted change in the repository.
async fn picked_up_with_a_change(s: &Setup, cfg: &Path, t: &str) {
    let mut c = McpProc::start(s, cfg, None).await;
    c.call("pickup", json!({ "task": t, "repo_path": s.repo }))
        .await;
    c.close().await;
    std::fs::write(s.repo.join("README.md"), format!("web\n{t}\n")).unwrap();
}

fn handoff_commits(hs: &[Value]) -> Vec<String> {
    hs.iter()
        .filter_map(|h| h["code"]["commit"].as_str().map(String::from))
        .collect()
}

/// Window 3, with no retry: a checkpoint (with release) killed after its
/// push and before the server call. The next client start finds its record,
/// sees the commit on the remote, and releases the task with the handoff.
#[tokio::test]
async fn a_checkpoint_killed_after_its_push_is_recorded_by_the_next_client() {
    let s = setup().await;
    let cfg = client_toml(&s, &gated(""));
    picked_up_with_a_change(&s, &cfg, "WEB-3").await;
    let mut first =
        McpProc::start(&s, &cfg, Some(("checkpoint_after_push", &pause_file(&s)))).await;
    first
        .start_call(
            "checkpoint",
            json!({ "task": "WEB-3", "body": "## Goal\ninterrupted\n", "release": true,
                    "repo_path": s.repo }),
        )
        .await;
    wait_paused(&s).await;
    first.stop(Stop::KillGroup).await;
    // The window: the push landed, no handoff names it, the lease is held.
    let pushed = remote_tip(&s, "task/web-3").expect("the push");
    assert_eq!(pushed, git(&s.repo, &["rev-parse", "HEAD"]));
    assert!(!handoff_commits(&handoffs(&s, "WEB-3").await).contains(&pushed));
    assert!(task(&s, "WEB-3").await["task"]["lease_holder"].is_string());

    let second = McpProc::start(&s, &cfg, None).await;
    wait_for_handoff(&s, "WEB-3", &pushed).await;
    let t = task(&s, "WEB-3").await;
    assert!(t["task"]["lease_holder"].is_null(), "{t}");
    assert_eq!(t["latest_handoff"]["body"], "## Goal\ninterrupted\n");
    let commits = handoff_commits(&handoffs(&s, "WEB-3").await);
    assert_eq!(commits.iter().filter(|c| **c == pushed).count(), 1);
    second.close().await;
}

async fn wait_for_handoff(s: &Setup, t: &str, commit: &str) {
    let started = std::time::Instant::now();
    loop {
        if handoff_commits(&handoffs(s, t).await)
            .iter()
            .any(|c| c == commit)
        {
            return;
        }
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "no handoff for {commit} on {t}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Window 3, retried: a checkpoint stopped after the server recorded its
/// handoff and before it answered. A retry with the same body from a new
/// client records nothing more: one handoff for the commit. With release,
/// the retry is not refused for want of a lease.
async fn retried_checkpoint_records_one_handoff(release: bool, how: Stop) {
    let s = setup().await;
    let cfg = client_toml(&s, &gated(""));
    picked_up_with_a_change(&s, &cfg, "WEB-3").await;
    let body = "## Goal\nretried\n";
    let args = json!({ "task": "WEB-3", "body": body, "release": release,
                       "repo_path": s.repo });
    let mut first =
        McpProc::start(&s, &cfg, Some(("checkpoint_after_record", &pause_file(&s)))).await;
    first.start_call("checkpoint", args.clone()).await;
    wait_paused(&s).await;
    first.stop(how).await;
    let pushed = remote_tip(&s, "task/web-3").expect("the push");
    assert_eq!(
        handoff_commits(&handoffs(&s, "WEB-3").await)
            .iter()
            .filter(|c| **c == pushed)
            .count(),
        1
    );

    let mut second = McpProc::start(&s, &cfg, None).await;
    let r = second.call("checkpoint", args).await;
    assert_eq!(r["code"]["commit"], pushed.as_str(), "{r}");
    assert_eq!(r["handoff"]["code"]["commit"], pushed.as_str(), "{r}");
    let commits = handoff_commits(&handoffs(&s, "WEB-3").await);
    assert_eq!(
        commits.iter().filter(|c| **c == pushed).count(),
        1,
        "{commits:?}"
    );
    let t = task(&s, "WEB-3").await;
    assert_eq!(t["task"]["lease_holder"].is_null(), release, "{t}");
    second.close().await;
}

#[tokio::test]
async fn a_retried_checkpoint_records_one_handoff() {
    retried_checkpoint_records_one_handoff(false, Stop::KillGroup).await;
}

#[tokio::test]
async fn a_retried_checkpoint_with_release_records_one_handoff() {
    retried_checkpoint_records_one_handoff(true, Stop::CloseStdin).await;
}

/// A checkpoint whose client exits while `git commit` runs (here, during
/// the repository's pre-commit hook): the commit finishes after the client
/// is gone, no `index.lock` is left, and a retry from a new client pushes
/// it and records the handoff.
#[tokio::test]
async fn a_git_commit_outlives_a_client_that_exits_mid_call() {
    let s = setup().await;
    let cfg = client_toml(&s, &gated(""));
    picked_up_with_a_change(&s, &cfg, "WEB-3").await;
    let started = s.tmp.path().join("hook.started");
    let go = s.tmp.path().join("hook.go");
    let hook = s.repo.join(".git/hooks/pre-commit");
    std::fs::write(
        &hook,
        format!(
            "#!/bin/sh\ntouch '{}'\nwhile [ ! -f '{}' ]; do sleep 0.1; done\nexit 0\n",
            started.display(),
            go.display()
        ),
    )
    .unwrap();
    std::process::Command::new("chmod")
        .args(["+x", hook.to_str().unwrap()])
        .status()
        .unwrap();
    let args = json!({ "task": "WEB-3", "body": "## Goal\ncommitted\n", "repo_path": s.repo });
    let mut first = McpProc::start(&s, &cfg, None).await;
    first.start_call("checkpoint", args.clone()).await;
    wait_file(&started, 60).await;
    first.stop(Stop::CloseStdin).await;
    std::fs::write(&go, "").unwrap();
    let base = git(&s.repo, &["rev-parse", "main"]);
    wait_for("the commit to land", 30, || {
        git(&s.repo, &["rev-parse", "HEAD"]) != base
    })
    .await;
    wait_for("index.lock to go", 30, || {
        !s.repo.join(".git/index.lock").exists()
    })
    .await;
    std::fs::remove_file(&hook).unwrap();

    let mut second = McpProc::start(&s, &cfg, None).await;
    let r = second.call("checkpoint", args).await;
    let head = git(&s.repo, &["rev-parse", "HEAD"]);
    assert_eq!(r["code"]["commit"], head.as_str(), "{r}");
    assert_eq!(remote_tip(&s, "task/web-3").as_deref(), Some(head.as_str()));
    assert_eq!(
        task(&s, "WEB-3").await["latest_handoff"]["code"]["commit"],
        head.as_str()
    );
    second.close().await;
}

// ---------------------------------------------------------------------------
// cancel_job

/// Window 4: a `cancel_job` killed after it wrote the cancel request and
/// before its wait. The job is canceled anyway, and a retry from a new
/// client returns the canceled job.
#[tokio::test]
async fn a_cancel_whose_client_is_killed_still_cancels() {
    let s = setup().await;
    let cfg = client_toml(&s, &gated(""));
    let mut first = McpProc::start(&s, &cfg, None).await;
    let job = first
        .call(
            "dispatch",
            json!({ "task": "WEB-1", "worker": "pi-local", "repo_path": s.repo }),
        )
        .await;
    let id = job["id"].as_str().unwrap().to_string();
    wait_file(&job_dir(&s, &id).join("started"), 30).await;
    let mut canceller =
        McpProc::start(&s, &cfg, Some(("cancel_after_request", &pause_file(&s)))).await;
    canceller
        .start_call("cancel_job", json!({ "job": id }))
        .await;
    wait_paused(&s).await;
    canceller.stop(Stop::KillGroup).await;
    let done = first
        .call("wait_job", json!({ "job": id, "timeout_seconds": 30 }))
        .await;
    assert_eq!(done["end"], "canceled", "{done}");
    let mut second = McpProc::start(&s, &cfg, None).await;
    let again = second.call("cancel_job", json!({ "job": id })).await;
    assert_eq!(again["end"], "canceled", "{again}");
    let t = task(&s, "WEB-1").await;
    assert!(t["task"]["lease_holder"].is_null(), "{t}");
    assert_eq!(t["task"]["state"], "ready");
    first.close().await;
    second.close().await;
}

// ---------------------------------------------------------------------------
// The shared-state comparison

/// Window 5: the snapshot of shared repository state is taken and compared
/// by the job's supervisor, so a change the worker makes to `.git/config` is
/// reported when the dispatching client was killed during the job.
#[tokio::test]
async fn the_shared_state_report_does_not_need_the_dispatching_client() {
    let s = setup().await;
    let cfg = client_toml(&s, &gated("git config interrupt.test worker"));
    let mut first = McpProc::start(&s, &cfg, None).await;
    let job = first
        .call(
            "dispatch",
            json!({ "task": "WEB-1", "worker": "pi-local", "repo_path": s.repo }),
        )
        .await;
    let id = job["id"].as_str().unwrap().to_string();
    wait_file(&job_dir(&s, &id).join("started"), 30).await;
    first.stop(Stop::KillGroup).await;
    std::fs::write(job_dir(&s, &id).join("go"), "").unwrap();
    let mut second = McpProc::start(&s, &cfg, None).await;
    let done = second
        .call("wait_job", json!({ "job": id, "timeout_seconds": 60 }))
        .await;
    assert_eq!(done["state"], "succeeded", "{done}");
    let warnings = done["warnings"].to_string();
    assert!(warnings.contains("config: changed"), "{done}");
    second.close().await;
}

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;
