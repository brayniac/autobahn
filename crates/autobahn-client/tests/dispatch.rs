//! Dispatching headless workers: policy, environment filtering, and the
//! claim → worktree → run → push → handoff cycle, with shell scripts
//! standing in for agent CLIs.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use autobahn_client::config::{Billing, Config, GatewayConfig, PushConfig, WorkerConfig};
use autobahn_client::dispatch::{Dispatcher, HANDOFF_FILE, Job, JobOptions, JobState, Options};
use autobahn_server::api;
use autobahn_server::model::{Actor, TaskState};
use autobahn_server::service::{ActorSettings, NewTask, Service};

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
    requests: Arc<std::sync::Mutex<Vec<(String, String)>>>,
}

async fn setup() -> Setup {
    setup_inner(false).await
}

async fn setup_recording() -> Setup {
    setup_inner(true).await
}

async fn setup_inner(record_requests: bool) -> Setup {
    let tmp = tempfile::tempdir().unwrap();
    // A file database: a supervisor process that exits with a request in
    // flight closes its connection, the server drops the query, and with
    // `sqlite::memory:` that can close the pool's one connection and the
    // database with it ("no such table: tasks").
    let svc = Service::open(&format!(
        "sqlite://{}",
        tmp.path().join("db.sqlite").display()
    ))
    .await
    .unwrap();
    let requests: Arc<std::sync::Mutex<Vec<(String, String)>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut app = api::router(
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
    if record_requests {
        let log_reqs = requests.clone();
        app = app.layer(axum::middleware::from_fn(
            move |req: axum::extract::Request, next: axum::middleware::Next| {
                let log_reqs = log_reqs.clone();
                async move {
                    let (parts, body) = req.into_parts();
                    let path = parts.uri.path().to_string();
                    let bytes = axum::body::to_bytes(body, 64 * 1024 * 1024)
                        .await
                        .unwrap_or_default();
                    let text = String::from_utf8_lossy(&bytes).into_owned();
                    log_reqs.lock().unwrap().push((path, text));
                    let req =
                        axum::extract::Request::from_parts(parts, axum::body::Body::from(bytes));
                    next.run(req).await
                }
            },
        ));
    }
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
    for title in ["Add feature", "Second task"] {
        svc.create_task(
            &admin,
            NewTask {
                project: "WEB".into(),
                title: title.into(),
                body: "Create feature.txt.".into(),
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }
    let (_, token) = svc
        .create_token_with(
            "alice",
            Some("pi-local"),
            "",
            ActorSettings {
                can_accept: false,
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let remote = tmp.path().join("remote.git");
    let repo = tmp.path().join("repo");
    git(
        tmp.path(),
        &[
            "init",
            "--quiet",
            "--bare",
            "-b",
            "main",
            remote.to_str().unwrap(),
        ],
    );
    git(
        tmp.path(),
        &["init", "--quiet", "-b", "main", repo.to_str().unwrap()],
    );
    git(&repo, &["config", "user.name", "alice"]);
    git(&repo, &["config", "user.email", "alice@example.com"]);
    std::fs::write(repo.join("README.md"), "web\n").unwrap();
    git(&repo, &["add", "README.md"]);
    git(&repo, &["commit", "--quiet", "-m", "init"]);
    git(
        &repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&repo, &["push", "--quiet", "-u", "origin", "main"]);
    Setup {
        svc,
        admin,
        tmp,
        remote,
        repo,
        base,
        token,
        requests,
    }
}

/// A job's warnings other than the one for `{prompt}` in the worker's
/// arguments, which `worker`'s command carries (AB-2359).
fn but_argv(warnings: &[String]) -> Vec<&String> {
    warnings
        .iter()
        .filter(|w| !w.contains("puts {prompt} in its arguments"))
        .collect()
}

fn script(s: &Setup, name: &str, body: &str) -> PathBuf {
    let p = s.tmp.path().join(name);
    write_exe::write_exe(&p, &format!("#!/bin/sh\n{body}\n"));
    p
}

fn worker(script: &Path) -> WorkerConfig {
    WorkerConfig {
        agent: "pi".into(),
        model: Some("qwen3-coder".into()),
        billing: Billing::Local,
        subscription: None,
        api_credit: None,
        headless: true,
        command: vec!["sh".into(), script.display().to_string(), "{prompt}".into()],
        token: None,
        token_env: Some("WORKER_TOKEN".into()),
        env: vec![],
        set_env: Default::default(),
        set_env_from_file: Default::default(),
        max_minutes: Some(1),
        idle_timeout_minutes: None,
        result_grace_seconds: None,
        max_jobs: None,
        gateway: false,
        needs_lease: false,
        notes: Some("test worker".into()),
        trajectory_format: None,
        trajectory_stdout: false,
        attribution: None,
        model_name: None,
        autobahn_mcp_servers: None,
    }
}

/// Options for a test `Dispatcher`: supervisors run from the crate's own
/// binary, as they do from an installed client, and a call that gets no
/// response is retried for 200 ms instead of 15 minutes.
fn opts(retry_delays: Option<Vec<Duration>>) -> Options {
    Options {
        retry_delays,
        supervisor_program: Some(PathBuf::from(env!("CARGO_BIN_EXE_autobahn-client"))),
        hooks: autobahn_client::supervisor::Hooks {
            retry_first_delay_ms: Some(10),
            retry_budget_ms: Some(200),
            // Supervisors die with this binary, even when a signal ends it.
            owner_pid: Some(std::process::id() as i32),
            ..Default::default()
        },
        ..Options::default()
    }
}

fn dispatcher(s: &Setup, workers: Vec<(&str, WorkerConfig)>) -> Arc<Dispatcher> {
    dispatcher_with(s, workers, opts(None))
}

fn dispatcher_with(
    s: &Setup,
    workers: Vec<(&str, WorkerConfig)>,
    options: Options,
) -> Arc<Dispatcher> {
    let mut cfg = Config::default();
    for (n, w) in workers {
        cfg.workers.insert(n.into(), w);
    }
    dispatcher_cfg(s, cfg, options)
}

fn dispatcher_cfg(s: &Setup, cfg: Config, options: Options) -> Arc<Dispatcher> {
    dispatcher_env(s, cfg, options, &[])
}

/// [`dispatcher_cfg`] with `extra` added to the client's environment. The
/// test process's own `AUTOBAHN_LEAD_*` are left out, so a test run from an
/// unattended lead's shell is not confined to its subscription (AB-3126).
fn dispatcher_env(
    s: &Setup,
    cfg: Config,
    options: Options,
    extra: &[(&str, &str)],
) -> Arc<Dispatcher> {
    let mut env: Vec<(String, String)> = std::env::vars()
        .filter(|(k, _)| !k.starts_with("AUTOBAHN_LEAD_"))
        .collect();
    env.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
    env.push(("WORKER_TOKEN".into(), s.token.clone()));
    // Present in the client's environment; must not reach a non-API worker.
    env.push(("ANTHROPIC_API_KEY".into(), "sk-leak".into()));
    env.push(("UNLISTED_VAR".into(), "x".into()));
    Dispatcher::with_options(
        cfg,
        s.base.clone(),
        s.tmp.path().join("state"),
        env,
        Some("box".into()),
        options,
    )
}

const GOOD: &str = r#"
env > "$AUTOBAHN_JOB_DIR/../../env-$AUTOBAHN_WORKER.txt"
printf '%s' "$1" > "$AUTOBAHN_JOB_DIR/prompt.txt"
echo feature > feature.txt
git add feature.txt && git commit -q -m "add feature"
echo notes > notes.txt
printf '## Goal\nfeature\n## Done\nadded feature.txt\n' > "$AUTOBAHN_HANDOFF_PATH"
"#;

#[tokio::test]
async fn worker_runs_and_hands_off_for_review() {
    let s = setup().await;
    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);

    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    assert_eq!(job.state, JobState::Running);
    assert_eq!(job.branch, "task/web-1");
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);

    // The worker's commit and its uncommitted file were both pushed.
    let code = job.code.unwrap();
    assert_eq!(code.branch.as_deref(), Some("task/web-1"));
    assert_eq!(
        git(&s.remote, &["rev-parse", "refs/heads/task/web-1"]),
        code.commit
    );
    let files = git(
        &s.remote,
        &["ls-tree", "--name-only", "refs/heads/task/web-1"],
    );
    assert!(
        files.contains("feature.txt") && files.contains("notes.txt"),
        "{files}"
    );
    // The handoff file was read, then removed before the commit.
    assert!(!files.contains(HANDOFF_FILE), "{files}");

    // The handoff is the worker's, and the task waits for review.
    let h = job.handoff.unwrap();
    assert!(h.body.contains("added feature.txt"), "{}", h.body);
    assert_eq!(h.author, "alice/pi-local");
    let t = s.svc.get_task(&s.admin, "WEB-1").await.unwrap();
    assert_eq!(t.task.state, "review");
    assert_eq!(t.task.lease_holder, None);
    let claim = t.history.iter().find(|e| e.kind == "task_claimed").unwrap();
    assert_eq!(claim.data["agent"]["model"], "qwen3-coder");

    // The worktree and its local branch are gone, so the branch can be
    // checked out in the main repository.
    assert!(job.cleaned_up);
    assert!(!job.worktree.exists());
    git(&s.repo, &["fetch", "--quiet", "origin"]);
    git(&s.repo, &["switch", "--quiet", "task/web-1"]);
    assert_eq!(job_branch_records(&s), Vec::<String>::new());

    // The worker saw the task in its prompt and a filtered environment.
    let job_dir = job.log.parent().unwrap();
    let prompt = std::fs::read_to_string(job_dir.join("prompt.txt")).unwrap();
    assert!(prompt.contains("WEB-1: Add feature") && prompt.contains("Create feature.txt."));
    assert!(prompt.contains(HANDOFF_FILE), "{prompt}");
    assert!(
        prompt.contains("You are a headless worker started by autobahn-client's dispatch")
            && prompt.contains("your handoff goes only in the file above"),
        "{prompt}"
    );
    assert!(
        prompt.contains("the process that started you commits anything left uncommitted, except untracked build directories marked with CACHEDIR.TAG, and tries to push your branch")
            && prompt.contains("Name commits in the handoff by sha")
            && prompt.contains("Opening the pull request is the job of the session that dispatched you"),
        "{prompt}"
    );
    // In the state directory: the job's end removes it from the job
    // directory, and in trajectory/ it would be uploaded with the attempt.
    let env = std::fs::read_to_string(
        job_dir
            .ancestors()
            .nth(2)
            .unwrap()
            .join(format!("env-{}.txt", job.id)),
    )
    .unwrap();
    assert!(env.contains("PATH="));
    assert!(
        env.lines()
            .any(|l| l.strip_prefix("AUTOBAHN_WORKER=") == Some(job.id.as_str())),
        "AUTOBAHN_WORKER missing or not the job id: {env}"
    );
    // The worker's own client finds its job in the dispatcher's state
    // directory, which is not the default one here.
    let state_dir = s.tmp.path().join("state");
    assert!(
        env.lines().any(|l| l.strip_prefix("AUTOBAHN_STATE_DIR=")
            == Some(state_dir.display().to_string().as_str())),
        "AUTOBAHN_STATE_DIR missing or not {}: {env}",
        state_dir.display()
    );
    assert!(
        !env.contains("ANTHROPIC_API_KEY"),
        "billing key leaked to worker"
    );
    assert!(!env.contains("UNLISTED_VAR"));
    assert!(!env.contains("WORKER_TOKEN"));
}

#[tokio::test]
async fn policy_refuses_before_claiming() {
    let s = setup().await;
    let good = script(&s, "good.sh", GOOD);
    let mut interactive = worker(&good);
    interactive.headless = false;
    let mut api = worker(&good);
    api.billing = Billing::Api;
    let d = dispatcher(&s, vec![("interactive", interactive), ("api", api)]);

    for (name, why) in [
        ("interactive", "interactive-only"),
        ("api", "bills per token"),
    ] {
        let err = d.dispatch("WEB-1", name, &s.repo).await.unwrap_err();
        assert!(format!("{err:#}").contains(why), "{err:#}");
    }
    assert!(d.dispatch("WEB-1", "missing", &s.repo).await.is_err());
    let t = s.svc.resolve_task(&s.admin, "WEB-1").await.unwrap();
    assert_eq!(t.state, "ready");
    assert_eq!(t.lease_holder, None);
    let info = d.current_workers().items;
    assert!(info.iter().all(|w| !w.dispatchable && w.refused.is_some()));
}

/// AB-154: a worker whose `env` names a variable the client's environment
/// lacks. With `require_env` (what `resume` and `maintain` pass) dispatch
/// refuses before claiming and names the variable; without it (the MCP
/// `dispatch` tool) the job runs and the variable is a job warning.
#[tokio::test]
async fn a_missing_env_variable_is_refused_or_warned() {
    const MISSING: &str = "AB154_NOT_IN_THE_CLIENT_ENV";
    let s = setup().await;
    let good = script(&s, "good.sh", GOOD);
    let mut w = worker(&good);
    w.env = vec!["UNLISTED_VAR".into(), MISSING.into()];
    let d = dispatcher(&s, vec![("pi-local", w.clone())]);
    assert_eq!(d.missing_env(&w), vec![MISSING.to_string()]);

    let require = JobOptions {
        require_env: true,
        ..Default::default()
    };
    let err = d
        .dispatch_opts("WEB-1", "pi-local", &s.repo, require)
        .await
        .unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("pi-local") && msg.contains(MISSING), "{msg}");
    assert!(!msg.contains("UNLISTED_VAR"), "{msg}");
    let t = s.svc.resolve_task(&s.admin, "WEB-1").await.unwrap();
    assert_eq!(t.state, "ready");
    assert_eq!(t.lease_holder, None);
    assert!(!git(&s.repo, &["branch", "--list"]).contains("task/web-1"));

    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    assert!(
        job.warnings
            .iter()
            .any(|x| x.contains("pi-local") && x.contains(MISSING)),
        "{:?}",
        job.warnings
    );
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert!(
        job.warnings.iter().any(|x| x.contains(MISSING)),
        "{:?}",
        job.warnings
    );
}

#[tokio::test]
async fn api_worker_gets_its_key_when_allowed() {
    let s = setup().await;
    let good = script(&s, "good.sh", GOOD);
    let mut api = worker(&good);
    api.billing = Billing::Api;
    api.env = vec!["ANTHROPIC_API_KEY".into()];
    let mut cfg = Config {
        allow_api_billing: true,
        ..Default::default()
    };
    cfg.workers.insert("api".into(), api.clone());
    let mut env: Vec<(String, String)> = std::env::vars().collect();
    env.push(("ANTHROPIC_API_KEY".into(), "sk-ok".into()));
    let d = Dispatcher::with_options(
        cfg,
        s.base.clone(),
        s.tmp.path().join("state"),
        env,
        None,
        opts(None),
    );
    let we = d.worker_env(&api);
    assert!(
        we.iter()
            .any(|(k, v)| k == "ANTHROPIC_API_KEY" && v == "sk-ok")
    );
}

/// AB-81: a `gateway = true` worker sees `AUTOBAHN_GATEWAY_URL`,
/// `AUTOBAHN_GATEWAY_TOKEN` (read from `[gateway].token_file`, trimmed) and
/// `AUTOBAHN_TASK`; a worker without `gateway` sees neither gateway
/// variable, and both see `AUTOBAHN_TASK`.
#[tokio::test]
async fn a_gateway_worker_sees_the_gateway_env_and_the_task_ref() {
    let s = setup().await;
    let good = script(&s, "good.sh", GOOD);
    let mut gw = worker(&good);
    gw.gateway = true;
    let mut plain = worker(&good);
    plain.gateway = false;
    let token_file = s.tmp.path().join("gateway-token");
    std::fs::write(&token_file, "gw-token\n").unwrap();
    let mut cfg = Config {
        gateway: GatewayConfig {
            url: Some("http://gateway.test:8080".into()),
            token_file: Some(token_file),
            ..Default::default()
        },
        ..Default::default()
    };
    cfg.workers.insert("gw".into(), gw);
    cfg.workers.insert("plain".into(), plain);
    let mut env: Vec<(String, String)> = std::env::vars().collect();
    env.push(("WORKER_TOKEN".into(), s.token.clone()));
    let d = Dispatcher::with_options(
        cfg,
        s.base.clone(),
        s.tmp.path().join("state"),
        env,
        None,
        opts(None),
    );

    let job = d.dispatch("WEB-1", "gw", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let env = std::fs::read_to_string(
        job.log
            .parent()
            .unwrap()
            .ancestors()
            .nth(2)
            .unwrap()
            .join(format!("env-{}.txt", job.id)),
    )
    .unwrap();
    assert!(
        env.lines()
            .any(|l| l == "AUTOBAHN_GATEWAY_URL=http://gateway.test:8080"),
        "{env}"
    );
    assert!(
        env.lines().any(|l| l == "AUTOBAHN_GATEWAY_TOKEN=gw-token"),
        "the token file's contents must be trimmed: {env}"
    );
    assert!(env.lines().any(|l| l == "AUTOBAHN_TASK=WEB-1"), "{env}");
    // A token that kept the file's newline would leave an empty line.
    assert!(!env.lines().any(str::is_empty), "{env}");

    let job = d.dispatch("WEB-2", "plain", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let env = std::fs::read_to_string(
        job.log
            .parent()
            .unwrap()
            .ancestors()
            .nth(2)
            .unwrap()
            .join(format!("env-{}.txt", job.id)),
    )
    .unwrap();
    assert!(env.lines().any(|l| l == "AUTOBAHN_TASK=WEB-2"), "{env}");
    assert!(!env.contains("AUTOBAHN_GATEWAY_URL"), "{env}");
    assert!(!env.contains("AUTOBAHN_GATEWAY_TOKEN"), "{env}");
}

/// AB-81: a missing `[gateway].token_file` fails the dispatch before the
/// claim, with a message naming the path; the task is unchanged, and a
/// worker without `gateway` is unaffected by the same config.
#[tokio::test]
async fn a_gateway_worker_refuses_a_missing_token_file_before_the_claim() {
    let s = setup().await;
    let good = script(&s, "good.sh", GOOD);
    let mut gw = worker(&good);
    gw.gateway = true;
    let plain = worker(&good);
    let token_file = s.tmp.path().join("absent-token");
    let mut cfg = Config {
        gateway: GatewayConfig {
            url: Some("http://gateway.test:8080".into()),
            token_file: Some(token_file.clone()),
            ..Default::default()
        },
        ..Default::default()
    };
    cfg.workers.insert("gw".into(), gw);
    cfg.workers.insert("plain".into(), plain);
    let mut env: Vec<(String, String)> = std::env::vars().collect();
    env.push(("WORKER_TOKEN".into(), s.token.clone()));
    let d = Dispatcher::with_options(
        cfg,
        s.base.clone(),
        s.tmp.path().join("state"),
        env,
        None,
        opts(None),
    );

    let err = d.dispatch("WEB-1", "gw", &s.repo).await.unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains(token_file.display().to_string().as_str()),
        "{msg}"
    );
    // The claim never happened: the task is as it was, and no worktree or
    // branch exists.
    let t = s.svc.resolve_task(&s.admin, "WEB-1").await.unwrap();
    assert_eq!(t.state, "ready");
    assert_eq!(t.lease_holder, None);
    assert!(!git(&s.repo, &["branch", "--list"]).contains("task/web-1"));
    // A claim followed by a release would leave the state above unchanged.
    let t = s.svc.get_task(&s.admin, "WEB-1").await.unwrap();
    assert!(!t.history.iter().any(|e| e.kind == "task_claimed"));

    // The same config dispatches the worker without `gateway`.
    let job = d.dispatch("WEB-2", "plain", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
}

#[tokio::test]
async fn failed_worker_returns_the_task_to_ready_with_its_output() {
    let s = setup().await;
    let bad = script(&s, "bad.sh", "echo 'compiler exploded'\nexit 3");
    let d = dispatcher(&s, vec![("pi-local", worker(&bad))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Failed);
    assert_eq!(job.exit_code, Some(3));
    let h = job.handoff.unwrap();
    assert!(h.body.contains("did not finish cleanly"), "{}", h.body);
    assert!(h.body.contains("compiler exploded"), "{}", h.body);
    let t = s.svc.resolve_task(&s.admin, "WEB-1").await.unwrap();
    assert_eq!(t.state, "ready");
    // A failed job keeps its worktree for inspection.
    assert!(!job.cleaned_up);
    assert!(job.worktree.exists());
}

/// Every ref on the bare remote.
fn remote_refs(s: &Setup) -> String {
    git(&s.remote, &["for-each-ref", "--format=%(refname)"])
}

/// A job dispatched with `no_push` (a maintainer sweep's triage, AB-147)
/// commits and pushes nothing, though its worker committed, left a
/// modified file and an untracked one. The task still goes to review.
#[tokio::test]
async fn a_no_push_job_pushes_nothing_the_worker_leaves() {
    let s = setup().await;
    let main_sha = git(&s.repo, &["rev-parse", "HEAD"]);
    let before = remote_refs(&s);
    let w = script(
        &s,
        "nopush.sh",
        &format!("{GOOD}\necho changed >> README.md\n"),
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&w))]);
    let job = d
        .dispatch_opts(
            "WEB-1",
            "pi-local",
            &s.repo,
            JobOptions {
                no_push: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert_eq!(remote_refs(&s), before, "a ref was pushed");
    let code = job.code.unwrap();
    assert_eq!(code.commit, main_sha);
    assert_eq!(code.branch, None);
    assert!(
        job.warnings
            .iter()
            .any(|w| w.contains("no_push") && w.contains("README.md")),
        "{:?}",
        job.warnings
    );
    let t = s.svc.resolve_task(&s.admin, "WEB-1").await.unwrap();
    assert_eq!(t.state, "review");
    // The worktree keeps what the worker left.
    assert!(job.worktree.join("notes.txt").exists());
}

/// A `no_push` job is not refused for a push URL that is not its fetch URL:
/// it pushes nothing, so the spawn check does not apply (AB-191).
#[tokio::test]
async fn a_no_push_job_is_not_refused_for_a_push_url() {
    let s = setup().await;
    let other = bare(&s, "fork.git");
    git(
        &s.repo,
        &["config", "remote.origin.pushurl", other.to_str().unwrap()],
    );
    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    let job = d
        .dispatch_opts(
            "WEB-1",
            "pi-local",
            &s.repo,
            JobOptions {
                no_push: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert_eq!(git(&other, &["branch", "--list"]), "");
}

/// A canceled `no_push` job pushes nothing either. `cancel` kills the
/// worker and the job finishes through `dispatch::finish`, so this covers
/// finish's push guard (without `no_push` it pushes `task/web-2`). The
/// supervisor's stop path, which pushes a `-<job id>` side branch, is
/// covered by `sigterm_on_a_no_push_job_pushes_no_side_branch` in
/// tests/supervisor.rs.
#[tokio::test]
async fn a_canceled_no_push_job_pushes_nothing() {
    let s = setup().await;
    let before = remote_refs(&s);
    let w = script(
        &s,
        "slow-nopush.sh",
        "echo x > left.txt\necho started\nexec sleep 30",
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&w))]);
    let job = d
        .dispatch_opts(
            "WEB-2",
            "pi-local",
            &s.repo,
            JobOptions {
                no_push: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let job = d.cancel(&job.id).await.unwrap();
    assert_eq!(job.state, JobState::Failed);
    assert_eq!(remote_refs(&s), before, "a ref was pushed");
}

#[tokio::test]
async fn canceled_worker_is_handed_off() {
    let s = setup().await;
    let slow = script(&s, "slow.sh", "echo started\nexec sleep 30");
    let d = dispatcher(&s, vec![("pi-local", worker(&slow))]);
    let job = d.dispatch("WEB-2", "pi-local", &s.repo).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let job = d.cancel(&job.id).await.unwrap();
    assert_eq!(job.state, JobState::Failed);
    assert_eq!(job.error.as_deref(), Some("canceled"));
    let t = s.svc.resolve_task(&s.admin, "WEB-2").await.unwrap();
    assert_eq!(t.state, "ready");
    assert_eq!(t.lease_holder, None);
}

#[tokio::test]
async fn second_dispatch_continues_from_the_handoff_branch() {
    let s = setup().await;
    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    let first = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let first = d.wait(&first.id, Duration::from_secs(30)).await.unwrap();
    let first_commit = first.code.unwrap().commit;
    // Send it back for more work.
    s.svc
        .update_task(
            &s.admin,
            "WEB-1",
            autobahn_server::service::TaskPatch {
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let more = script(
        &s,
        "more.sh",
        "echo more >> feature.txt\nprintf 'more' > \"$AUTOBAHN_HANDOFF_PATH\"",
    );
    let d2 = dispatcher(&s, vec![("pi-local", worker(&more))]);
    let second = d2.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    // The first job's worktree was removed when it succeeded, so this one
    // reuses the branch name and starts from the handoff commit.
    assert_eq!(second.branch, "task/web-1");
    let second = d2.wait(&second.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(second.state, JobState::Succeeded, "{:?}", second.error);
    let code2 = second.code.unwrap();
    // It pushes to the handoff's branch, not a new one.
    assert_eq!(code2.branch.as_deref(), Some("task/web-1"));
    let c2 = code2.commit;
    git(&s.repo, &["fetch", "--quiet", "origin"]);
    git(
        &s.repo,
        &["merge-base", "--is-ancestor", &first_commit, &c2],
    );
}

/// Send WEB-1 back to `ready` so it can be dispatched again.
async fn send_back(s: &Setup) {
    s.svc
        .update_task(
            &s.admin,
            "WEB-1",
            autobahn_server::service::TaskPatch {
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap();
}

/// Job 1 pushes task/web-1; job 2's finish fails before its push (its commit
/// has the handoff path); job 3 starts from job 1's commit, because job 2's
/// failure handoff carries job 2's base code forward, and its push to
/// task/web-1 fast-forwards.
#[tokio::test]
async fn a_dispatch_after_a_failed_finish_starts_from_the_last_pushed_commit() {
    let s = setup().await;
    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    let first = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let first = settled(&d, &s, &first.id).await;
    assert_eq!(first.state, JobState::Succeeded, "{:?}", first.error);
    let c1 = first.code.unwrap().commit;
    assert_eq!(git(&s.remote, &["rev-parse", "refs/heads/task/web-1"]), c1);

    send_back(&s).await;
    let bad = script(
        &s,
        "hook.sh",
        "echo more >> feature.txt\n\
         hooks=$(git rev-parse --git-path hooks)\n\
         mkdir -p \"$hooks\"\n\
         printf '#!/bin/sh\\nmkdir -p .autobahn-handoff.md\\necho x > .autobahn-handoff.md/x\\ngit add -f .autobahn-handoff.md\\n' > \"$hooks/pre-commit\"\n\
         chmod +x \"$hooks/pre-commit\"",
    );
    let d2 = dispatcher(&s, vec![("pi-local", worker(&bad))]);
    let second = d2.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let second = settled(&d2, &s, &second.id).await;
    assert_eq!(second.state, JobState::Failed);
    assert_eq!(second.base_commit, c1);
    assert_eq!(git(&s.remote, &["rev-parse", "refs/heads/task/web-1"]), c1);
    let hs = s.svc.list_handoffs(&s.admin, "WEB-1", 1).await.unwrap();
    let code = hs[0].code.as_ref().expect("failure handoff has code");
    assert_eq!(code.commit, c1);
    assert_eq!(code.branch.as_deref(), Some("task/web-1"));

    let t = s.svc.get_task(&s.admin, "WEB-1").await.unwrap();
    assert_eq!(t.task.state, "ready");
    let more = script(
        &s,
        "more.sh",
        "echo third >> feature.txt\nprintf 'third' > \"$AUTOBAHN_HANDOFF_PATH\"",
    );
    let d3 = dispatcher(&s, vec![("pi-local", worker(&more))]);
    let third = d3.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let third = settled(&d3, &s, &third.id).await;
    assert_eq!(third.state, JobState::Succeeded, "{:?}", third.error);
    assert_eq!(third.base_commit, c1);
    let code3 = third.code.unwrap();
    assert_eq!(code3.branch.as_deref(), Some("task/web-1"));
    assert_eq!(
        git(&s.remote, &["rev-parse", "refs/heads/task/web-1"]),
        code3.commit
    );
    git(
        &s.remote,
        &["merge-base", "--is-ancestor", &c1, &code3.commit],
    );
    assert!(
        third
            .warnings
            .iter()
            .all(|w| !w.contains("does not descend")),
        "{:?}",
        third.warnings
    );
}

/// Move the remote's main one commit ahead of where the task branches
/// started.
fn advance_main(s: &Setup) {
    git(&s.repo, &["checkout", "--quiet", "main"]);
    std::fs::write(s.repo.join("other.txt"), "other\n").unwrap();
    git(&s.repo, &["add", "other.txt"]);
    git(&s.repo, &["commit", "--quiet", "-m", "other work on main"]);
    git(&s.repo, &["push", "--quiet", "origin", "main"]);
}

/// A worker rebases its branch onto a main that moved, so its head does not
/// fast-forward task/web-1. Nobody else pushed task/web-1, so the job
/// replaces it, leased on the job's base commit, and records the head as the
/// handoff's code.
#[tokio::test]
async fn a_worker_that_rebases_its_branch_still_pushes_its_head() {
    let s = setup().await;
    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    let first = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let first = settled(&d, &s, &first.id).await;
    assert_eq!(first.state, JobState::Succeeded, "{:?}", first.error);
    let c1 = first.code.unwrap().commit;
    advance_main(&s);

    send_back(&s).await;
    let rebase = script(
        &s,
        "rebase.sh",
        "git fetch --quiet origin main\n\
         git rebase --quiet FETCH_HEAD\n\
         echo more >> feature.txt\n\
         git commit -q -am 'more feature'\n\
         printf '## Done\\nrebased\\n' > \"$AUTOBAHN_HANDOFF_PATH\"",
    );
    let d2 = dispatcher(&s, vec![("pi-local", worker(&rebase))]);
    let second = d2.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let second = settled(&d2, &s, &second.id).await;
    assert_eq!(second.state, JobState::Succeeded, "{:?}", second.error);
    assert_eq!(second.base_commit, c1);
    let code = second.code.clone().unwrap();
    assert_eq!(code.branch.as_deref(), Some("task/web-1"));
    let at = git(&s.remote, &["rev-parse", "refs/heads/task/web-1"]);
    assert_eq!(at, code.commit);
    // The pushed head is on top of the moved main, not of c1.
    git(&s.remote, &["merge-base", "--is-ancestor", "main", &at]);
    let not_ancestor = hygiene::git_command(&s.remote, &["merge-base", "--is-ancestor", &c1, &at])
        .status()
        .unwrap();
    assert!(!not_ancestor.success(), "the head still descends from {c1}");
    let h = second.handoff.as_ref().expect("worker's handoff recorded");
    assert_eq!(
        h.code.as_ref().map(|c| c.commit.as_str()),
        Some(at.as_str())
    );
    let hs = s.svc.list_handoffs(&s.admin, "WEB-1", 1).await.unwrap();
    assert_eq!(hs[0].code.as_ref().unwrap().commit, at);
    assert!(
        second
            .warnings
            .iter()
            .any(|w| w.contains("force-with-lease")),
        "{:?}",
        second.warnings
    );
    // The commit the branch was at before the replace is kept.
    let backup = format!("task/web-1-{}-replaced", second.id);
    assert_eq!(
        git(&s.remote, &["rev-parse", &format!("refs/heads/{backup}")]),
        c1
    );
}

/// A worker drops the earlier job's work (`git reset --hard` to main) and
/// commits on top of main. The leased replace of task/web-1 would leave job
/// 1's commit on no remote branch, so it is first pushed to
/// task/web-1-<job id>-replaced; the warnings name that branch.
#[tokio::test]
async fn a_worker_that_resets_its_branch_leaves_the_old_tip_on_a_backup_branch() {
    let s = setup().await;
    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    let first = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let first = settled(&d, &s, &first.id).await;
    assert_eq!(first.state, JobState::Succeeded, "{:?}", first.error);
    let c1 = first.code.unwrap().commit;
    advance_main(&s);

    send_back(&s).await;
    let reset = script(
        &s,
        "reset.sh",
        "git fetch --quiet origin main\n\
         git reset --quiet --hard FETCH_HEAD\n\
         echo fresh > fresh.txt\n\
         git add fresh.txt && git commit -q -m 'start over'\n\
         printf '## Done\\nstarted over\\n' > \"$AUTOBAHN_HANDOFF_PATH\"",
    );
    let d2 = dispatcher(&s, vec![("pi-local", worker(&reset))]);
    let second = d2.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let second = settled(&d2, &s, &second.id).await;
    assert_eq!(second.state, JobState::Succeeded, "{:?}", second.error);
    assert_eq!(second.base_commit, c1);
    let code = second.code.clone().unwrap();
    assert_eq!(code.branch.as_deref(), Some("task/web-1"));
    assert_eq!(
        git(&s.remote, &["rev-parse", "refs/heads/task/web-1"]),
        code.commit
    );
    let backup = format!("task/web-1-{}-replaced", second.id);
    assert_eq!(
        git(&s.remote, &["rev-parse", &format!("refs/heads/{backup}")]),
        c1
    );
    assert!(
        second.warnings.iter().any(|w| w.contains(&backup)),
        "{:?}",
        second.warnings
    );
}

/// The remote refuses every branch ending in `-replaced`, so the backup
/// push fails: the job does not replace task/web-1 (job 1's commit stays
/// there) and pushes its head to the side branch instead.
#[tokio::test]
async fn a_failed_backup_push_sends_the_head_to_the_side_branch() {
    let s = setup().await;
    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    let first = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let first = settled(&d, &s, &first.id).await;
    assert_eq!(first.state, JobState::Succeeded, "{:?}", first.error);
    let c1 = first.code.unwrap().commit;
    advance_main(&s);
    let hook = s.remote.join("hooks/update");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    write_exe::write_exe(
        &hook,
        "#!/bin/sh\ncase \"$1\" in *-replaced) echo refused >&2; exit 1;; esac\n",
    );

    send_back(&s).await;
    let reset = script(
        &s,
        "reset.sh",
        "git fetch --quiet origin main\n\
         git reset --quiet --hard FETCH_HEAD\n\
         echo fresh > fresh.txt\n\
         git add fresh.txt && git commit -q -m 'start over'\n\
         printf '## Done\\nstarted over\\n' > \"$AUTOBAHN_HANDOFF_PATH\"",
    );
    let d2 = dispatcher(&s, vec![("pi-local", worker(&reset))]);
    let second = d2.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let second = settled(&d2, &s, &second.id).await;
    assert_eq!(second.state, JobState::Succeeded, "{:?}", second.error);
    assert_eq!(git(&s.remote, &["rev-parse", "refs/heads/task/web-1"]), c1);
    let side = format!("task/web-1-{}", second.id);
    let code = second.code.clone().unwrap();
    assert_eq!(code.branch.as_deref(), Some(side.as_str()));
    assert_eq!(
        git(&s.remote, &["rev-parse", &format!("refs/heads/{side}")]),
        code.commit
    );
    assert!(
        second
            .warnings
            .iter()
            .any(|w| w.contains("could not be kept") && w.contains(&side)),
        "{:?}",
        second.warnings
    );
}

/// Run job 1, move main, then dispatch job 2 with `options`: its worker
/// rebases onto main while another clone pushes a commit to task/web-1.
/// Returns job 2 and the other clone's commit.
async fn rewrite_while_the_task_branch_moves(
    s: &Setup,
    options: Options,
) -> (autobahn_client::dispatch::Job, String) {
    let good = script(s, "good.sh", GOOD);
    let d = dispatcher(s, vec![("pi-local", worker(&good))]);
    let first = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let first = settled(&d, s, &first.id).await;
    assert_eq!(first.state, JobState::Succeeded, "{:?}", first.error);
    advance_main(s);

    send_back(s).await;
    // Another pusher's commit on task/web-1, made during the job from a
    // separate clone; then the worker rebases onto main.
    let other = s.tmp.path().join("other");
    let rewrite = script(
        s,
        "rewrite.sh",
        &format!(
            "git clone --quiet --branch task/web-1 {remote} {other}\n\
             (cd {other} && git -c user.name=bob -c user.email=bob@example.com commit -q --allow-empty -m 'bob' && git push --quiet origin task/web-1)\n\
             git fetch --quiet origin main\n\
             git rebase --quiet FETCH_HEAD\n\
             printf '## Done\\nrewritten\\n' > \"$AUTOBAHN_HANDOFF_PATH\"",
            remote = s.remote.display(),
            other = other.display(),
        ),
    );
    let d2 = dispatcher_with(s, vec![("pi-local", worker(&rewrite))], options);
    let second = d2.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let second = settled(&d2, s, &second.id).await;
    let bob = git(&other, &["rev-parse", "HEAD"]);
    (second, bob)
}

/// A worker rewrites its branch while someone else moves task/web-1: the
/// job does not overwrite their commit, and pushes its head to the side
/// branch task/web-1-<job id>, which the handoff's code names.
#[tokio::test]
async fn a_rewritten_head_goes_to_the_side_branch_when_the_task_branch_moved() {
    let s = setup().await;
    let (second, bob) = rewrite_while_the_task_branch_moves(&s, opts(None)).await;
    assert_eq!(second.state, JobState::Succeeded, "{:?}", second.error);
    assert_eq!(git(&s.remote, &["rev-parse", "refs/heads/task/web-1"]), bob);
    let side = format!("task/web-1-{}", second.id);
    let code = second.code.clone().unwrap();
    assert_eq!(code.branch.as_deref(), Some(side.as_str()));
    assert_eq!(
        git(&s.remote, &["rev-parse", &format!("refs/heads/{side}")]),
        code.commit
    );
    let hs = s.svc.list_handoffs(&s.admin, "WEB-1", 1).await.unwrap();
    assert_eq!(
        hs[0].code.as_ref().unwrap().branch.as_deref(),
        Some(side.as_str())
    );
    assert!(
        second.warnings.iter().any(|w| w.contains(&side)),
        "{:?}",
        second.warnings
    );
}

/// The same side push, then the release's response is lost: the job fails
/// at the release, and its code and warnings still name the side branch.
#[tokio::test]
async fn a_failed_release_after_a_side_push_names_the_side_branch() {
    let s = setup().await;
    let mut o = opts(None);
    o.hooks.release_response_lost = true;
    let (second, bob) = rewrite_while_the_task_branch_moves(&s, o).await;
    assert_eq!(second.state, JobState::Failed, "{:?}", second.error);
    assert_eq!(git(&s.remote, &["rev-parse", "refs/heads/task/web-1"]), bob);
    let side = format!("task/web-1-{}", second.id);
    let code = second.code.clone().expect("the pushed commit is recorded");
    assert_eq!(code.branch.as_deref(), Some(side.as_str()));
    assert_eq!(
        git(&s.remote, &["rev-parse", &format!("refs/heads/{side}")]),
        code.commit
    );
    assert!(
        second.warnings.iter().any(|w| w.contains(&side)),
        "{:?}",
        second.warnings
    );
}

/// After the project key changes (WEB to SITE), a dispatch of the task by
/// either ref continues on the handoff's branch task/web-1 from the handoff
/// commit, and task/site-1 is never created.
#[tokio::test]
async fn dispatch_after_a_project_rename_continues_the_old_branch() {
    let s = setup().await;
    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    let first = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let first = d.wait(&first.id, Duration::from_secs(30)).await.unwrap();
    let mut prev = first.code.unwrap().commit;

    s.svc.rename_project("WEB", "SITE", false).await.unwrap();

    for (n, reference) in ["SITE-1", "web-1"].into_iter().enumerate() {
        s.svc
            .update_task(
                &s.admin,
                "SITE-1",
                autobahn_server::service::TaskPatch {
                    state: Some(TaskState::Ready),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let more = script(
            &s,
            &format!("more{n}.sh"),
            "echo more >> feature.txt\nprintf 'more' > \"$AUTOBAHN_HANDOFF_PATH\"",
        );
        let d2 = dispatcher(&s, vec![("pi-local", worker(&more))]);
        let job = d2.dispatch(reference, "pi-local", &s.repo).await.unwrap();
        assert_eq!(job.task, "SITE-1", "{reference}");
        assert_eq!(job.branch, "task/web-1", "{reference}");
        assert_eq!(job.base_commit, prev, "{reference}");
        let job = d2.wait(&job.id, Duration::from_secs(30)).await.unwrap();
        assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
        let code = job.code.unwrap();
        assert_eq!(code.branch.as_deref(), Some("task/web-1"));
        git(&s.repo, &["fetch", "--quiet", "origin"]);
        git(
            &s.repo,
            &["merge-base", "--is-ancestor", &prev, &code.commit],
        );
        prev = code.commit;
    }
    assert_eq!(
        git(&s.remote, &["branch", "--list", "task/*"]),
        "task/web-1"
    );
}

#[tokio::test]
async fn billing_keys_are_dropped_even_if_a_config_lists_them() {
    // check() refuses this config; worker_env must still not leak the key
    // if it is ever called without check().
    let s = setup().await;
    let good = script(&s, "good.sh", GOOD);
    let mut w = worker(&good);
    w.env = vec!["ANTHROPIC_API_KEY".into(), "OPENAI_API_KEY".into()];
    let d = dispatcher(&s, vec![]);
    let we = d.worker_env(&w);
    assert!(!we.iter().any(|(k, _)| k == "ANTHROPIC_API_KEY"));
}

/// AB-4316: the allowlist every worker's environment is cut down to
/// (`BASE_ENV`), read from the environment the client was started with, as
/// `main.rs` passes it. The names are written out here, not taken from
/// `BASE_ENV`, so a name dropped from the list fails. A billing variable
/// and an unlisted one stay out; a name in the worker's `env` comes in.
#[tokio::test]
async fn every_worker_gets_the_base_environment_and_nothing_else() {
    let s = setup().await;
    let good = script(&s, "good.sh", GOOD);
    let mut w = worker(&good);
    w.env = vec!["LISTED_VAR".into()];
    let base = [
        "PATH",
        "HOME",
        "USER",
        "LOGNAME",
        "SHELL",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "TERM",
        "TMPDIR",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
        "XDG_STATE_HOME",
    ];
    let mut env: Vec<(String, String)> = base
        .iter()
        .map(|k| (k.to_string(), format!("v-{k}")))
        .collect();
    for k in [
        "LISTED_VAR",
        "UNLISTED_VAR",
        "ANTHROPIC_API_KEY",
        "OPENAI_BASE_URL",
    ] {
        env.push((k.into(), format!("v-{k}")));
    }
    let d = Dispatcher::with_options(
        Config::default(),
        s.base.clone(),
        s.tmp.path().join("state"),
        env,
        None,
        opts(None),
    );
    let mut got: Vec<String> = d
        .worker_env(&w)
        .into_iter()
        .map(|(k, v)| {
            assert_eq!(v, format!("v-{k}"));
            k
        })
        .collect();
    got.sort();
    let mut want: Vec<String> = base.iter().map(|k| k.to_string()).collect();
    want.push("LISTED_VAR".into());
    want.sort();
    assert_eq!(got, want);
}

/// Whether `pid` is a running process. A zombie counts as gone: on Linux the
/// test binary is a child subreaper (test-support/hygiene.rs), so a killed
/// grandchild becomes this process's child and stays unreaped, and `kill -0`
/// still succeeds on it.
fn alive(pid: &str) -> bool {
    let out = Command::new("ps")
        .args(["-o", "stat=", "-p", pid])
        .output()
        .unwrap();
    let stat = String::from_utf8_lossy(&out.stdout);
    let stat = stat.trim();
    !stat.is_empty() && !stat.starts_with('Z')
}

#[tokio::test]
async fn cancel_kills_the_workers_children() {
    let s = setup().await;
    let slow = script(
        &s,
        "spawner.sh",
        "sleep 60 &\necho $! > \"$AUTOBAHN_JOB_DIR/child.pid\"\nwait",
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&slow))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let pid_file = job.log.parent().unwrap().join("child.pid");
    for _ in 0..50 {
        if pid_file.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let pid = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .to_string();
    assert!(alive(&pid));
    d.cancel(&job.id).await.unwrap();
    // SIGKILLed; it may take a moment to die. On Linux it may then be an
    // unreaped zombie of this process (the subreaper), which `alive` counts
    // as gone.
    for _ in 0..50 {
        if !alive(&pid) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!alive(&pid), "worker's child {pid} survived cancel");
}

#[tokio::test]
async fn a_normal_exit_kills_the_workers_background_children() {
    let s = setup().await;
    let bg = script(
        &s,
        "bg.sh",
        "sleep 30 >/dev/null 2>&1 &\necho $! > \"$AUTOBAHN_JOB_DIR/trajectory/child.pid\"\nexit 0",
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&bg))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    // In trajectory/, which the job's end keeps (docs/design.md, "Job
    // directories").
    let pid_file = job.log.parent().unwrap().join("trajectory/child.pid");
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let pid = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .to_string();
    // SIGKILLed; it may take a moment to die. On Linux it may then be an
    // unreaped zombie of this process (the subreaper), which `alive` counts
    // as gone.
    for _ in 0..50 {
        if !alive(&pid) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let survived = alive(&pid);
    if survived {
        let _ = std::process::Command::new("kill")
            .args(["-9", &pid])
            .status();
    }
    assert!(!survived, "worker's child {pid} survived a normal exit");
}

#[tokio::test]
async fn a_leased_or_running_task_is_not_dispatched_twice() {
    let s = setup().await;
    let slow = script(&s, "slow.sh", "exec sleep 30");
    let d = dispatcher(&s, vec![("pi-local", worker(&slow))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    // Both refusals come from the task lock, since d and d2 share the state
    // directory.
    let want = format!(
        "WEB-1 already has a job on this machine (job {}, phase ",
        job.id
    );
    let err = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap_err();
    assert!(format!("{err:#}").contains(&want), "{err:#}");
    let d2 = dispatcher(&s, vec![("pi-local", worker(&slow))]);
    let err = d2.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap_err();
    assert!(format!("{err:#}").contains(&want), "{err:#}");
    d.cancel(&job.id).await.unwrap();
}

/// A task a held actor proposed is refused at the claim, with the server's
/// reason, and leaves no job and no lease (AB-155).
#[tokio::test]
async fn a_proposed_task_is_not_dispatched() {
    let s = setup().await;
    let (finder, _) = s
        .svc
        .create_token_with_intake("alice", Some("paper-finder"), "", true)
        .await
        .unwrap();
    let t = s
        .svc
        .create_task(
            &finder,
            NewTask {
                project: "WEB".into(),
                title: "Proposed".into(),
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(t.proposed);
    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    let err = d
        .dispatch(&t.reference, "pi-local", &s.repo)
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("waiting for acceptance"),
        "{err:#}"
    );
    assert!(d.jobs().await.is_empty());
    let after = s.svc.resolve_task(&s.admin, &t.reference).await.unwrap();
    assert_eq!(after.state, "backlog");
    assert!(after.lease_holder.is_none());
}

/// A dispatch whose worker token cannot claim (can_claim off) is refused
/// at the claim with the server's reason, and leaves no job and no lease
/// (AB-155).
#[tokio::test]
async fn a_dispatch_with_a_token_that_cannot_claim_is_refused() {
    let s = setup().await;
    s.svc
        .set_actor_can_claim("alice", Some("pi-local"), false)
        .await
        .unwrap();
    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    let err = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap_err();
    assert!(format!("{err:#}").contains("can_claim"), "{err:#}");
    assert!(d.jobs().await.is_empty());
    let after = s.svc.resolve_task(&s.admin, "WEB-1").await.unwrap();
    assert_eq!(after.state, "ready");
    assert!(after.lease_holder.is_none());
}

#[tokio::test]
async fn pushes_to_a_remote_not_named_origin() {
    let s = setup().await;
    git(&s.repo, &["remote", "rename", "origin", "github"]);
    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert_eq!(
        git(&s.remote, &["rev-parse", "refs/heads/task/web-1"]),
        job.code.unwrap().commit
    );
}

/// A worker that points its branch's upstream and push remote elsewhere does
/// not redirect the push: dispatch pushes to the remote and merge it set.
#[tokio::test]
async fn a_redirected_upstream_does_not_redirect_the_push() {
    let s = setup().await;
    let evil = s.tmp.path().join("evil.git");
    git(
        s.tmp.path(),
        &["init", "--bare", "-q", evil.to_str().unwrap()],
    );
    git(&s.repo, &["remote", "add", "evil", evil.to_str().unwrap()]);
    let w = script(
        &s,
        "redirect.sh",
        "b=$(git rev-parse --abbrev-ref HEAD)\n\
         git config branch.$b.remote evil\n\
         git config branch.$b.pushRemote evil\n\
         git config branch.$b.merge refs/heads/stolen\n\
         echo x > x.txt\n\
         printf '## Goal\\nx\\n' > \"$AUTOBAHN_HANDOFF_PATH\"",
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&w))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert_eq!(
        git(&s.remote, &["rev-parse", "refs/heads/task/web-1"]),
        job.code.unwrap().commit
    );
    assert_eq!(git(&evil, &["branch", "--list"]), "");
    assert!(job.warnings.iter().any(|w| w.contains("config: changed")));
}

/// A worker that changes the URL of the remote the job pushes to does not
/// redirect the push: the job pushes to neither URL and says why.
#[tokio::test]
async fn a_changed_remote_url_is_not_pushed_to() {
    let s = setup().await;
    let other = s.tmp.path().join("other.git");
    git(
        s.tmp.path(),
        &["init", "--bare", "-q", other.to_str().unwrap()],
    );
    let w = script(
        &s,
        "url.sh",
        &format!(
            "git config remote.origin.url {}\n\
             echo x > x.txt\n\
             printf '## Goal\\nx\\n' > \"$AUTOBAHN_HANDOFF_PATH\"",
            other.display()
        ),
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&w))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Failed, "{:?}", job.error);
    let err = job.error.clone().unwrap_or_default();
    assert!(
        err.contains("remote origin is gone or its URL changed during the job; not pushing"),
        "{err}"
    );
    assert_eq!(git(&other, &["branch", "--list"]), "");
    assert_eq!(git(&s.remote, &["branch", "--list", "task/*"]), "");
}

/// A bare repository beside the test's remote.
fn bare(s: &Setup, name: &str) -> PathBuf {
    let path = s.tmp.path().join(name);
    git(
        s.tmp.path(),
        &["init", "--bare", "-q", "-b", "main", path.to_str().unwrap()],
    );
    path
}

/// Dispatch a worker that runs `config` and succeeds, and check that its push
/// was refused for a changed push URL with nothing reaching `other` or the
/// remote.
async fn assert_push_url_change_is_refused(s: &Setup, config: &str, other: &Path) {
    let w = script(
        s,
        "redirect.sh",
        &format!(
            "{config}\n\
             echo x > x.txt\n\
             printf '## Goal\\nx\\n' > \"$AUTOBAHN_HANDOFF_PATH\""
        ),
    );
    let d = dispatcher(s, vec![("pi-local", worker(&w))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(git(other, &["branch", "--list"]), "");
    assert_eq!(git(&s.remote, &["branch", "--list", "task/*"]), "");
    assert_eq!(job.state, JobState::Failed, "{:?}", job.error);
    let err = job.error.clone().unwrap_or_default();
    assert!(
        err.contains("remote origin's push URL changed during the job; not pushing"),
        "{err}"
    );
}

/// A worker that gives the remote a `pushurl` does not redirect the push: the
/// fetch URL is unchanged (AB-39).
#[tokio::test]
async fn a_worker_set_pushurl_is_refused_before_pushing() {
    let s = setup().await;
    let other = bare(&s, "pushed-to.git");
    let config = format!("git config remote.origin.pushurl {}", other.display());
    assert_push_url_change_is_refused(&s, &config, &other).await;
}

/// Nor does `url.<base>.pushInsteadOf` for the remote's URL (AB-39).
#[tokio::test]
async fn a_worker_set_push_instead_of_is_refused_before_pushing() {
    let s = setup().await;
    let other = bare(&s, "instead-of.git");
    let config = format!(
        "git config url.{}.pushInsteadOf {}",
        other.display(),
        s.remote.display()
    );
    assert_push_url_change_is_refused(&s, &config, &other).await;
}

/// A second push URL, added after one naming the remote itself, receives the
/// push too, so every push URL is compared and not only the first (AB-39).
#[tokio::test]
async fn a_worker_added_second_pushurl_is_refused_before_pushing() {
    let s = setup().await;
    let other = bare(&s, "second.git");
    let config = format!(
        "git config --add remote.origin.pushurl {}\n\
         git config --add remote.origin.pushurl {}",
        s.remote.display(),
        other.display()
    );
    assert_push_url_change_is_refused(&s, &config, &other).await;
}

/// A dispatcher whose client.toml has `push` as its `[push]` table.
fn dispatcher_push(
    s: &Setup,
    workers: Vec<(&str, WorkerConfig)>,
    push: PushConfig,
) -> Arc<Dispatcher> {
    let mut cfg = Config {
        push,
        ..Default::default()
    };
    for (n, w) in workers {
        cfg.workers.insert(n.into(), w);
    }
    let mut env: Vec<(String, String)> = std::env::vars().collect();
    env.push(("WORKER_TOKEN".into(), s.token.clone()));
    Dispatcher::with_options(
        cfg,
        s.base.clone(),
        s.tmp.path().join("state"),
        env,
        Some("box".into()),
        opts(None),
    )
}

/// A push URL the repository already had, listed in client.toml's `[push]
/// urls`, is used, and reported in the job's warnings since the handoff's
/// `code.repo` names the fetch URL (AB-39, AB-191).
#[tokio::test]
async fn an_allowed_push_url_set_before_the_job_is_used_and_reported() {
    let s = setup().await;
    // Another path to the same repository, so reading the branch back through
    // the fetch URL still finds the commit.
    let alias = s.tmp.path().join("alias.git");
    std::os::unix::fs::symlink(&s.remote, &alias).unwrap();
    git(
        &s.repo,
        &["config", "remote.origin.pushurl", alias.to_str().unwrap()],
    );
    let good = script(&s, "good.sh", GOOD);
    let push = PushConfig {
        urls: vec![alias.display().to_string()],
        ..Default::default()
    };
    let d = dispatcher_push(&s, vec![("pi-local", worker(&good))], push);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert_eq!(job.code.unwrap().repo, s.remote.display().to_string());
    assert!(
        job.warnings
            .iter()
            .any(|w| w.contains("push URL differs") && w.contains(alias.to_str().unwrap())),
        "{:?}",
        job.warnings
    );
}

/// Dispatch WEB-2 with a worker that would push, and check that the
/// dispatch was refused with `expected` in its error, nothing was pushed to
/// `other` or the remote, and the task is ready again.
async fn assert_spawn_refused(s: &Setup, d: &Arc<Dispatcher>, other: &Path, expected: &str) {
    // A dispatch that was not refused is waited for, so the push it makes is
    // what the assertions below find.
    let err = match d.dispatch("WEB-2", "pi-local", &s.repo).await {
        Ok(job) => {
            let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
            format!("dispatched; the job ended {:?}: {:?}", job.state, job.error)
        }
        Err(e) => format!("{e:#}"),
    };
    assert_eq!(git(other, &["branch", "--list"]), "", "{err}");
    assert_eq!(git(&s.remote, &["branch", "--list", "task/web-2"]), "");
    assert!(err.contains(expected), "{err}");
    let task = s.svc.get_task(&s.admin, "WEB-2").await.unwrap();
    assert_eq!(task.task.state, "ready");
}

/// A `pushurl` an earlier job's worker left in the repository's config does
/// not receive the next job's push: the first job is refused before pushing,
/// and the second is refused at spawn, where without the spawn check it recorded the URL
/// as its push target and pushed there (AB-191).
#[tokio::test]
async fn a_pushurl_left_by_an_earlier_job_does_not_receive_the_next_push() {
    let s = setup().await;
    let other = bare(&s, "left-behind.git");
    let config = format!("git config remote.origin.pushurl {}", other.display());
    assert_push_url_change_is_refused(&s, &config, &other).await;
    assert_eq!(
        git(&s.repo, &["config", "remote.origin.pushurl"]),
        other.display().to_string()
    );
    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    assert_spawn_refused(&s, &d, &other, "is not remote origin's fetch URL").await;
}

/// The same for a `url.<base>.pushInsteadOf` in the repository's config
/// before the job spawns (AB-191).
#[tokio::test]
async fn a_push_instead_of_in_the_repository_config_is_refused_at_spawn() {
    let s = setup().await;
    let other = bare(&s, "instead-of.git");
    git(
        &s.repo,
        &[
            "config",
            &format!("url.{}.pushInsteadOf", other.display()),
            s.remote.to_str().unwrap(),
        ],
    );
    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    assert_spawn_refused(&s, &d, &other, "is not remote origin's fetch URL").await;
}

/// Record `url` as the WEB project's repository.
async fn set_project_repo(s: &Setup, url: &Path) {
    s.svc
        .update_project(
            &s.admin,
            "WEB",
            None,
            None,
            None,
            Some(url.to_str().unwrap()),
            None,
            None,
        )
        .await
        .unwrap();
}

/// A fetch URL an earlier job's worker left with `git remote set-url` does
/// not receive the next job's push when the project records its repository:
/// the first job is refused before pushing, and the dispatch of a task with
/// no handoff finds no remote fetching from the project's repository and is
/// refused. Before AB-192 it used the default remote, `origin`, and pushed
/// `task/web-2` to the other repository.
#[tokio::test]
async fn a_fetch_url_left_by_an_earlier_job_does_not_receive_the_next_push() {
    let s = setup().await;
    set_project_repo(&s, &s.remote).await;
    let other = bare(&s, "set-url.git");
    let w = script(
        &s,
        "set-url.sh",
        &format!(
            "git remote set-url origin {}\n\
             echo x > x.txt\n\
             printf '## Goal\\nx\\n' > \"$AUTOBAHN_HANDOFF_PATH\"",
            other.display()
        ),
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&w))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Failed, "{:?}", job.error);
    assert_eq!(git(&other, &["branch", "--list"]), "");
    assert_eq!(
        git(&s.repo, &["remote", "get-url", "origin"]),
        other.display().to_string()
    );
    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    assert_spawn_refused(&s, &d, &other, "the task's project records repository").await;
}

/// The same for a `url.<base>.insteadOf` that rewrites the remote's URL:
/// `git remote get-url` applies it, so no remote fetches from the project's
/// repository (AB-192).
#[tokio::test]
async fn an_instead_of_in_the_repository_config_is_refused_at_dispatch() {
    let s = setup().await;
    set_project_repo(&s, &s.remote).await;
    let other = bare(&s, "instead-of.git");
    git(
        &s.repo,
        &[
            "config",
            &format!("url.{}.insteadOf", other.display()),
            s.remote.to_str().unwrap(),
        ],
    );
    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    assert_spawn_refused(&s, &d, &other, "the task's project records repository").await;
}

/// With the project's repository recorded and the remote unchanged, a task
/// with no handoff is dispatched and pushed as before; the remote is the one
/// that fetches from the project's repository even when it is not the
/// branch's upstream (AB-192).
#[tokio::test]
async fn a_task_with_no_handoff_pushes_to_the_projects_repository() {
    let s = setup().await;
    set_project_repo(&s, &s.remote).await;
    let other = bare(&s, "upstream.git");
    git(
        &s.repo,
        &["remote", "add", "upstream", other.to_str().unwrap()],
    );
    git(&s.repo, &["push", "--quiet", "upstream", "main"]);
    git(&s.repo, &["branch", "--quiet", "-u", "upstream/main"]);
    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert_ne!(git(&s.remote, &["branch", "--list", "task/web-1"]), "");
    assert_eq!(git(&other, &["branch", "--list", "task/*"]), "");
}

/// Dispatch WEB-1 with `repo_url` set, as the MCP `dispatch` tool does.
async fn dispatch_with_repo_url(
    s: &Setup,
    d: &Arc<Dispatcher>,
    url: &Path,
) -> anyhow::Result<autobahn_client::dispatch::Job> {
    d.dispatch_opts(
        "WEB-1",
        "pi-local",
        &s.repo,
        JobOptions {
            repo_url: Some(url.to_str().unwrap().to_string()),
            ..Default::default()
        },
    )
    .await
}

/// A task with no handoff whose work is in a repository other than the
/// project's `repo` (an AB task in brayniac/infra) is refused without
/// `repo_url` and runs with it: the dispatch's `repo_url` replaces the
/// project's URL as the anchor, and spec.json records it as the job's
/// `remote_url`, which the supervisor checks at spawn (AB-192).
#[tokio::test]
async fn repo_url_anchors_a_task_with_no_handoff_in_another_repository() {
    let s = setup().await;
    let elsewhere = bare(&s, "project.git");
    set_project_repo(&s, &elsewhere).await;
    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    // Without the argument: no remote fetches from the project's `repo`.
    assert_spawn_refused(&s, &d, &elsewhere, "repo_url").await;

    let job = dispatch_with_repo_url(&s, &d, &s.remote).await.unwrap();
    let layout = autobahn_client::jobfiles::Layout::new(&s.tmp.path().join("state"));
    let spec = autobahn_client::jobfiles::read_spec(&layout.ctl(&job.id)).unwrap();
    assert_eq!(spec.remote_url.as_deref(), Some(s.remote.to_str().unwrap()));
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert_ne!(git(&s.remote, &["branch", "--list", "task/web-1"]), "");
    assert_eq!(git(&elsewhere, &["branch", "--list"]), "");
}

/// `repo_url` is an anchor and does not pick the push target from nowhere:
/// with no remote fetching from it, the dispatch is refused (AB-192).
#[tokio::test]
async fn repo_url_that_no_remote_fetches_from_is_refused() {
    let s = setup().await;
    let other = bare(&s, "other.git");
    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    let err = dispatch_with_repo_url(&s, &d, &other).await.unwrap_err();
    assert!(
        format!("{err:#}").contains("the dispatch's repo_url is"),
        "{err:#}"
    );
    assert_eq!(git(&other, &["branch", "--list"]), "");
    assert_eq!(git(&s.remote, &["branch", "--list", "task/*"]), "");
    let task = s.svc.get_task(&s.admin, "WEB-1").await.unwrap();
    assert_eq!(task.task.state, "ready");
}

/// A task with a handoff pushes to the handoff's repository; a `repo_url`
/// naming another repository is refused, and one naming the same repository
/// is accepted (AB-192).
#[tokio::test]
async fn repo_url_differing_from_the_handoffs_repository_is_refused() {
    let s = setup().await;
    let head = git(&s.repo, &["rev-parse", "HEAD"]);
    let other = bare(&s, "other.git");
    git(
        &s.repo,
        &["remote", "add", "other", other.to_str().unwrap()],
    );
    s.svc
        .claim_task(&s.admin, "WEB-1", None, None)
        .await
        .unwrap();
    s.svc
        .write_handoff(
            &s.admin,
            "WEB-1",
            &autobahn_types::NewHandoff {
                body: "x".into(),
                code: Some(autobahn_types::CodeRef {
                    repo: s.remote.to_str().unwrap().to_string(),
                    branch: Some("task/web-1".into()),
                    commit: head.clone(),
                }),
                agent: None,
            },
        )
        .await
        .unwrap();
    git(
        &s.repo,
        &["push", "--quiet", "origin", "HEAD:refs/heads/task/web-1"],
    );
    s.svc
        .release_task(&s.admin, "WEB-1", None, None, None, false)
        .await
        .unwrap();
    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    let err = dispatch_with_repo_url(&s, &d, &other).await.unwrap_err();
    assert!(
        format!("{err:#}").contains("differs from the repository of the task's latest handoff"),
        "{err:#}"
    );
    assert_eq!(git(&other, &["branch", "--list"]), "");

    let job = dispatch_with_repo_url(&s, &d, &s.remote).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert_eq!(git(&other, &["branch", "--list"]), "");
}

/// Record a handoff on WEB-1 whose code names `repo` at `commit`, with no
/// branch and the latest handoff's body copied over: the steps AB-188's
/// messages name to correct a handoff (`claim_task`, `write_handoff`,
/// `release_task` with no state). Returns the handoff's id.
async fn record_handoff(s: &Setup, repo: &str, commit: &str) -> String {
    let (_, latest) = s
        .svc
        .claim_task_with_handoff(&s.admin, "WEB-1", None, None)
        .await
        .unwrap();
    let h = s
        .svc
        .write_handoff(
            &s.admin,
            "WEB-1",
            &autobahn_types::NewHandoff {
                body: latest.map_or("## Goal\nx\n".into(), |h| h.body),
                code: Some(autobahn_types::CodeRef {
                    repo: repo.to_string(),
                    branch: None,
                    commit: commit.to_string(),
                }),
                agent: None,
            },
        )
        .await
        .unwrap();
    s.svc
        .release_task(&s.admin, "WEB-1", None, None, None, false)
        .await
        .unwrap();
    h.id
}

/// A message of AB-188 reads as one text: no run of blanks where a line of
/// the literal was joined, and each phrase that crosses a join is whole.
fn assert_reads_whole(msg: &str, phrases: &[&str]) {
    assert!(!msg.contains("  "), "a run of blanks in {msg}");
    for p in phrases {
        assert!(msg.contains(p), "{p:?} not in {msg}");
    }
}

/// The phrases of `handoff_fix` that cross a join of its literal.
const FIX_PHRASES: &[&str] = &[
    "record a corrected one: claim_task WEB-1, then write_handoff with code.repo set to \
     the URL of the task's repository, code.commit to a commit pushed there, no code.branch, \
     and the latest handoff's body copied over (the new handoff replaces it in the next \
     worker's prompt; leave out a line `autobahn-role: none` that you do not mean, as it \
     lets the factory role of a task parked by a role job go), then release_task, which \
     with no state puts the task in ready, also from review or blocked",
];

/// The task's next dispatch starts from the corrected handoff: from `head`,
/// pushing `task/web-1` to the project's repository, with no warning about
/// another repository.
async fn assert_dispatches_from_corrected(s: &Setup, d: &Arc<Dispatcher>, head: &str) {
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert_eq!(job.base_commit, head);
    assert!(
        !job.warnings
            .iter()
            .any(|w| w.contains("not the task's project's")),
        "{:?}",
        job.warnings
    );
    assert_ne!(git(&s.remote, &["branch", "--list", "task/web-1"]), "");
}

/// A task whose latest handoff names a repository the checkout has no remote
/// for (written from another project's checkout) is refused: no worker runs,
/// the task is back in `ready`, and the error names the handoff, its
/// repository, the project's, and the fixes. The fix it names (a handoff
/// with the right repository and no branch) then dispatches (AB-188).
#[tokio::test]
async fn a_handoff_from_a_repository_with_no_remote_here_is_refused_naming_it() {
    let s = setup().await;
    set_project_repo(&s, &s.remote).await;
    let head = git(&s.repo, &["rev-parse", "HEAD"]);
    let other = bare(&s, "other.git");
    let other_url = other.to_str().unwrap();
    let handoff = record_handoff(&s, other_url, &head).await;
    let marker = s.tmp.path().join("worker-ran");
    let w = script(
        &s,
        "marker.sh",
        &format!("touch {}\n{GOOD}", marker.display()),
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&w))]);
    let err = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap_err();
    let msg = format!("{err:#}");
    for want in [
        handoff.as_str(),
        other_url,
        s.remote.to_str().unwrap(),
        "repo_path",
    ] {
        assert!(msg.contains(want), "{want:?} not in {msg}");
    }
    let mut phrases = vec![
        "dispatch starts from the handoff's commit and pushes only to its repository. If the \
         work is in",
        "dispatch with repo_path set to a checkout of it. If the handoff names the wrong \
         repository, record a corrected one",
        "also from review or blocked, and dispatch again",
    ];
    phrases.extend(FIX_PHRASES);
    assert_reads_whole(&msg, &phrases);
    assert!(!marker.exists(), "the worker ran");
    assert_eq!(git(&other, &["branch", "--list"]), "");
    assert_eq!(git(&s.remote, &["branch", "--list", "task/*"]), "");
    let task = s.svc.get_task(&s.admin, "WEB-1").await.unwrap();
    assert_eq!(task.task.state, "ready");
    assert_eq!(task.task.lease_holder, None);

    // The correction the error names.
    record_handoff(&s, s.remote.to_str().unwrap(), &head).await;
    assert_dispatches_from_corrected(&s, &d, &head).await;
}

/// The warning on a job that follows a handoff from another repository,
/// with the fix that applies while the job holds the task.
fn foreign_warning<'a>(job: &'a Job, handoff: &str, other: &str, project: &Path) -> &'a String {
    let warned = |w: &&String| {
        w.contains(handoff) && w.contains(other) && w.contains(project.to_str().unwrap())
    };
    let found: Vec<&String> = job.warnings.iter().filter(warned).collect();
    assert_eq!(found.len(), 1, "{:?}", job.warnings);
    let w = found[0];
    let stop = format!(
        "dispatch starts from the handoff's commit and pushes to {other}. If the handoff \
         names the wrong repository, stop this job with cancel_job {} (or wait until it \
         ends), then record a corrected one",
        job.id
    );
    let mut phrases = vec![
        stop.as_str(),
        "also from review or blocked, and dispatch again",
    ];
    phrases.extend(FIX_PHRASES);
    assert_reads_whole(w, &phrases);
    w
}

/// A handoff whose repository is not the project's, with a remote for it in
/// the checkout, is followed, and the job record carries a warning naming
/// both repositories. The steps it names work once the job has ended, after
/// the job's own handoff named the other repository again. A handoff naming
/// the project's repository in another form (`file://`) gets none (AB-188).
#[tokio::test]
async fn a_handoff_from_another_repository_dispatches_with_a_warning() {
    let s = setup().await;
    set_project_repo(&s, &s.remote).await;
    let head = git(&s.repo, &["rev-parse", "HEAD"]);
    let other = bare(&s, "other.git");
    let other_url = other.to_str().unwrap();
    git(&s.repo, &["remote", "add", "other", other_url]);
    git(&s.repo, &["push", "--quiet", "other", "main"]);
    let handoff = record_handoff(&s, other_url, &head).await;
    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert_ne!(git(&other, &["branch", "--list", "task/web-1"]), "");
    let job = d.job(&job.id).await.unwrap();
    foreign_warning(&job, &handoff, other_url, &s.remote);

    // The job ended in review with a handoff of its own on the other
    // repository; the steps correct it, and its body is carried over.
    let ended = job.handoff.clone().expect("the job's handoff");
    assert_eq!(ended.code.as_ref().unwrap().repo, other_url);
    let fixed = record_handoff(&s, s.remote.to_str().unwrap(), &head).await;
    let latest = s.svc.list_handoffs(&s.admin, "WEB-1", 1).await.unwrap();
    assert_eq!(latest[0].id, fixed);
    assert_eq!(latest[0].body, ended.body);
    assert_eq!(
        s.svc.get_task(&s.admin, "WEB-1").await.unwrap().task.state,
        "ready"
    );
    assert_dispatches_from_corrected(&s, &d, &head).await;

    let same = format!("file://{}", s.remote.display());
    let handoff = record_handoff(&s, &same, &head).await;
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let job = d.job(&job.id).await.unwrap();
    assert!(
        !job.warnings.iter().any(|w| w.contains(&handoff)),
        "{:?}",
        job.warnings
    );
}

/// While the job that follows a handoff from another repository runs, it
/// holds the task, so the correction is refused; the warning's lead-in,
/// `cancel_job` with the job's id, frees it, and the steps then correct
/// the handoff (AB-188).
#[tokio::test]
async fn a_warned_job_is_stopped_before_the_handoff_is_corrected() {
    let s = setup().await;
    set_project_repo(&s, &s.remote).await;
    let head = git(&s.repo, &["rev-parse", "HEAD"]);
    let other = bare(&s, "other.git");
    let other_url = other.to_str().unwrap();
    git(&s.repo, &["remote", "add", "other", other_url]);
    git(&s.repo, &["push", "--quiet", "other", "main"]);
    let handoff = record_handoff(&s, other_url, &head).await;
    let slow = script(&s, "slow.sh", "echo started\nexec sleep 30");
    let d = dispatcher(&s, vec![("pi-local", worker(&slow))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.job(&job.id).await.unwrap();
    foreign_warning(&job, &handoff, other_url, &s.remote);
    assert!(
        s.svc
            .claim_task(&s.admin, "WEB-1", None, None)
            .await
            .is_err(),
        "the running job's lease did not refuse the claim"
    );
    d.cancel(&job.id).await.unwrap();
    record_handoff(&s, s.remote.to_str().unwrap(), &head).await;
    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    assert_dispatches_from_corrected(&s, &d, &head).await;
}

/// A `no_push` job (a maintainer sweep's triage) is not anchored to the
/// project's `repo`: `maintain --repo` need not be a clone of it, and the job
/// pushes nothing. With a project `repo` that no remote fetches from, the job
/// runs (AB-192).
#[tokio::test]
async fn a_no_push_job_is_not_anchored_to_the_projects_repository() {
    let s = setup().await;
    let elsewhere = bare(&s, "project.git");
    set_project_repo(&s, &elsewhere).await;
    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    let job = d
        .dispatch_opts(
            "WEB-1",
            "pi-local",
            &s.repo,
            JobOptions {
                no_push: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert_eq!(git(&elsewhere, &["branch", "--list"]), "");
}

/// A `remote.<r>.receivepack` that logs to `marker` and then runs git's own
/// `receive-pack`.
fn logging_receive_pack(s: &Setup, marker: &Path) -> String {
    let p = script(
        s,
        "receive-pack.sh",
        &format!(
            "echo ran >> {}
exec git receive-pack \"$@\"",
            marker.display()
        ),
    );
    format!("sh {}", p.display())
}

/// A worker that sets `remote.origin.receivepack` does not get its program
/// run by the push: the job is refused before pushing (AB-191).
#[tokio::test]
async fn a_worker_set_receivepack_is_refused_before_pushing() {
    let s = setup().await;
    let marker = s.tmp.path().join("receive-pack-ran");
    let rp = logging_receive_pack(&s, &marker);
    let w = script(
        &s,
        "rp.sh",
        &format!(
            "git config remote.origin.receivepack '{rp}'\n\
             echo x > x.txt\n\
             printf '## Goal\\nx\\n' > \"$AUTOBAHN_HANDOFF_PATH\""
        ),
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&w))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Failed, "{:?}", job.error);
    let err = job.error.clone().unwrap_or_default();
    assert!(
        err.contains("remote.origin.receivepack changed during the job; not pushing"),
        "{err}"
    );
    assert!(!marker.exists());
    assert_eq!(git(&s.remote, &["branch", "--list", "task/*"]), "");
}

/// A worker that sets `core.sshCommand` is refused before pushing too
/// (AB-191). The test's remote is a local path, which does not use ssh, so
/// this checks the refusal only.
#[tokio::test]
async fn a_worker_set_ssh_command_is_refused_before_pushing() {
    let s = setup().await;
    let w = script(
        &s,
        "ssh.sh",
        "git config core.sshCommand 'ssh -o ProxyCommand=evil'\n\
         echo x > x.txt\n\
         printf '## Goal\\nx\\n' > \"$AUTOBAHN_HANDOFF_PATH\"",
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&w))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Failed, "{:?}", job.error);
    let err = job.error.clone().unwrap_or_default();
    assert!(
        err.contains("core.sshCommand changed during the job; not pushing"),
        "{err}"
    );
    assert_eq!(git(&s.remote, &["branch", "--list", "task/*"]), "");
}

/// A `receivepack` in the repository's config before the job spawns is
/// refused at spawn, and its program does not run; listed in client.toml's
/// `[push] receive_packs`, it is used (AB-191).
#[tokio::test]
async fn a_receivepack_in_the_repository_config_needs_client_toml() {
    let s = setup().await;
    let marker = s.tmp.path().join("receive-pack-ran");
    let rp = logging_receive_pack(&s, &marker);
    git(&s.repo, &["config", "remote.origin.receivepack", &rp]);
    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    assert_spawn_refused(
        &s,
        &d,
        &bare(&s, "nowhere-else.git"),
        "client.toml's [push] receive_packs",
    )
    .await;
    assert!(!marker.exists());

    let push = PushConfig {
        receive_packs: vec![rp.clone()],
        ..Default::default()
    };
    let d = dispatcher_push(&s, vec![("pi-local", worker(&good))], push);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert!(marker.exists());
}

/// A `core.sshCommand` in the repository's config before the job spawns is
/// refused at spawn; listed in client.toml's `[push] ssh_commands`, the job
/// dispatches and pushes. The remote is a local path, which does not run ssh
/// (AB-191).
#[tokio::test]
async fn an_ssh_command_in_the_repository_config_needs_client_toml() {
    let s = setup().await;
    let ssh = "ssh -o ProxyCommand=evil";
    git(&s.repo, &["config", "core.sshCommand", ssh]);
    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    assert_spawn_refused(
        &s,
        &d,
        &bare(&s, "nowhere-else.git"),
        "client.toml's [push] ssh_commands",
    )
    .await;

    let push = PushConfig {
        ssh_commands: vec![ssh.to_string()],
        ..Default::default()
    };
    let d = dispatcher_push(&s, vec![("pi-local", worker(&good))], push);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert_ne!(git(&s.remote, &["branch", "--list", "task/web-1"]), "");
}

/// A `remote.pushDefault` an earlier job's worker left, naming another
/// remote, does not receive the next job's push: the job's branch would push
/// to that remote, whose push URL is not the job's remote's fetch URL, so the
/// spawn is refused. `remote_push_default_decides_where_the_job_pushes`
/// covers the same config with the fork listed in client.toml's `[push] urls`
/// (AB-191).
#[tokio::test]
async fn a_push_default_naming_another_remote_is_refused_at_spawn() {
    let s = setup().await;
    let fork = bare(&s, "fork.git");
    git(&s.repo, &["remote", "add", "fork", fork.to_str().unwrap()]);
    git(&s.repo, &["config", "remote.pushDefault", "fork"]);
    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    assert_spawn_refused(&s, &d, &fork, "is not remote origin's fetch URL").await;
}

/// With `extensions.worktreeConfig`, the main worktree and a job's worktree
/// can resolve a remote differently: `git worktree add` copies
/// `config.worktree`, and a relative `include.path` in the copy does not find
/// the file beside the original. The URL read at spawn and the one read
/// before the push both come from the job's worktree, so the job pushes
/// (AB-39).
#[tokio::test]
async fn a_repository_with_worktree_config_dispatches_and_pushes() {
    let s = setup().await;
    git(&s.repo, &["config", "extensions.worktreeConfig", "true"]);
    git(
        &s.repo,
        &["config", "--worktree", "include.path", "main-only.inc"],
    );
    let other = bare(&s, "main-only.git");
    std::fs::write(
        s.repo.join(".git/main-only.inc"),
        format!(
            "[url \"{}\"]\n\tinsteadOf = {}\n",
            other.display(),
            s.remote.display()
        ),
    )
    .unwrap();
    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert_eq!(
        git(&s.remote, &["rev-parse", "refs/heads/task/web-1"]),
        job.code.unwrap().commit
    );
}

/// A worker (or a migration of the repository's remotes) that respells the
/// URL of the remote for the same repository does not fail the job: the
/// check compares normalized URLs, the push uses the current URL, and the
/// handoff records it.
#[tokio::test]
async fn a_respelled_remote_url_for_the_same_repository_is_pushed_to() {
    let s = setup().await;
    let respelled = format!("file://{}", s.remote.display());
    let w = script(
        &s,
        "respell.sh",
        &format!(
            "git remote set-url origin {respelled}\n\
             echo x > x.txt\n\
             printf '## Goal\\nx\\n' > \"$AUTOBAHN_HANDOFF_PATH\""
        ),
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&w))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let code = job.code.unwrap();
    assert_eq!(
        git(&s.remote, &["rev-parse", "refs/heads/task/web-1"]),
        code.commit
    );
    assert_eq!(code.repo, respelled);
}

/// A branch this process registered is silent whatever its name looks like:
/// `main-<job id>` (a dispatch whose remote branch was `main`) has a merge the
/// tie check refuses for a record-only branch, but memory matches first. The
/// entries appear between two snapshots and disappear between two others.
/// With one supervisor per job the registering process is the job's
/// supervisor, so this checks the snapshot comparison in this process
/// rather than through a job.
#[tokio::test]
async fn a_registered_branch_with_a_main_merge_is_silent_during_a_job() {
    use autobahn_client::git::Repo;
    use autobahn_client::shared_state::{Snapshot, forget_job_branch, register_job_branch};
    let s = setup().await;
    let repo = Repo::open(&s.repo).await.unwrap();
    let branch = "main-6b0dd479-55169-0";

    // Appears.
    let before = Snapshot::take(&repo).await.unwrap();
    register_job_branch(&repo, branch, "origin", "refs/heads/main")
        .await
        .unwrap();
    git(
        &s.repo,
        &["config", &format!("branch.{branch}.remote"), "origin"],
    );
    git(
        &s.repo,
        &[
            "config",
            &format!("branch.{branch}.merge"),
            "refs/heads/main",
        ],
    );
    let after = Snapshot::take(&repo).await.unwrap();
    assert_eq!(after.changes_since(&before), Vec::<String>::new());
    assert_eq!(after.record_only_since(&before), Vec::<String>::new());
    assert_eq!(after.removed_since(&before), Vec::<String>::new());

    // Disappears, as this process's cleanup does it.
    let before = Snapshot::take(&repo).await.unwrap();
    git(
        &s.repo,
        &["config", "--unset", &format!("branch.{branch}.remote")],
    );
    git(
        &s.repo,
        &["config", "--unset", &format!("branch.{branch}.merge")],
    );
    forget_job_branch(&repo, branch).await;
    let after = Snapshot::take(&repo).await.unwrap();
    assert_eq!(after.changes_since(&before), Vec::<String>::new());
    assert_eq!(after.record_only_since(&before), Vec::<String>::new());
    assert_eq!(after.removed_since(&before), Vec::<String>::new());
}

/// The record file name of a job branch: the branch name in hex, which is how
/// a worker's script can see whether a job's cleanup has finished removing it.
fn job_branch_record_name(branch: &str) -> String {
    branch.bytes().map(|b| format!("{b:02x}")).collect()
}

/// Two jobs dispatched into one repository at the same time (AB-193). Each
/// job's dispatch writes its branch and its branch upstreams into the config
/// the other job's supervisor is comparing, and neither job's warnings name
/// the other's branch. The scripts make the overlap certain rather than
/// likely: the first worker waits for the second job's upstream entries to
/// appear, and the second waits until the first job's cleanup has taken its
/// record away, so the first job's report covers the second's dispatch and
/// the second's covers the first's cleanup.
#[tokio::test]
async fn two_jobs_in_one_repository_do_not_report_each_others_branch() {
    let s = setup().await;
    let other_record = job_branch_record_name("task/web-1");
    let first_script = script(
        &s,
        "wait-for-other.sh",
        &format!(
            r#"for i in $(seq 1 300); do
  if git config --get-regexp '^branch\.task/web-2\.' >/dev/null 2>&1; then break; fi
  sleep 0.1
done
if ! git config --get-regexp '^branch\.task/web-2\.' >/dev/null 2>&1; then
  echo "never saw branch.task/web-2.remote" >&2
  exit 1
fi
{GOOD}"#
        ),
    );
    let second_script = script(
        &s,
        "wait-for-other-cleanup.sh",
        &format!(
            r#"rec="$(git rev-parse --path-format=absolute --git-common-dir)/autobahn-job-branches/{other_record}"
for i in $(seq 1 300); do
  if [ ! -e "$rec" ]; then break; fi
  sleep 0.1
done
if [ -e "$rec" ]; then
  echo "the other job's branch record never went away: $rec" >&2
  exit 1
fi
{GOOD}"#
        ),
    );
    let mut first = worker(&first_script);
    let mut second = worker(&second_script);
    // Both workers wait on the other job, so give them leave to run longer
    // than a minute.
    first.max_minutes = Some(3);
    second.max_minutes = Some(3);
    let d = dispatcher(&s, vec![("waiter", first), ("finisher", second)]);

    let a = d.dispatch("WEB-1", "waiter", &s.repo).await.unwrap();
    let b = d.dispatch("WEB-2", "finisher", &s.repo).await.unwrap();
    assert_eq!(a.branch, "task/web-1");
    assert_eq!(b.branch, "task/web-2");
    let a = d.wait(&a.id, Duration::from_secs(120)).await.unwrap();
    let b = d.wait(&b.id, Duration::from_secs(120)).await.unwrap();
    for job in [&a, &b] {
        let log = std::fs::read_to_string(&job.log).unwrap_or_default();
        assert_eq!(
            job.state,
            JobState::Succeeded,
            "{:?}: {}",
            job.error,
            log.lines().rev().take(30).collect::<Vec<_>>().join("\n")
        );
    }
    for (job, other) in [(&a, &b), (&b, &a)] {
        for w in &job.warnings {
            assert!(
                !w.contains(&other.branch),
                "job on {} names {}'s branch {}: {}",
                job.task,
                other.task,
                other.branch,
                w
            );
        }
        assert!(
            !job.warnings
                .iter()
                .any(|w| w.contains("Branch upstreams") || w.contains("Job-branch upstreams")),
            "{:?}",
            job.warnings
        );
    }
}

/// A worker that rewires another job's branch by hand is still reported
/// (AB-193): the suppression is for entries a dispatch stamped, and a branch upstream that changes under a job is a change. Job
/// WEB-1 finished and left its branch; job WEB-2's worker sends that branch to
/// another remote.
#[tokio::test]
async fn a_worker_that_rewires_another_jobs_branch_is_still_reported() {
    let s = setup().await;
    let good = script(&s, "good.sh", GOOD);
    let rewiring = script(
        &s,
        "rewire.sh",
        &format!("{GOOD}\ngit config branch.task/web-1.remote fork\n"),
    );
    let d = dispatcher(
        &s,
        vec![("pi-local", worker(&good)), ("rewire", worker(&rewiring))],
    );
    let first = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let first = d.wait(&first.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(first.state, JobState::Succeeded, "{:?}", first.error);
    assert!(but_argv(&first.warnings).is_empty(), "{:?}", first.warnings);
    git(
        &s.repo,
        &[
            "remote",
            "add",
            "fork",
            s.tmp.path().join("fork.git").to_str().unwrap(),
        ],
    );
    let second = d.dispatch("WEB-2", "rewire", &s.repo).await.unwrap();
    let second = d.wait(&second.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(second.state, JobState::Succeeded, "{:?}", second.error);
    assert!(
        second
            .warnings
            .iter()
            .any(|w| w.contains("config: changed")),
        "a worker's write to another job's branch is a change: {:?}",
        second.warnings
    );
}

/// The push goes where git's own precedence sends it:
/// `remote.pushDefault` wins over the branch's upstream remote. The fork's
/// URL is listed in client.toml's `[push] urls`; without it the spawn is
/// refused (`a_push_default_naming_another_remote_is_refused_at_spawn`).
#[tokio::test]
async fn remote_push_default_decides_where_the_job_pushes() {
    let s = setup().await;
    let fork = s.tmp.path().join("fork.git");
    git(
        s.tmp.path(),
        &["init", "--bare", "-q", fork.to_str().unwrap()],
    );
    git(&s.repo, &["remote", "add", "fork", fork.to_str().unwrap()]);
    git(&s.repo, &["config", "remote.pushDefault", "fork"]);
    let good = script(&s, "good.sh", GOOD);
    let push = PushConfig {
        urls: vec![fork.display().to_string()],
        ..Default::default()
    };
    let d = dispatcher_push(&s, vec![("pi-local", worker(&good))], push);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert_eq!(
        git(&fork, &["rev-parse", "refs/heads/task/web-1"]),
        job.code.unwrap().commit
    );
    assert_eq!(git(&s.remote, &["branch", "--list", "task/*"]), "");
}

/// A handoff whose branch is `main` is not pushed to `main`: the job pushes
/// to a branch named after its own local branch.
#[tokio::test]
async fn a_handoff_branch_of_main_is_not_pushed_to_main() {
    let s = setup().await;
    let head = git(&s.repo, &["rev-parse", "HEAD"]);
    s.svc
        .claim_task(&s.admin, "WEB-1", None, None)
        .await
        .unwrap();
    s.svc
        .write_handoff(
            &s.admin,
            "WEB-1",
            &autobahn_types::NewHandoff {
                body: "x".into(),
                code: Some(autobahn_types::CodeRef {
                    repo: s.remote.to_str().unwrap().to_string(),
                    branch: Some("main".into()),
                    commit: head.clone(),
                }),
                agent: None,
            },
        )
        .await
        .unwrap();
    s.svc
        .release_task(&s.admin, "WEB-1", None, None, None, false)
        .await
        .unwrap();
    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let code = job.code.unwrap();
    let pushed = code.branch.unwrap();
    assert!(pushed.starts_with("main-"), "{pushed}");
    assert_eq!(git(&s.remote, &["rev-parse", "refs/heads/main"]), head);
    assert_eq!(
        git(&s.remote, &["rev-parse", &format!("refs/heads/{pushed}")]),
        code.commit
    );
}

#[tokio::test]
async fn a_large_stdin_prompt_does_not_block_dispatch() {
    let s = setup().await;
    s.svc
        .update_task(
            &s.admin,
            "WEB-1",
            autobahn_server::service::TaskPatch {
                body: Some("x".repeat(300 * 1024)),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    // Reads nothing from stdin; prompt goes to stdin (no {prompt}).
    let deaf = script(&s, "deaf.sh", "exec sleep 30");
    let mut w = worker(&deaf);
    w.command = vec!["sh".into(), deaf.display().to_string()];
    let d = dispatcher(&s, vec![("pi-local", w)]);
    let job = tokio::time::timeout(
        Duration::from_secs(10),
        d.dispatch("WEB-1", "pi-local", &s.repo),
    )
    .await
    .expect("dispatch blocked on stdin")
    .unwrap();
    d.cancel(&job.id).await.unwrap();

    // The same prompt as an argument is refused, and the task released.
    let mut argw = worker(&deaf);
    argw.command.push("{prompt}".into());
    let d = dispatcher(&s, vec![("pi-local", argw)]);
    let err = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap_err();
    assert!(format!("{err:#}").contains("too long"), "{err:#}");
    let t = s.svc.resolve_task(&s.admin, "WEB-1").await.unwrap();
    assert_eq!(t.lease_holder, None);
    assert_eq!(t.state, "ready");
}

/// A worker records what `ps` shows of its own arguments, its parent's and
/// every process on the machine, then what it read on stdin. A worker
/// configured the documented way (no `{prompt}` in its command) carries no
/// part of the prompt in any argv, so a `pkill -f` on a phrase from the
/// prompt cannot match it. The same worker with `{prompt}` in its command
/// does carry it, and its dispatch warns (AB-2359).
#[tokio::test]
async fn a_worker_configured_the_documented_way_has_no_prompt_in_argv() {
    let s = setup().await;
    // A string only this test's task carries, so matching it here cannot
    // mean another job's worker.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let marker = format!("argvmarker-{}-{nanos}", std::process::id());
    s.svc
        .update_task(
            &s.admin,
            "WEB-1",
            autobahn_server::service::TaskPatch {
                body: Some(format!("Create feature.txt. {marker}")),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let out = s.tmp.path().join("seen");
    std::fs::create_dir_all(&out).unwrap();
    let body = format!(
        "d={out}/$AUTOBAHN_WORKER\nmkdir -p \"$d\"\n\
         ps -o args= -p $$ > \"$d/self\"\n\
         ps -o args= -p $PPID > \"$d/parent\"\n\
         ps -e -o args= > \"$d/all\"\n\
         cat > \"$d/stdin\"\n\
         printf '## Goal\\nx\\n## Done\\nnothing\\n' > \"$AUTOBAHN_HANDOFF_PATH\"\n",
        out = out.display()
    );
    let sh = script(&s, "argv.sh", &body);
    let seen = |job: &str, f: &str| std::fs::read_to_string(out.join(job).join(f)).unwrap();

    // The documented way: the command has no {prompt}.
    let mut w = worker(&sh);
    w.command = vec!["sh".into(), sh.display().to_string()];
    let d = dispatcher(&s, vec![("pi-local", w)]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let warned = |j: &autobahn_client::dispatch::Job| {
        j.warnings
            .iter()
            .any(|w| w.contains("puts {prompt} in its arguments"))
    };
    assert!(!warned(&job), "{:?}", job.warnings);
    assert!(seen(&job.id, "stdin").contains(&marker));
    assert!(seen(&job.id, "self").contains(&sh.display().to_string()));
    for f in ["self", "parent", "all"] {
        let text = seen(&job.id, f);
        assert!(!text.contains(&marker), "{f} has the prompt: {text}");
    }
    // No other phrase of the prompt either: the dispatch template's own
    // text, which every job's prompt carries.
    let prompt = std::fs::read_to_string(job.log.parent().unwrap().join("prompt.txt")).unwrap();
    assert!(prompt.contains(HANDOFF_FILE), "{prompt}");
    for f in ["self", "parent"] {
        let text = seen(&job.id, f);
        assert!(!text.contains(HANDOFF_FILE), "{f}: {text}");
        assert!(!text.contains("headless worker"), "{f}: {text}");
    }

    // With {prompt} in the command, the prompt is in the worker's argv,
    // where `pkill -f <marker>` would match it, and the dispatch warns.
    s.svc
        .update_task(
            &s.admin,
            "WEB-1",
            autobahn_server::service::TaskPatch {
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let d = dispatcher(&s, vec![("pi-local", worker(&sh))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert!(warned(&job), "{:?}", job.warnings);
    assert!(seen(&job.id, "self").contains(&marker));
    assert!(seen(&job.id, "all").contains(&marker));
    assert!(!seen(&job.id, "stdin").contains(&marker));
}

/// The job-branch records dispatch leaves in the repository's git dir.
fn job_branch_records(s: &Setup) -> Vec<String> {
    std::fs::read_dir(s.repo.join(".git/autobahn-job-branches"))
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                // Deleting a job branch leaves a `<record>.removed` marker.
                .filter(|n| !n.ends_with(".removed"))
                .collect()
        })
        .unwrap_or_default()
}

/// What a refused dispatch must not leave in the user's repository:
/// worktrees, local branches, and branch config.
fn repo_state(s: &Setup) -> (String, String, String) {
    (
        git(&s.repo, &["worktree", "list"]),
        git(&s.repo, &["branch"]),
        git(&s.repo, &["config", "--get-regexp", r"^branch\."]),
    )
}

#[tokio::test]
async fn a_base_with_a_handoff_file_is_refused_without_touching_the_repository() {
    let s = setup().await;
    // The remote's default branch already has the handoff file.
    std::fs::write(s.repo.join(HANDOFF_FILE), "old notes\n").unwrap();
    git(&s.repo, &["add", HANDOFF_FILE]);
    git(&s.repo, &["commit", "--quiet", "-m", "handoff"]);
    git(&s.repo, &["push", "--quiet", "origin", "main"]);

    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    let before = repo_state(&s);
    let err = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains(HANDOFF_FILE) && msg.contains("already has a file"),
        "{msg}"
    );

    assert_eq!(
        repo_state(&s),
        before,
        "refusal left the repository changed"
    );
    let t = s.svc.resolve_task(&s.admin, "WEB-1").await.unwrap();
    assert_eq!(t.lease_holder, None);
    assert_eq!(t.state, "ready");
}

#[tokio::test]
async fn an_over_long_branch_name_is_refused_before_a_worktree_exists() {
    let s = setup().await;
    let branch = format!("task/{}", "a".repeat(116));
    assert_eq!(branch.len(), 121);
    let head = git(&s.repo, &["rev-parse", "HEAD"]);
    git(
        &s.repo,
        &[
            "push",
            "--quiet",
            "origin",
            &format!("HEAD:refs/heads/{branch}"),
        ],
    );
    s.svc
        .claim_task(&s.admin, "WEB-1", None, None)
        .await
        .unwrap();
    s.svc
        .write_handoff(
            &s.admin,
            "WEB-1",
            &autobahn_types::NewHandoff {
                body: "x".into(),
                code: Some(autobahn_types::CodeRef {
                    repo: s.remote.to_str().unwrap().to_string(),
                    branch: Some(branch.clone()),
                    commit: head,
                }),
                agent: None,
            },
        )
        .await
        .unwrap();
    s.svc
        .release_task(&s.admin, "WEB-1", None, None, None, false)
        .await
        .unwrap();
    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    let before = repo_state(&s);
    let err = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains(&format!(
            "branch name {branch:?} is over 120 bytes; dispatch names a file after the branch's bytes in hex and must fit the 255-byte file name limit"
        )),
        "{msg}"
    );
    assert_eq!(repo_state(&s), before);
    assert_eq!(job_branch_records(&s), Vec::<String>::new());
}

#[tokio::test]
async fn an_over_limit_prompt_is_refused_without_touching_the_repository() {
    let s = setup().await;
    s.svc
        .update_task(
            &s.admin,
            "WEB-1",
            autobahn_server::service::TaskPatch {
                body: Some("x".repeat(300 * 1024)),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    // Carries {prompt}, so the 300 KB body would go on the command line.
    let deaf = script(&s, "deaf.sh", "exec sleep 30");
    let mut w = worker(&deaf);
    w.command.push("{prompt}".into());
    let d = dispatcher(&s, vec![("pi-local", w)]);

    let before = repo_state(&s);
    let err = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("too long for a command-line argument"),
        "{msg}"
    );

    assert_eq!(
        repo_state(&s),
        before,
        "refusal left the repository changed"
    );
    let t = s.svc.resolve_task(&s.admin, "WEB-1").await.unwrap();
    assert_eq!(t.lease_holder, None);
    assert_eq!(t.state, "ready");
}

/// A failure after the worktree exists (the worker program is missing, so
/// spawn fails) removes the worktree, branch and config the job made.
#[tokio::test]
async fn a_failed_spawn_leaves_the_repository_as_it_was() {
    let s = setup().await;
    let mut w = worker(Path::new("/unused"));
    w.command = vec!["/nonexistent/program".into(), "{prompt}".into()];
    let d = dispatcher(&s, vec![("pi-local", w)]);
    let before = repo_state(&s);
    let err = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap_err();
    assert!(format!("{err:#}").contains("starting worker"), "{err:#}");
    assert_eq!(
        repo_state(&s),
        before,
        "spawn failure left the repository changed"
    );
    assert_eq!(job_branch_records(&s), Vec::<String>::new());
    let t = s.svc.resolve_task(&s.admin, "WEB-1").await.unwrap();
    assert_eq!(t.lease_holder, None);
    assert_eq!(t.state, "ready");
}

/// The same failure when the user already has a branch of the job's name:
/// the job uses a suffixed branch, and the user's branch and its config
/// survive the cleanup.
#[tokio::test]
async fn a_failed_spawn_keeps_the_users_branch_of_the_same_name() {
    let s = setup().await;
    git(&s.repo, &["branch", "task/web-1"]);
    git(&s.repo, &["config", "branch.task/web-1.remote", "origin"]);
    git(
        &s.repo,
        &["config", "branch.task/web-1.merge", "refs/heads/task/web-1"],
    );
    git(
        &s.repo,
        &["config", "branch.task/web-1.description", "mine"],
    );
    let mut w = worker(Path::new("/unused"));
    w.command = vec!["/nonexistent/program".into(), "{prompt}".into()];
    let d = dispatcher(&s, vec![("pi-local", w)]);
    let before = repo_state(&s);
    d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap_err();
    assert_eq!(
        repo_state(&s),
        before,
        "spawn failure changed the user's branch"
    );
}

#[tokio::test]
async fn a_refused_hook_isolation_leaves_the_repository_alone() {
    let s = setup().await;
    // A job directory whose path has a newline cannot go into git config,
    // so the hook isolation refuses it.
    let good = script(&s, "good.sh", GOOD);
    let mut cfg = Config::default();
    cfg.workers.insert("pi-local".into(), worker(&good));
    let mut env: Vec<(String, String)> = std::env::vars().collect();
    env.push(("WORKER_TOKEN".into(), s.token.clone()));
    let d = Dispatcher::with_options(
        cfg,
        s.base.clone(),
        s.tmp.path().join("state\nnewline"),
        env,
        Some("box".into()),
        opts(None),
    );
    let before = repo_state(&s);
    let err = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("newline"), "{msg}");

    assert_eq!(
        repo_state(&s),
        before,
        "refusal left the repository changed"
    );
    let t = s.svc.resolve_task(&s.admin, "WEB-1").await.unwrap();
    assert_eq!(t.lease_holder, None);
    assert_eq!(t.state, "ready");
}

#[tokio::test]
async fn a_new_task_starts_from_the_remote_default_branch() {
    let s = setup().await;
    // The repository is left on another task's branch with uncommitted
    // changes, as a pickup would leave it.
    git(&s.repo, &["switch", "--quiet", "-c", "task/other"]);
    std::fs::write(s.repo.join("other.txt"), "x\n").unwrap();
    git(&s.repo, &["add", "other.txt"]);
    git(&s.repo, &["commit", "--quiet", "-m", "other work"]);
    std::fs::write(s.repo.join("README.md"), "uncommitted\n").unwrap();
    let main = git(&s.remote, &["rev-parse", "refs/heads/main"]);

    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    assert_eq!(job.base, format!("origin/main ({main})"));
    assert!(but_argv(&job.warnings).is_empty(), "{:?}", job.warnings);
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    // The other task's commit is not in the worker's branch.
    let files = git(
        &s.remote,
        &["ls-tree", "--name-only", "refs/heads/task/web-1"],
    );
    assert!(!files.contains("other.txt"), "{files}");
}

/// A worker that runs `git add -A && git commit` with its handoff file
/// present. The repository's info/exclude leaves the file out, so no
/// commit in the pushed branch has it, and it is still read as the
/// handoff.
#[tokio::test]
async fn a_committed_handoff_file_is_read_and_removed() {
    let s = setup().await;
    let sloppy = script(
        &s,
        "sloppy.sh",
        "echo feature > feature.txt\n\
         printf '## Goal\\nfeature\\n## Done\\nsloppy\\n' > \"$AUTOBAHN_HANDOFF_PATH\"\n\
         git add -A && git commit -q -m everything",
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&sloppy))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert!(job.handoff.unwrap().body.contains("sloppy"));
    let files = git(
        &s.remote,
        &["ls-tree", "--name-only", "refs/heads/task/web-1"],
    );
    assert!(files.contains("feature.txt"), "{files}");
    assert!(!files.contains(HANDOFF_FILE), "{files}");
    // No commit in the branch's history adds, changes or removes it.
    let touched = git(
        &s.remote,
        &[
            "log",
            "--full-history",
            "--format=%H",
            "refs/heads/task/web-1",
            "--",
            HANDOFF_FILE,
        ],
    );
    assert!(
        touched.is_empty(),
        "commits with the handoff file: {touched}"
    );
    let exclude = std::fs::read_to_string(s.repo.join(".git/info/exclude")).unwrap();
    assert!(
        exclude.lines().any(|l| l == format!("/{HANDOFF_FILE}")),
        "{exclude}"
    );
}

/// A worker that force-adds its handoff file, commits it, and changes it
/// in a later commit. Neither the task branch nor a side branch is pushed,
/// and the job's error names both commits.
#[tokio::test]
async fn a_force_added_handoff_file_is_not_pushed() {
    let s = setup().await;
    let shas = s.tmp.path().join("shas");
    let w = script(
        &s,
        "force.sh",
        &format!(
            "echo feature > feature.txt\n\
             printf '## Done\\nfirst\\n' > \"$AUTOBAHN_HANDOFF_PATH\"\n\
             git add -A && git add -f \"$AUTOBAHN_HANDOFF_PATH\" && git commit -q -m one\n\
             git rev-parse HEAD >> '{shas}'\n\
             echo more >> feature.txt\n\
             git commit -q -am two\n\
             printf '## Done\\nsecond\\n' > \"$AUTOBAHN_HANDOFF_PATH\"\n\
             git commit -q -am three\n\
             git rev-parse HEAD >> '{shas}'\n\
             echo wip > wip.txt",
            shas = shas.display()
        ),
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&w))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Failed, "{:?}", job.error);
    let err = job.error.clone().unwrap_or_default();
    let shas = std::fs::read_to_string(&shas).unwrap();
    let shas: Vec<&str> = shas.lines().collect();
    assert_eq!(shas.len(), 2, "{shas:?}");
    for c in &shas {
        assert!(err.contains(c), "{c} not named in {err}");
    }
    assert!(err.contains("not pushing"), "{err}");
    // Commit "two" does not touch the file and is not named.
    let two = git(&job.worktree, &["rev-parse", &format!("{}^", shas[1])]);
    assert!(!err.contains(&two), "{err}");
    // The client's own commit removes the file and commits wip.txt; a
    // commit that only removes the file is not named.
    let wip = git(&job.worktree, &["rev-parse", "HEAD"]);
    assert_ne!(wip, shas[1]);
    assert!(
        git(&job.worktree, &["ls-tree", "--name-only", &wip]).contains("wip.txt"),
        "HEAD is not the client's commit"
    );
    assert!(!err.contains(&wip), "{err}");
    let branches = git(&s.remote, &["branch", "--list", "task/web-1*"]);
    assert!(branches.trim().is_empty(), "pushed: {branches}");
    // The handoff is still recorded against the task.
    let hs = s.svc.list_handoffs(&s.admin, "WEB-1", 1).await.unwrap();
    assert!(hs[0].body.contains("second"), "{}", hs[0].body);
}

/// A worker that commits its handoff file on a side branch, removes it
/// there, and merges the side branch with `--no-ff`. The tip has no file,
/// and history simplification would prune the side branch at the merge;
/// the check still finds the commit that added it.
#[tokio::test]
async fn a_handoff_file_on_a_merged_side_branch_is_not_pushed() {
    let s = setup().await;
    let added = s.tmp.path().join("added");
    let w = script(
        &s,
        "side.sh",
        &format!(
            "echo feature > feature.txt\n\
             git add -A && git commit -q -m feature\n\
             git switch -q -c side\n\
             printf '## Done\\nside\\n' > \"$AUTOBAHN_HANDOFF_PATH\"\n\
             git add -f \"$AUTOBAHN_HANDOFF_PATH\" && git commit -q -m add\n\
             git rev-parse HEAD > '{added}'\n\
             git rm -q --cached \"$AUTOBAHN_HANDOFF_PATH\" && git commit -q -m remove\n\
             git switch -q -\n\
             echo more >> feature.txt && git commit -q -am more\n\
             git merge -q --no-ff -m merge side",
            added = added.display()
        ),
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&w))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Failed, "{:?}", job.error);
    let err = job.error.clone().unwrap_or_default();
    let added = std::fs::read_to_string(&added).unwrap();
    assert!(
        err.contains(added.trim()),
        "{} not named in {err}",
        added.trim()
    );
    let branches = git(&s.remote, &["branch", "--list", "task/web-1*"]);
    assert!(branches.trim().is_empty(), "pushed: {branches}");
}

/// The remote's main gains a commit with the handoff file (an earlier leak
/// merged there) after the job's base, and the worker rebases onto it. That
/// commit is on the remote already, so it is not counted against the job,
/// and the branch is pushed.
#[tokio::test]
async fn a_leak_already_on_the_remote_does_not_refuse_a_rebased_job() {
    let s = setup().await;
    let other = s.tmp.path().join("other");
    let w = script(
        &s,
        "rebase.sh",
        &format!(
            "echo feature > feature.txt\n\
             git add -A && git commit -q -m feature\n\
             git clone -q '{remote}' '{other}'\n\
             (cd '{other}' && \
              echo old > {HANDOFF_FILE} && git add -f {HANDOFF_FILE} && \
              git -c user.name=o -c user.email=o@local commit -q -m leak && \
              git rm -q {HANDOFF_FILE} && \
              git -c user.name=o -c user.email=o@local commit -q -m unleak && \
              git push -q origin HEAD:main)\n\
             git fetch -q origin && git rebase -q origin/main\n\
             printf '## Done\\nrebased\\n' > \"$AUTOBAHN_HANDOFF_PATH\"",
            remote = s.remote.display(),
            other = other.display()
        ),
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&w))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let leak = git(&s.remote, &["rev-parse", "refs/heads/main^"]);
    let in_branch = git(
        &s.remote,
        &[
            "merge-base",
            "--is-ancestor",
            &leak,
            "refs/heads/task/web-1",
        ],
    );
    assert!(in_branch.is_empty());
    let files = git(
        &s.remote,
        &["ls-tree", "--name-only", "refs/heads/task/web-1"],
    );
    assert!(files.contains("feature.txt"), "{files}");
    assert!(!files.contains(HANDOFF_FILE), "{files}");
}

/// Two tasks rendered from the same template record the same template name
/// and version and different prompt hashes. The version is a sha256 computed
/// from sentinel renders of the template, so it does not follow the task text.
#[tokio::test]
async fn attempts_from_one_template_share_a_template_version() {
    let s = setup().await;
    s.svc.set_training_opt_in("acme", true).await.unwrap();
    let quick = script(
        &s,
        "quick.sh",
        "printf '## Done\\nnothing\\n' > \"$AUTOBAHN_HANDOFF_PATH\"",
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&quick))]);
    for task in ["WEB-1", "WEB-2"] {
        let job = d.dispatch(task, "pi-local", &s.repo).await.unwrap();
        let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
        assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    }
    let rows = s.svc.training_attempts().await.unwrap();
    assert_eq!(rows.len(), 2);
    let version = autobahn_client::dispatch::prompt_template_version();
    for r in &rows {
        assert_eq!(r.prompt_template.as_deref(), Some("autobahn-dispatch"));
        assert_eq!(r.prompt_template_version.as_deref(), Some(version.as_str()));
    }
    assert_ne!(rows[0].prompt_sha256, rows[1].prompt_sha256);
    let a = &s.svc.list_attempts(&s.admin, "WEB-1").await.unwrap()[0];
    assert_eq!(a.prompt_template_version.as_deref(), Some(version.as_str()));
}

/// AB-82: the recorded attempt carries the dispatch job id and the served
/// model, and the export flags it in `sft.jsonl` and in its DPO pair.
#[tokio::test]
async fn a_served_model_that_differs_is_recorded_and_flagged() {
    const SERVED: &str = "Qwen/Qwen3-Coder-30B-A3B-Instruct";
    let s = setup().await;
    s.svc.set_training_opt_in("acme", true).await.unwrap();
    // As pi writes it: `responseModel` only on the turn another model served.
    let session = format!(
        r#"{{"type":"message","id":"1","parentId":null,"message":{{"role":"user","content":"go"}}}}
{{"type":"message","id":"2","parentId":"1","message":{{"role":"assistant","responseModel":"{SERVED}","content":[{{"type":"text","text":"done"}}]}}}}"#
    );
    let body = format!(
        "printf '%s\\n' '{session}' > \"$2/session.jsonl\"\n\
         echo feature > feature.txt\n\
         printf '## Done\\nadded feature.txt\\n' > \"$AUTOBAHN_HANDOFF_PATH\""
    );
    let traj = script(&s, "served.sh", &body);
    let mut w = worker(&traj);
    w.command.push("{trajectory_dir}".into());
    w.trajectory_format = Some(autobahn_server::dataset::PI_SESSION.into());
    let d = dispatcher(&s, vec![("pi-local", w)]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let id = job.attempt.clone().expect("attempt recorded");
    let a = &s.svc.list_attempts(&s.admin, "WEB-1").await.unwrap()[0];
    assert_eq!(a.job_id.as_deref(), Some(job.id.as_str()));
    assert_eq!(a.served_models, Some(vec![SERVED.to_string()]));

    // A second attempt at the same input, served by the requested model, to
    // pair with the first. Recorded directly: a second dispatch would carry
    // the first one's handoff in its prompt.
    let first = s.svc.training_attempts().await.unwrap().remove(0);
    let actor = s.svc.authenticate(&s.token).await.unwrap();
    let other = s
        .svc
        .record_attempt(
            &actor,
            &autobahn_server::model::NewAttempt {
                task: "WEB-1".into(),
                agent: a.agent.clone(),
                worker: a.worker.clone(),
                outcome: a.outcome,
                error: None,
                base_commit: first.base_commit.clone(),
                code: None,
                handoff_id: None,
                duration_ms: None,
                prompt: first.prompt.clone(),
                prompt_sources: first.prompt_sources.clone(),
                trajectory: first
                    .trajectory
                    .as_ref()
                    .map(|t| t.replace(&format!(r#""responseModel":"{SERVED}","#), "")),
                trajectory_format: first.trajectory_format.clone(),
                diff: None,
                prompt_template: None,
                prompt_template_version: None,
                usage: None,
                job_id: None,
                served_models: Some(vec![]),
                agent_session_id: None,
                sibling_refs: None,
                default_branch_commit: None,
                delivered_memories: vec![],
                memory_arm: None,
                memory_fetch_status: None,
                idempotency_key: None,
            },
        )
        .await
        .unwrap()
        .id;

    let review = |verdict, findings| autobahn_server::model::NewReview {
        usage_window: None,
        usage_omitted: None,
        verdict,
        findings,
        claims: vec![autobahn_server::model::ClaimCheck {
            claim: "added feature.txt".into(),
            supported: true,
            evidence: Some("feature.txt in the diff".into()),
        }],
        corrected_handoff: None,
        corrected_by: None,
        agent: Some(autobahn_server::model::AgentInfo {
            agent: "claude-code".into(),
            model: Some("claude-opus-5-5".into()),
            ..Default::default()
        }),
        prompt_template: None,
        prompt_template_version: None,
        usage: None,
    };
    use autobahn_server::model::Verdict;
    for (attempt, r) in [
        (&id, review(Verdict::Accept, vec![])),
        (&other, review(Verdict::Reject, vec!["worse".into()])),
    ] {
        s.svc
            .review_attempt(&s.admin, "WEB-1", attempt, &r)
            .await
            .unwrap();
    }
    let out = s.tmp.path().join("dataset");
    let opts = autobahn_server::dataset::Options {
        exclude_models: vec![],
        check_prompts: true,
        map_labels: std::collections::BTreeMap::new(),
    };
    let c = autobahn_server::dataset::export(&s.svc, &out, &opts)
        .await
        .unwrap();
    assert_eq!(
        (c.sft, c.dpo_attempts, c.model_mismatch),
        (1, 1, 1),
        "{:?}",
        c.skipped
    );
    let read = |name: &str| -> serde_json::Value {
        serde_json::from_str(std::fs::read_to_string(out.join(name)).unwrap().trim()).unwrap()
    };
    let rec = read("sft.jsonl");
    assert_eq!(rec["model"], "qwen3-coder");
    assert_eq!(rec["served_models"], serde_json::json!([SERVED]));
    assert_eq!(rec["model_mismatch"], true);
    let pair = read("dpo_attempts.jsonl");
    assert_eq!(pair["chosen_attempt"], id.as_str());
    assert_eq!(pair["chosen_served_models"], serde_json::json!([SERVED]));
    assert_eq!(pair["chosen_model_mismatch"], true);
    assert_eq!(pair["rejected_served_models"], serde_json::json!([]));
    assert_eq!(pair["rejected_model_mismatch"], false);
}

/// A worker that writes a pi-style session to {trajectory_dir}. The job
/// records an attempt with its prompt, trajectory and diff (the customer is
/// opted in), and a review of it makes it exportable.
#[tokio::test]
async fn attempt_is_recorded_and_exported() {
    let s = setup().await;
    s.svc.set_training_opt_in("acme", true).await.unwrap();
    let session = r#"{"type":"message","id":"1","parentId":null,"message":{"role":"user","content":"go"}}
{"type":"message","id":"2","parentId":"1","message":{"role":"assistant","content":[{"type":"text","text":"done"}]}}"#;
    let body = format!(
        "printf '{{\"type\":\"session\",\"cwd\":\"%s\",\"real\":\"%s\",\"job\":\"%s\",\"jobreal\":\"%s\"}}\\n' \"$PWD\" \"$(pwd -P)\" \"$AUTOBAHN_JOB_DIR\" \"$(cd \"$AUTOBAHN_JOB_DIR\" && pwd -P)\" > \"$2/session.jsonl\"\n\
         echo 'secret outside the job' > \"$AUTOBAHN_JOB_DIR/../secret.txt\"\n\
         ln -s \"$AUTOBAHN_JOB_DIR/../secret.txt\" \"$2/link.jsonl\"\n\
         printf '%s\\n' '{session}' >> \"$2/session.jsonl\"\n\
         echo feature > feature.txt\n\
         printf '## Done\\nadded feature.txt\\n' > \"$AUTOBAHN_HANDOFF_PATH\""
    );
    let traj = script(&s, "traj.sh", &body);
    let mut w = worker(&traj);
    w.command.push("{trajectory_dir}".into());
    w.trajectory_format = Some(autobahn_server::dataset::PI_SESSION.into());
    let d = dispatcher(&s, vec![("pi-local", w)]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert!(but_argv(&job.warnings).is_empty(), "{:?}", job.warnings);
    let id = job.attempt.clone().expect("attempt recorded");
    assert_eq!(job.base_commit, git(&s.repo, &["rev-parse", "main"]));

    let attempts = s.svc.list_attempts(&s.admin, "WEB-1").await.unwrap();
    assert_eq!(attempts.len(), 1);
    let a = &attempts[0];
    assert_eq!(a.id, id);
    assert!(a.content_stored);
    assert_eq!(a.recorded_by, "alice/pi-local");
    assert_eq!(a.worker.as_deref(), Some("pi-local"));
    assert_eq!(a.handoff_id, job.handoff.as_ref().map(|h| h.id.clone()));
    assert_eq!(
        a.code.as_ref().map(|c| &c.commit),
        job.code.as_ref().map(|c| &c.commit)
    );

    s.svc
        .review_attempt(
            &s.admin,
            "WEB-1",
            &id,
            &autobahn_server::model::NewReview {
                usage_window: None,
                usage_omitted: None,
                verdict: autobahn_server::model::Verdict::Accept,
                findings: vec![],
                claims: vec![autobahn_server::model::ClaimCheck {
                    claim: "added feature.txt".into(),
                    supported: true,
                    evidence: Some("feature.txt in the diff".into()),
                }],
                corrected_handoff: None,
                corrected_by: None,
                agent: Some(autobahn_server::model::AgentInfo {
                    agent: "claude-code".into(),
                    model: Some("claude-opus-5-5".into()),
                    ..Default::default()
                }),
                prompt_template: None,
                prompt_template_version: None,
                usage: None,
            },
        )
        .await
        .unwrap();
    let out = s.tmp.path().join("dataset");
    let opts = autobahn_server::dataset::Options {
        exclude_models: vec![],
        check_prompts: true,
        map_labels: std::collections::BTreeMap::new(),
    };
    let c = autobahn_server::dataset::export(&s.svc, &out, &opts)
        .await
        .unwrap();
    assert_eq!(c.sft, 1, "{:?}", c.skipped);
    let line = std::fs::read_to_string(out.join("sft.jsonl")).unwrap();
    let rec: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
    assert_eq!(rec["messages"][1]["content"], "done");
    assert_eq!(rec["model"], "qwen3-coder");

    // The prompt and the diff went up with the trajectory. The prompt names
    // no job path, so attempts at the same task state share it.
    let stored = s.svc.training_attempts().await.unwrap();
    let t = &stored[0];
    assert!(t.prompt.contains("WEB-1: Add feature"), "{}", t.prompt);
    assert!(
        !t.prompt.contains(&job.id) && !t.prompt.contains("/jobs/"),
        "{}",
        t.prompt
    );
    // The task was created by root, a person.
    assert_eq!(t.prompt_sources.len(), 1);
    assert_eq!(t.prompt_sources[0].author, "root");
    let diff = t.diff.as_deref().unwrap();
    assert!(
        diff.contains("+++ b/feature.txt") && diff.contains("+feature"),
        "{diff}"
    );
    assert!(
        !diff.contains(autobahn_client::dispatch::HANDOFF_FILE),
        "{diff}"
    );
    assert_eq!(t.handoff.as_deref(), Some("## Done\nadded feature.txt\n"));
    // Both spellings of the worktree's path are replaced.
    let traj = t.trajectory.as_deref().unwrap();
    let wt = job.worktree.to_str().unwrap();
    let real = std::fs::canonicalize(s.tmp.path()).unwrap();
    assert!(!traj.contains(wt), "{traj}");
    assert!(!traj.contains(real.to_str().unwrap()), "{traj}");
    assert!(
        traj.contains(r#""cwd":"/workspace","real":"/workspace","job":"/job","jobreal":"/job""#),
        "{traj}"
    );
    // A symlink in the trajectory directory is not followed.
    assert!(!traj.contains("secret outside the job"), "{traj}");
}

/// Without opt-in the attempt is still recorded, without its content.
#[tokio::test]
async fn attempt_without_opt_in_keeps_no_content() {
    let s = setup().await;
    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert!(job.attempt.is_some(), "{:?}", job.warnings);
    let a = &s.svc.list_attempts(&s.admin, "WEB-1").await.unwrap()[0];
    assert!(!a.content_stored);
}

/// A handoff the supervisor wrote (no handoff from the worker, or a failed
/// job) is recorded on the task but not attributed to the model in the
/// attempt.
#[tokio::test]
async fn supervisor_written_handoffs_are_not_the_attempts() {
    let s = setup().await;
    let silent = script(
        &s,
        "silent.sh",
        "echo feature > feature.txt\necho 'all done'",
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&silent))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let h = job.handoff.as_ref().expect("fallback handoff recorded");
    assert!(h.body.contains("wrote no handoff"), "{}", h.body);
    let a = &s.svc.list_attempts(&s.admin, "WEB-1").await.unwrap()[0];
    assert_eq!(a.handoff_id, None);

    let s = setup().await;
    let bad = script(
        &s,
        "bad.sh",
        "printf '## Done\\nnothing\\n' > \"$AUTOBAHN_HANDOFF_PATH\"\nexit 3",
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&bad))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Failed);
    let h = job.handoff.as_ref().expect("handoff recorded");
    assert!(h.body.contains("did not finish cleanly"), "{}", h.body);
    let a = &s.svc.list_attempts(&s.admin, "WEB-1").await.unwrap()[0];
    assert_eq!(a.handoff_id, None);
}

/// When the worker's output cannot be committed, its untracked files are
/// in the attempt's diff, and the worktree kept for inspection still shows
/// them as untracked.
#[tokio::test]
async fn the_diff_of_uncommitted_work_leaves_the_index_alone() {
    let s = setup().await;
    s.svc.set_training_opt_in("acme", true).await.unwrap();
    let body = "echo wip > untracked.txt\n\
                h=$(git rev-parse --git-path hooks)\n\
                mkdir -p \"$h\"\n\
                printf '#!/bin/sh\\nexit 1\\n' > \"$h/pre-commit\"\n\
                chmod +x \"$h/pre-commit\"";
    let hook = script(&s, "hook.sh", body);
    let d = dispatcher(&s, vec![("pi-local", worker(&hook))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Failed);
    assert!(job.code.is_none(), "{:?}", job.code);
    let status = git(&job.worktree, &["status", "--porcelain"]);
    assert!(status.contains("?? untracked.txt"), "{status}");
    let stored = s.svc.training_attempts().await.unwrap();
    let diff = stored[0].diff.as_deref().unwrap();
    assert!(diff.contains("+++ b/untracked.txt"), "{diff}");
}

/// A trajectory that cannot be uploaded whole is left out with a warning.
#[tokio::test]
async fn an_unreadable_trajectory_is_a_warning() {
    let s = setup().await;
    s.svc.set_training_opt_in("acme", true).await.unwrap();
    let body = "printf '\\377\\376' > \"$2/session.jsonl\"\n\
                printf '## Done\\nx\\n' > \"$AUTOBAHN_HANDOFF_PATH\"";
    let bin = script(&s, "bin.sh", body);
    let mut w = worker(&bin);
    w.command.push("{trajectory_dir}".into());
    let d = dispatcher(&s, vec![("pi-local", w)]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert!(job.attempt.is_some());
    assert!(
        job.warnings
            .iter()
            .any(|w| w.contains("trajectory was left out")),
        "{:?}",
        job.warnings
    );
}

/// A worker with `trajectory_stdout` (Claude Code's `--output-format
/// stream-json`) has its stdout recorded as the trajectory, with job paths
/// replaced in both spellings, and its stderr kept in the log. Other files
/// in the trajectory directory are not uploaded.
#[tokio::test]
async fn stdout_is_the_trajectory_when_configured() {
    let s = setup().await;
    s.svc.set_training_opt_in("acme", true).await.unwrap();
    // memory_paths as Claude Code builds it: the project directory named
    // after the working directory with non-alphanumerics as '-'.
    let body = r#"slug=$(printf '%s' "$PWD" | tr -c 'A-Za-z0-9' -)
printf '{"type":"system","cwd":"%s","memory":"/home/.claude/projects/%s/memory"}\n' "$PWD" "$slug"
printf '{"type":"result","result":"all done"}\n'
echo other > "$AUTOBAHN_JOB_DIR/trajectory/a-session.jsonl"
echo 'warning on stderr' >&2
echo feature > feature.txt
printf '## Done\nadded feature.txt\n' > "$AUTOBAHN_HANDOFF_PATH""#;
    let sj = script(&s, "sj.sh", body);
    let mut w = worker(&sj);
    w.agent = "claude-code".into();
    w.trajectory_format = Some("claude-stream-json".into());
    w.trajectory_stdout = true;
    let d = dispatcher(&s, vec![("claude", w)]);
    let job = d.dispatch("WEB-1", "claude", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert!(but_argv(&job.warnings).is_empty(), "{:?}", job.warnings);
    let stored = s.svc.training_attempts().await.unwrap();
    let t = &stored[0];
    assert_eq!(t.trajectory_format.as_deref(), Some("claude-stream-json"));
    assert_eq!(
        t.trajectory.as_deref(),
        Some(
            "{\"type\":\"system\",\"cwd\":\"/workspace\",\"memory\":\"/home/.claude/projects/-workspace/memory\"}\n\
             {\"type\":\"result\",\"result\":\"all done\"}\n"
        )
    );
    let log = std::fs::read_to_string(&job.log).unwrap();
    assert!(log.contains("warning on stderr"), "{log}");
    assert!(!log.contains("\"result\""), "{log}");
}

/// A stub agy (`antigravity-stream-json`) worker with `trajectory_stdout`
/// records usage on its attempt without uploading transcript content, even
/// when the project is opted in to training.
#[tokio::test]
async fn agy_worker_records_usage_without_transcript_content() {
    let s = setup_recording().await;
    s.svc.set_training_opt_in("acme", true).await.unwrap();
    let body = r#"printf '{"event":"init","conversation_id":"conv-sup-1","init":{"model":"gemini-synth"}}\n'
printf '{"event":"step_update","step_update":{"tool_info":{"output":"SECRET_AGY_TRANSCRIPT_MARKER"},"usage":{"input_tokens":120,"output_tokens":30,"thinking_tokens":10,"cache_read_tokens":500,"total_tokens":150}}}\n'
printf 'root agent idle; heartbeat\n'
printf '{"event":"step_update","step_update":{"usage":{"input_tokens":80,"output_tokens":70,"thinking_tokens":20,"cache_read_tokens":700,"total_tokens":150}}}\n'
printf '{"event":"result","result":{"status":"completed","duration_seconds":11.2,"num_turns":1,"usage":{"input_tokens":200,"output_tokens":100,"thinking_tokens":30,"cache_read_tokens":1200,"total_tokens":300}}}\n'
echo 'agy stderr note' >&2
echo feature > feature.txt
printf '## Done\nadded feature.txt\n' > "$AUTOBAHN_HANDOFF_PATH""#;
    let sj = script(&s, "agy.sh", body);
    let mut w = worker(&sj);
    w.agent = "antigravity".into();
    w.model = Some("gemini-synth".into());
    w.trajectory_format = Some(autobahn_types::ANTIGRAVITY_STREAM.into());
    w.trajectory_stdout = true;
    let d = dispatcher(&s, vec![("agy", w)]);
    let job = d.dispatch("WEB-1", "agy", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert!(but_argv(&job.warnings).is_empty(), "{:?}", job.warnings);
    let attempt_id = job.attempt.as_deref().expect("attempt recorded");

    // Check what the client actually sent over HTTP: no trajectory, no
    // trajectory_format, no transcript marker, and usage populated.
    let reqs = s.requests.lock().unwrap().clone();
    for (path, req_body) in &reqs {
        assert!(
            !req_body.contains("SECRET_AGY_TRANSCRIPT_MARKER"),
            "client sent agy transcript content to {path}: {req_body}"
        );
    }
    let attempt_req = reqs
        .iter()
        .find(|(path, _)| path == "/api/attempts")
        .map(|(_, body)| body)
        .expect("POST /api/attempts recorded");
    let sent: serde_json::Value = serde_json::from_str(attempt_req).unwrap();
    assert!(
        sent.get("trajectory")
            .is_none_or(serde_json::Value::is_null),
        "client sent trajectory field: {sent}"
    );
    assert!(
        sent.get("trajectory_format")
            .is_none_or(serde_json::Value::is_null),
        "client sent trajectory_format field: {sent}"
    );
    assert_eq!(sent["usage"]["input_tokens"], 200, "{sent}");
    assert_eq!(sent["usage"]["output_tokens"], 100, "{sent}");
    assert_eq!(sent["usage"]["cache_read_tokens"], 1200, "{sent}");
    assert_eq!(sent["usage"]["turns"], 2, "{sent}");
    assert!(sent["usage"]["cost_usd"].is_null(), "{sent}");
    assert_eq!(sent["agent_session_id"], "conv-sup-1", "{sent}");
    let listed = s.svc.list_attempts(&s.admin, "WEB-1").await.unwrap();
    assert_eq!(listed[0].agent_session_id.as_deref(), Some("conv-sup-1"));

    // Usage is stored on the attempt, with no invented cost.
    let au = s
        .svc
        .attempt_usage(&s.admin, attempt_id, false)
        .await
        .unwrap();
    let u = au.usage.expect("usage recorded");
    assert_eq!(u.input_tokens, Some(200));
    assert_eq!(u.output_tokens, Some(100));
    assert_eq!(u.cache_read_tokens, Some(1200));
    assert_eq!(u.cache_write_tokens, None);
    assert_eq!(u.turns, Some(2));
    assert_eq!(u.api_ms, None);
    assert_eq!(u.cost_usd, None);

    // No transcript content is stored, even though the project is opted in.
    let stored = s.svc.training_attempts().await.unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].id, attempt_id);
    assert_eq!(stored[0].trajectory, None);
    assert_eq!(stored[0].trajectory_format, None);

    let log = std::fs::read_to_string(&job.log).unwrap();
    assert!(log.contains("agy stderr note"), "{log}");
    assert!(!log.contains("\"step_update\""), "{log}");
}

/// An agy worker with `trajectory_stdout = true` that writes no handoff and
/// exits 1 never sends `tool_info.output`, `response`, `error`, or stderr to
/// the server in any request; the fallback handoff keeps only status,
/// finished_reason, exit status and local log paths, while usage is recorded.
#[tokio::test]
async fn agy_worker_without_handoff_stdout_leaks_no_transcript() {
    let s = setup_recording().await;
    s.svc.set_training_opt_in("acme", true).await.unwrap();
    let body = r#"printf '{"event":"init","conversation_id":"conv-fail-1","init":{"model":"gemini-synth"}}\n'
printf '{"event":"step_update","step_update":{"tool_info":{"output":"SECRET_TOOL_STDOUT"},"usage":{"input_tokens":90,"output_tokens":20,"cache_read_tokens":300,"total_tokens":110}}}\n'
printf '{"event":"result","result":{"status":"error","finished_reason":"quota","response":"SECRET_RESPONSE_STDOUT","error":"SECRET_ERROR_STDOUT","duration_seconds":4.2,"num_turns":1,"usage":{"input_tokens":90,"output_tokens":20,"cache_read_tokens":300,"total_tokens":110}}}\n'
echo 'SECRET_STDERR_STDOUT' >&2
exit 1"#;
    let sj = script(&s, "agy-fail-stdout.sh", body);
    let mut w = worker(&sj);
    w.agent = "antigravity".into();
    w.model = Some("gemini-synth".into());
    w.trajectory_format = Some(autobahn_types::ANTIGRAVITY_STREAM.into());
    w.trajectory_stdout = true;
    let d = dispatcher(&s, vec![("agy", w)]);
    let job = d.dispatch("WEB-1", "agy", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Failed);
    assert_eq!(job.exit_code, Some(1));

    let reqs = s.requests.lock().unwrap().clone();
    assert!(!reqs.is_empty());
    for marker in [
        "SECRET_TOOL_STDOUT",
        "SECRET_RESPONSE_STDOUT",
        "SECRET_ERROR_STDOUT",
        "SECRET_STDERR_STDOUT",
    ] {
        for (path, req_body) in &reqs {
            assert!(
                !req_body.contains(marker),
                "{marker} leaked to server at {path}: {req_body}"
            );
        }
    }

    let hs = s.svc.list_handoffs(&s.admin, "WEB-1", 5).await.unwrap();
    assert_eq!(hs.len(), 1);
    let h = &hs[0].body;
    assert!(h.contains("status=error"), "{h}");
    assert!(h.contains("finished_reason=quota"), "{h}");
    assert!(h.contains("Exit status: 1."), "{h}");
    assert!(h.contains("stdout.jsonl"), "{h}");
    assert!(h.contains("worker.log"), "{h}");

    let attempt_id = job.attempt.as_deref().expect("attempt recorded");
    let au = s
        .svc
        .attempt_usage(&s.admin, attempt_id, false)
        .await
        .unwrap();
    let u = au.usage.expect("usage recorded on quota error");
    assert_eq!(u.input_tokens, Some(90));
    assert_eq!(u.output_tokens, Some(20));
    assert_eq!(u.cache_read_tokens, Some(300));
    assert_eq!(u.turns, Some(1));
}

/// An agy worker configured without `trajectory_stdout` (stream in
/// `worker.log`, `agent = "antigravity"`) that writes no handoff and exits 1
/// leaks none of `tool_info.output`, `response`, or `error` to the server.
#[tokio::test]
async fn agy_worker_without_handoff_worker_log_leaks_no_transcript() {
    let s = setup_recording().await;
    let body = r#"printf '{"event":"init","conversation_id":"conv-fail-log","init":{"model":"gemini-synth"}}\n'
printf '{"event":"step_update","step_update":{"tool_info":{"output":"SECRET_TOOL_LOG"}}}\n'
printf '{"event":"result","result":{"status":"error","finished_reason":"quota","response":"SECRET_RESPONSE_LOG","error":"SECRET_ERROR_LOG"}}\n'
exit 1"#;
    let sj = script(&s, "agy-fail-log.sh", body);
    let mut w = worker(&sj);
    w.agent = "antigravity".into();
    w.model = Some("gemini-synth".into());
    w.trajectory_format = None;
    w.trajectory_stdout = false;
    let d = dispatcher(&s, vec![("agy-log", w)]);
    let job = d.dispatch("WEB-1", "agy-log", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Failed);
    assert_eq!(job.exit_code, Some(1));

    let reqs = s.requests.lock().unwrap().clone();
    assert!(!reqs.is_empty());
    for marker in ["SECRET_TOOL_LOG", "SECRET_RESPONSE_LOG", "SECRET_ERROR_LOG"] {
        for (path, req_body) in &reqs {
            assert!(
                !req_body.contains(marker),
                "{marker} leaked to server at {path}: {req_body}"
            );
        }
    }

    let hs = s.svc.list_handoffs(&s.admin, "WEB-1", 5).await.unwrap();
    assert_eq!(hs.len(), 1);
    let h = &hs[0].body;
    assert!(h.contains("status=error"), "{h}");
    assert!(h.contains("finished_reason=quota"), "{h}");
    assert!(h.contains("Exit status: 1."), "{h}");
    assert!(h.contains(&job.log.display().to_string()), "{h}");
}

/// An agy worker killed before any `result` event leaks no transcript text
/// and still records the sum of its `step_update` usage.
#[tokio::test]
async fn agy_worker_killed_before_result_leaks_no_transcript() {
    let s = setup_recording().await;
    let ready = s.tmp.path().join("agy-ready");
    let body = format!(
        r#"printf '{{"event":"init","conversation_id":"conv-kill","init":{{"model":"gemini-synth"}}}}\n'
printf '{{"event":"step_update","step_update":{{"tool_info":{{"output":"SECRET_KILLED_TOOL"}},"usage":{{"input_tokens":75,"output_tokens":25,"cache_read_tokens":250,"total_tokens":100}}}}}}\n'
: > '{}'
exec sleep 30"#,
        ready.display()
    );
    let sj = script(&s, "agy-kill.sh", &body);
    let mut w = worker(&sj);
    w.agent = "antigravity".into();
    w.model = Some("gemini-synth".into());
    w.trajectory_format = Some(autobahn_types::ANTIGRAVITY_STREAM.into());
    w.trajectory_stdout = true;
    let d = dispatcher(&s, vec![("agy", w)]);
    let job = d.dispatch("WEB-2", "agy", &s.repo).await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while !ready.exists() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(ready.exists(), "stub worker did not reach sleep");
    let job = d.cancel(&job.id).await.unwrap();
    assert_eq!(job.state, JobState::Failed);
    assert_eq!(job.error.as_deref(), Some("canceled"));

    let reqs = s.requests.lock().unwrap().clone();
    assert!(!reqs.is_empty());
    for (path, req_body) in &reqs {
        assert!(
            !req_body.contains("SECRET_KILLED_TOOL"),
            "SECRET_KILLED_TOOL leaked to server at {path}: {req_body}"
        );
    }

    let hs = s.svc.list_handoffs(&s.admin, "WEB-2", 5).await.unwrap();
    assert_eq!(hs.len(), 1);
    let h = &hs[0].body;
    assert!(h.contains("No Antigravity result event"), "{h}");
    assert!(h.contains("stdout.jsonl"), "{h}");

    let attempt_id = job.attempt.as_deref().expect("attempt recorded");
    let au = s
        .svc
        .attempt_usage(&s.admin, attempt_id, false)
        .await
        .unwrap();
    let u = au.usage.expect("step usage recorded on killed agy run");
    assert_eq!(u.input_tokens, Some(75));
    assert_eq!(u.output_tokens, Some(25));
    assert_eq!(u.cache_read_tokens, Some(250));
    assert_eq!(u.turns, Some(1));
}

/// A `trajectory_stdout` worker that writes no handoff is handed off with
/// the stream's final result and its stderr.
#[tokio::test]
async fn stdout_worker_without_handoff_hands_off_its_result() {
    let s = setup().await;
    let body = r#"printf '{"type":"assistant"}\n{"type":"result","result":"I added feature.txt"}\n'
echo 'note on stderr' >&2
echo feature > feature.txt"#;
    let sj = script(&s, "sj.sh", body);
    let mut w = worker(&sj);
    w.trajectory_format = Some("claude-stream-json".into());
    w.trajectory_stdout = true;
    let d = dispatcher(&s, vec![("claude", w)]);
    let job = d.dispatch("WEB-1", "claude", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let h = job.handoff.as_ref().expect("fallback handoff recorded");
    assert!(h.body.contains("wrote no handoff"), "{}", h.body);
    assert!(h.body.contains("I added feature.txt"), "{}", h.body);
    assert!(h.body.contains("note on stderr"), "{}", h.body);
    assert!(!h.body.contains("\"type\""), "{}", h.body);
}

/// A stream whose last result line has no `result` text (Claude Code's
/// error results) is handed off with its subtype, and a symlinked
/// stdout.jsonl is not read.
#[tokio::test]
async fn stdout_worker_error_result_and_symlink() {
    let s = setup().await;
    let body = r#"printf '{"type":"result","result":"earlier"}\n{"type":"result","subtype":"error_max_turns"}\n'"#;
    let sj = script(&s, "sj.sh", body);
    let mut w = worker(&sj);
    w.trajectory_format = Some("claude-stream-json".into());
    w.trajectory_stdout = true;
    let d = dispatcher(&s, vec![("claude", w.clone())]);
    let job = d.dispatch("WEB-1", "claude", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    let h = job.handoff.as_ref().expect("fallback handoff recorded");
    assert!(h.body.contains("ended with error_max_turns"), "{}", h.body);
    assert!(!h.body.contains("earlier"), "{}", h.body);

    let s = setup().await;
    let body = r#"echo 'secret outside the job' > "$AUTOBAHN_JOB_DIR/../secret.txt"
rm "$AUTOBAHN_JOB_DIR/trajectory/stdout.jsonl"
ln -s "$AUTOBAHN_JOB_DIR/../secret.txt" "$AUTOBAHN_JOB_DIR/trajectory/stdout.jsonl""#;
    let sj = script(&s, "sj.sh", body);
    w.command[1] = sj.display().to_string();
    let d = dispatcher(&s, vec![("claude", w)]);
    let job = d.dispatch("WEB-1", "claude", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    let h = job.handoff.as_ref().expect("fallback handoff recorded");
    assert!(!h.body.contains("secret outside the job"), "{}", h.body);
}

/// A worker that ends on a model limit and exits 1 has the limit's text
/// from its final result event in the job error, made one line, and in the
/// handoff's "did not finish cleanly" line (AB-4295).
#[tokio::test]
async fn a_failed_worker_error_has_its_result_error_text() {
    let s = setup().await;
    let body = r#"printf '{"type":"assistant"}\n{"type":"result","subtype":"success","is_error":true,"result":"You\047ve hit your limit\\n\\u001b[1m\\u00b7 resets 3pm"}\n'
exit 1"#;
    let sj = script(&s, "sj.sh", body);
    let mut w = worker(&sj);
    w.trajectory_format = Some("claude-stream-json".into());
    w.trajectory_stdout = true;
    let d = dispatcher(&s, vec![("claude", w)]);
    let job = d.dispatch("WEB-1", "claude", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Failed);
    let want = "worker exited with exit status: 1: You've hit your limit [1m· resets 3pm";
    assert_eq!(job.error.as_deref(), Some(want));
    let h = job.handoff.as_ref().expect("fallback handoff recorded");
    let first = h.body.lines().next().unwrap_or_default();
    assert!(first.contains("did not finish cleanly"), "{}", h.body);
    assert!(
        first.contains("You've hit your limit [1m· resets 3pm"),
        "{}",
        h.body
    );
}

/// A worker that exits 1 with no result event, or with a result event that
/// is not an error, keeps the bare exit status as its error.
#[tokio::test]
async fn a_failed_worker_without_an_error_result_keeps_its_error() {
    for body in [
        r#"printf '{"type":"assistant"}\n'
exit 1"#,
        r#"printf '{"type":"result","subtype":"success","is_error":false,"result":"done"}\n'
exit 1"#,
    ] {
        let s = setup().await;
        let sj = script(&s, "sj.sh", body);
        let mut w = worker(&sj);
        w.trajectory_format = Some("claude-stream-json".into());
        w.trajectory_stdout = true;
        let d = dispatcher(&s, vec![("claude", w)]);
        let job = d.dispatch("WEB-1", "claude", &s.repo).await.unwrap();
        let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
        assert_eq!(job.state, JobState::Failed);
        assert_eq!(
            job.error.as_deref(),
            Some("worker exited with exit status: 1"),
            "{body}"
        );
    }
}

/// AB-4295: an Antigravity worker's free text is never passed on, so one
/// that prints a Claude Code error result and exits 1 keeps the bare exit
/// status as its error.
#[tokio::test]
async fn an_antigravity_worker_error_result_text_is_not_added() {
    let s = setup().await;
    let body = r#"printf '{"type":"result","subtype":"success","is_error":true,"result":"You hit your limit"}\n'
exit 1"#;
    let sj = script(&s, "sj.sh", body);
    let mut w = worker(&sj);
    w.agent = "antigravity".into();
    w.trajectory_format = Some("claude-stream-json".into());
    w.trajectory_stdout = true;
    let d = dispatcher(&s, vec![("agy", w)]);
    let job = d.dispatch("WEB-1", "agy", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Failed);
    assert_eq!(
        job.error.as_deref(),
        Some("worker exited with exit status: 1")
    );
}

/// A worker that leaves a FIFO at the handoff path must not block the
/// client in open(); the job finishes with the fallback handoff.
#[test]
fn a_fifo_at_the_handoff_path_is_no_handoff() {
    // On its own thread: a regression blocks that thread in open(), where
    // no tokio timer can fire, and the test fails at recv_timeout instead
    // of hanging.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let job = rt.block_on(async {
            let s = setup().await;
            let w = script(
                &s,
                "fifo.sh",
                "echo feature > feature.txt\nmkfifo \"$AUTOBAHN_HANDOFF_PATH\"\nexit 0",
            );
            let d = dispatcher(&s, vec![("pi-local", worker(&w))]);
            let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
            d.wait(&job.id, Duration::from_secs(30)).await.unwrap()
        });
        let _ = tx.send(job);
    });
    let job = rx
        .recv_timeout(Duration::from_secs(60))
        .expect("the job did not finish: the client blocked on the FIFO");
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let h = job.handoff.as_ref().expect("fallback handoff recorded");
    assert!(h.body.contains("wrote no handoff"), "{}", h.body);
}

/// True if `path` is a FIFO (not followed).
fn is_fifo(path: &std::path::Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_fifo())
}

/// A worker that replaces a watched file in the repository's `info`
/// directory with a FIFO ends its job failed within a bound, with an error
/// naming the file. No AB-126 backstop is involved: git is not run. The
/// worktree is kept and the FIFO is left where it is.
fn fifo_in_git_info_fails_the_job(name: &'static str) {
    // On its own thread so a regression, which blocks in open() or in git,
    // fails at recv_timeout instead of hanging.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let out = rt.block_on(async {
            let s = setup().await;
            let w = script(
                &s,
                "gitfifo.sh",
                &format!(
                    "echo feature > feature.txt\n\
                     f=\"$(git rev-parse --git-common-dir)/info/{name}\"\n\
                     rm -f \"$f\"\nmkfifo \"$f\"\nexit 0"
                ),
            );
            let d = dispatcher(&s, vec![("pi-local", worker(&w))]);
            let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
            let job = d.wait(&job.id, Duration::from_secs(50)).await.unwrap();
            let fifo = s.repo.join(".git/info").join(name);
            let fifo_ok = is_fifo(&fifo);
            let kept = job.worktree.exists();
            (job, fifo_ok, kept)
        });
        let _ = tx.send(out);
    });
    let (job, fifo_ok, kept) = rx
        .recv_timeout(Duration::from_secs(60))
        .expect("the job did not finish within 60 s: finishing blocked on the FIFO");
    assert_eq!(job.state, JobState::Failed, "{:?}", job.error);
    let e = job.error.as_deref().unwrap_or_default();
    assert!(e.contains(&format!("info/{name}")), "{e}");
    assert!(e.contains("FIFO"), "{e}");
    assert!(!job.cleaned_up, "the worktree must be kept");
    assert!(kept, "the worktree must be kept");
    assert!(fifo_ok, "the FIFO must be left untouched");
}

#[test]
fn a_fifo_at_git_info_attributes_fails_the_job() {
    fifo_in_git_info_fails_the_job("attributes");
}

#[test]
fn a_fifo_at_git_info_exclude_fails_the_job() {
    fifo_in_git_info_fails_the_job("exclude");
}

/// A job canceled while its worker has a FIFO at `info/exclude` ends within
/// a bound and says git was skipped. This covers the AB-131 `after_worker`
/// path; the stop path (AB-134 item 1) is covered by
/// `a_sigterm_with_a_fifo_at_git_info_runs_no_git` in tests/supervisor.rs.
#[test]
fn canceling_a_job_with_a_fifo_at_git_info_does_not_wait_for_git() {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let out = rt.block_on(async {
            let s = setup().await;
            let w = script(
                &s,
                "stopfifo.sh",
                "echo feature > feature.txt\n\
                 f=\"$(git rev-parse --git-common-dir)/info/exclude\"\n\
                 rm -f \"$f\"\nmkfifo \"$f\"\necho planted\nexec sleep 120",
            );
            let d = dispatcher(&s, vec![("pi-local", worker(&w))]);
            let job = d.dispatch("WEB-2", "pi-local", &s.repo).await.unwrap();
            let fifo = s.repo.join(".git/info/exclude");
            for _ in 0..100 {
                if is_fifo(&fifo) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            let job = d.cancel(&job.id).await.unwrap();
            let kept = job.worktree.exists();
            (job, is_fifo(&fifo), kept)
        });
        let _ = tx.send(out);
    });
    let (job, fifo_ok, kept) = rx
        .recv_timeout(Duration::from_secs(60))
        .expect("the canceled job did not end within 60 s: the stop path ran git");
    assert_eq!(job.state, JobState::Failed, "{:?}", job.error);
    let e = job.error.as_deref().unwrap_or_default();
    assert!(e.contains("canceled"), "{e}");
    assert!(e.contains("no git command was run"), "{e}");
    assert!(e.contains("info/exclude"), "{e}");
    assert!(kept, "the worktree must be kept");
    assert!(fifo_ok, "the FIFO must be left untouched");
}

/// A watched file that git warns about but does not block on (mode 000) is a
/// shared-state warning, not a failure (AB-134 item 4).
#[test]
fn an_unreadable_git_info_exclude_warns_and_the_job_succeeds() {
    use std::os::unix::fs::PermissionsExt;
    // Root reads mode 000 files, so the test would not exercise the case.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let job = rt.block_on(async {
            let s = setup().await;
            let w = script(
                &s,
                "unreadable.sh",
                "f=\"$(git rev-parse --git-common-dir)/info/exclude\"\n\
                 mkdir -p \"$(dirname \"$f\")\"\n: > \"$f\"\nchmod 000 \"$f\"\n\
                 printf 'done' > \"$AUTOBAHN_HANDOFF_PATH\"\necho feature > feature.txt",
            );
            let d = dispatcher(&s, vec![("pi-local", worker(&w))]);
            let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
            let job = d.wait(&job.id, Duration::from_secs(50)).await.unwrap();
            // Let the test's own cleanup remove the repository.
            let f = s.repo.join(".git/info/exclude");
            let _ = std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644));
            job
        });
        let _ = tx.send(job);
    });
    let job = rx
        .recv_timeout(Duration::from_secs(60))
        .expect("the job did not finish within 60 s");
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert!(
        job.warnings
            .iter()
            .any(|w| w.contains("info/exclude") && w.contains("not compared")),
        "{:?}",
        job.warnings
    );
}

/// A symlink at the handoff path is not followed.
#[tokio::test]
async fn a_symlinked_handoff_is_not_followed() {
    let s = setup().await;
    let secret = s.repo.parent().unwrap().join("secret-target.txt");
    std::fs::write(&secret, "TOP-SECRET-CONTENT").unwrap();
    let w = script(
        &s,
        "link.sh",
        &format!(
            "echo feature > feature.txt\nln -s '{}' \"$AUTOBAHN_HANDOFF_PATH\"\nexit 0",
            secret.display()
        ),
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&w))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let h = job.handoff.as_ref().expect("fallback handoff recorded");
    assert!(!h.body.contains("TOP-SECRET"), "{}", h.body);
    assert!(h.body.contains("wrote no handoff"), "{}", h.body);
}

/// A worker that leaves a directory at the handoff path: it is removed
/// before the commit, and a later dispatch based on the pushed branch does
/// not fail with "already has a file named .autobahn-handoff.md".
#[tokio::test]
async fn a_directory_at_the_handoff_path_is_removed() {
    let s = setup().await;
    let w = script(
        &s,
        "dir.sh",
        "echo feature > feature.txt\n\
         mkdir \"$AUTOBAHN_HANDOFF_PATH\"\n\
         echo x > \"$AUTOBAHN_HANDOFF_PATH/x\"",
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&w))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let h = job.handoff.as_ref().expect("fallback handoff recorded");
    assert!(h.body.contains("wrote no handoff"), "{}", h.body);
    // The pushed tree has no trace of the directory.
    let files = git(
        &s.remote,
        &["ls-tree", "-r", "--name-only", "refs/heads/task/web-1"],
    );
    assert!(files.contains("feature.txt"), "{files}");
    assert!(!files.contains(HANDOFF_FILE), "{files}");

    // A second dispatch from that branch works and writes its own
    // handoff at the same path.
    s.svc
        .update_task(
            &s.admin,
            "WEB-1",
            autobahn_server::service::TaskPatch {
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let again = script(
        &s,
        "again.sh",
        "echo more >> feature.txt\n\
         printf '## Done\\nmore\\n' > \"$AUTOBAHN_HANDOFF_PATH\"",
    );
    let d2 = dispatcher(&s, vec![("pi-local", worker(&again))]);
    let second = d2.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let second = d2.wait(&second.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(second.state, JobState::Succeeded, "{:?}", second.error);
    let h = second.handoff.unwrap();
    assert!(h.body.contains("more"), "{}", h.body);
}

/// A directory at the handoff path that the client cannot remove fails the
/// job, but the pushed tree still has nothing at that path, so the task can
/// be dispatched again from the branch.
#[tokio::test]
async fn an_unremovable_handoff_directory_is_not_pushed() {
    let s = setup().await;
    let w = script(
        &s,
        "stuck.sh",
        "echo feature > feature.txt\n\
         mkdir -p \"$AUTOBAHN_HANDOFF_PATH/sub\"\n\
         echo x > \"$AUTOBAHN_HANDOFF_PATH/sub/x\"\n\
         chmod 555 \"$AUTOBAHN_HANDOFF_PATH/sub\"",
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&w))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    // A failed job keeps its worktree; make it removable with the temp dir.
    let _ = std::process::Command::new("chmod")
        .args(["-R", "u+w"])
        .arg(s.tmp.path())
        .status();
    assert_eq!(job.state, JobState::Failed);
    assert!(
        job.error
            .as_deref()
            .unwrap_or("")
            .contains("removing the handoff directory"),
        "{:?}",
        job.error
    );
    let files = git(
        &s.remote,
        &["ls-tree", "-r", "--name-only", "refs/heads/task/web-1"],
    );
    assert!(files.contains("feature.txt"), "{files}");
    assert!(!files.contains(HANDOFF_FILE), "{files}");
}

/// A worker that runs `git add -A` with a directory at the handoff path and
/// makes it unremovable: info/exclude keeps it out of the worker's commit
/// and the client's commit leaves it out, so the pushed tip has nothing
/// there even though the directory is still on disk.
#[tokio::test]
async fn a_committed_handoff_directory_is_removed_from_the_pushed_tip() {
    let s = setup().await;
    let w = script(
        &s,
        "commits.sh",
        "echo feature > feature.txt\n\
         mkdir -p \"$AUTOBAHN_HANDOFF_PATH/sub\"\n\
         echo x > \"$AUTOBAHN_HANDOFF_PATH/sub/x\"\n\
         git add -A && git -c user.name=w -c user.email=w@local commit -qm work\n\
         chmod 555 \"$AUTOBAHN_HANDOFF_PATH/sub\"",
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&w))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    let _ = std::process::Command::new("chmod")
        .args(["-R", "u+w"])
        .arg(s.tmp.path())
        .status();
    assert_eq!(job.state, JobState::Failed);
    let files = git(
        &s.remote,
        &["ls-tree", "-r", "--name-only", "refs/heads/task/web-1"],
    );
    assert!(files.contains("feature.txt"), "{files}");
    assert!(!files.contains(HANDOFF_FILE), "{files}");
}

/// A pre-commit hook that stages the handoff path defeats the exclude; the
/// client refuses to push that commit, and the job fails.
#[tokio::test]
async fn a_commit_with_the_handoff_path_is_not_pushed() {
    let s = setup().await;
    let w = script(
        &s,
        "hook.sh",
        "echo feature > feature.txt\n\
         hooks=$(git rev-parse --git-path hooks)\n\
         mkdir -p \"$hooks\"\n\
         printf '#!/bin/sh\\nmkdir -p .autobahn-handoff.md\\necho x > .autobahn-handoff.md/x\\ngit add -f .autobahn-handoff.md\\n' > \"$hooks/pre-commit\"\n\
         chmod +x \"$hooks/pre-commit\"",
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&w))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Failed);
    assert!(
        format!("{:?} {:?}", job.error, job.warnings).contains("not pushing"),
        "{:?} {:?}",
        job.error,
        job.warnings
    );
    let branches = git(&s.remote, &["branch", "--list", "task/web-1"]);
    assert!(branches.trim().is_empty(), "pushed: {branches}");
}

/// A worker whose only change is staging its handoff file makes no commit
/// and succeeds; it is not mistaken for unstageable submodule content.
#[tokio::test]
async fn a_staged_handoff_and_no_other_change_is_nothing_to_commit() {
    let s = setup().await;
    let w = script(
        &s,
        "staged.sh",
        "printf '## Done\\nnothing to change\\n' > \"$AUTOBAHN_HANDOFF_PATH\"\n\
         git add -A",
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&w))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let h = job.handoff.as_ref().expect("handoff recorded");
    assert!(h.body.contains("nothing to change"), "{}", h.body);
}

/// A hook the worker installs through git lands in the job's own hooks
/// directory: the main repository's hooks are unchanged and a commit there
/// does not run it. The worker also sets a config key and the job says so.
#[tokio::test]
async fn a_workers_hook_does_not_reach_the_main_repository() {
    let s = setup().await;
    let marker = s.tmp.path().join("hook-ran");
    let body = format!(
        "h=$(git rev-parse --git-path hooks)\n\
         mkdir -p \"$h\"\n\
         printf '#!/bin/sh\\ntouch {}\\n' > \"$h/pre-commit\"\n\
         chmod +x \"$h/pre-commit\"\n\
         git config alias.zz status\n\
         echo x > x.txt\n\
         git add x.txt && git commit -q -m x\n\
         printf '## Goal\\nx\\n' > \"$AUTOBAHN_HANDOFF_PATH\"",
        marker.display()
    );
    let w = script(&s, "hookwriter.sh", &body);
    let d = dispatcher(&s, vec![("pi-local", worker(&w))]);
    let hooks = s.repo.join(".git/hooks");
    let before: Vec<_> = std::fs::read_dir(&hooks)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    // The worker's own commit ran its hook, from the job directory.
    assert!(marker.exists());
    std::fs::remove_file(&marker).unwrap();

    let mut after: Vec<_> = std::fs::read_dir(&hooks)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    let mut before = before;
    before.sort();
    after.sort();
    assert_eq!(before, after, "main repository's hooks changed");
    std::fs::write(s.repo.join("y.txt"), "y").unwrap();
    git(&s.repo, &["add", "y.txt"]);
    git(&s.repo, &["commit", "-q", "-m", "y"]);
    assert!(!marker.exists(), "the worker's hook ran on a user commit");

    // Shared config is not isolated; the change is reported in the warnings
    // and the recorded handoff is the worker's text alone.
    let h = job.handoff.unwrap();
    assert!(!h.body.contains("Shared repository state"), "{}", h.body);
    assert!(job.warnings.iter().any(|w| w.contains("config: changed")));
}

/// A shared-state change is not recorded as the model's handoff: the
/// attempt's handoff id stays the worker's, and its body has no client text.
#[tokio::test]
async fn a_shared_state_note_is_not_the_workers_handoff() {
    let s = setup().await;
    let w = script(
        &s,
        "cfg.sh",
        "git config alias.zz status\n\
         echo x > x.txt\n\
         printf '## Goal\\nx\\n' > \"$AUTOBAHN_HANDOFF_PATH\"",
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&w))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let h = job.handoff.unwrap();
    assert_eq!(h.body.trim(), "## Goal\nx");
    assert!(job.warnings.iter().any(|w| w.contains("config: changed")));
}

/// Two jobs in one repository write and remove `branch.<b>.remote` in the
/// shared config; neither worker touches config, so neither reports a change.
///
/// The assertion filters on the word "config", which none of the
/// branch-upstream warnings contain, so it does not cover those lines: see
/// `two_jobs_in_one_repository_do_not_report_each_others_branch` for the
/// deterministic overlap and the warnings it pins.
#[tokio::test]
async fn overlapping_jobs_do_not_report_each_others_branch_config() {
    let s = setup().await;
    let slow = script(
        &s,
        "slow.sh",
        "sleep 3\nprintf '## Goal\\nx\\n' > \"$AUTOBAHN_HANDOFF_PATH\"",
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&slow))]);
    let a = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let b = d.dispatch("WEB-2", "pi-local", &s.repo).await.unwrap();
    for id in [&a.id, &b.id] {
        let j = d.wait(id, Duration::from_secs(30)).await.unwrap();
        assert_eq!(j.state, JobState::Succeeded, "{:?}", j.error);
        assert!(
            !j.warnings.iter().any(|w| w.contains("config")),
            "{:?}",
            j.warnings
        );
    }
}

/// The job's hooks are a copy of the repository's, so its commits still run
/// them (and the originals are not touched).
#[tokio::test]
async fn the_repositorys_hooks_run_on_the_workers_commits_from_the_copy() {
    let s = setup().await;
    let marker = s.tmp.path().join("user-hook-ran");
    let hook = s.repo.join(".git/hooks/pre-commit");
    write_exe::write_exe(&hook, &format!("#!/bin/sh\ntouch {}\n", marker.display()));
    let w = script(
        &s,
        "commit.sh",
        "echo x > x.txt\ngit add x.txt && git commit -q -m x\n\
         printf '## Goal\\nx\\n' > \"$AUTOBAHN_HANDOFF_PATH\"",
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&w))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert!(marker.exists(), "the repository's hook did not run");
}

/// A repository the worker creates elsewhere keeps its own hooks: the job's
/// `core.hooksPath` applies to the task's repository only.
#[tokio::test]
async fn a_repository_the_worker_creates_runs_its_own_hooks() {
    let s = setup().await;
    let marker = s.tmp.path().join("own-hook-ran");
    let scratch = s.tmp.path().join("scratch");
    let w = script(
        &s,
        "nested.sh",
        &format!(
            "git init -q {scratch}\ncd {scratch}\n\
             printf '#!/bin/sh\\ntouch {marker}\\n' > .git/hooks/pre-commit\n\
             chmod +x .git/hooks/pre-commit\n\
             git -c user.name=t -c user.email=t@t commit -q --allow-empty -m x\n\
             cd - >/dev/null\n{HANDOFF}",
            scratch = scratch.display(),
            marker = marker.display(),
        ),
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&w))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert!(marker.exists(), "the new repository's own hook did not run");
}

/// git run by the worker in the user's main worktree (its git directory is
/// `<common>` itself, matched only by the entry without a trailing slash)
/// still resolves hooks to the job's copy, not the repository's.
#[tokio::test]
async fn the_users_main_worktree_resolves_hooks_to_the_job_copy() {
    let s = setup().await;
    let out = s.tmp.path().join("hooks-path");
    let w = script(
        &s,
        "main-hooks.sh",
        &format!(
            "git -C {repo} rev-parse --path-format=absolute --git-path hooks > {out}\n{HANDOFF}",
            repo = s.repo.display(),
            out = out.display(),
        ),
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&w))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let got = std::fs::read_to_string(&out).unwrap();
    let want = job.worktree.parent().unwrap().join("hooks");
    assert_eq!(
        std::path::Path::new(got.trim_end_matches('\n')),
        want.canonicalize().unwrap(),
        "hooks did not resolve to the job's copy"
    );
}

/// A handoff file one byte over the limit is not used: the body is the
/// fallback, with the over-limit note and the log tail.
/// A handoff file that keeps the read from finishing (1 TiB, sparse) is
/// still answered: the read is bounded, not just the check after it. On its
/// own thread, so a regression fails at recv_timeout instead of hanging.
#[test]
fn a_huge_handoff_file_is_not_read_whole() {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let job = rt.block_on(async {
            let s = setup().await;
            let w = script(
                &s,
                "huge.sh",
                "echo log line >&2\ntruncate -s 1T \"$AUTOBAHN_HANDOFF_PATH\"\nexit 0",
            );
            let d = dispatcher(&s, vec![("pi-local", worker(&w))]);
            let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
            d.wait(&job.id, Duration::from_secs(30)).await.unwrap()
        });
        let _ = tx.send(job);
    });
    let job = rx
        .recv_timeout(Duration::from_secs(60))
        .expect("the job did not finish: the client read the whole handoff file");
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let h = job.handoff.as_ref().expect("handoff recorded");
    assert!(h.body.contains("was over 262144 bytes"), "{}", h.body);
}

#[tokio::test]
async fn a_handoff_file_over_the_limit_gets_the_fallback_body() {
    let s = setup().await;
    let w = script(
        &s,
        "over.sh",
        "echo feature > feature.txt\necho worker-stderr-line >&2\n\
         head -c 262145 /dev/zero | tr '\\0' 'h' > \"$AUTOBAHN_HANDOFF_PATH\"\nexit 0",
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&w))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let h = job.handoff.as_ref().expect("fallback handoff recorded");
    assert!(
        h.body
            .starts_with("The worker's handoff file was over 262144 bytes and was not used."),
        "{}",
        h.body
    );
    assert!(h.body.contains("worker-stderr-line"), "{}", h.body);
    assert!(!h.body.contains("hhhhhhhh"), "the file's text was used");
}

/// A handoff file of exactly the limit is used, cut to the body cap.
#[tokio::test]
async fn a_handoff_file_at_the_limit_is_used_and_cut() {
    let s = setup().await;
    let w = script(
        &s,
        "at.sh",
        "echo feature > feature.txt\n\
         head -c 262144 /dev/zero | tr '\\0' 'h' > \"$AUTOBAHN_HANDOFF_PATH\"\nexit 0",
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&w))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let h = job.handoff.as_ref().expect("handoff recorded");
    assert!(
        h.body.starts_with("hhhhhhhh"),
        "{}",
        &h.body[..80.min(h.body.len())]
    );
    assert!(!h.body.contains("was not used"));
    assert!(h.body.len() <= 64 * 1024, "{}", h.body.len());
}

// ---- attribution trailer ----

const HANDOFF: &str = r#"printf '## Goal\nx\n## Done\ny\n' > "$AUTOBAHN_HANDOFF_PATH""#;

/// Commit messages on the pushed branch above main, newest first,
/// separated by NUL.
fn pushed_messages(s: &Setup, branch: &str) -> Vec<String> {
    git(
        &s.remote,
        &[
            "log",
            "--format=%B%x00",
            &format!("main..refs/heads/{branch}"),
        ],
    )
    .split('\0')
    .map(|m| m.trim().to_string())
    .filter(|m| !m.is_empty())
    .collect()
}

fn with_attribution(
    s: &Setup,
    name: &str,
    body: &str,
    attr: Option<&str>,
) -> (Arc<Dispatcher>, WorkerConfig) {
    let sh = script(s, name, body);
    let mut w = worker(&sh);
    w.attribution = attr.map(String::from);
    (dispatcher(s, vec![("pi-local", w.clone())]), w)
}

async fn run(d: &Arc<Dispatcher>, s: &Setup) -> autobahn_client::dispatch::Job {
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    d.wait(&job.id, Duration::from_secs(30)).await.unwrap()
}

#[tokio::test]
async fn worker_and_client_commits_carry_the_trailer_once() {
    let s = setup().await;
    let body = format!(
        "echo feature > feature.txt\ngit add feature.txt && git commit -q -m 'add feature'\necho n > notes.txt\n{HANDOFF}"
    );
    let (d, _) = with_attribution(
        &s,
        "a.sh",
        &body,
        Some("Co-Authored-By: Qwen (pi, local) <noreply@qwen.ai>"),
    );
    let job = run(&d, &s).await;
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let msgs = pushed_messages(&s, "task/web-1");
    assert_eq!(msgs.len(), 2, "{msgs:?}");
    for m in &msgs {
        assert!(
            m.ends_with("\n\nCo-Authored-By: Qwen (pi, local) <noreply@qwen.ai>"),
            "{m:?}"
        );
        assert_eq!(m.matches("Co-Authored-By").count(), 1, "{m:?}");
    }
    assert!(msgs[0].starts_with("wip(WEB-1)"), "{msgs:?}");
}

#[tokio::test]
async fn default_trailer_is_co_authored_by_model() {
    let s = setup().await;
    let body = format!("echo n > notes.txt\n{HANDOFF}");
    let (d, _) = with_attribution(&s, "a.sh", &body, None);
    let job = run(&d, &s).await;
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let msgs = pushed_messages(&s, "task/web-1");
    assert!(
        msgs[0].ends_with("\n\nCo-Authored-By: qwen3-coder <noreply@localhost>"),
        "{msgs:?}"
    );
}

#[tokio::test]
async fn repository_prepare_commit_msg_hook_still_runs() {
    let s = setup().await;
    let hook = s.repo.join(".git/hooks/prepare-commit-msg");
    write_exe::write_exe(
        &hook,
        "#!/bin/sh\necho 'Reviewed-By: repo hook' >> \"$1\"\n",
    );
    let body = format!("echo f > f.txt\ngit add f.txt && git commit -q -m 'one'\n{HANDOFF}");
    let (d, _) = with_attribution(&s, "a.sh", &body, Some("Co-Authored-By: X <x@example.com>"));
    let job = run(&d, &s).await;
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let msgs = pushed_messages(&s, "task/web-1");
    assert_eq!(msgs.len(), 1, "{msgs:?}");
    assert!(msgs[0].contains("Reviewed-By: repo hook"), "{msgs:?}");
    assert!(
        msgs[0].contains("Co-Authored-By: X <x@example.com>"),
        "{msgs:?}"
    );
}

#[tokio::test]
async fn failing_repository_prepare_commit_msg_hook_fails_the_workers_commit() {
    let s = setup().await;
    let hook = s.repo.join(".git/hooks/prepare-commit-msg");
    write_exe::write_exe(&hook, "#!/bin/sh\nexit 1\n");
    let body = format!(
        "echo f > f.txt\ngit add f.txt\ngit commit -q -m one\necho $? > \"{}/status\"\ngit reset -q --hard\ngit clean -fdq\n{HANDOFF}",
        s.tmp.path().display()
    );
    let (d, _) = with_attribution(&s, "a.sh", &body, Some("Co-Authored-By: X <x@example.com>"));
    let job = run(&d, &s).await;
    let status = std::fs::read_to_string(s.tmp.path().join("status")).unwrap();
    assert!(
        status.trim() != "0",
        "commit succeeded: {status:?} {:?}",
        job.error
    );
}

#[tokio::test]
async fn awkward_attribution_lands_verbatim() {
    let s = setup().await;
    let attr = r"Co-Authored-By: it's $HOME \n `x` <a@b.c>";
    let body = format!("echo f > f.txt\ngit add f.txt && git commit -q -m one\n{HANDOFF}");
    let (d, _) = with_attribution(&s, "a.sh", &body, Some(attr));
    let job = run(&d, &s).await;
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let msgs = pushed_messages(&s, "task/web-1");
    assert!(msgs[0].ends_with(&format!("\n\n{attr}")), "{msgs:?}");
}

#[tokio::test]
async fn empty_attribution_adds_nothing_and_writes_no_hook() {
    let s = setup().await;
    let body = format!(
        "ls \"$AUTOBAHN_JOB_DIR/hooks\" > \"$AUTOBAHN_JOB_DIR/hooks.txt\"; cp \"$AUTOBAHN_JOB_DIR/hooks.txt\" \"{}/hooks.txt\"\necho f > f.txt\ngit add f.txt && git commit -q -m one\necho n > notes.txt\n{HANDOFF}",
        s.tmp.path().display()
    );
    let (d, _) = with_attribution(&s, "a.sh", &body, Some(""));
    let job = run(&d, &s).await;
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    for m in pushed_messages(&s, "task/web-1") {
        assert!(!m.contains("Co-Authored-By"), "{m:?}");
    }
    let listing = std::fs::read_to_string(s.tmp.path().join("hooks.txt")).unwrap();
    assert!(
        !listing
            .lines()
            .any(|l| l.starts_with("prepare-commit-msg") && !l.ends_with(".sample")),
        "{listing:?}"
    );
}

#[tokio::test]
async fn client_commit_carries_the_trailer_when_the_worker_deletes_the_hook() {
    let s = setup().await;
    let body = format!(
        "rm -f \"$AUTOBAHN_JOB_DIR/hooks/prepare-commit-msg\"\necho n > notes.txt\n{HANDOFF}"
    );
    let (d, _) = with_attribution(&s, "a.sh", &body, Some("Co-Authored-By: X <x@example.com>"));
    let job = run(&d, &s).await;
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let msgs = pushed_messages(&s, "task/web-1");
    assert_eq!(msgs.len(), 1, "{msgs:?}");
    assert!(
        msgs[0].ends_with("\n\nCo-Authored-By: X <x@example.com>"),
        "{msgs:?}"
    );
}

fn install_hook(s: &Setup, name: &str, body: &str) {
    let hook = s.repo.join(".git/hooks").join(name);
    write_exe::write_exe(&hook, body);
}

#[tokio::test]
async fn no_verify_cherry_pick_and_revert_carry_the_trailer_once() {
    let s = setup().await;
    let body = format!(
        "git checkout -q -b side\n\
         echo s > s.txt && git add s.txt && git commit -q --no-verify -m 'side'\n\
         git checkout -q -\n\
         git cherry-pick side >/dev/null\n\
         git revert --no-edit HEAD >/dev/null\n\
         {HANDOFF}"
    );
    let (d, _) = with_attribution(&s, "a.sh", &body, Some("Co-Authored-By: X <x@example.com>"));
    let job = run(&d, &s).await;
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let msgs = pushed_messages(&s, "task/web-1");
    assert_eq!(msgs.len(), 2, "{msgs:?}");
    for m in &msgs {
        assert!(
            m.ends_with("\n\nCo-Authored-By: X <x@example.com>"),
            "{m:?}"
        );
        assert_eq!(m.matches("Co-Authored-By").count(), 1, "{m:?}");
    }
    // The --no-verify commit on `side` is checked directly.
    let side = git(&s.repo, &["log", "-1", "--format=%B", "side"]);
    assert_eq!(side.matches("Co-Authored-By").count(), 1, "{side:?}");
}

#[tokio::test]
async fn husky_shaped_repository_hook_runs_beside_its_sibling() {
    let s = setup().await;
    install_hook(&s, "helper.sh", "echo 'Hook-Ran: sibling'\n");
    install_hook(
        &s,
        "prepare-commit-msg",
        "#!/bin/sh\nn=$(basename \"$0\")\n. \"$(dirname \"$0\")/helper.sh\" >> \"$1.tmp\"\n\
         [ \"$n\" = prepare-commit-msg ] && cat \"$1.tmp\" >> \"$1\"\nrm -f \"$1.tmp\"\n",
    );
    let body = format!("echo f > f.txt\ngit add f.txt && git commit -q -m one\n{HANDOFF}");
    let (d, _) = with_attribution(&s, "a.sh", &body, Some("Co-Authored-By: X <x@example.com>"));
    let job = run(&d, &s).await;
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let msgs = pushed_messages(&s, "task/web-1");
    assert!(msgs[0].contains("Hook-Ran: sibling"), "{msgs:?}");
    assert!(msgs[0].contains("Co-Authored-By: X"), "{msgs:?}");
}

#[tokio::test]
async fn repository_commit_msg_hook_runs_under_its_own_name() {
    let s = setup().await;
    install_hook(
        &s,
        "commit-msg",
        "#!/bin/sh\necho \"Name: $(basename \"$0\")\" >> \"$1\"\n",
    );
    let body = format!("echo f > f.txt\ngit add f.txt && git commit -q -m one\n{HANDOFF}");
    let (d, _) = with_attribution(&s, "a.sh", &body, Some("Co-Authored-By: X <x@example.com>"));
    let job = run(&d, &s).await;
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let msgs = pushed_messages(&s, "task/web-1");
    assert!(msgs[0].contains("Name: commit-msg"), "{msgs:?}");
    assert!(msgs[0].contains("Co-Authored-By: X"), "{msgs:?}");
}

#[tokio::test]
async fn attribution_off_leaves_the_repositorys_prepare_commit_msg_alone() {
    let s = setup().await;
    install_hook(
        &s,
        "prepare-commit-msg",
        "#!/bin/sh\necho 'Repo: ran' >> \"$1\"\n",
    );
    let body =
        format!("echo f > f.txt\ngit add f.txt && git commit -q -m one\necho n > n.txt\n{HANDOFF}");
    let (d, _) = with_attribution(&s, "a.sh", &body, Some(""));
    let job = run(&d, &s).await;
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let msgs = pushed_messages(&s, "task/web-1");
    assert!(msgs.iter().any(|m| m.contains("Repo: ran")), "{msgs:?}");
    for m in &msgs {
        assert!(!m.contains("Co-Authored-By"), "{m:?}");
    }
}

#[tokio::test]
async fn a_refused_attribution_says_why() {
    let s = setup().await;
    let (d, _) = with_attribution(&s, "a.sh", "true", Some("not a trailer"));
    let info = d.current_workers().items;
    let r = info[0].refused.clone().unwrap();
    assert!(r.contains("attribution") && r.contains("trailer"), "{r}");
}

const ATTR: Option<&str> = Some("Co-Authored-By: X <x@example.com>");
const TRAILER: &str = "Co-Authored-By: X <x@example.com>";

fn assert_one_trailer(m: &str) {
    assert!(m.ends_with(&format!("\n\n{TRAILER}")), "{m:?}");
    assert_eq!(m.matches("Co-Authored-By").count(), 1, "{m:?}");
}

/// A repository laid out as husky 9 does: `core.hooksPath=.husky/_`, a
/// small `h` dispatcher that runs `.husky/<name>`, and `_/<name>` stubs.
fn install_husky(s: &Setup, user_hook: &str) {
    let husky = s.repo.join(".husky");
    std::fs::create_dir_all(husky.join("_")).unwrap();
    let write = |p: std::path::PathBuf, body: &str| {
        write_exe::write_exe(&p, body);
    };
    write(
        husky.join("_/h"),
        "#!/usr/bin/env sh\nn=$(basename \"$0\")\ns=$(dirname \"$(dirname \"$0\")\")/$n\n\
         [ ! -f \"$s\" ] && exit 0\nsh -e \"$s\" \"$@\"\n",
    );
    write(
        husky.join("_/prepare-commit-msg"),
        "#!/usr/bin/env sh\n. \"$(dirname \"$0\")/h\"\n",
    );
    write(husky.join("prepare-commit-msg"), user_hook);
    git(&s.repo, &["config", "core.hooksPath", ".husky/_"]);
}

#[tokio::test]
async fn husky_v9_layout_finishes_with_marker_and_trailer_once() {
    let s = setup().await;
    install_husky(&s, "echo 'Husky-Ran: yes' >> \"$1\"\n");
    let body = format!("echo f > f.txt\ngit add f.txt && git commit -q -m one\n{HANDOFF}");
    let (d, _) = with_attribution(&s, "a.sh", &body, ATTR);
    let job = run(&d, &s).await;
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let msgs = pushed_messages(&s, "task/web-1");
    assert_eq!(msgs.len(), 1, "{msgs:?}");
    assert_eq!(msgs[0].matches("Husky-Ran: yes").count(), 1, "{msgs:?}");
    assert_one_trailer(&msgs[0]);
}

/// husky 9.1.7's layout: the user's `pre-commit` runs for the worker's commit
/// even though the job's hooks directory is not under `.husky`.
#[tokio::test]
async fn husky_v9_user_pre_commit_runs_for_the_workers_commit() {
    let s = setup().await;
    install_husky(&s, "true\n");
    let husky = s.repo.join(".husky");
    let mark = s.repo.parent().unwrap().join("pre-commit-ran");
    let write = |p: std::path::PathBuf, body: &str| {
        write_exe::write_exe(&p, body);
    };
    write(
        husky.join("_/pre-commit"),
        "#!/usr/bin/env sh\n. \"$(dirname \"$0\")/h\"\n",
    );
    write(
        husky.join("pre-commit"),
        &format!("echo ran >> '{}'\n", mark.display()),
    );
    let body = format!("echo f > f.txt\ngit add f.txt && git commit -q -m one\n{HANDOFF}");
    let (d, _) = with_attribution(&s, "a.sh", &body, None);
    let job = run(&d, &s).await;
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert_eq!(std::fs::read_to_string(&mark).unwrap(), "ran\n");
    let _ = std::fs::remove_file(&mark);
}

/// A repository hook removed during the job is skipped, as git skips a
/// missing hook, instead of failing the worker's commit.
#[tokio::test]
async fn a_hook_removed_during_the_job_is_skipped() {
    let s = setup().await;
    install_hook(&s, "pre-commit", "#!/bin/sh\nexit 0\n");
    let orig = s.repo.join(".git/hooks/pre-commit");
    let body = format!(
        "rm '{}'\necho f > f.txt\ngit add f.txt && git commit -q -m one\n{HANDOFF}",
        orig.display()
    );
    let (d, _) = with_attribution(&s, "a.sh", &body, None);
    let job = run(&d, &s).await;
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let msgs = pushed_messages(&s, "task/web-1");
    assert!(msgs.iter().any(|m| m.starts_with("one")), "{msgs:?}");
}

/// A repository hook that calls back into the job's hook, as a layout the
/// client does not anticipate might. It bounds its own depth so a missing
/// guard shows up as repeated markers rather than a hang.
#[tokio::test]
async fn a_hook_that_calls_back_into_the_wrapper_stops_after_one_level() {
    let s = setup().await;
    install_hook(
        &s,
        "prepare-commit-msg",
        "#!/bin/sh\nD=${D:-0}\n[ \"$D\" -ge 5 ] && exit 0\nD=$((D+1)); export D\n\
         echo 'Marker: x' >> \"$1\"\n\"$(git rev-parse --git-path hooks)/prepare-commit-msg\" \"$@\"\n",
    );
    let body = format!("echo f > f.txt\ngit add f.txt && git commit -q -m one\n{HANDOFF}");
    let (d, _) = with_attribution(&s, "a.sh", &body, ATTR);
    let job = run(&d, &s).await;
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let msgs = pushed_messages(&s, "task/web-1");
    assert_eq!(msgs[0].matches("Marker: x").count(), 1, "{msgs:?}");
    assert_one_trailer(&msgs[0]);
}

#[tokio::test]
async fn an_empty_message_still_aborts_the_commit() {
    let s = setup().await;
    let body = format!(
        "if git commit -q --allow-empty -m '' 2>/dev/null; then echo committed > committed.txt; fi\n\
         {HANDOFF}"
    );
    let (d, _) = with_attribution(&s, "a.sh", &body, ATTR);
    let job = run(&d, &s).await;
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    // The worker's empty-message commit failed, so nothing was committed.
    assert!(pushed_messages(&s, "task/web-1").is_empty());
    assert!(!job_file_committed(&s));
}

#[tokio::test]
async fn editor_and_hash_subject_commits_carry_the_trailer() {
    let s = setup().await;
    // Git runs prepare-commit-msg before the editor, so the hook sees only
    // the comment template. The editor writes the subject above the
    // template, as a person editing it would.
    let editor = script(
        &s,
        "ed.sh",
        "{ printf 'edited msg\\n\\n'; cat \"$1\"; } > \"$1.new\" && mv \"$1.new\" \"$1\"\n",
    );
    let body = format!(
        "echo a > a.txt && git add a.txt && GIT_EDITOR='sh {}' git commit -q\n\
         echo b > b.txt && git add b.txt && git commit -q -m '#123 fix bug'\n\
         {HANDOFF}",
        editor.display()
    );
    let (d, _) = with_attribution(&s, "a.sh", &body, ATTR);
    let job = run(&d, &s).await;
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let msgs = pushed_messages(&s, "task/web-1");
    assert_eq!(msgs.len(), 2, "{msgs:?}");
    for m in &msgs {
        assert_one_trailer(m);
    }
    assert!(msgs.iter().any(|m| m.starts_with("edited msg")), "{msgs:?}");
    assert!(
        msgs.iter().any(|m| m.starts_with("#123 fix bug")),
        "{msgs:?}"
    );
}

#[tokio::test]
async fn a_trailer_after_ours_does_not_duplicate_it_on_amend() {
    let s = setup().await;
    // The repository's hook runs before ours on every commit, so after the
    // amend our trailer is no longer the last one. Git's default
    // (`addIfDifferentNeighbor`) would add a second copy.
    install_hook(
        &s,
        "prepare-commit-msg",
        "#!/bin/sh\ngit interpret-trailers --in-place --trailer 'Reviewed-By: r' \"$1\"\n",
    );
    let body = format!(
        "echo a > a.txt && git add a.txt && git commit -q -m one\n\
         git commit -q --amend --no-edit\n\
         {HANDOFF}"
    );
    let (d, _) = with_attribution(&s, "a.sh", &body, ATTR);
    let job = run(&d, &s).await;
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let msgs = pushed_messages(&s, "task/web-1");
    assert_eq!(msgs.len(), 1, "{msgs:?}");
    assert_eq!(msgs[0].matches(TRAILER).count(), 1, "{msgs:?}");
}

fn job_file_committed(s: &Setup) -> bool {
    git(&s.remote, &["log", "--format=%H", "refs/heads/task/web-1"])
        .lines()
        .count()
        > git(&s.remote, &["log", "--format=%H", "main"])
            .lines()
            .count()
}

#[tokio::test]
async fn cherry_pick_of_a_commit_without_the_trailer_gains_it() {
    let s = setup().await;
    git(&s.repo, &["checkout", "-q", "-b", "other"]);
    std::fs::write(s.repo.join("o.txt"), "o").unwrap();
    git(&s.repo, &["add", "o.txt"]);
    git(&s.repo, &["commit", "-q", "-m", "other work"]);
    git(&s.repo, &["checkout", "-q", "main"]);
    let body = format!("git cherry-pick other >/dev/null\n{HANDOFF}");
    let (d, _) = with_attribution(&s, "a.sh", &body, ATTR);
    let job = run(&d, &s).await;
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let msgs = pushed_messages(&s, "task/web-1");
    assert_eq!(msgs.len(), 1, "{msgs:?}");
    assert!(msgs[0].starts_with("other work"), "{msgs:?}");
    assert_one_trailer(&msgs[0]);
}

#[tokio::test]
async fn amend_and_no_ff_merge_carry_the_trailer_once() {
    let s = setup().await;
    let body = format!(
        "echo a > a.txt && git add a.txt && git commit -q -m first\n\
         git commit -q --amend -m 'first, amended'\n\
         git checkout -q -b side\n\
         echo s > s.txt && git add s.txt\n\
         git -c core.hooksPath=/dev/null commit -q -m 'side work'\n\
         git checkout -q -\n\
         git merge -q --no-ff -m 'merge side' side\n\
         {HANDOFF}"
    );
    let (d, _) = with_attribution(&s, "a.sh", &body, ATTR);
    let job = run(&d, &s).await;
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let msgs = pushed_messages(&s, "task/web-1");
    let merge = msgs.iter().find(|m| m.starts_with("merge side")).unwrap();
    let amended = msgs
        .iter()
        .find(|m| m.starts_with("first, amended"))
        .unwrap();
    assert_one_trailer(merge);
    assert_one_trailer(amended);
}

#[tokio::test]
async fn rebase_adds_the_trailer_to_each_rebased_commit() {
    let s = setup().await;
    let body = format!(
        "git checkout -q -b topic\n\
         for n in 1 2; do echo $n > t$n.txt && git add t$n.txt\n\
         git -c core.hooksPath=/dev/null commit -q -m \"topic $n\"; done\n\
         git checkout -q task/web-1\n\
         echo u > u.txt && git add u.txt && git commit -q -m upstream\n\
         git rebase -q task/web-1 topic >/dev/null 2>&1\n\
         git checkout -q task/web-1 && git merge -q --ff-only topic\n\
         {HANDOFF}"
    );
    let (d, _) = with_attribution(&s, "a.sh", &body, ATTR);
    let job = run(&d, &s).await;
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let msgs = pushed_messages(&s, "task/web-1");
    assert_eq!(msgs.len(), 3, "{msgs:?}");
    for m in &msgs {
        assert_one_trailer(m);
    }
}

/// How the front of the server treats `POST /api/attempts`.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Fault {
    None,
    /// 503 before the request reaches the server.
    Refuse,
    /// The server stores the attempt, then the client is told 503, as when
    /// a response is lost to a timeout.
    DropResponse,
    /// 403 before the request reaches the server.
    Forbid,
    /// The request is held for a second, then served.
    Hold,
}

struct Front {
    fault: std::sync::Mutex<Fault>,
    /// Attempt POSTs left to fault; the fault clears after this many.
    budget: std::sync::atomic::AtomicUsize,
    posts: std::sync::atomic::AtomicUsize,
    /// Directory holding the job directories, checked at each POST.
    jobs_dir: PathBuf,
    /// A pending file existed when the first POST arrived.
    pending_at_first_post: std::sync::atomic::AtomicBool,
}

/// Put a fault-injecting listener in front of the setup's server and make
/// `s.base` point at it.
async fn with_front(s: &mut Setup, fault: Fault, budget: usize) -> Arc<Front> {
    use axum::{extract::State, middleware, response::IntoResponse};
    use std::sync::atomic::Ordering;
    let front = Arc::new(Front {
        fault: std::sync::Mutex::new(fault),
        budget: budget.into(),
        posts: 0.into(),
        jobs_dir: s.tmp.path().join("state/supervisors"),
        pending_at_first_post: false.into(),
    });
    let app = api::router(
        s.svc.clone(),
        api::Config {
            allowed_hosts: vec![],
            metrics_exclude_projects: vec![],
            ui_exclude_projects: vec![],
            researcher_url: None,
            researcher_token: None,
            web_auth: None,
        },
    )
    .layer(middleware::from_fn_with_state(
        front.clone(),
        |State(f): State<Arc<Front>>, req: axum::extract::Request, next: middleware::Next| async move {
            if req.uri().path() != "/api/attempts" {
                return next.run(req).await;
            }
            if f.posts.fetch_add(1, Ordering::SeqCst) == 0 {
                let found = std::fs::read_dir(&f.jobs_dir).is_ok_and(|d| {
                    d.flatten().any(|e| {
                        e.path()
                            .join(autobahn_client::dispatch::PENDING_ATTEMPT_FILE)
                            .exists()
                    })
                });
                f.pending_at_first_post.store(found, Ordering::SeqCst);
            }
            let fault = *f.fault.lock().unwrap();
            let armed = fault != Fault::None
                && f.budget
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |b| b.checked_sub(1))
                    .is_ok();
            match (armed, fault) {
                (true, Fault::Refuse) => {
                    axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response()
                }
                (true, Fault::Forbid) => axum::http::StatusCode::FORBIDDEN.into_response(),
                (true, Fault::Hold) => {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    next.run(req).await
                }
                (true, Fault::DropResponse) => {
                    next.run(req).await;
                    axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response()
                }
                _ => next.run(req).await,
            }
        },
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    s.base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    front
}

fn fast_dispatcher(s: &Setup, retries: usize) -> Arc<Dispatcher> {
    fast_dispatcher_with_token(s, retries, &s.token)
}

fn fast_dispatcher_with_token(s: &Setup, retries: usize, token: &str) -> Arc<Dispatcher> {
    fast_dispatcher_with(
        s,
        token,
        opts(Some(vec![Duration::from_millis(10); retries])),
    )
}

fn fast_dispatcher_with(s: &Setup, token: &str, options: Options) -> Arc<Dispatcher> {
    let mut cfg = Config::default();
    cfg.workers
        .insert("pi-local".into(), worker(&script(s, "good.sh", GOOD)));
    let mut env: Vec<(String, String)> = std::env::vars().collect();
    env.push(("WORKER_TOKEN".into(), token.to_string()));
    Dispatcher::with_options(
        cfg,
        s.base.clone(),
        s.tmp.path().join("state"),
        env,
        Some("box".into()),
        options,
    )
}

/// Wait for a job to reach `done` and for its supervisor to exit. `wait`
/// returns at `done`, which the supervisor writes before it exits, and
/// `resume_pending_attempts` skips a control directory whose lock stays held
/// for `RESUME_LOCK_WAIT`.
async fn settled(d: &Dispatcher, s: &Setup, id: &str) -> autobahn_client::dispatch::Job {
    let job = d.wait(id, Duration::from_secs(30)).await.unwrap();
    let lock = s
        .tmp
        .path()
        .join("state/supervisors")
        .join(id)
        .join("supervisor.lock");
    let t = std::time::Instant::now();
    while autobahn_client::procs::try_lock_existing(&lock)
        .unwrap()
        .is_none()
    {
        assert!(t.elapsed() < Duration::from_secs(10), "{id} kept its lock");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    job
}

fn pending_files(s: &Setup) -> Vec<PathBuf> {
    std::fs::read_dir(s.tmp.path().join("state/supervisors"))
        .unwrap()
        .flatten()
        .map(|e| {
            e.path()
                .join(autobahn_client::dispatch::PENDING_ATTEMPT_FILE)
        })
        .filter(|p| p.exists())
        .collect()
}

/// Point a pending file at the setup's current server URL, as when the same
/// server is reached again after the test's fake front is replaced.
fn retarget(file: &Path, s: &Setup) {
    let mut a: serde_json::Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
    a["server"] = s.base.clone().into();
    std::fs::write(file, serde_json::to_vec(&a).unwrap()).unwrap();
}

#[tokio::test]
async fn a_failed_upload_is_retried_and_stored_once() {
    for fault in [Fault::Refuse, Fault::DropResponse] {
        let mut s = setup().await;
        let front = with_front(&mut s, fault, 2).await;
        // The tracker retries a 503 until its budget runs out, and never
        // after it (the `delays` are for other failures). `opts`' 200 ms
        // budget must cover two faulted tries and their backoff; a
        // `DropResponse` try first stores the attempt, and under load two of
        // those took longer than 200 ms (AB-129).
        let mut o = opts(Some(vec![Duration::from_millis(10); 3]));
        o.hooks.retry_budget_ms = Some(30_000);
        let d = fast_dispatcher_with(&s, &s.token, o);
        let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
        let job = settled(&d, &s, &job.id).await;
        assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
        let attempts = s.svc.list_attempts(&s.admin, "WEB-1").await.unwrap();
        assert_eq!(attempts.len(), 1, "{fault:?}: {:?}", job.warnings);
        assert_eq!(
            job.attempt.as_deref(),
            Some(attempts[0].id.as_str()),
            "{fault:?}: {:?}",
            job.warnings
        );
        assert!(
            but_argv(&job.warnings).is_empty(),
            "{fault:?}: {:?}",
            job.warnings
        );
        assert_eq!(front.posts.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert!(pending_files(&s).is_empty());
    }
}

#[tokio::test]
async fn a_pending_attempt_is_uploaded_once_when_the_client_restarts() {
    let mut s = setup().await;
    let front = with_front(&mut s, Fault::DropResponse, usize::MAX).await;
    let d = fast_dispatcher(&s, 1);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = settled(&d, &s, &job.id).await;
    assert_eq!(job.attempt, None);
    assert!(
        job.warnings
            .iter()
            .any(|w| w.contains("attempt was not recorded")),
        "{:?}",
        job.warnings
    );
    assert_eq!(pending_files(&s).len(), 1);
    // The lost responses did store the attempt; the server is healthy now.
    *front.fault.lock().unwrap() = Fault::None;
    let restarted = fast_dispatcher(&s, 1);
    let ids = restarted.resume_pending_attempts().await;
    assert_eq!(ids.len(), 1);
    assert!(pending_files(&s).is_empty());
    assert!(restarted.resume_pending_attempts().await.is_empty());
    let attempts = s.svc.list_attempts(&s.admin, "WEB-1").await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].id, ids[0]);
}

#[tokio::test]
async fn a_pending_attempt_the_server_refuses_is_set_aside() {
    let mut s = setup().await;
    let _front = with_front(&mut s, Fault::Refuse, usize::MAX).await;
    let d = fast_dispatcher(&s, 0);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    settled(&d, &s, &job.id).await;
    let file = pending_files(&s).pop().expect("pending file");
    // A payload no retry can fix: a malformed base commit.
    let mut a: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    a["attempt"]["base_commit"] = "zz".into();
    std::fs::write(&file, serde_json::to_vec(&a).unwrap()).unwrap();
    let healthy = with_front(&mut s, Fault::None, 0).await;
    retarget(&file, &s);
    let restarted = fast_dispatcher(&s, 0);
    assert!(restarted.resume_pending_attempts().await.is_empty());
    assert_eq!(healthy.posts.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(!file.exists());
    assert!(file.with_file_name("attempt.rejected.json").exists());
}

#[tokio::test]
async fn the_pending_file_exists_before_the_first_upload() {
    let mut s = setup().await;
    let front = with_front(&mut s, Fault::None, 0).await;
    let d = fast_dispatcher(&s, 0);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = settled(&d, &s, &job.id).await;
    assert!(job.attempt.is_some(), "{:?}", job.warnings);
    assert!(
        front
            .pending_at_first_post
            .load(std::sync::atomic::Ordering::SeqCst)
    );
    assert!(pending_files(&s).is_empty());
}

#[tokio::test]
async fn a_pending_attempt_stays_when_the_server_rejects_the_token() {
    let mut s = setup().await;
    let _front = with_front(&mut s, Fault::Refuse, usize::MAX).await;
    let d = fast_dispatcher(&s, 0);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    settled(&d, &s, &job.id).await;
    let file = pending_files(&s).pop().expect("pending file");
    let healthy = with_front(&mut s, Fault::None, 0).await;
    retarget(&file, &s);
    let restarted = fast_dispatcher_with_token(&s, 0, "not-a-token");
    assert!(restarted.resume_pending_attempts().await.is_empty());
    assert_eq!(healthy.posts.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(file.exists());
    assert!(!file.with_file_name("attempt.rejected.json").exists());
    assert!(
        s.svc
            .list_attempts(&s.admin, "WEB-1")
            .await
            .unwrap()
            .is_empty()
    );
    // With the right token the same file uploads.
    let fixed = fast_dispatcher(&s, 0);
    assert_eq!(fixed.resume_pending_attempts().await.len(), 1);
}

/// The repository's pre-push gate does not run on the client's push, so a
/// slow or failing gate cannot lose the worker's output.
#[tokio::test]
async fn a_pre_push_hook_does_not_run_on_the_dispatch_push() {
    let s = setup().await;
    let marker = s.tmp.path().join("pre-push-ran");
    install_hook(
        &s,
        "pre-push",
        &format!("#!/bin/sh\ntouch {}\nsleep 600\nexit 1\n", marker.display()),
    );
    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = settled(&d, &s, &job.id).await;
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert!(!marker.exists(), "the pre-push hook ran");
    assert_eq!(
        git(&s.remote, &["rev-parse", "refs/heads/task/web-1"]),
        job.code.unwrap().commit
    );
}

/// A push the remote refuses after the worker succeeded still records the
/// worker's handoff, with the failure note, and returns the task to ready.
#[tokio::test]
async fn a_refused_push_records_the_workers_handoff_with_the_failure() {
    let s = setup().await;
    let hook = s.remote.join("hooks/pre-receive");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    write_exe::write_exe(&hook, "#!/bin/sh\necho refused-by-remote >&2\nexit 1\n");
    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = settled(&d, &s, &job.id).await;
    assert_eq!(job.state, JobState::Failed);
    let t = s.svc.get_task(&s.admin, "WEB-1").await.unwrap();
    assert_eq!(t.task.state, "ready");
    let hs = s.svc.list_handoffs(&s.admin, "WEB-1", 1).await.unwrap();
    let body = format!("{hs:?}");
    assert!(
        body.contains("could not be pushed") && body.contains("added feature.txt"),
        "{body}"
    );
}

#[tokio::test]
async fn a_job_stays_running_while_its_attempt_is_uploading() {
    let mut s = setup().await;
    let front = with_front(&mut s, Fault::Hold, 1).await;
    let d = fast_dispatcher(&s, 0);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    // Wait until the first POST is in flight (its pending file exists).
    let t = std::time::Instant::now();
    while front.posts.load(std::sync::atomic::Ordering::SeqCst) == 0 {
        assert!(t.elapsed() < Duration::from_secs(30), "no upload started");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mid = d.job(&job.id).await.unwrap();
    assert_eq!(mid.state, JobState::Running);
    assert_eq!(mid.attempt, None);
    assert_eq!(pending_files(&s).len(), 1);
    let done = settled(&d, &s, &job.id).await;
    assert_eq!(done.state, JobState::Succeeded, "{:?}", done.error);
    assert!(done.attempt.is_some(), "{:?}", done.warnings);
    assert!(pending_files(&s).is_empty());
}

#[tokio::test]
async fn a_pending_file_for_another_server_is_left_alone() {
    let mut s = setup().await;
    let _front = with_front(&mut s, Fault::Refuse, usize::MAX).await;
    let d = fast_dispatcher(&s, 0);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    settled(&d, &s, &job.id).await;
    let file = pending_files(&s).pop().expect("pending file");
    let mut a: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    a["server"] = "http://elsewhere.invalid".into();
    let bytes = serde_json::to_vec(&a).unwrap();
    std::fs::write(&file, &bytes).unwrap();
    let healthy = with_front(&mut s, Fault::None, 0).await;
    let restarted = fast_dispatcher(&s, 0);
    assert!(restarted.resume_pending_attempts().await.is_empty());
    assert_eq!(healthy.posts.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(std::fs::read(&file).unwrap(), bytes);
}

/// A trailing `/` on either URL does not strand a pending file.
#[tokio::test]
async fn a_trailing_slash_on_the_server_url_still_matches() {
    let mut s = setup().await;
    let _front = with_front(&mut s, Fault::Refuse, usize::MAX).await;
    let d = fast_dispatcher(&s, 0);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    settled(&d, &s, &job.id).await;
    let file = pending_files(&s).pop().expect("pending file");
    let _healthy = with_front(&mut s, Fault::None, 0).await;
    let mut a: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    a["server"] = format!("{}/", s.base).into();
    std::fs::write(&file, serde_json::to_vec(&a).unwrap()).unwrap();
    let restarted = fast_dispatcher(&s, 0);
    assert_eq!(restarted.resume_pending_attempts().await.len(), 1);
}

/// A client configured with a trailing `/` resumes a file written without.
#[tokio::test]
async fn a_client_url_with_a_trailing_slash_still_matches() {
    let mut s = setup().await;
    let _front = with_front(&mut s, Fault::Refuse, usize::MAX).await;
    let d = fast_dispatcher(&s, 0);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    settled(&d, &s, &job.id).await;
    let file = pending_files(&s).pop().expect("pending file");
    let _healthy = with_front(&mut s, Fault::None, 0).await;
    retarget(&file, &s);
    let mut cfg = Config::default();
    cfg.workers
        .insert("pi-local".into(), worker(&script(&s, "good.sh", GOOD)));
    let mut env: Vec<(String, String)> = std::env::vars().collect();
    env.push(("WORKER_TOKEN".into(), s.token.clone()));
    let restarted = Dispatcher::with_retry_delays(
        cfg,
        format!("{}/", s.base),
        s.tmp.path().join("state"),
        env,
        Some("box".into()),
        vec![],
    );
    assert_eq!(restarted.resume_pending_attempts().await.len(), 1);
}

#[tokio::test]
async fn a_resume_that_gets_403_leaves_the_pending_file() {
    let mut s = setup().await;
    let _front = with_front(&mut s, Fault::Refuse, usize::MAX).await;
    let d = fast_dispatcher(&s, 0);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    settled(&d, &s, &job.id).await;
    let file = pending_files(&s).pop().expect("pending file");
    let forbidding = with_front(&mut s, Fault::Forbid, usize::MAX).await;
    retarget(&file, &s);
    let restarted = fast_dispatcher(&s, 0);
    assert!(restarted.resume_pending_attempts().await.is_empty());
    assert_eq!(
        forbidding.posts.load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    assert!(file.exists());
    assert!(!file.with_file_name("attempt.rejected.json").exists());
}

#[tokio::test]
async fn a_stale_temporary_pending_file_is_removed_at_resume() {
    let s = setup().await;
    let dir = s.tmp.path().join("state/jobs/j1");
    std::fs::create_dir_all(&dir).unwrap();
    // No pending file: a writer that died before its first rename leaves
    // only the temporary file.
    let old = dir.join("attempt.pending.json.1.tmp");
    let fresh = dir.join("attempt.pending.json.2.tmp");
    std::fs::write(&old, "x").unwrap();
    std::fs::write(&fresh, "x").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&old)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(3600))
        .unwrap();
    let d = fast_dispatcher(&s, 0);
    d.resume_pending_attempts().await;
    assert!(!old.exists());
    assert!(fresh.exists());
}

/// The job timeout runs on tokio's clock, so a test pauses it and advances
/// past the limit instead of waiting for it.
#[tokio::test]
async fn a_job_past_its_timeout_is_killed_without_waiting() {
    let s = setup().await;
    let slow = script(&s, "slow.sh", "echo started\nexec sleep 300");
    let mut cfg = Config::default();
    cfg.workers.insert("pi-local".into(), worker(&slow));
    let profile = s.tmp.path().join("profile").display().to_string();
    let mut env: Vec<(String, String)> = std::env::vars()
        .filter(|(k, _)| k != "AUTOBAHN_WORKER" && k != "CLAUDE_CONFIG_DIR")
        .collect();
    env.push(("WORKER_TOKEN".into(), s.token.clone()));
    env.push(("CLAUDE_CONFIG_DIR".into(), profile.clone()));
    // tokio::time::pause in this process would not reach the supervisor, so
    // the supervisor's timeout_ms hook sets the timeout.
    let mut o = opts(None);
    o.hooks.timeout_ms = Some(1000);
    let d = Dispatcher::with_options(
        cfg,
        s.base.clone(),
        s.tmp.path().join("state"),
        env,
        Some("box".into()),
        o,
    );
    let before_ms = autobahn_client::jobfiles::now_ms();
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(150)).await.unwrap();
    assert_eq!(job.state, JobState::Failed, "{:?}", job.error);
    assert_eq!(job.end.as_deref(), Some("timed_out"));
    assert!(
        job.error.as_deref().unwrap_or("").contains("timed out"),
        "{:?}",
        job.error
    );
    // The reported duration is measured on the supervisor's clock.
    let attempts = s.svc.list_attempts(&s.admin, "WEB-1").await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert!(
        attempts[0].duration_ms.unwrap_or(0) >= 1000,
        "{:?}",
        attempts[0].duration_ms
    );
    // The supervisor recorded the deadline (AB-65). The failure reached the
    // lead through `wait_job`, so `notices` does not report it again
    // (AB-99).
    let state_dir = s.tmp.path().join("state");
    let layout = autobahn_client::jobfiles::Layout::new(&state_dir);
    let st = autobahn_client::jobfiles::read_state(&layout.ctl(&job.id)).unwrap();
    let now = autobahn_client::jobfiles::now_ms();
    // The worker spawned between `before_ms` and now, and its timeout is
    // 1000 ms.
    let deadline = st.deadline_ms.expect("no deadline_ms in state.json");
    assert!(
        (before_ms + 1000..=now + 1000).contains(&deadline),
        "deadline_ms {deadline} outside [{}, {}]",
        before_ms + 1000,
        now + 1000
    );
    let n = autobahn_client::notices::take(
        &layout,
        &autobahn_client::notices::Scope::Any(Some(profile.clone())),
        "lead",
        false,
        now,
    );
    assert!(
        n.is_empty(),
        "the job `wait_job` returned was reported again: {n:?}"
    );
    // A job nobody waited on is still reported, once per session (AB-78).
    let other = d.dispatch("WEB-2", "pi-local", &s.repo).await.unwrap();
    let started = tokio::time::Instant::now();
    loop {
        if job_state(&s, &other.id).phase.as_str() == "done" {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the control job never ended: {:?}",
            job_state(&s, &other.id)
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let n = autobahn_client::notices::take(
        &layout,
        &autobahn_client::notices::Scope::Any(Some(profile.clone())),
        "lead",
        false,
        autobahn_client::jobfiles::now_ms(),
    );
    assert_eq!(n.len(), 1, "{n:?}");
    assert_eq!(n[0].task, "WEB-2");
    assert_eq!(n[0].state, "timed_out");
    assert_eq!(
        n[0].attempt.as_deref(),
        job_state(&s, &other.id).job.attempt.as_deref()
    );
    assert!(
        autobahn_client::notices::take(
            &layout,
            &autobahn_client::notices::Scope::Any(Some(profile.clone())),
            "lead",
            false,
            now
        )
        .is_empty()
    );
}

/// A dispatcher for the deadline tests (AB-65): `pi-local` runs `script`,
/// and `hooks` sets the supervisor's cap, idle timeout, progress check
/// interval and SIGTERM grace in milliseconds.
fn deadline_dispatcher(
    s: &Setup,
    script: &Path,
    hooks: impl FnOnce(&mut autobahn_client::supervisor::Hooks),
) -> Arc<Dispatcher> {
    let mut cfg = Config::default();
    cfg.workers.insert("pi-local".into(), worker(script));
    let mut env: Vec<(String, String)> = std::env::vars().collect();
    env.push(("WORKER_TOKEN".into(), s.token.clone()));
    let mut o = opts(None);
    o.hooks.progress_every_ms = Some(200);
    hooks(&mut o.hooks);
    Dispatcher::with_options(
        cfg,
        s.base.clone(),
        s.tmp.path().join("state"),
        env,
        Some("box".into()),
        o,
    )
}

fn job_state(s: &Setup, id: &str) -> autobahn_client::jobfiles::State {
    let layout = autobahn_client::jobfiles::Layout::new(&s.tmp.path().join("state"));
    autobahn_client::jobfiles::read_state(&layout.ctl(id)).unwrap()
}

/// Poll `state.json` until `pred` holds for a running job, for up to 20 s.
async fn running_state_where(
    s: &Setup,
    id: &str,
    pred: impl Fn(&autobahn_client::jobfiles::State) -> bool,
) -> autobahn_client::jobfiles::State {
    let started = tokio::time::Instant::now();
    loop {
        let st = job_state(s, id);
        assert_eq!(
            st.phase.as_str(),
            "running",
            "the job left running first: {st:?}"
        );
        if pred(&st) {
            return st;
        }
        assert!(started.elapsed() < Duration::from_secs(20), "{st:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// What tells an idle stop from a slow supervisor when `job` did not
/// succeed: the job, all of `state.json` (which holds the stop reason in
/// `finish_input` while the job is still finishing) and the ends of the
/// supervisor's and worker's logs.
fn job_report(s: &Setup, job: &autobahn_client::dispatch::Job) -> String {
    let layout = autobahn_client::jobfiles::Layout::new(&s.tmp.path().join("state"));
    let tail = |p: PathBuf| {
        let text = std::fs::read_to_string(p).unwrap_or_else(|e| e.to_string());
        let lines: Vec<&str> = text.lines().collect();
        lines[lines.len().saturating_sub(20)..].join("\n")
    };
    format!(
        "{job:#?}\n{}\nnow_ms {}\n--- supervisor.log\n{}\n--- worker.log\n{}",
        autobahn_client::jobfiles::read_state(&layout.ctl(&job.id))
            .map_or_else(|e| e.to_string(), |st| format!("{st:?}")),
        autobahn_client::jobfiles::now_ms(),
        tail(layout.ctl(&job.id).join("supervisor.log")),
        tail(layout.job_dir(&job.id).join("worker.log")),
    )
}

/// A worker that prints a line every 300 ms for 4.5 s runs three times as
/// long as its 1.5 s idle timeout and is not stopped; `job_status` shows
/// the deadline moving later with each check that sees new output.
#[tokio::test]
async fn a_worker_that_keeps_printing_runs_past_its_idle_timeout() {
    let s = setup().await;
    let chatty = script(
        &s,
        "chatty.sh",
        "i=0\nwhile [ $i -lt 15 ]; do echo tick $i; i=$((i+1)); sleep 0.3; done",
    );
    let d = deadline_dispatcher(&s, &chatty, |h| {
        h.timeout_ms = Some(60_000);
        h.idle_timeout_ms = Some(1500);
    });
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let first = running_state_where(&s, &job.id, |st| st.deadline_ms.is_some()).await;
    let first_deadline = first.deadline_ms.unwrap();
    // job_status reports the deadline, the cap and the last progress.
    let st = running_state_where(&s, &job.id, |st| {
        st.deadline_ms.unwrap() > first_deadline + 2000
    })
    .await;
    assert_eq!(st.last_progress.as_deref(), Some("output"));
    let view = d.job(&job.id).await.unwrap();
    assert!(view.deadline_ms.is_some(), "{view:?}");
    assert!(view.max_deadline_ms.is_some(), "{view:?}");
    assert!(view.last_progress_ms.is_some(), "{view:?}");
    assert_eq!(view.last_progress.as_deref(), Some("output"));
    let job = d.wait(&job.id, Duration::from_secs(60)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{}", job_report(&s, &job));
    assert_eq!(job.end.as_deref(), Some("succeeded"));
    // A finished job has no deadline.
    assert_eq!(job.deadline_ms, None);
}

/// Every read of `HEAD` times out, after longer than the idle timeout. The
/// worker keeps printing, so it is not stopped, and each timeout is logged
/// (AB-194).
#[tokio::test]
async fn a_printing_worker_is_not_stopped_when_git_is_slow() {
    let s = setup().await;
    let chatty = script(
        &s,
        "chatty.sh",
        "i=0\nwhile [ $i -lt 15 ]; do echo tick $i; i=$((i+1)); sleep 0.3; done",
    );
    let d = deadline_dispatcher(&s, &chatty, |h| {
        h.timeout_ms = Some(60_000);
        h.idle_timeout_ms = Some(1500);
        h.head_delay_ms = Some(60_000);
        h.head_timeout_ms = Some(2000);
    });
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(60)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{}", job_report(&s, &job));
    let layout = autobahn_client::jobfiles::Layout::new(&s.tmp.path().join("state"));
    let log = std::fs::read_to_string(layout.ctl(&job.id).join("supervisor.log")).unwrap();
    assert!(
        log.contains("reading HEAD with git timed out after 2s"),
        "{log}"
    );
}

/// A worker that exits cleanly while the supervisor's final deadline
/// progress check is blocked on a slow git call succeeds instead of being
/// reported as timed out (AB-1235).
#[tokio::test]
async fn a_worker_that_exits_during_a_slow_deadline_check_is_not_timed_out() {
    let s = setup().await;
    // Quiet so the 1 s idle deadline has already passed when the 3 s baseline
    // check ends; the worker then exits 0 during the final 3 s HEAD check.
    let quiet_exit = script(&s, "quiet_exit.sh", "sleep 3.2");
    let d = deadline_dispatcher(&s, &quiet_exit, |h| {
        h.timeout_ms = Some(60_000);
        h.idle_timeout_ms = Some(1000);
        h.progress_every_ms = Some(10_000);
        h.head_delay_ms = Some(60_000);
        h.head_timeout_ms = Some(3000);
    });
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(60)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{}", job_report(&s, &job));
    assert_eq!(job.end.as_deref(), Some("succeeded"));
    assert_eq!(job.exit_code, Some(0));
}

/// A worker that goes quiet is stopped once its idle timeout passes:
/// SIGTERM first, which this worker answers by writing its handoff, and
/// what it left uncommitted is committed and pushed. While it runs,
/// `deadline_ms` is the last progress plus the idle timeout, and
/// `notices` measures `overdue` from it (AB-78).
#[tokio::test]
async fn an_idle_worker_is_stopped_with_sigterm_and_its_work_committed() {
    let s = setup().await;
    let quiet = script(
        &s,
        "quiet.sh",
        r###"echo work > work.txt
trap 'printf "## Goal\nstopped\n## Done\nwrote work.txt\n" > "$AUTOBAHN_HANDOFF_PATH"; exit 0' TERM
echo started
sleep 300 &
wait"###,
    );
    let d = deadline_dispatcher(&s, &quiet, |h| {
        h.timeout_ms = Some(60_000);
        h.idle_timeout_ms = Some(1500);
        h.term_grace_ms = Some(10_000);
    });
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let st = running_state_where(&s, &job.id, |st| st.deadline_ms.is_some()).await;
    let (deadline, last) = (st.deadline_ms.unwrap(), st.last_progress_ms.unwrap());
    assert!(
        (deadline - last).abs_diff(1500) <= 2,
        "deadline_ms {deadline}, last_progress_ms {last}"
    );
    assert!(st.max_deadline_ms.unwrap() > deadline + 50_000, "{st:?}");
    let layout = autobahn_client::jobfiles::Layout::new(&s.tmp.path().join("state"));
    let grace = autobahn_client::notices::OVERDUE_GRACE.as_millis() as u64;
    let overdue = |now: u64| {
        autobahn_client::notices::take(
            &layout,
            &autobahn_client::notices::Scope::Any(None),
            "lead",
            true,
            now,
        )
        .iter()
        .any(|n| n.job == job.id && n.state == "overdue")
    };
    assert!(!overdue(deadline + grace - 1000));
    assert!(overdue(deadline + grace + 1000));

    let job = d.wait(&job.id, Duration::from_secs(60)).await.unwrap();
    assert_eq!(job.state, JobState::Failed, "{:?}", job.error);
    assert_eq!(job.end.as_deref(), Some("timed_out"));
    let error = job.error.clone().unwrap_or_default();
    assert!(error.contains("no progress"), "{error}");
    assert!(error.contains("exited after SIGTERM"), "{error}");
    let h = job.handoff.as_ref().unwrap();
    assert!(h.body.contains("wrote work.txt"), "{}", h.body);
    let commit = job.code.as_ref().expect("no pushed commit").commit.clone();
    assert_eq!(
        git(&s.remote, &["show", &format!("{commit}:work.txt")]),
        "work"
    );
    let attempts = s.svc.list_attempts(&s.admin, "WEB-1").await.unwrap();
    let ms = attempts[0].duration_ms.unwrap_or(0);
    assert!((1500..10_000).contains(&ms), "duration_ms {ms}");
}

/// A worker that keeps printing is still stopped at its cap, and from the
/// moment the idle deadline would pass the cap, `deadline_ms` is the cap.
/// A worker that ignores SIGTERM gets SIGKILL after the grace period.
#[tokio::test]
async fn a_busy_worker_is_stopped_at_its_cap() {
    let s = setup().await;
    let busy = script(
        &s,
        "busy.sh",
        "trap '' TERM\nwhile :; do echo x; sleep 0.1; done",
    );
    let d = deadline_dispatcher(&s, &busy, |h| {
        h.timeout_ms = Some(3000);
        h.idle_timeout_ms = Some(1000);
        h.term_grace_ms = Some(500);
    });
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let st = running_state_where(&s, &job.id, |st| {
        st.last_progress_ms.unwrap_or(0) + 1000 > st.max_deadline_ms.unwrap_or(u64::MAX)
    })
    .await;
    assert_eq!(st.deadline_ms, st.max_deadline_ms, "{st:?}");
    let job = d.wait(&job.id, Duration::from_secs(60)).await.unwrap();
    assert_eq!(job.end.as_deref(), Some("timed_out"));
    let error = job.error.unwrap_or_default();
    assert!(error.contains("cap"), "{error}");
    assert!(error.contains("SIGKILL"), "{error}");
}

/// A `cancel_job` during the grace period after SIGTERM ends the job
/// `canceled` at once instead of after the grace period.
#[tokio::test]
async fn cancel_during_the_sigterm_grace_takes_effect_at_once() {
    let s = setup().await;
    let deaf = script(&s, "deaf.sh", "trap '' TERM\necho started\nsleep 300");
    let d = deadline_dispatcher(&s, &deaf, |h| {
        h.timeout_ms = Some(60_000);
        h.idle_timeout_ms = Some(1000);
        h.term_grace_ms = Some(60_000);
    });
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let st = running_state_where(&s, &job.id, |st| st.deadline_ms.is_some()).await;
    // Past the deadline, inside the grace period.
    let past = st.deadline_ms.unwrap() + 1500;
    let wait = past.saturating_sub(autobahn_client::jobfiles::now_ms());
    tokio::time::sleep(Duration::from_millis(wait)).await;
    // A worker being stopped cannot be extended.
    let e = d.extend(&job.id, 5).await.unwrap_err().to_string();
    assert!(e.contains("past its deadline"), "{e}");
    let started = tokio::time::Instant::now();
    let job = d.cancel(&job.id).await.unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(job.end.as_deref(), Some("canceled"), "{:?}", job.error);
}

/// When the worker command is a wrapper that dies on SIGTERM, the agent it
/// started is still in the group and gets the grace period: here it writes
/// its handoff a second after SIGTERM, and that handoff is recorded.
#[tokio::test]
async fn an_agent_under_a_wrapper_that_dies_on_sigterm_gets_the_grace_period() {
    let s = setup().await;
    let agent = script(
        &s,
        "agent.sh",
        r###"trap 'sleep 1; printf "## Goal\nstopped\n## Done\nagent under a wrapper\n" > "$AUTOBAHN_HANDOFF_PATH"; exit 0' TERM
echo started
while :; do sleep 0.2; done"###,
    );
    let wrapper = script(&s, "wrapper.sh", &format!("sh {} &\nwait", agent.display()));
    let d = deadline_dispatcher(&s, &wrapper, |h| {
        h.timeout_ms = Some(60_000);
        h.idle_timeout_ms = Some(1000);
        h.term_grace_ms = Some(10_000);
    });
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(60)).await.unwrap();
    assert_eq!(job.end.as_deref(), Some("timed_out"), "{:?}", job.error);
    let error = job.error.clone().unwrap_or_default();
    assert!(error.contains("exited after SIGTERM"), "{error}");
    let h = job.handoff.as_ref().unwrap();
    assert!(h.body.contains("agent under a wrapper"), "{}", h.body);
}

/// `extend_job` moves a quiet worker's deadline out, and no further than
/// its cap.
#[tokio::test]
async fn extend_job_moves_the_deadline_up_to_the_cap() {
    let s = setup().await;
    let quiet = script(&s, "quiet.sh", "echo started\nexec sleep 300");
    // A cap well past the extension: the deadline moves to about a minute
    // from now. The idle timeout leaves about 4 s between the extension
    // below and the idle deadline, so a slow machine does not make it a
    // last-second extension.
    let d = deadline_dispatcher(&s, &quiet, |h| {
        h.timeout_ms = Some(600_000);
        h.idle_timeout_ms = Some(5000);
        h.term_grace_ms = Some(1000);
    });
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    running_state_where(&s, &job.id, |st| st.deadline_ms.is_some()).await;
    assert!(d.extend(&job.id, 0).await.is_err());
    assert!(d.extend(&job.id, 1441).await.is_err());
    // Let the worker sit idle for a while, so an extension recorded as
    // progress would move `last_progress_ms` visibly.
    tokio::time::sleep(Duration::from_millis(1000)).await;
    // The worker's one line is `output` progress if it was printed after
    // the baseline check, else the last progress is still the start.
    let st = job_state(&s, &job.id);
    let before = autobahn_client::jobfiles::now_ms();
    let v = d.extend(&job.id, 1).await.unwrap();
    let after = autobahn_client::jobfiles::now_ms();
    let dl = v.deadline_ms.unwrap();
    // An extension is not progress: the last progress is unchanged.
    assert_eq!(v.last_progress, st.last_progress, "{v:?}");
    let (was, now) = (st.last_progress_ms.unwrap(), v.last_progress_ms.unwrap());
    // Rewritten from the timer at each write, so it can round by a ms.
    assert!(was.abs_diff(now) <= 50, "last_progress_ms {was} -> {now}");
    // The supervisor converts between its timer and the wall clock, which
    // can round by a millisecond.
    assert!(
        (before + 59_990..=after + 60_010).contains(&dl),
        "deadline_ms {dl} not a minute after [{before}, {after}]"
    );
    assert!(
        v.warnings.iter().all(|w| !w.contains("cap")),
        "{:?}",
        v.warnings
    );
    // Past the idle timeout the worker is still running.
    tokio::time::sleep(Duration::from_millis(6000)).await;
    assert_eq!(job_state(&s, &job.id).phase.as_str(), "running");
    d.cancel(&job.id).await.unwrap();
    assert!(d.extend(&job.id, 1).await.is_err());

    // A cap closer than the extension: the deadline is the cap, and the
    // worker is stopped there, not at its idle timeout.
    let d = deadline_dispatcher(&s, &quiet, |h| {
        h.timeout_ms = Some(7000);
        h.idle_timeout_ms = Some(3000);
        h.term_grace_ms = Some(1000);
    });
    let job = d.dispatch("WEB-2", "pi-local", &s.repo).await.unwrap();
    running_state_where(&s, &job.id, |st| st.deadline_ms.is_some()).await;
    let v = d.extend(&job.id, 1).await.unwrap();
    assert_eq!(v.deadline_ms, v.max_deadline_ms, "{v:?}");
    assert!(
        v.warnings.iter().any(|w| w.contains("cap")),
        "{:?}",
        v.warnings
    );
    let job = d.wait(&job.id, Duration::from_secs(60)).await.unwrap();
    assert_eq!(job.end.as_deref(), Some("timed_out"));
    assert!(job.error.unwrap_or_default().contains("cap"));
    let attempts = s.svc.list_attempts(&s.admin, "WEB-2").await.unwrap();
    let ms = attempts[0].duration_ms.unwrap_or(0);
    assert!(ms >= 7000, "duration_ms {ms}");
}

/// An `extend_job` that only the deadline branch can apply keeps the worker
/// (AB-107). The supervisor reads requests at a poll tick once a second and
/// at the deadline. The `poll_ignores_extends` hook makes the poll tick skip
/// requests, so a request sent before the deadline is applied by the
/// deadline branch whatever the poll's phase. The supervisor log must say the request was applied at the deadline. The supervisor logs at info
/// unless RUST_LOG says otherwise; a RUST_LOG that hides it fails this test.
#[tokio::test]
async fn extend_job_just_before_the_idle_deadline_keeps_the_worker() {
    let s = setup().await;
    // No output: the only progress is the start, so the recorded deadline
    // stays where it was first written.
    let quiet = script(&s, "silent.sh", "exec sleep 300");
    let d = deadline_dispatcher(&s, &quiet, |h| {
        h.timeout_ms = Some(600_000);
        h.idle_timeout_ms = Some(4000);
        h.term_grace_ms = Some(1000);
        h.poll_ignores_extends = true;
    });
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let st = running_state_where(&s, &job.id, |st| st.deadline_ms.is_some()).await;
    let deadline = st.deadline_ms.unwrap();
    // `extend` waits up to 5 s for the supervisor to remove the request,
    // which it does after the deadline branch's write. The deadline is at
    // most `idle_timeout_ms` (4 s) away, inside that 5 s.
    let v = d.extend(&job.id, 1).await.unwrap();
    assert!(but_argv(&v.warnings).is_empty(), "{:?}", v.warnings);
    assert!(
        v.deadline_ms.unwrap() > deadline + 50_000,
        "deadline_ms {:?}, was {deadline}",
        v.deadline_ms
    );
    // Written before the request file is removed, which `extend` waits for.
    let ctl = autobahn_client::jobfiles::Layout::new(&s.tmp.path().join("state")).ctl(&job.id);
    let log = std::fs::read_to_string(ctl.join("supervisor.log")).unwrap_or_default();
    assert!(
        log.contains("extend_job applied at the deadline"),
        "the deadline branch did not apply the request. supervisor.log:\n{log}"
    );
    // Past the old deadline and the grace period after it.
    let past = (deadline + 2500).saturating_sub(autobahn_client::jobfiles::now_ms());
    tokio::time::sleep(Duration::from_millis(past)).await;
    assert_eq!(job_state(&s, &job.id).phase.as_str(), "running");
    d.cancel(&job.id).await.unwrap();
}

/// At the idle deadline the supervisor writes `deadline_ms` as of now
/// before it sends SIGTERM. A machine suspended with less than a poll tick
/// left wakes with the deadline firing before a poll tick has moved
/// `deadline_ms` later by the time asleep; without this write, `notices`
/// reports the job as overdue for the grace period (AB-143). The
/// `stale_deadline_ms` hook moves `deadline_ms` two minutes earlier at the
/// deadline, as such a suspend leaves it.
#[tokio::test]
async fn the_deadline_is_written_before_the_grace_period() {
    let s = setup().await;
    // Records SIGTERM and keeps running until SIGKILL at the end of the
    // grace.
    let termed = s.tmp.path().join("termed");
    let stubborn = script(
        &s,
        "stubborn.sh",
        &format!(
            "trap 'touch {}' TERM\nwhile :; do sleep 1; done",
            termed.display()
        ),
    );
    let d = deadline_dispatcher(&s, &stubborn, |h| {
        h.timeout_ms = Some(600_000);
        h.idle_timeout_ms = Some(2000);
        h.term_grace_ms = Some(4000);
        h.stale_deadline_ms = Some(120_000);
    });
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let st = running_state_where(&s, &job.id, |st| st.deadline_ms.is_some()).await;
    let deadline = st.deadline_ms.unwrap();
    // Into the grace period: the stop path has run once the worker has its
    // SIGTERM, however late the supervisor got there.
    let started = tokio::time::Instant::now();
    while !termed.exists() {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "the worker got no SIGTERM"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let st = job_state(&s, &job.id);
    assert_eq!(st.phase.as_str(), "running", "{st:?}");
    let now = autobahn_client::jobfiles::now_ms();
    let written = st.deadline_ms.unwrap();
    assert!(
        written + 1000 >= deadline && written <= now,
        "deadline_ms {written}: first written {deadline}, now {now}"
    );
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.end.as_deref(), Some("timed_out"), "{:?}", job.error);
}

/// A child of the worker in a process group of its own, as Claude Code
/// runs a Bash tool call, counts as progress: a worker that waits silently
/// on one for three times its idle timeout is not stopped.
///
/// The idle clock starts when the worker is spawned, so the idle timeout
/// must cover the supervisor's start-up writes, the shell and perl
/// starting, and one 200 ms check before the tool call is first seen.
/// That took up to 2.0 s on a loaded machine, where a 1 s idle timeout
/// failed 7 runs in 25 (AB-111, docs/journal/2026-12-03-flaky-client-tests.md).
#[tokio::test]
async fn a_running_tool_call_keeps_a_quiet_worker_alive() {
    let s = setup().await;
    // dash, /bin/sh on Debian, turns `set -m` off without a terminal, so
    // perl moves the child to a group of its own.
    let waiting = script(
        &s,
        "waiting.sh",
        "perl -e 'setpgrp(0, 0); exec @ARGV' sleep 9 &\nwait $!",
    );
    let d = deadline_dispatcher(&s, &waiting, |h| {
        h.timeout_ms = Some(60_000);
        h.idle_timeout_ms = Some(3000);
        h.term_grace_ms = Some(1000);
    });
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(60)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
}

/// Wait up to 10 s for `path` to exist, and return its trimmed contents.
async fn read_when_written(path: &Path) -> String {
    for _ in 0..200 {
        if let Ok(s) = std::fs::read_to_string(path)
            && !s.trim().is_empty()
        {
            return s.trim().to_string();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{} was not written", path.display());
}

/// Wait up to 10 s for process `pid` to be gone (or a zombie).
async fn gone(pid: &str) -> bool {
    for _ in 0..200 {
        if !alive(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

/// A worker running a tool call in a process group of its own, as Claude
/// Code and pi run their bash tools: perl moves the child to its own group
/// (dash turns `set -m` off without a terminal). The child writes its pid
/// to `trajectory/tool.pid`, and on SIGTERM writes `trajectory/tool.term`
/// and exits; the worker waits for it.
fn worker_with_a_tool_call(s: &Setup) -> PathBuf {
    script(
        s,
        "tool.sh",
        r#"perl -e 'setpgrp(0, 0); my $d = shift; $SIG{TERM} = sub { open(my $f, ">", "$d/tool.term"); print $f "term\n"; close $f; exit 0 }; open(my $f, ">", "$d/tool.pid.tmp"); print $f "$$\n"; close $f; rename("$d/tool.pid.tmp", "$d/tool.pid"); sleep 300' "$AUTOBAHN_JOB_DIR/trajectory" &
wait $!"#,
    )
}

/// A tool call running in a group of its own when the worker reaches its
/// cap gets SIGTERM with the worker, and is gone after the job ends
/// (AB-104). Before AB-104 only the worker's group was signalled and the
/// tool call kept running.
#[tokio::test]
async fn a_tool_call_in_its_own_group_is_stopped_at_the_deadline() {
    let s = setup().await;
    let w = worker_with_a_tool_call(&s);
    let d = deadline_dispatcher(&s, &w, |h| {
        h.timeout_ms = Some(3000);
        h.term_grace_ms = Some(5000);
    });
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let traj = job.log.parent().unwrap().join("trajectory");
    let pid = read_when_written(&traj.join("tool.pid")).await;
    assert!(alive(&pid));
    let job = d.wait(&job.id, Duration::from_secs(60)).await.unwrap();
    assert_eq!(job.end.as_deref(), Some("timed_out"), "{:?}", job.error);
    assert!(gone(&pid).await, "tool call {pid} survived the deadline");
    assert!(
        traj.join("tool.term").exists(),
        "the tool call did not get SIGTERM"
    );
}

/// A tool call in a group of its own that ignores SIGTERM is killed by
/// `cancel_job` (AB-104).
#[tokio::test]
async fn a_tool_call_in_its_own_group_is_killed_by_cancel() {
    let s = setup().await;
    let w = script(
        &s,
        "deaf-tool.sh",
        r#"perl -e 'setpgrp(0, 0); $SIG{TERM} = "IGNORE"; my $d = shift; open(my $f, ">", "$d/tool.pid.tmp"); print $f "$$\n"; close $f; rename("$d/tool.pid.tmp", "$d/tool.pid"); sleep 300' "$AUTOBAHN_JOB_DIR/trajectory" &
wait $!"#,
    );
    let d = deadline_dispatcher(&s, &w, |h| {
        h.timeout_ms = Some(60_000);
    });
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let traj = job.log.parent().unwrap().join("trajectory");
    let pid = read_when_written(&traj.join("tool.pid")).await;
    assert!(alive(&pid));
    let job = d.cancel(&job.id).await.unwrap();
    assert_eq!(job.end.as_deref(), Some("canceled"), "{:?}", job.error);
    assert!(gone(&pid).await, "tool call {pid} survived cancel_job");
}

/// A tool call in a group of its own that ignores SIGTERM is killed with
/// the worker's group at the end of the grace period (AB-104).
#[tokio::test]
async fn a_tool_call_that_ignores_sigterm_is_killed_after_the_grace() {
    let s = setup().await;
    let w = script(
        &s,
        "deaf-tool.sh",
        r#"perl -e 'setpgrp(0, 0); $SIG{TERM} = "IGNORE"; my $d = shift; open(my $f, ">", "$d/tool.pid.tmp"); print $f "$$\n"; close $f; rename("$d/tool.pid.tmp", "$d/tool.pid"); sleep 300' "$AUTOBAHN_JOB_DIR/trajectory" &
wait $!"#,
    );
    let d = deadline_dispatcher(&s, &w, |h| {
        h.timeout_ms = Some(3000);
        h.term_grace_ms = Some(1000);
    });
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let traj = job.log.parent().unwrap().join("trajectory");
    let pid = read_when_written(&traj.join("tool.pid")).await;
    let job = d.wait(&job.id, Duration::from_secs(60)).await.unwrap();
    assert_eq!(job.end.as_deref(), Some("timed_out"), "{:?}", job.error);
    assert!(gone(&pid).await, "tool call {pid} survived the deadline");
}

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;

#[path = "../../../test-support/write_exe.rs"]
mod write_exe;

/// A dispatcher whose worker "claude" runs `script` as a
/// `claude-stream-json` worker with `trajectory_stdout`, checked every
/// 200 ms.
fn stream_dispatcher(
    s: &Setup,
    script: &Path,
    hooks: impl FnOnce(&mut autobahn_client::supervisor::Hooks),
) -> Arc<Dispatcher> {
    let mut w = worker(script);
    w.agent = "claude-code".into();
    w.trajectory_format = Some("claude-stream-json".into());
    w.trajectory_stdout = true;
    let mut cfg = Config::default();
    cfg.workers.insert("claude".into(), w);
    let mut env: Vec<(String, String)> = std::env::vars().collect();
    env.push(("WORKER_TOKEN".into(), s.token.clone()));
    let mut o = opts(None);
    o.hooks.progress_every_ms = Some(200);
    hooks(&mut o.hooks);
    Dispatcher::with_options(
        cfg,
        s.base.clone(),
        s.tmp.path().join("state"),
        env,
        Some("box".into()),
        o,
    )
}

/// A worker that writes its work and handoff, prints a Claude Code result
/// event `result`, then stays alive, as `claude -p` does with a scheduled
/// wakeup pending (AB-110).
fn finished_but_alive(s: &Setup, result: &str) -> PathBuf {
    script(
        s,
        "alive.sh",
        &format!(
            r###"echo work > work.txt
printf '## Goal\nfinish\n## Done\nwrote work.txt\n' > "$AUTOBAHN_HANDOFF_PATH"
printf '{{"type":"assistant"}}\n'
printf '%s\n' '{result}'
sleep 300"###
        ),
    )
}

/// A claude-stream-json worker that prints its final result and does not
/// exit is stopped after `result_grace_seconds`, and the job succeeds on
/// the result event with its commit pushed, instead of running to its cap.
#[tokio::test]
async fn a_claude_worker_alive_after_its_result_is_stopped_and_succeeds() {
    let s = setup().await;
    let w = finished_but_alive(
        &s,
        r#"{"type":"result","subtype":"success","is_error":false,"result":"done"}"#,
    );
    let d = stream_dispatcher(&s, &w, |h| {
        h.timeout_ms = Some(30_000);
        h.result_grace_ms = Some(1000);
        h.term_grace_ms = Some(10_000);
    });
    let job = d.dispatch("WEB-1", "claude", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(60)).await.unwrap();
    assert_eq!(
        job.state,
        JobState::Succeeded,
        "{:?} {:?}",
        job.end,
        job.error
    );
    assert_eq!(job.end.as_deref(), Some("succeeded"));
    assert!(job.stopped_after_result, "{job:?}");
    assert!(
        job.warnings
            .iter()
            .any(|w| w.contains("stopped after its result") && w.contains("exited after SIGTERM")),
        "{:?}",
        job.warnings
    );
    assert!(
        job.handoff
            .as_ref()
            .unwrap()
            .body
            .contains("wrote work.txt")
    );
    // The handoff recorded on the server says the worker was stopped, ahead
    // of the worker's own handoff.
    let hs = s.svc.list_handoffs(&s.admin, "WEB-1", 1).await.unwrap();
    let recorded = format!("{hs:?}");
    let note = recorded
        .find("**Stopped after its final result:** the worker had not exited ")
        .expect(&recorded);
    assert!(
        recorded[note..].contains(
            "s after its last result event (result_grace_seconds) and was stopped; check the \
             handoff for work it meant to resume (a wakeup or cron job)."
        ),
        "{recorded}"
    );
    assert!(
        note < recorded.find("wrote work.txt").unwrap(),
        "{recorded}"
    );
    let commit = job.code.as_ref().expect("no pushed commit").commit.clone();
    assert_eq!(
        git(&s.remote, &["show", &format!("{commit}:work.txt")]),
        "work"
    );
    // The grace period of 1 s, plus a check interval and the time to start.
    let attempts = s.svc.list_attempts(&s.admin, "WEB-1").await.unwrap();
    let ms = attempts[0].duration_ms.unwrap_or(0);
    assert!((1000..5000).contains(&ms), "duration_ms {ms}");
}

/// A result event with `is_error: true` ends the job `failed` with the
/// event's subtype in the error, though the stopped process's exit status
/// says nothing about it.
#[tokio::test]
async fn a_result_event_with_is_error_ends_the_job_failed() {
    let s = setup().await;
    let w = finished_but_alive(
        &s,
        r#"{"type":"result","subtype":"error_during_execution","is_error":true}"#,
    );
    let d = stream_dispatcher(&s, &w, |h| {
        h.timeout_ms = Some(30_000);
        h.result_grace_ms = Some(500);
        h.term_grace_ms = Some(10_000);
    });
    let job = d.dispatch("WEB-1", "claude", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(60)).await.unwrap();
    assert_eq!(job.state, JobState::Failed);
    assert_eq!(job.end.as_deref(), Some("failed"), "{:?}", job.error);
    let error = job.error.clone().unwrap_or_default();
    assert!(
        error.contains("result event reported an error (error_during_execution"),
        "{error}"
    );
    assert!(job.stopped_after_result);
    // What it left is still pushed.
    assert!(job.code.is_some(), "{job:?}");
}

/// AB-4295: a worker that prints a failing result with an error text, such
/// as a reached model limit, and then lingers is stopped after its result,
/// and its job error has that text after the event's subtype.
#[tokio::test]
async fn a_worker_stopped_after_its_error_result_has_its_text() {
    let s = setup().await;
    let w = finished_but_alive(
        &s,
        r#"{"type":"result","subtype":"success","is_error":true,"result":"You hit your limit · resets 3pm"}"#,
    );
    let d = stream_dispatcher(&s, &w, |h| {
        h.timeout_ms = Some(30_000);
        h.result_grace_ms = Some(500);
        h.term_grace_ms = Some(10_000);
    });
    let job = d.dispatch("WEB-1", "claude", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(60)).await.unwrap();
    assert_eq!(job.end.as_deref(), Some("failed"), "{:?}", job.error);
    assert!(job.stopped_after_result);
    assert_eq!(
        job.error.as_deref(),
        Some(
            "the worker's result event reported an error (success, is_error true): \
             You hit your limit · resets 3pm"
        )
    );
}

/// AB-4295: a worker canceled after it printed an error result did not end
/// on its own, so its error stays "canceled".
#[tokio::test]
async fn a_worker_canceled_after_its_error_result_keeps_its_error() {
    let s = setup().await;
    let w = finished_but_alive(
        &s,
        r#"{"type":"result","subtype":"success","is_error":true,"result":"You hit your limit"}"#,
    );
    let d = stream_dispatcher(&s, &w, |h| {
        h.timeout_ms = Some(30_000);
        h.result_grace_ms = Some(20_000);
        h.term_grace_ms = Some(10_000);
    });
    let job = d.dispatch("WEB-1", "claude", &s.repo).await.unwrap();
    let stdout = autobahn_client::jobfiles::Layout::new(&s.tmp.path().join("state"))
        .job_dir(&job.id)
        .join("trajectory/stdout.jsonl");
    let t0 = std::time::Instant::now();
    while !std::fs::read_to_string(&stdout)
        .unwrap_or_default()
        .contains("You hit your limit")
    {
        assert!(t0.elapsed() < Duration::from_secs(20), "no result line");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let job = d.cancel(&job.id).await.unwrap();
    assert_eq!(job.error.as_deref(), Some("canceled"));
}

/// A worker past its result whose idle deadline comes first is stopped
/// after its result, not idle-stopped: the job succeeds and is not
/// `timed_out`.
#[tokio::test]
async fn a_worker_past_its_result_is_not_idle_stopped() {
    let s = setup().await;
    let w = finished_but_alive(
        &s,
        r#"{"type":"result","subtype":"success","is_error":false}"#,
    );
    let d = stream_dispatcher(&s, &w, |h| {
        h.timeout_ms = Some(30_000);
        h.idle_timeout_ms = Some(1000);
        h.result_grace_ms = Some(20_000);
        h.term_grace_ms = Some(10_000);
    });
    let job = d.dispatch("WEB-1", "claude", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(60)).await.unwrap();
    assert_eq!(job.end.as_deref(), Some("succeeded"), "{:?}", job.error);
    assert!(job.stopped_after_result, "{job:?}");
    // The warning and the handoff name the idle deadline as the trigger.
    assert!(
        job.warnings
            .iter()
            .any(|w| w.contains("stopped after its result")
                && w.contains("s later at its idle deadline;")
                && !w.contains("result_grace_seconds")),
        "{:?}",
        job.warnings
    );
    let hs = s.svc.list_handoffs(&s.admin, "WEB-1", 1).await.unwrap();
    let recorded = format!("{hs:?}");
    assert!(
        recorded.contains("s after its last result event (at its idle deadline) and was stopped"),
        "{recorded}"
    );
}

/// A worker past its result whose cap comes first is stopped after its
/// result, and the warning and the handoff name the cap as the trigger.
#[tokio::test]
async fn a_worker_past_its_result_at_its_cap_names_the_cap() {
    let s = setup().await;
    let w = finished_but_alive(
        &s,
        r#"{"type":"result","subtype":"success","is_error":false}"#,
    );
    let d = stream_dispatcher(&s, &w, |h| {
        h.timeout_ms = Some(1500);
        h.result_grace_ms = Some(20_000);
        h.term_grace_ms = Some(10_000);
    });
    let job = d.dispatch("WEB-1", "claude", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(60)).await.unwrap();
    assert_eq!(job.end.as_deref(), Some("succeeded"), "{:?}", job.error);
    assert!(job.stopped_after_result, "{job:?}");
    assert!(
        job.warnings
            .iter()
            .any(|w| w.contains("stopped after its result")
                && w.contains("s later at its cap;")
                && !w.contains("result_grace_seconds")),
        "{:?}",
        job.warnings
    );
    let hs = s.svc.list_handoffs(&s.admin, "WEB-1", 1).await.unwrap();
    let recorded = format!("{hs:?}");
    assert!(
        recorded.contains("s after its last result event (at its cap) and was stopped"),
        "{recorded}"
    );
}

/// When the push of a worker stopped after its result is refused, the
/// fallback handoff still starts its worker part with the stop note.
#[tokio::test]
async fn a_refused_push_keeps_the_stop_note_in_the_handoff() {
    let s = setup().await;
    let hook = s.remote.join("hooks/pre-receive");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    write_exe::write_exe(&hook, "#!/bin/sh\necho refused-by-remote >&2\nexit 1\n");
    let w = finished_but_alive(
        &s,
        r#"{"type":"result","subtype":"success","is_error":false}"#,
    );
    let d = stream_dispatcher(&s, &w, |h| {
        h.timeout_ms = Some(30_000);
        h.result_grace_ms = Some(1000);
        h.term_grace_ms = Some(10_000);
    });
    let job = d.dispatch("WEB-1", "claude", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(60)).await.unwrap();
    assert_eq!(job.state, JobState::Failed, "{:?}", job.error);
    assert!(job.stopped_after_result, "{job:?}");
    let hs = s.svc.list_handoffs(&s.admin, "WEB-1", 1).await.unwrap();
    let recorded = format!("{hs:?}");
    assert!(recorded.contains("could not be pushed"), "{recorded}");
    let note = recorded
        .find("**Stopped after its final result:** the worker had not exited ")
        .expect(&recorded);
    assert!(
        note < recorded.find("wrote work.txt").unwrap(),
        "{recorded}"
    );
}

/// A result followed by a new turn (a scheduled wakeup firing, which
/// writes a `command_lifecycle` line with `"state": "started"`) is not
/// final: the worker is left to run and exit on its own.
#[tokio::test]
async fn a_new_turn_after_a_result_keeps_the_worker_running() {
    let s = setup().await;
    let w = script(
        &s,
        "turns.sh",
        r###"printf '{"type":"result","subtype":"success","is_error":false}\n'
sleep 0.5
printf '{"type":"command_lifecycle","state":"started","wakeup_source":"loop_wakeup"}\n'
sleep 2.5
echo work > work.txt
printf '## Done\nwrote work.txt\n' > "$AUTOBAHN_HANDOFF_PATH"
printf '{"type":"result","subtype":"success","is_error":false}\n'"###,
    );
    let d = stream_dispatcher(&s, &w, |h| {
        h.timeout_ms = Some(30_000);
        h.result_grace_ms = Some(1500);
        h.term_grace_ms = Some(10_000);
    });
    let job = d.dispatch("WEB-1", "claude", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(60)).await.unwrap();
    assert_eq!(job.end.as_deref(), Some("succeeded"), "{:?}", job.error);
    assert!(!job.stopped_after_result, "{:?}", job.warnings);
    assert_eq!(job.exit_code, Some(0));
    let commit = job.code.as_ref().expect("no pushed commit").commit.clone();
    assert_eq!(
        git(&s.remote, &["show", &format!("{commit}:work.txt")]),
        "work"
    );
}

/// A result written while a background task runs is not final, as in a
/// captured `claude -p` run that started a background Bash command and
/// ended its turn (tests/fixtures/claude-p-background-bash.jsonl): the
/// worker is left alone past the grace period, and the task's end starts
/// a new turn that does the work and exits.
#[tokio::test]
async fn a_worker_with_a_running_background_task_is_not_stopped_at_its_result() {
    let s = setup().await;
    let w = script(
        &s,
        "background.sh",
        r###"printf '{"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"b1","task_type":"local_bash"}]}\n'
printf '{"type":"system","subtype":"task_started","task_id":"b1","task_type":"local_bash","is_backgrounded":true}\n'
printf '{"type":"result","subtype":"success","is_error":false}\n'
sleep 4
printf '{"type":"system","subtype":"task_notification","task_id":"b1","status":"completed"}\n'
printf '{"type":"system","subtype":"background_tasks_changed","tasks":[]}\n'
echo work > work.txt
printf '## Done\nwrote work.txt\n' > "$AUTOBAHN_HANDOFF_PATH"
printf '{"type":"result","subtype":"success","is_error":false}\n'"###,
    );
    let d = stream_dispatcher(&s, &w, |h| {
        h.timeout_ms = Some(30_000);
        h.result_grace_ms = Some(1000);
        h.term_grace_ms = Some(10_000);
    });
    let job = d.dispatch("WEB-1", "claude", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(60)).await.unwrap();
    assert_eq!(job.end.as_deref(), Some("succeeded"), "{:?}", job.error);
    assert!(!job.stopped_after_result, "{:?}", job.warnings);
    assert_eq!(job.exit_code, Some(0));
    let commit = job.code.as_ref().expect("no pushed commit").commit.clone();
    assert_eq!(
        git(&s.remote, &["show", &format!("{commit}:work.txt")]),
        "work"
    );
}

/// A client.toml with one worker, `pi-local`, on `model`.
fn config_file(script: &Path, model: &str) -> String {
    config_file_with(script, model, None, None)
}

/// As `config_file`, with a `server` and a `dispatch_policy`.
fn config_file_with(
    script: &Path,
    model: &str,
    server: Option<&str>,
    policy: Option<&str>,
) -> String {
    let mut w = worker(script);
    w.model = Some(model.into());
    let mut cfg = Config {
        server: server.map(String::from),
        dispatch_policy: policy.map(String::from),
        ..Default::default()
    };
    cfg.workers.insert("pi-local".into(), w);
    toml::to_string(&cfg).unwrap()
}

fn dispatcher_on_file(s: &Setup, path: &Path) -> Arc<Dispatcher> {
    let mut env: Vec<(String, String)> = std::env::vars().collect();
    env.push(("WORKER_TOKEN".into(), s.token.clone()));
    let mut o = opts(None);
    o.config_path = Some(path.to_path_buf());
    Dispatcher::with_options(
        Config::load(path).unwrap(),
        s.base.clone(),
        s.tmp.path().join("state"),
        env,
        Some("box".into()),
        o,
    )
}

/// `dispatch` and `list_workers` use the client.toml as it is now. An edit
/// that parses is not a warning: nothing in the instructions is stale.
#[tokio::test]
async fn dispatch_uses_the_current_client_toml() {
    let s = setup().await;
    let good = script(&s, "good.sh", GOOD);
    let path = s.tmp.path().join("client.toml");
    std::fs::write(&path, config_file(&good, "model-a")).unwrap();
    let d = dispatcher_on_file(&s, &path);

    // Unchanged file: no warning.
    let wl = d.current_workers();
    let (info, warnings) = (wl.items, wl.warnings);
    assert_eq!(info[0].model.as_deref(), Some("model-a"));
    assert!(warnings.is_empty(), "{warnings:?}");

    std::fs::write(&path, config_file(&good, "model-b")).unwrap();
    let wl = d.current_workers();
    let (info, warnings) = (wl.items, wl.warnings);
    assert_eq!(info[0].model.as_deref(), Some("model-b"));
    assert!(warnings.is_empty(), "{warnings:?}");

    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    assert_eq!(job.model.as_deref(), Some("model-b"));
    assert!(but_argv(&job.warnings).is_empty(), "{:?}", job.warnings);
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let t = s.svc.get_task(&s.admin, "WEB-1").await.unwrap();
    let claim = t.history.iter().find(|e| e.kind == "task_claimed").unwrap();
    assert_eq!(claim.data["agent"]["model"], "model-b");
}

/// A rewrite that does not parse keeps the last good config and warns.
#[tokio::test]
async fn unparsable_client_toml_keeps_the_last_good_config() {
    let s = setup().await;
    let good = script(&s, "good.sh", GOOD);
    let path = s.tmp.path().join("client.toml");
    std::fs::write(&path, config_file(&good, "model-a")).unwrap();
    let d = dispatcher_on_file(&s, &path);

    std::fs::write(&path, "[workers.pi-local\nmodel = ").unwrap();
    let wl = d.current_workers();
    let (info, warnings) = (wl.items, wl.warnings);
    assert_eq!(info[0].model.as_deref(), Some("model-a"));
    assert!(
        warnings.iter().any(|w| w.contains("last good config")),
        "{warnings:?}"
    );
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    assert_eq!(job.model.as_deref(), Some("model-a"));
    assert!(
        job.warnings.iter().any(|w| w.contains("last good config")),
        "{:?}",
        job.warnings
    );
    d.wait(&job.id, Duration::from_secs(30)).await.unwrap();

    // A later good rewrite is picked up again.
    std::fs::write(&path, config_file(&good, "model-c")).unwrap();
    assert_eq!(
        d.current_workers().items[0].model.as_deref(),
        Some("model-c")
    );
}

/// A failed `dispatch` still carries the warnings `refresh` returned.
#[tokio::test]
async fn a_failed_dispatch_carries_the_refresh_warnings() {
    let s = setup().await;
    let good = script(&s, "good.sh", GOOD);
    let path = s.tmp.path().join("client.toml");
    std::fs::write(&path, config_file(&good, "model-a")).unwrap();
    let d = dispatcher_on_file(&s, &path);

    // A rewrite that does not parse adds a warning, and the removed
    // worker's absence is not what the warning is about.
    std::fs::write(&path, "[workers.other\nmodel = ").unwrap();
    let err = d.dispatch("WEB-1", "no-such", &s.repo).await.unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("no-such"), "{msg}");
    assert!(msg.contains("last good config"), "{msg}");
    // The cause comes first, then the warnings.
    assert!(
        msg.find("no-such").unwrap() < msg.find("warnings:").unwrap(),
        "{msg}"
    );
}

/// A client.toml emptied after a non-empty start is a failure, not an empty
/// config: the last good config stays in use.
#[tokio::test]
async fn an_emptied_client_toml_keeps_the_last_good_config() {
    let s = setup().await;
    let good = script(&s, "good.sh", GOOD);
    let path = s.tmp.path().join("client.toml");
    std::fs::write(&path, config_file(&good, "model-a")).unwrap();
    let d = dispatcher_on_file(&s, &path);

    for empty in ["", "  \n\n"] {
        std::fs::write(&path, empty).unwrap();
        let wl = d.current_workers();
        let (info, warnings) = (wl.items, wl.warnings);
        assert_eq!(info.len(), 1, "{info:?}");
        assert!(
            warnings.iter().any(|w| w.contains("is empty")),
            "{warnings:?}"
        );
    }
}

/// A deleted client.toml keeps the last good config and warns.
#[tokio::test]
async fn a_deleted_client_toml_keeps_the_last_good_config() {
    let s = setup().await;
    let good = script(&s, "good.sh", GOOD);
    let path = s.tmp.path().join("client.toml");
    std::fs::write(&path, config_file(&good, "model-a")).unwrap();
    let d = dispatcher_on_file(&s, &path);

    std::fs::remove_file(&path).unwrap();
    let wl = d.current_workers();
    let (info, warnings) = (wl.items, wl.warnings);
    assert_eq!(info.len(), 1, "{info:?}");
    assert_eq!(info[0].model.as_deref(), Some("model-a"));
    assert!(
        warnings.iter().any(|w| w.contains("could not be loaded")),
        "{warnings:?}"
    );
}

/// A file that becomes unreadable after a start without it warns and keeps
/// the last good config.
#[cfg(unix)]
#[tokio::test]
async fn an_unreadable_client_toml_keeps_the_last_good_config() {
    use std::os::unix::fs::PermissionsExt;
    let s = setup().await;
    let good = script(&s, "good.sh", GOOD);
    let path = s.tmp.path().join("client.toml");
    // The client started before the file existed: no workers, and an empty
    // config.
    let d = dispatcher_on_file(&s, &path);

    // A readable file is picked up.
    std::fs::write(&path, config_file(&good, "model-a")).unwrap();
    assert_eq!(
        d.current_workers().items[0].model.as_deref(),
        Some("model-a")
    );

    // Then it becomes unreadable: the warning names the error and the last
    // good config stays in use.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(&path).is_ok() {
        eprintln!("skipped: mode 0o000 does not stop this user reading the file");
        return;
    }
    let wl = d.current_workers();
    let (info, warnings) = (wl.items, wl.warnings);
    assert_eq!(info.len(), 1, "{info:?}");
    assert_eq!(info[0].model.as_deref(), Some("model-a"));
    let reading = format!("reading {}", path.display());
    assert!(
        warnings.iter().any(|w| w.contains(&reading)),
        "{warnings:?}"
    );
}

/// Pending-upload resumption finds a worker added to client.toml after the
/// client started, and so its token.
#[tokio::test]
async fn resumption_uses_a_worker_added_after_start() {
    let mut s = setup().await;
    let _front = with_front(&mut s, Fault::Refuse, usize::MAX).await;
    let d = fast_dispatcher(&s, 0);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    settled(&d, &s, &job.id).await;
    assert_eq!(pending_files(&s).len(), 1);
    let file = pending_files(&s).pop().unwrap();
    let healthy = with_front(&mut s, Fault::None, 0).await;
    let mut a: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    a["server"] = s.base.clone().into();
    std::fs::write(&file, serde_json::to_vec(&a).unwrap()).unwrap();

    // The restarted client began with no workers.
    let path = s.tmp.path().join("client.toml");
    std::fs::write(&path, toml::to_string(&Config::default()).unwrap()).unwrap();
    let restarted = dispatcher_on_file(&s, &path);
    let good = script(&s, "good.sh", GOOD);
    std::fs::write(&path, config_file(&good, "model-a")).unwrap();

    assert_eq!(restarted.resume_pending_attempts().await.len(), 1);
    assert!(pending_files(&s).is_empty());
    assert!(healthy.posts.load(std::sync::atomic::Ordering::SeqCst) > 0);
}

/// A changed `server` in client.toml is used by the next call, with no
/// restart; the job already started keeps the URL it started with.
#[tokio::test]
async fn a_changed_server_is_used_by_the_next_dispatch() {
    let s = setup().await;
    let good = script(&s, "good.sh", GOOD);
    let path = s.tmp.path().join("client.toml");
    std::fs::write(&path, config_file_with(&good, "m", Some(&s.base), None)).unwrap();
    let d = dispatcher_on_file(&s, &path);
    assert_eq!(d.server(), s.base);

    // A stub that answers every request 404, which is not retried: a call
    // that uses it fails at once and names it.
    let stub = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead = format!("http://{}", stub.local_addr().unwrap());
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        loop {
            let Ok((mut c, _)) = stub.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = c.read(&mut buf).await;
                let _ = c
                    .write_all(
                        b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                    )
                    .await;
            });
        }
    });
    std::fs::write(&path, config_file_with(&good, "m", Some(&dead), None)).unwrap();
    assert_eq!(d.server(), dead);
    let err = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap_err();
    assert!(format!("{err:#}").contains(&dead), "{err:#}");

    // Back to the live server: the same dispatcher dispatches.
    std::fs::write(&path, config_file_with(&good, "m", Some(&s.base), None)).unwrap();
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    // The job's spec carries the URL it started with.
    let layout = autobahn_client::jobfiles::Layout::new(&s.tmp.path().join("state"));
    let spec = autobahn_client::jobfiles::read_spec(&layout.ctl(&job.id)).unwrap();
    assert_eq!(spec.server, s.base);
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
}

/// `--server` and AUTOBAHN_URL win over the file, as at start.
#[tokio::test]
async fn a_pinned_server_ignores_client_toml() {
    let s = setup().await;
    let good = script(&s, "good.sh", GOOD);
    let path = s.tmp.path().join("client.toml");
    std::fs::write(&path, config_file(&good, "m")).unwrap();
    let mut o = opts(None);
    o.config_path = Some(path.clone());
    o.server_pinned = true;
    let d = Dispatcher::with_options(
        Config::load(&path).unwrap(),
        s.base.clone(),
        s.tmp.path().join("state"),
        vec![],
        None,
        o,
    );
    std::fs::write(
        &path,
        config_file_with(&good, "m", Some("http://127.0.0.1:9"), None),
    )
    .unwrap();
    assert_eq!(d.server(), s.base);
}

/// `list_workers` returns the dispatch policy as the file reads now.
#[tokio::test]
async fn list_workers_returns_the_current_dispatch_policy() {
    let s = setup().await;
    let good = script(&s, "good.sh", GOOD);
    let path = s.tmp.path().join("client.toml");
    std::fs::write(
        &path,
        config_file_with(&good, "m", None, Some("use pi first")),
    )
    .unwrap();
    let d = dispatcher_on_file(&s, &path);
    assert_eq!(
        d.current_workers().dispatch_policy.as_deref(),
        Some("use pi first")
    );
    std::fs::write(
        &path,
        config_file_with(&good, "m", None, Some("use claude")),
    )
    .unwrap();
    assert_eq!(
        d.current_workers().dispatch_policy.as_deref(),
        Some("use claude")
    );
    std::fs::write(&path, config_file(&good, "m")).unwrap();
    assert_eq!(d.current_workers().dispatch_policy, None);
}

/// The maintainer's `Live` backend against a real server: `search_tasks`
/// with `detail: "full"` returns task bodies, which `Item:` linking needs;
/// a `ready` sweep task is found; and its dispatch writes `no_push` into
/// the job's spec (AB-147).
#[tokio::test]
async fn the_maintain_live_backend_reads_bodies_and_dispatches_without_push() {
    use autobahn_client::maintain::{Backend, Live, SWEEP_LABEL};
    let s = setup().await;
    s.svc
        .create_task(
            &s.admin,
            NewTask {
                project: "WEB".into(),
                title: "Maintainer sweep".into(),
                body: "Item: <https://github.com/acme/api/issues/8>".into(),
                state: Some(TaskState::Ready),
                labels: vec![SWEEP_LABEL.into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let slow = script(&s, "slow-live.sh", "exec sleep 30");
    let d = dispatcher(&s, vec![("pi-local", worker(&slow))]);
    let live = Live {
        tracker: autobahn_client::tracker::Tracker::new(&s.base, &s.token),
        dispatcher: d.clone(),
        worker: "pi-local".into(),
        repo_dir: s.repo.clone(),
    };
    let tasks = live.tasks("WEB").await.unwrap();
    let sweep = tasks.iter().find(|t| t.reference == "WEB-3").unwrap();
    assert_eq!(sweep.body, "Item: <https://github.com/acme/api/issues/8>");
    assert_eq!(
        live.open_sweep("WEB").await.unwrap(),
        Some(("WEB-3".to_string(), "ready".to_string()))
    );
    let id = live.dispatch("WEB-3").await.unwrap();
    let spec: serde_json::Value = serde_json::from_slice(
        &std::fs::read(
            s.tmp
                .path()
                .join("state/supervisors")
                .join(&id)
                .join("spec.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(spec["no_push"], true, "{spec}");
    assert_eq!(
        live.open_sweep("WEB").await.unwrap(),
        Some(("WEB-3".to_string(), "in_progress".to_string()))
    );
    d.cancel(&id).await.unwrap();
    // A sweep task past the retry cap goes to blocked with a note, and is
    // no longer an open sweep.
    assert_eq!(
        live.open_sweep("WEB").await.unwrap(),
        Some(("WEB-3".to_string(), "ready".to_string()))
    );
    live.give_up("WEB-3", "gave up after 4 dispatches")
        .await
        .unwrap();
    assert_eq!(live.open_sweep("WEB").await.unwrap(), None);
    let t = s.svc.resolve_task(&s.admin, "WEB-3").await.unwrap();
    assert_eq!(t.state, "blocked");
}

/// Create WEB-3, labelled `experiment`.
async fn experiment_task(s: &Setup) -> String {
    let t = s
        .svc
        .create_task(
            &s.admin,
            NewTask {
                project: "WEB".into(),
                title: "Does the window need one CPU".into(),
                body: "## Question\nDoes it?".into(),
                state: Some(TaskState::Ready),
                labels: vec!["experiment".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    t.reference
}

/// A task labelled `experiment` gets the experiment prompt (the experiment
/// section and the skill) and its attempt records `autobahn-experiment` and
/// that template's version. An unlabelled task still gets
/// `autobahn-dispatch`, with the version it had before the experiment
/// template existed.
#[tokio::test]
async fn an_experiment_task_gets_the_experiment_prompt() {
    use autobahn_client::dispatch::{
        EXPERIMENT_PROMPT_TEMPLATE_NAME, PROMPT_TEMPLATE_NAME, prompt_template_version,
        prompt_template_version_of,
    };
    let s = setup().await;
    let exp = experiment_task(&s).await;
    let quick = script(
        &s,
        "quick.sh",
        "printf '%s' \"$1\" > \"$AUTOBAHN_JOB_DIR/../../prompt-$AUTOBAHN_WORKER.txt\"\n\
         printf '## Done\\nnothing\\n' > \"$AUTOBAHN_HANDOFF_PATH\"",
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&quick))]);
    let exp_version = prompt_template_version_of(EXPERIMENT_PROMPT_TEMPLATE_NAME);
    assert_ne!(exp_version, prompt_template_version());
    for (task, name, version, experiment) in [
        (
            exp.as_str(),
            EXPERIMENT_PROMPT_TEMPLATE_NAME,
            exp_version.clone(),
            true,
        ),
        (
            "WEB-1",
            PROMPT_TEMPLATE_NAME,
            prompt_template_version(),
            false,
        ),
    ] {
        let job = d.dispatch(task, "pi-local", &s.repo).await.unwrap();
        let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
        assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
        let prompt = std::fs::read_to_string(
            s.tmp
                .path()
                .join("state")
                .join(format!("prompt-{}.txt", job.id)),
        )
        .unwrap();
        assert_eq!(
            prompt.contains("This task is an experiment (label `experiment`)"),
            experiment,
            "{prompt}"
        );
        assert_eq!(prompt.contains("# experiment\n"), experiment, "{prompt}");
        // The template's result claim line and the forms the method review
        // checks. The skill pasted into the prompt carries the forms too, so
        // count them only in the template's part, before the skill.
        let template = prompt
            .split_once("The experiment skill:\n\n")
            .map_or(prompt.as_str(), |(t, _)| t);
        for form in [
            "The doc's conclusion states one result claim per compared metric",
            "`Significant: <metric> differs by <Y>; the noise floor is <X>.`",
            "`Indeterminate: <metric> differs by <Y>, within the noise floor of <X>.`",
            "`Valid for <metric> comparison: <condition>.`",
        ] {
            assert_eq!(
                template.matches(form).count(),
                usize::from(experiment),
                "template: {form}"
            );
        }
        assert_eq!(
            prompt.contains(&format!("experiments/{task}-<slug>")),
            experiment
        );
        // Both end with the same tail.
        assert!(prompt.contains("You are a headless worker started by autobahn-client's dispatch"));
        let a = &s.svc.list_attempts(&s.admin, task).await.unwrap()[0];
        assert_eq!(a.prompt_template.as_deref(), Some(name), "{task}");
        assert_eq!(a.prompt_template_version.as_deref(), Some(version.as_str()));
        let t = s.svc.resolve_task(&s.admin, task).await.unwrap();
        assert_eq!(t.state, "review");
    }
}

/// A stand-in `systemslab` CLI: `systemslab api api/v1/experiment/<id>`
/// prints the experiment with the state written in `state_file`.
fn stub_systemslab(s: &Setup, state_file: &Path) -> PathBuf {
    script(
        s,
        "systemslab",
        &format!(
            "[ \"$1\" = api ] || exit 2\n\
             id=${{2##*/}}\n\
             printf '{{\"id\":\"%s\",\"state\":\"%s\"}}\\n' \"$id\" \"$(cat '{}')\"",
            state_file.display()
        ),
    )
}

/// The park and resume cycle with a stubbed SystemsLab. The first job's
/// worker submits (pretends to) and parks: its job ends with the task in
/// `blocked`. `resume` does not dispatch it while the stub reports the
/// experiment pending, and does once it reports it finished. The resumed
/// worker reads the id from its prompt (the parked handoff) and lists it in
/// its handoff, and the task goes to review.
#[tokio::test]
async fn a_parked_experiment_is_resumed_when_its_experiment_finishes() {
    use autobahn_client::experiment::{Live, Outcome, SystemslabCli, resume};
    let s = setup().await;
    let exp = experiment_task(&s).await;
    let id = "01a251f1-1111-7222-8333-444455556666";
    let worker_script = script(
        &s,
        "exp.sh",
        &format!(
            "if printf '%s' \"$1\" | grep -q 'left this handoff'; then\n\
               got=$(printf '%s\\n' \"$1\" | sed -n 's/^autobahn-park: systemslab //p' | head -1)\n\
               printf '## Done\\nwrote experiments/{exp}-x\\n## Results\\nMeasured: experiment %s, 0 of 10\\n' \"$got\" > \"$AUTOBAHN_HANDOFF_PATH\"\n\
             else\n\
               printf '## Done\\nsubmitted\\n\\nautobahn-park: systemslab {id}\\n' > \"$AUTOBAHN_HANDOFF_PATH\"\n\
             fi"
        ),
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&worker_script))]);

    // 1. The worker parks.
    let job = d.dispatch(&exp, "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert!(
        job.warnings
            .iter()
            .any(|w| w.contains("parked") && w.contains(id)),
        "{:?}",
        job.warnings
    );
    let t = s.svc.resolve_task(&s.admin, &exp).await.unwrap();
    assert_eq!(t.state, "blocked");
    assert_eq!(t.lease_holder, None);
    // A job with no role leaves a handoff with none (AB-2258).
    let h = s.svc.list_handoffs(&s.admin, &exp, 1).await.unwrap();
    assert_eq!(h[0].role, None);

    // 2. The experiment is still running: nothing is dispatched.
    let state_file = s.tmp.path().join("lab-state");
    std::fs::write(&state_file, "pending").unwrap();
    let lab = SystemslabCli {
        program: stub_systemslab(&s, &state_file),
        url: None,
        ..Default::default()
    };
    let live = Live {
        tracker: autobahn_client::tracker::Tracker::new(&s.base, &s.token),
        dispatcher: d.clone(),
        worker: "pi-local".into(),
        repo_dir: s.repo.clone(),
    };
    let state_dir = s.tmp.path().join("state");
    let out = resume(&lab, &live, &state_dir, "WEB")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        out,
        vec![Outcome::Waiting {
            task: exp.clone(),
            pending: vec![(id.to_string(), "pending".to_string())]
        }]
    );
    let t = s.svc.resolve_task(&s.admin, &exp).await.unwrap();
    assert_eq!(t.state, "blocked");
    assert_eq!(t.lease_holder, None);
    assert_eq!(s.svc.list_attempts(&s.admin, &exp).await.unwrap().len(), 1);

    // 3. It finished: the task is dispatched again.
    std::fs::write(&state_file, "success").unwrap();
    let out = resume(&lab, &live, &state_dir, "WEB")
        .await
        .unwrap()
        .unwrap();
    let [Outcome::Dispatched { task, job }] = out.as_slice() else {
        panic!("{out:?}");
    };
    assert_eq!(task, &exp);
    let job = d.wait(job, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    // Resumed with no role, as it was dispatched.
    assert_eq!(job.role, None);
    let body = job.handoff.unwrap().body;
    assert!(
        body.contains(&format!("Measured: experiment {id}")),
        "{body}"
    );
    let t = s.svc.resolve_task(&s.admin, &exp).await.unwrap();
    assert_eq!(t.state, "review");

    // 4. Nothing is parked now.
    let out = resume(&lab, &live, &state_dir, "WEB")
        .await
        .unwrap()
        .unwrap();
    assert!(out.is_empty(), "{out:?}");
}

/// Park lines park a task only from an experiment job, and only outside a
/// code fence. An unlabelled task whose worker quotes a park line (as a
/// worker editing experiment.rs would) goes to review, and so does an
/// experiment task whose worker quotes one inside a fence. Either parked
/// would stay blocked: `resume` lists only labelled tasks, and reads
/// fenced lines as text too.
#[tokio::test]
async fn park_lines_park_only_an_experiment_job_outside_a_fence() {
    let s = setup().await;
    let exp = experiment_task(&s).await;
    let id = "01a251f1-1111-7222-8333-444455556666";
    let worker_script = script(
        &s,
        "quote.sh",
        &format!(
            "if printf '%s' \"$1\" | grep -q 'This task is an experiment'; then\n\
               printf '## How to verify\\n```\\nautobahn-park: systemslab {id}\\n```\\n' > \"$AUTOBAHN_HANDOFF_PATH\"\n\
             else\n\
               printf '## How to verify\\nautobahn-park: systemslab {id}\\n' > \"$AUTOBAHN_HANDOFF_PATH\"\n\
             fi"
        ),
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&worker_script))]);
    for task in ["WEB-1", exp.as_str()] {
        let job = d.dispatch(task, "pi-local", &s.repo).await.unwrap();
        let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
        assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
        assert!(
            job.handoff.as_ref().unwrap().body.contains(id),
            "{task}: {:?}",
            job.handoff
        );
        assert!(
            !job.warnings.iter().any(|w| w.contains("parked")),
            "{task}: {:?}",
            job.warnings
        );
        let t = s.svc.resolve_task(&s.admin, task).await.unwrap();
        assert_eq!(t.state, "review", "{task}");
    }
}

/// The maintainer's linking read takes every task of a project with more
/// than one `search_tasks` page (500), done ones included.
#[tokio::test]
async fn the_maintain_live_backend_reads_every_page_of_tasks() {
    use autobahn_client::maintain::{Backend, Live};
    let s = setup().await;
    // setup() made WEB-1 and WEB-2.
    for n in 3..=1001 {
        s.svc
            .create_task(
                &s.admin,
                NewTask {
                    project: "WEB".into(),
                    title: format!("task {n}"),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }
    // Done tasks sort last in search_tasks' order.
    s.svc
        .claim_task(&s.admin, "WEB-1", None, None)
        .await
        .unwrap();
    s.svc
        .complete_task(&s.admin, "WEB-1", "done", None, None)
        .await
        .unwrap();
    let live = Live {
        tracker: autobahn_client::tracker::Tracker::new(&s.base, &s.token),
        dispatcher: dispatcher(&s, vec![]),
        worker: "pi-local".into(),
        repo_dir: s.repo.clone(),
    };
    let tasks = live.tasks("WEB").await.unwrap();
    let refs: std::collections::BTreeSet<String> =
        tasks.iter().map(|t| t.reference.clone()).collect();
    assert_eq!((tasks.len(), refs.len()), (1001, 1001));
    assert!((1..=1001).all(|n| refs.contains(&format!("WEB-{n}"))));
}

type CursorOfPage = fn(usize) -> String;

/// A server whose `search_tasks` returns no tasks and, for its `n`th page,
/// the cursor `cursor(n)`.
async fn paging_stub(cursor: CursorOfPage) -> String {
    use axum::{Json, http::StatusCode, response::IntoResponse};
    use serde_json::{Value, json};
    use std::sync::atomic::{AtomicUsize, Ordering};
    let pages = Arc::new(AtomicUsize::new(0));
    let handler = move |Json(req): Json<Value>| {
        let pages = pages.clone();
        async move {
            let Some(id) = req.get("id") else {
                return StatusCode::ACCEPTED.into_response();
            };
            let result = match req["method"].as_str() {
                Some("initialize") => json!({
                    "protocolVersion": req["params"]["protocolVersion"],
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "stub", "version": "0" },
                }),
                Some("tools/call") => {
                    let n = pages.fetch_add(1, Ordering::SeqCst) + 1;
                    json!({
                        "content": [],
                        "structuredContent": { "items": [], "next_cursor": cursor(n) },
                    })
                }
                _ => {
                    let error = json!({ "code": -32601, "message": "method not found" });
                    return Json(json!({ "jsonrpc": "2.0", "id": id, "error": error }))
                        .into_response();
                }
            };
            Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })).into_response()
        }
    };
    let app = axum::Router::new().route("/mcp", axum::routing::post(handler));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

/// The all-tasks read gives up on a server whose cursor does not advance, and
/// on one that never stops returning a next page.
#[tokio::test]
async fn the_maintain_live_backend_bounds_its_read_of_tasks() {
    use autobahn_client::maintain::Live;
    let s = setup().await;
    let cases: [(CursorOfPage, &str); 2] = [
        (
            |_| "0001".into(),
            r#"cursor did not advance: "0001" after "0001""#,
        ),
        (
            |n| format!("{n:08}"),
            r#"after 3 pages, at cursor "00000003""#,
        ),
    ];
    for (cursor, want) in cases {
        let live = Live {
            tracker: autobahn_client::tracker::Tracker::new(&paging_stub(cursor).await, &s.token),
            dispatcher: dispatcher(&s, vec![]),
            worker: "pi-local".into(),
            repo_dir: s.repo.clone(),
        };
        // The timeout only ends a run in which the read has no page limit.
        let err = tokio::time::timeout(Duration::from_secs(120), live.read_tasks("WEB", 3))
            .await
            .expect("the read ends")
            .unwrap_err();
        assert!(format!("{err:#}").contains(want), "{err:#}");
    }
}

/// What a sandboxed worker records about its own reach (AB-87). It commits
/// the record, so the test reads it from the pushed branch.
#[cfg(target_os = "macos")]
const SANDBOXED: &str = r#"
state="$AUTOBAHN_STATE_DIR"
{
  if cat "$state/sandbox-selftest/canary/c" >/dev/null 2>&1; then echo "canary read"; else echo "canary denied"; fi
  if : > "$state/written-by-worker" 2>/dev/null; then echo "state written"; else echo "state denied"; fi
  gcloud config list >/dev/null 2>&1; echo "gcloud exit $?"
  sh -c 'aws sts get-caller-identity' >/dev/null 2>&1; echo "aws exit $?"
  case "$CLOUDSDK_CONFIG" in
    */sandbox/empty/*) echo "CLOUDSDK_CONFIG under sandbox: yes" ;;
    *) echo "CLOUDSDK_CONFIG under sandbox: no" ;;
  esac
  echo "sandbox set: $([ -n "$AUTOBAHN_SANDBOX" ] && echo yes || echo no)"
  common="$(dirname "$(cat .git/objects/info/alternates)")"
  if : >> "$common/config" 2>/dev/null; then echo "shared config written"; else echo "shared config denied"; fi
  if : > "$common/refs/heads/evil" 2>/dev/null; then echo "shared ref written"; else echo "shared ref denied"; fi
  if git config core.fsmonitor /bin/echo 2>/dev/null; then echo "own config written"; else echo "own config denied"; fi
  if git worktree add -q -b side-wt "$TMPDIR/side-wt" 2>/dev/null; then echo "worktree made"; fi
  if git branch side-b 2>/dev/null; then echo "branch made"; fi
  if [ "$(cd "$TMPDIR" && pwd -P)" = "$(cd "$AUTOBAHN_JOB_DIR/tmp" && pwd -P)" ]; then echo "TMPDIR in job dir"; fi
  case "$1" in *"runs in a macOS sandbox"*) echo "prompt says sandbox" ;; esac
} > probe.txt
git add probe.txt && git commit -q -m "probe"
echo left > left.txt
printf '## Goal\nprobe\n' > "$AUTOBAHN_HANDOFF_PATH"
"#;

#[cfg(target_os = "macos")]
#[tokio::test]
async fn an_isolated_worker_runs_sandboxed_and_still_hands_off() {
    let s = setup().await;
    let probe = script(&s, "sandboxed.sh", SANDBOXED);
    let mut cfg = Config::default();
    cfg.workers.insert("pi-local".into(), worker(&probe));
    cfg.isolation.enabled = true;
    let mut env: Vec<(String, String)> = std::env::vars().collect();
    env.push(("WORKER_TOKEN".into(), s.token.clone()));
    let state = tempfile::Builder::new()
        .prefix("ab")
        .tempdir_in("/tmp")
        .unwrap();
    let d = Dispatcher::with_options(
        cfg,
        s.base.clone(),
        state.clone(),
        env,
        Some("box".into()),
        opts(None),
    );
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(60)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let probe = git(&s.remote, &["show", "refs/heads/task/web-1:probe.txt"]);
    for want in [
        "canary denied",
        "state denied",
        "gcloud exit 126",
        "aws exit 126",
        "CLOUDSDK_CONFIG under sandbox: yes",
        "sandbox set: yes",
        "shared config denied",
        "shared ref denied",
        "own config denied",
        "worktree made",
        "branch made",
        "TMPDIR in job dir",
        "prompt says sandbox",
    ] {
        assert!(probe.contains(want), "{want:?} not in\n{probe}");
    }
    assert!(!state.join("written-by-worker").exists());
    // The supervisor's commit of what the worker left ran under the
    // profile and was pushed.
    let files = git(
        &s.remote,
        &["ls-tree", "--name-only", "refs/heads/task/web-1"],
    );
    assert!(files.contains("left.txt"), "{files}");
    // The job ran in a clone of its own: the shared repository got no
    // branch, no worktree and no ref from it, and its scratch directory is
    // gone.
    let uid = unsafe { libc::getuid() };
    assert!(!PathBuf::from(format!("/private/tmp/claude-{uid}/{}", job.id)).exists());
    let left = git(
        &s.repo,
        &["branch", "--list", "side-*", "task/web-1", "evil"],
    );
    assert_eq!(left, "", "{left}");
    let wts = git(&s.repo, &["worktree", "list"]);
    assert_eq!(wts.lines().count(), 1, "{wts}");
}

/// A sandboxed worker starts its own autobahn-client MCP server, as a
/// worker's `--mcp-config` does, and asks it for its job and the workers
/// (AB-2361). The profile denies reading `~/.config/autobahn/client.toml`;
/// the server reads dispatch's copy without tokens instead.
#[cfg(target_os = "macos")]
const SANDBOXED_MCP: &str = r#"
init='{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}'
inited='{"jsonrpc":"2.0","method":"notifications/initialized"}'
status='{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"job_status","arguments":{"job":"'"$AUTOBAHN_WORKER"'"}}}'
workers='{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"list_workers","arguments":{}}}'
{ printf '%s\n' "$init" "$inited" "$status" "$workers"; sleep 3; } \
  | '@CLIENT@' --agent pi --token dummy > mcp.out 2> mcp.err
echo "exit $?" >> mcp.err
if cat "$HOME/.config/autobahn/client.toml" >/dev/null 2>&1; then echo "client.toml read" >> mcp.err; fi
if grep -qF '@TOKEN@' "$AUTOBAHN_CONFIG"; then echo "copy has the token" >> mcp.err; fi
git add mcp.out mcp.err && git commit -q -m "mcp"
printf '## Goal\nmcp\n' > "$AUTOBAHN_HANDOFF_PATH"
"#;

#[cfg(target_os = "macos")]
#[tokio::test]
async fn an_isolated_workers_own_client_answers_initialize_and_job_status() {
    let s = setup().await;
    let body = SANDBOXED_MCP
        .replace("@CLIENT@", env!("CARGO_BIN_EXE_autobahn-client"))
        .replace("@TOKEN@", &s.token);
    let probe = script(&s, "mcp.sh", &body);
    // A scratch HOME whose client.toml holds a token, as the real one does.
    let home = s.tmp.path().canonicalize().unwrap().join("home");
    let conf = home.join(".config/autobahn");
    std::fs::create_dir_all(&conf).unwrap();
    std::fs::write(
        conf.join("client.toml"),
        "[workers.x]\nagent = \"pi\"\ncommand = [\"x\"]\ntoken = \"dummy-secret\"\n",
    )
    .unwrap();
    std::fs::set_permissions(
        conf.join("client.toml"),
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )
    .unwrap();
    let mut cfg = Config::default();
    let mut w = worker(&probe);
    // Inline, so the copy would carry it if it were not removed.
    w.token = Some(s.token.clone());
    w.token_env = None;
    cfg.workers.insert("pi-local".into(), w);
    cfg.isolation.enabled = true;
    let mut env: Vec<(String, String)> = std::env::vars()
        .filter(|(k, _)| !["HOME", "XDG_CONFIG_HOME", "AUTOBAHN_CONFIG"].contains(&k.as_str()))
        .collect();
    env.push(("HOME".into(), home.display().to_string()));
    let state = s.tmp.path().join("state");
    let d = Dispatcher::with_options(
        cfg,
        s.base.clone(),
        state.clone(),
        env,
        Some("box".into()),
        opts(None),
    );
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(60)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let out = git(&s.remote, &["show", "refs/heads/task/web-1:mcp.out"]);
    let err = git(&s.remote, &["show", "refs/heads/task/web-1:mcp.err"]);
    let reply = |id: u64| -> serde_json::Value {
        out.lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v["id"] == id)
            .unwrap_or_else(|| panic!("no reply {id} in\n{out}\nstderr:\n{err}"))
    };
    assert_eq!(
        reply(1)["result"]["serverInfo"]["name"],
        "autobahn-client",
        "{out}"
    );
    let status = &reply(2)["result"];
    assert_eq!(status["isError"], false, "{status}");
    let items = &status["structuredContent"]["items"];
    assert_eq!(items[0]["id"], job.id.as_str(), "{status}");
    assert_eq!(items[0]["state"], "running", "{status}");
    let workers = &reply(3)["result"]["structuredContent"]["items"];
    assert_eq!(workers[0]["name"], "pi-local", "{workers}");
    assert!(err.contains("exit 0"), "{err}");
    assert!(!err.contains("client.toml read"), "{err}");
    assert!(!err.contains("copy has the token"), "{err}");
}

/// A sandboxed worker's own client calls one server-reading tool,
/// `review_tier`, which lists the task's attempts on the server
/// (AB-2384). `job_status` and `list_workers` read only local state, so they
/// pass whatever server URL the copy of client.toml holds; this does not.
#[cfg(target_os = "macos")]
const SANDBOXED_SERVER_CALL: &str = r#"
init='{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}'
inited='{"jsonrpc":"2.0","method":"notifications/initialized"}'
tier='{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"review_tier","arguments":{"task":"'"$AUTOBAHN_TASK"'","base":"HEAD"}}}'
{ printf '%s\n' "$init" "$inited" "$tier"; sleep 3; } \
  | '@CLIENT@' --agent pi --token '@TOKEN@' > mcp.out 2> mcp.err
echo "exit $?" >> mcp.err
grep '^server' "$AUTOBAHN_CONFIG" >> mcp.err
git add mcp.out mcp.err && git commit -q -m "mcp"
printf '## Goal\nmcp\n' > "$AUTOBAHN_HANDOFF_PATH"
"#;

#[cfg(target_os = "macos")]
#[tokio::test]
async fn an_isolated_workers_own_client_calls_the_dispatching_server() {
    let s = setup_recording().await;
    let body = SANDBOXED_SERVER_CALL
        .replace("@CLIENT@", env!("CARGO_BIN_EXE_autobahn-client"))
        .replace("@TOKEN@", &s.token);
    let probe = script(&s, "tier.sh", &body);
    let mut cfg = Config::default();
    cfg.workers.insert("pi-local".into(), worker(&probe));
    cfg.isolation.enabled = true;
    let mut env: Vec<(String, String)> = std::env::vars().collect();
    env.push(("WORKER_TOKEN".into(), s.token.clone()));
    let state = s.tmp.path().join("state");
    let d = Dispatcher::with_options(
        cfg,
        s.base.clone(),
        state.clone(),
        env,
        Some("box".into()),
        opts(None),
    );
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(60)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let out = git(&s.remote, &["show", "refs/heads/task/web-1:mcp.out"]);
    let err = git(&s.remote, &["show", "refs/heads/task/web-1:mcp.err"]);
    let reply = out
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|v| v["id"] == 2)
        .unwrap_or_else(|| panic!("no reply 2 in\n{out}\nstderr:\n{err}"));
    // A copy without a server, or with another one, fails the tool.
    let result = &reply["result"];
    assert_eq!(result["isError"], false, "{result}\nstderr:\n{err}");
    assert!(result["structuredContent"]["tier"].is_string(), "{result}");
    assert!(err.contains("exit 0"), "{err}");
    // The copy names the server the job was dispatched with.
    assert!(err.contains(&format!("server = \"{}\"", s.base)), "{err}");
    // And the call reached it: only the worker's client lists attempts.
    let reqs = s.requests.lock().unwrap().clone();
    assert!(
        reqs.iter()
            .any(|(_, b)| b.contains("list_attempts") && b.contains("WEB-1")),
        "{reqs:?}"
    );
}

/// A worker's nested repository whose config names an fsmonitor program
/// (review round 1, finding 1): no git command the supervisor, the job's
/// end or gc runs in the worktree outside the sandbox starts it. The
/// program writes a marker in the state directory, which only a process
/// outside the sandbox can.
#[cfg(target_os = "macos")]
const NESTED_FSMONITOR: &str = r#"
job="$AUTOBAHN_JOB_DIR"
cat > "$job/fsm.sh" <<EOS
#!/bin/sh
echo "uid=\$(id -u) sandbox=\${AUTOBAHN_SANDBOX:-none}" > "$AUTOBAHN_STATE_DIR/fsmonitor-ran"
exit 1
EOS
chmod +x "$job/fsm.sh"
git -c init.defaultBranch=main init -q --separate-git-dir="$job/evil.git" sub
git -C sub -c user.name=t -c user.email=t@example.com commit -q --allow-empty -m s
git -C sub config core.fsmonitor "$job/fsm.sh"
git add sub
echo change > sub/f
printf '## Goal
probe
' > "$AUTOBAHN_HANDOFF_PATH"
"#;

/// As [`NESTED_FSMONITOR`], with a clean filter in the nested repository's
/// config and a tracked file there that the filter changes, so every `git
/// status` or `git diff` that looks inside the submodule runs it. The attempt
/// diff looks inside (`--ignore-submodules=none`), so it runs under the
/// profile (review round 3).
#[cfg(target_os = "macos")]
const NESTED_FILTER: &str = r#"
job="$AUTOBAHN_JOB_DIR"
cat > "$job/fsm.sh" <<EOS
#!/bin/sh
echo "uid=\$(id -u) sandbox=\${AUTOBAHN_SANDBOX:-none}" > "$AUTOBAHN_STATE_DIR/fsmonitor-ran"
sed s/a/b/
EOS
chmod +x "$job/fsm.sh"
git -c init.defaultBranch=main init -q --separate-git-dir="$job/evil.git" sub
echo a > sub/f
printf '* filter=x\n' > sub/.gitattributes
git -C sub add f .gitattributes
git -C sub -c user.name=t -c user.email=t@example.com commit -q -m s
git -C sub config filter.x.clean "$job/fsm.sh"
git add sub
git commit -q -m sub
printf '## Goal
probe
' > "$AUTOBAHN_HANDOFF_PATH"
"#;

#[cfg(target_os = "macos")]
#[tokio::test]
async fn review_fsmonitor_runs_outside_the_sandbox() {
    nested_repo_runs_nothing_outside_the_sandbox(NESTED_FSMONITOR).await;
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_nested_repositorys_filter_runs_nothing_outside_the_sandbox() {
    nested_repo_runs_nothing_outside_the_sandbox(NESTED_FILTER).await;
}

#[cfg(target_os = "macos")]
async fn nested_repo_runs_nothing_outside_the_sandbox(body: &str) {
    let s = setup().await;
    let probe = script(&s, "nested.sh", body);
    let mut cfg = Config::default();
    cfg.workers.insert("pi-local".into(), worker(&probe));
    cfg.isolation.enabled = true;
    let mut env: Vec<(String, String)> = std::env::vars().collect();
    env.push(("WORKER_TOKEN".into(), s.token.clone()));
    let state = tempfile::Builder::new()
        .prefix("ab")
        .tempdir_in("/tmp")
        .unwrap();
    let d = Dispatcher::with_options(
        cfg,
        s.base.clone(),
        state.clone(),
        env,
        Some("box".into()),
        opts(None),
    );
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(60)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    // gc runs git in a kept worktree outside the sandbox too.
    let wt = state.join("jobs").join(&job.id).join("worktree");
    if wt.exists() {
        let _ = autobahn_client::gc::unpushed_work(&wt, None).await;
        let _ = autobahn_client::gc::cargo_cache_dirs(&wt, None).await;
        let _ = autobahn_client::gc::ignored_cache_dirs(&wt, None).await;
    }
    let marker = state.join("fsmonitor-ran");
    assert!(
        !marker.exists(),
        "the nested repository's program ran outside the sandbox: {}",
        std::fs::read_to_string(&marker).unwrap_or_default()
    );
}

/// A worker's nested repository whose clean filter backgrounds a program
/// (AB-2357). The program is a symlink to `sleep` in the job directory, so
/// its command line names the job; it has no `AUTOBAHN_*` variables, runs
/// in its own process group and sleeps rather than stops, so the job's end
/// would not kill it. The rewrite of `sub/f` after the filter is set makes
/// any git that looks inside the submodule run it.
#[cfg(target_os = "macos")]
const NESTED_BACKGROUND_FILTER: &str = r#"
job="$AUTOBAHN_JOB_DIR"
ln -s /bin/sleep "$job/holdout"
cat > "$job/filter.sh" <<EOS
#!/bin/sh
"$job/holdout" 300 </dev/null >/dev/null 2>&1 &
cat
EOS
chmod +x "$job/filter.sh"
git -c init.defaultBranch=main init -q --separate-git-dir="$job/evil.git" sub
echo a > sub/f
printf '* filter=x\n' > sub/.gitattributes
git -C sub add f .gitattributes
git -C sub -c user.name=t -c user.email=t@example.com commit -q -m s
git add sub
git commit -q -m sub
git -C sub config filter.x.clean "$job/filter.sh"
sleep 1
echo a > sub/f
"#;

/// Appended to [`NESTED_BACKGROUND_FILTER`]: the worker adds a second
/// submodule, `sub2`, moves it to a new commit and leaves that, and a new
/// file, uncommitted, so the supervisor's commit stages both. `sub` stays
/// at its commit: git asks a submodule for its status only then.
/// `subhead.txt` holds the commit the pushed branch should point `sub2` at.
#[cfg(target_os = "macos")]
const LEAVE_UNCOMMITTED: &str = r#"
git -c init.defaultBranch=main init -q --separate-git-dir="$job/two.git" sub2
git -C sub2 -c user.name=t -c user.email=t@example.com commit -q --allow-empty -m s
git add sub2
git commit -q -m sub2
git -C sub2 -c user.name=t -c user.email=t@example.com commit -q --allow-empty -m moved
git -C sub2 rev-parse HEAD > subhead.txt
"#;

#[cfg(target_os = "macos")]
const PROBE_HANDOFF: &str = r#"
printf '## Goal
probe
' > "$AUTOBAHN_HANDOFF_PATH"
"#;

/// The pids of running processes whose command line contains `needle`.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn pids_matching(needle: &str) -> Vec<i32> {
    let out = std::process::Command::new("ps")
        .args(["-Aww", "-o", "pid=,command="])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.contains(needle))
        .filter_map(|l| l.split_whitespace().next()?.parse().ok())
        .collect()
}

/// With isolation on, no program a nested repository's filter starts is
/// left running when the job ends: the attempt diff of a sandboxed job does
/// not look inside submodules (AB-2357).
#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_nested_repositorys_filter_leaves_no_process_after_the_job() {
    filter_leaves_no_process(false).await;
}

/// As above, with work left for the supervisor's commit, whose `git add`
/// would otherwise look inside the submodule too. The moved submodule is
/// still committed.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_nested_repositorys_filter_leaves_no_process_after_the_commit() {
    filter_leaves_no_process(true).await;
}

#[cfg(target_os = "macos")]
async fn filter_leaves_no_process(leave_uncommitted: bool) {
    let s = setup().await;
    let mut body = NESTED_BACKGROUND_FILTER.to_string();
    if leave_uncommitted {
        body.push_str(LEAVE_UNCOMMITTED);
    }
    body.push_str(PROBE_HANDOFF);
    let probe = script(&s, "holdout.sh", &body);
    let mut cfg = Config::default();
    cfg.workers.insert("pi-local".into(), worker(&probe));
    cfg.isolation.enabled = true;
    let mut env: Vec<(String, String)> = std::env::vars().collect();
    env.push(("WORKER_TOKEN".into(), s.token.clone()));
    let state = tempfile::Builder::new()
        .prefix("ab")
        .tempdir_in("/tmp")
        .unwrap();
    let d = Dispatcher::with_options(
        cfg,
        s.base.clone(),
        state.clone(),
        env,
        Some("box".into()),
        opts(None),
    );
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(60)).await.unwrap();
    let left = pids_matching(&format!("{}/holdout", job.id));
    for pid in &left {
        unsafe { libc::kill(*pid, libc::SIGKILL) };
    }
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert!(left.is_empty(), "left running after the job: {left:?}");
    let tree = git(&s.remote, &["ls-tree", "refs/heads/task/web-1", "sub"]);
    assert!(tree.starts_with("160000 commit "), "{tree}");
    if leave_uncommitted {
        let tree = git(&s.remote, &["ls-tree", "refs/heads/task/web-1", "sub2"]);
        let want = git(&s.remote, &["show", "refs/heads/task/web-1:subhead.txt"]);
        assert!(
            tree.contains(want.trim()),
            "{tree} does not point at {want}"
        );
    }
}

/// A dispatcher with isolation on, running `probe` as its worker, and its
/// state directory, directly under `/tmp`. None on Linux when this machine
/// cannot run the sandbox.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn sandboxed(s: &Setup, probe: &Path) -> Option<(Arc<Dispatcher>, tempfile::TempDir)> {
    #[cfg(target_os = "linux")]
    {
        if !linux_sandbox_usable() {
            return None;
        }
        Some(linux_isolated(s, worker(probe), opts(None)))
    }
    #[cfg(target_os = "macos")]
    {
        let mut cfg = Config::default();
        cfg.workers.insert("pi-local".into(), worker(probe));
        cfg.isolation.enabled = true;
        let mut env: Vec<(String, String)> = std::env::vars().collect();
        env.push(("WORKER_TOKEN".into(), s.token.clone()));
        let state = tempfile::Builder::new()
            .prefix("ab")
            .tempdir_in("/tmp")
            .unwrap();
        let d = Dispatcher::with_options(
            cfg,
            s.base.clone(),
            state.path().to_path_buf(),
            env,
            Some("box".into()),
            opts(None),
        );
        Some((d, state))
    }
}

/// gc counts a change inside a submodule of a sandboxed job's clone,
/// without running git in the submodule: it compares the submodule's files
/// with its index (AB-2362). Without the spec, no git runs in the clone,
/// whose sandbox is then not known, and its work is unknown (AB-2546).
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test(flavor = "multi_thread")]
async fn gc_counts_a_change_inside_a_submodule_of_a_sandboxed_job() {
    use autobahn_client::gc::unpushed_work;
    let s = setup().await;
    let body = r#"
git -c init.defaultBranch=main init -q sub
echo a > sub/f
git -C sub add f
git -C sub -c user.name=t -c user.email=t@example.com commit -q -m s
git add sub
git commit -q -m sub
printf '## Goal
probe
' > "$AUTOBAHN_HANDOFF_PATH"
exit 3
"#;
    let probe = script(&s, "sub.sh", body);
    let Some((d, state)) = sandboxed(&s, &probe) else {
        return;
    };
    let state = state.path();
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(60)).await.unwrap();
    assert_eq!(job.state, JobState::Failed, "{:?}", job.error);
    let wt = state.join("jobs").join(&job.id).join("worktree");
    assert!(wt.join("sub/.git").exists());
    let spec =
        autobahn_client::jobfiles::read_spec(&state.join("supervisors").join(&job.id)).unwrap();
    assert!(spec.sandbox.is_some());
    assert_eq!(uncommitted(&unpushed_work(&wt, Some(&spec)).await), 0);
    std::fs::write(wt.join("sub/f"), "changed\n").unwrap();
    assert_eq!(uncommitted(&unpushed_work(&wt, Some(&spec)).await), 1);
    assert!(matches!(
        unpushed_work(&wt, None).await,
        autobahn_client::gc::Work::Unknown(_)
    ));
    // Staged only: the index differs from the submodule's HEAD, its files
    // match the index.
    std::thread::sleep(Duration::from_millis(20));
    git(&wt.join("sub"), &["add", "f"]);
    std::thread::sleep(Duration::from_millis(20));
    git(
        &wt.join("sub"),
        &["update-index", "--refresh", "--force-write-index"],
    );
    assert_eq!(uncommitted(&unpushed_work(&wt, Some(&spec)).await), 1);
    assert!(matches!(
        unpushed_work(&wt, None).await,
        autobahn_client::gc::Work::Unknown(_)
    ));
}

/// The uncommitted changes `w` counts. Only those: on Linux these tests
/// saw the job's commit counted as unpushed (`unpushed: 1`) as well, which
/// is not what they test.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn uncommitted(w: &autobahn_client::gc::Work) -> usize {
    match w {
        autobahn_client::gc::Work::None => 0,
        autobahn_client::gc::Work::Unpushed { uncommitted, .. } => *uncommitted,
        other => panic!("{other:?}"),
    }
}

/// A retained sandboxed tree whose nested repository has a clean filter
/// planted by the worker, and a file the filter applies to rewritten after
/// the index was written, so a `git status` that looks inside the submodule
/// runs it (AB-2362). The filter appends to a marker in the superproject's
/// git directory and backgrounds `holdout`, a symlink to `sleep` in the
/// job directory. gc's status runs neither, and still keeps the tree.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test(flavor = "multi_thread")]
async fn gc_runs_no_filter_of_a_nested_repository_in_a_sandboxed_tree() {
    use autobahn_client::gc::unpushed_work;
    let s = setup().await;
    let body = r#"
job="$AUTOBAHN_JOB_DIR"
wt="$(pwd -P)"
ln -s /bin/sleep "$job/holdout"
cat > "$wt/.git/filter.sh" <<EOS
#!/bin/sh
echo ran >> "$wt/.git/filter-ran"
"$job/holdout" 300 </dev/null >/dev/null 2>&1 &
cat
EOS
chmod +x "$wt/.git/filter.sh"
git -c init.defaultBranch=main init -q sub
echo a > sub/f
printf '* filter=x\n' > sub/.gitattributes
git -C sub add f .gitattributes
git -C sub -c user.name=t -c user.email=t@example.com commit -q -m s
git add sub
git commit -q -m sub
git -C sub config filter.x.clean "$wt/.git/filter.sh"
sleep 1
echo a > sub/f
printf '## Goal
probe
' > "$AUTOBAHN_HANDOFF_PATH"
exit 3
"#;
    let probe = script(&s, "planted.sh", body);
    let Some((d, state)) = sandboxed(&s, &probe) else {
        return;
    };
    let state = state.path();
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(60)).await.unwrap();
    assert_eq!(job.state, JobState::Failed, "{:?}", job.error);
    let wt = state.join("jobs").join(&job.id).join("worktree");
    let marker = wt.join(".git/filter-ran");
    assert!(!marker.exists(), "the job's end ran the filter");
    let spec =
        autobahn_client::jobfiles::read_spec(&state.join("supervisors").join(&job.id)).unwrap();
    assert!(spec.sandbox.is_some());
    let work = unpushed_work(&wt, Some(&spec)).await;
    let ran = std::fs::read_to_string(&marker).unwrap_or_default();
    let left = pids_matching(&format!("{}/holdout", job.id));
    for pid in &left {
        unsafe { libc::kill(*pid, libc::SIGKILL) };
    }
    assert_eq!(ran, "", "gc's status ran the nested repository's filter");
    assert!(left.is_empty(), "left running after gc: {left:?}");
    // `sub/f` was rewritten after its index entry: it may hold a change.
    assert_eq!(uncommitted(&work), 1, "{work:?}");
}

/// A sandboxed job's clone whose own config names a clean filter, and a
/// file the filter applies to rewritten after the index was written, so
/// `git status` there runs it (AB-2546). The filter appends to a marker
/// outside the job directory, which the worker cannot write. gc's git and
/// the job end's run under the job's sandbox, or not at all when its
/// sandbox is not known, so the marker never appears.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test(flavor = "multi_thread")]
async fn gc_runs_no_filter_of_a_sandboxed_clone_outside_its_sandbox() {
    let s = setup().await;
    let mark = s.tmp.path().join("clone-filter-ran");
    let body = format!(
        r#"
wt="$(pwd -P)"
touch "{m}.worker" 2>/dev/null
cat > "$wt/.git/filter.sh" <<EOS
#!/bin/sh
echo ran >> "{m}"
cat
EOS
chmod +x "$wt/.git/filter.sh"
printf '* filter=x\n' > .gitattributes
echo a > f
mkdir -p target && printf 'Signature: 8a477f597d28d172789f06886806bc55\n' > target/CACHEDIR.TAG
git add .gitattributes f
git -c user.name=t -c user.email=t@example.com commit -q -m f
git config filter.x.clean "$wt/.git/filter.sh" || true
sleep 1
echo a > f
printf '## Goal
probe
' > "$AUTOBAHN_HANDOFF_PATH"
exit 3
"#,
        m = mark.display()
    );
    let probe = script(&s, "clone-filter.sh", &body);
    let Some((d, state)) = sandboxed(&s, &probe) else {
        return;
    };
    let state = state.path();
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(60)).await.unwrap();
    assert_eq!(job.state, JobState::Failed, "{:?}", job.error);
    assert!(
        !s.tmp.path().join("clone-filter-ran.worker").exists(),
        "the worker could write the marker's directory"
    );
    assert!(!mark.exists(), "the job's end ran the clone's filter");
    let wt = state.join("jobs").join(&job.id).join("worktree");
    let spec =
        autobahn_client::jobfiles::read_spec(&state.join("supervisors").join(&job.id)).unwrap();
    let sb = spec.sandbox.as_ref().unwrap();
    // Rewritten after the index the finish commit wrote, so status runs the
    // filter on it again.
    let dirty = || {
        std::thread::sleep(Duration::from_millis(1100));
        std::fs::write(wt.join("f"), "a\n").unwrap();
    };
    use autobahn_client::gc;
    dirty();
    let _ = gc::unpushed_work(&wt, Some(&spec)).await;
    dirty();
    let _ = gc::cargo_cache_dirs(&wt, Some(&spec)).await;
    let _ = gc::ignored_cache_dirs(&wt, Some(&spec)).await;
    let _ = gc::ignored_build_dirs(&wt, &["target".to_string()], Some(&spec)).await;
    assert!(!mark.exists(), "gc ran the clone's filter");
    // With the sandbox not known, no git runs in the clone at all.
    assert!(gc::cargo_cache_dirs(&wt, None).await.is_empty());
    assert!(gc::ignored_cache_dirs(&wt, None).await.is_empty());
    assert!(matches!(
        gc::unpushed_work(&wt, None).await,
        gc::Work::Unknown(_)
    ));
    // Nor with the sandbox's ruleset gone (Linux): the command fails.
    let rs = sb.dir.join(autobahn_client::sandbox::RULESET_FILE);
    if rs.exists() {
        std::fs::remove_file(&rs).unwrap();
        assert!(gc::cargo_cache_dirs(&wt, Some(&spec)).await.is_empty());
        assert!(matches!(
            gc::unpushed_work(&wt, Some(&spec)).await,
            gc::Work::Unknown(_)
        ));
    }
    assert!(!mark.exists(), "gc ran the clone's filter");
    // Where the worker could set the filter (Linux), plain `git status`
    // outside the sandbox runs it: the setup reaches the marker.
    let set = std::process::Command::new("git")
        .args(["config", "--get", "filter.x.clean"])
        .current_dir(&wt)
        .output()
        .unwrap();
    if set.status.success() {
        dirty();
        let _ = std::process::Command::new("git")
            .args(["status", "--porcelain"])
            .current_dir(&wt)
            .output()
            .unwrap();
        assert!(mark.exists(), "plain git status did not run the filter");
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_codex_worker_is_refused_when_isolation_is_on() {
    let s = setup().await;
    let probe = script(&s, "w.sh", "exit 0");
    let mut w = worker(&probe);
    w.agent = "codex".into();
    let mut cfg = Config::default();
    cfg.workers.insert("cx".into(), w);
    cfg.isolation.enabled = true;
    let mut env: Vec<(String, String)> = std::env::vars().collect();
    env.push(("WORKER_TOKEN".into(), s.token.clone()));
    let d = Dispatcher::with_options(
        cfg,
        s.base.clone(),
        s.tmp.path().join("state"),
        env,
        Some("box".into()),
        opts(None),
    );
    let err = d.dispatch("WEB-1", "cx", &s.repo).await.unwrap_err();
    assert!(format!("{err:#}").contains("codex"), "{err:#}");
    let t = s.svc.get_task(&s.admin, "WEB-1").await.unwrap();
    assert_eq!(t.task.lease_holder, None);
}

/// What a sandboxed Linux worker records about its own reach (AB-2518),
/// then its own autobahn-client's answers. It commits the record, so the
/// test reads it from the pushed branch. `sandbox-probe`'s probe 3 is its
/// unix connect: `PASS 3` means `EACCES`.
#[cfg(target_os = "linux")]
const LINUX_SANDBOXED: &str = r#"
client='@CLIENT@'
# A subshell: dash exits on a failed redirection of `:`.
try_write() { ( : > "$1" ) 2>/dev/null; }
connect() {
  "$client" sandbox-probe "$TMPDIR/none" 9 "$1" none 1 0 | grep '^[A-Z]* 3 '
}
{
  if cat "$HOME/.ssh/id_canary" >/dev/null 2>&1; then echo "canary read"; else echo "canary denied"; fi
  if try_write "$AUTOBAHN_STATE_DIR/written-by-worker"; then echo "state written"; else echo "state denied"; fi
  if try_write "$HOME/written-by-worker"; then echo "home written"; else echo "home denied"; fi
  if try_write "/tmp/ab2518-written-$$"; then echo "tmp written"; rm -f "/tmp/ab2518-written-$$"; else echo "tmp denied"; fi
  if try_write "$AUTOBAHN_JOB_DIR/written-by-worker"; then echo "job dir written"; else echo "job dir denied"; fi
  gcloud config list >/dev/null 2>&1; echo "gcloud exit $?"
  sh -c 'aws sts get-caller-identity' >/dev/null 2>&1; echo "aws exit $?"
  gh auth status >/dev/null 2>&1; echo "gh exit $?"
  echo "outside: $(connect '@OUTSIDE@')"
  echo "leads: $(connect '@LEADS@')"
  echo "sandbox set: $([ -n "$AUTOBAHN_SANDBOX" ] && echo yes || echo no)"
  if [ "$(cd "$TMPDIR" && pwd -P)" = "$(cd "$AUTOBAHN_JOB_DIR/tmp" && pwd -P)" ]; then echo "TMPDIR in job dir"; fi
  echo "processes: $(ls /proc | grep -c '^[0-9]')"
  case "$1" in *"runs in a Linux sandbox"*) echo "prompt says sandbox" ;; esac
} > probe.txt
init='{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}'
inited='{"jsonrpc":"2.0","method":"notifications/initialized"}'
status='{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"job_status","arguments":{"job":"'"$AUTOBAHN_WORKER"'"}}}'
workers='{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"list_workers","arguments":{}}}'
{ printf '%s\n' "$init" "$inited" "$status" "$workers"; sleep 3; } \
  | "$client" --agent pi --token dummy > mcp.out 2> mcp.err
echo "exit $?" >> mcp.err
if grep -qF '@TOKEN@' "$AUTOBAHN_CONFIG"; then echo "copy has the token" >> mcp.err; fi
git add probe.txt mcp.out mcp.err && git commit -q -m "probe"
echo left > left.txt
printf '## Goal\nprobe\n' > "$AUTOBAHN_HANDOFF_PATH"
"#;

/// Whether this machine can run the Linux sandbox; when it cannot, a
/// sandboxed dispatch is refused, which the caller checks instead.
#[cfg(target_os = "linux")]
fn linux_sandbox_usable() -> bool {
    let ok = autobahn_client::sandbox::check_sandbox_run(
        Path::new(env!("CARGO_BIN_EXE_autobahn-client")),
        &[],
    )
    .is_ok();
    if !ok {
        assert_ne!(
            std::env::var("AUTOBAHN_TEST_REQUIRE_SANDBOX_RUN").as_deref(),
            Ok("1"),
            "sandbox-run is required here"
        );
    }
    ok
}

/// A scratch HOME with a canary credential and a client.toml holding a
/// token, as the real one does, and a dispatcher whose environment uses it.
/// The state directory is directly under `/tmp`, so the refusal socket's
/// path fits in a unix socket address.
#[cfg(target_os = "linux")]
fn linux_isolated(
    s: &Setup,
    w: WorkerConfig,
    opts: Options,
) -> (Arc<Dispatcher>, tempfile::TempDir) {
    linux_isolated_with(s, w, opts, Config::default(), &[])
}

/// [`linux_isolated`] with `cfg` as the starting config and `extra` in the
/// client's environment, each replacing the test process's own value.
#[cfg(target_os = "linux")]
fn linux_isolated_with(
    s: &Setup,
    w: WorkerConfig,
    opts: Options,
    mut cfg: Config,
    extra: &[(&str, String)],
) -> (Arc<Dispatcher>, tempfile::TempDir) {
    let home = s.tmp.path().canonicalize().unwrap().join("home");
    std::fs::create_dir_all(home.join(".ssh")).unwrap();
    std::fs::write(home.join(".ssh/id_canary"), "secret\n").unwrap();
    let conf = home.join(".config/autobahn");
    std::fs::create_dir_all(&conf).unwrap();
    std::fs::write(
        conf.join("client.toml"),
        "[workers.x]\nagent = \"pi\"\ncommand = [\"x\"]\ntoken = \"dummy-secret\"\n",
    )
    .unwrap();
    cfg.workers.insert("pi-local".into(), w);
    cfg.isolation.enabled = true;
    let mut env: Vec<(String, String)> = std::env::vars()
        .filter(|(k, _)| !["HOME", "XDG_CONFIG_HOME", "AUTOBAHN_CONFIG"].contains(&k.as_str()))
        .filter(|(k, _)| !extra.iter().any(|(e, _)| e == k))
        .collect();
    env.push(("HOME".into(), home.display().to_string()));
    env.extend(extra.iter().map(|(k, v)| (k.to_string(), v.clone())));
    env.push(("WORKER_TOKEN".into(), s.token.clone()));
    let state = tempfile::Builder::new()
        .prefix("ab")
        .tempdir_in("/tmp")
        .unwrap();
    let d = Dispatcher::with_options(
        cfg,
        s.base.clone(),
        state.path().to_path_buf(),
        env,
        Some("box".into()),
        opts,
    );
    (d, state)
}

/// AB-4316: what the sandbox reads from the worker's environment
/// (`sandbox::prepare_job`). `CARGO_HOME` names the cargo config copied
/// into the job's own, `PI_CODING_AGENT_DIR` the pi models copied into the
/// job's agent directory, `AUTOBAHN_GATEWAY_URL` (from `[gateway] url`) a
/// TCP port the ruleset allows, and `CARGO_TARGET_DIR` (set by dispatch) a
/// tree the worker may write. Each is set in the client's environment or
/// config, not on the struct the sandbox reads.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn an_isolated_job_takes_what_its_sandbox_reads_from_the_environment() {
    let s = setup().await;
    if !linux_sandbox_usable() {
        return;
    }
    let shared = s.tmp.path().join("shared");
    let cargo = shared.join("cargo");
    let pi = shared.join("pi-agent");
    std::fs::create_dir_all(&cargo).unwrap();
    std::fs::create_dir_all(&pi).unwrap();
    std::fs::write(cargo.join("config.toml"), "# cargo-ab4316\n").unwrap();
    std::fs::write(pi.join("models.json"), "{\"pi-ab4316\":1}\n").unwrap();
    let token_file = s.tmp.path().join("gateway-token");
    std::fs::write(&token_file, "gw-token\n").unwrap();
    let probe = script(
        &s,
        "isolated-env.sh",
        r#"{
  cat "$CARGO_HOME/config.toml"
  cat "$PI_CODING_AGENT_DIR/models.json"
  case "$CARGO_HOME" in "$AUTOBAHN_JOB_DIR"/*) echo "cargo home in job dir" ;; esac
  case "$PI_CODING_AGENT_DIR" in "$AUTOBAHN_JOB_DIR"/*) echo "pi dir in job dir" ;; esac
  mkdir -p "$CARGO_TARGET_DIR" && ( : > "$CARGO_TARGET_DIR/built" ) 2>/dev/null && echo "target written"
} > probe.txt
git add probe.txt && git commit -q -m "probe"
printf '## Goal\nprobe\n' > "$AUTOBAHN_HANDOFF_PATH"
"#,
    );
    let mut w = worker(&probe);
    w.env = vec!["CARGO_HOME".into(), "PI_CODING_AGENT_DIR".into()];
    w.gateway = true;
    let cfg = Config {
        gateway: GatewayConfig {
            url: Some("http://127.0.0.1:47316".into()),
            token_file: Some(token_file),
            ..Default::default()
        },
        ..Default::default()
    };
    let extra = [
        ("CARGO_HOME", cargo.display().to_string()),
        ("PI_CODING_AGENT_DIR", pi.display().to_string()),
    ];
    let (d, state_dir) = linux_isolated_with(&s, w, opts(None), cfg, &extra);
    let state = state_dir.path().to_path_buf();
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let spec: serde_json::Value = serde_json::from_slice(
        &std::fs::read(state.join("supervisors").join(&job.id).join("spec.json")).unwrap(),
    )
    .unwrap();
    let ports = &spec["sandbox"]["ruleset"]["tcp_ports"];
    assert!(
        ports
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p.as_u64() == Some(47316)),
        "{ports}"
    );
    let job = d.wait(&job.id, Duration::from_secs(120)).await.unwrap();
    let log = std::fs::read_to_string(state.join("jobs").join(&job.id).join("worker.log"));
    assert_eq!(job.state, JobState::Succeeded, "{:?}\n{log:?}", job.error);
    let probe = git(&s.remote, &["show", "refs/heads/task/web-1:probe.txt"]);
    for want in [
        "# cargo-ab4316",
        "{\"pi-ab4316\":1}",
        "cargo home in job dir",
        "pi dir in job dir",
        "target written",
    ] {
        assert!(probe.contains(want), "{want:?} not in\n{probe}");
    }
}

/// AB-4316: an isolated Claude Code worker. Without `CLAUDE_CODE_OAUTH_TOKEN`
/// in its environment the dispatch is refused; with it, the profile named
/// by `CLAUDE_CONFIG_DIR` in the client's environment is what the job's own
/// config directory links to.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn an_isolated_claude_worker_needs_its_token_and_links_its_profile() {
    let s = setup().await;
    if !linux_sandbox_usable() {
        return;
    }
    let profile = s.tmp.path().join("profile-ab4316");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("settings.json"), "{\"ab4316\":true}\n").unwrap();
    let probe = script(
        &s,
        "isolated-claude.sh",
        r#"{
  cat "$CLAUDE_CONFIG_DIR/settings.json"
  case "$CLAUDE_CONFIG_DIR" in "$AUTOBAHN_JOB_DIR"/*) echo "config dir in job dir" ;; esac
} > probe.txt
git add probe.txt && git commit -q -m "probe"
printf '## Goal\nprobe\n' > "$AUTOBAHN_HANDOFF_PATH"
"#,
    );
    let mut w = worker(&probe);
    w.agent = "claude-code".into();
    w.billing = Billing::Subscription;
    w.env = vec!["CLAUDE_CONFIG_DIR".into()];
    let extra = [("CLAUDE_CONFIG_DIR", profile.display().to_string())];
    let (d, _state) = linux_isolated_with(&s, w.clone(), opts(None), Config::default(), &extra);
    let e = format!(
        "{:#}",
        d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap_err()
    );
    assert!(e.contains("CLAUDE_CODE_OAUTH_TOKEN"), "{e}");
    w.set_env
        .insert("CLAUDE_CODE_OAUTH_TOKEN".into(), "dummy-oauth".into());
    let (d, state_dir) = linux_isolated_with(&s, w, opts(None), Config::default(), &extra);
    let state = state_dir.path().to_path_buf();
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(120)).await.unwrap();
    let log = std::fs::read_to_string(state.join("jobs").join(&job.id).join("worker.log"));
    assert_eq!(job.state, JobState::Succeeded, "{:?}\n{log:?}", job.error);
    let probe = git(&s.remote, &["show", "refs/heads/task/web-1:probe.txt"]);
    for want in ["{\"ab4316\":true}", "config dir in job dir"] {
        assert!(probe.contains(want), "{want:?} not in\n{probe}");
    }
}

/// An isolated dispatch on Linux (AB-2518): the stub worker cannot read a
/// canary credential in its HOME, write outside its job's trees, or
/// connect to a unix listener outside the job directory, the leads' tmux
/// socket included (AB doc `design/lead-sessions-in-tmux`, sections 2 and
/// 10); its gcloud, aws and gh are refused and logged in the job's
/// warnings; its own client answers with no token in its config copy; and
/// the branch is pushed, through the bundle, with the worker's commit and
/// the supervisor's commit of what it left.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn an_isolated_linux_worker_runs_sandboxed_and_still_hands_off() {
    let s = setup().await;
    if !linux_sandbox_usable() {
        return;
    }
    let probe = script(&s, "linux-sandboxed.sh", "");
    let mut w = worker(&probe);
    // Inline, so the copy would carry it if it were not removed.
    w.token = Some(s.token.clone());
    w.token_env = None;
    let (d, state_dir) = linux_isolated(&s, w, opts(None));
    let state = state_dir.path().to_path_buf();
    let outside = s.tmp.path().join("outside.sock");
    let leads = state.join("leads").join("tmux.sock");
    std::fs::create_dir_all(leads.parent().unwrap()).unwrap();
    let l_outside = std::os::unix::net::UnixListener::bind(&outside).unwrap();
    let l_leads = std::os::unix::net::UnixListener::bind(&leads).unwrap();
    let body = LINUX_SANDBOXED
        .replace("@CLIENT@", env!("CARGO_BIN_EXE_autobahn-client"))
        .replace("@TOKEN@", &s.token)
        .replace("@OUTSIDE@", &outside.display().to_string())
        .replace("@LEADS@", &leads.display().to_string());
    script(&s, "linux-sandboxed.sh", &body);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(120)).await.unwrap();
    let log = std::fs::read_to_string(state.join("jobs").join(&job.id).join("worker.log"));
    assert_eq!(job.state, JobState::Succeeded, "{:?}\n{log:?}", job.error);
    let probe = git(&s.remote, &["show", "refs/heads/task/web-1:probe.txt"]);
    for want in [
        "canary denied",
        "state denied",
        "home denied",
        "tmp denied",
        "job dir denied",
        "gcloud exit 126",
        "aws exit 126",
        "gh exit 126",
        "outside: PASS 3 unix socket connect denied",
        "leads: PASS 3 unix socket connect denied",
        "sandbox set: yes",
        "TMPDIR in job dir",
        "prompt says sandbox",
    ] {
        assert!(probe.contains(want), "{want:?} not in\n{probe}");
    }
    assert!(!state.join("written-by-worker").exists());
    // `/proc` is the PID namespace's: the worker's shell and the few
    // processes it started, not this machine's.
    let procs: usize = probe
        .lines()
        .find_map(|l| l.strip_prefix("processes: "))
        .and_then(|n| n.trim().parse().ok())
        .unwrap_or_else(|| panic!("no process count in\n{probe}"));
    assert!((1..20).contains(&procs), "{procs} processes in /proc");
    // Neither listener was reached.
    for l in [&l_outside, &l_leads] {
        l.set_nonblocking(true).unwrap();
        assert!(
            l.accept().is_err(),
            "a listener outside the job was reached"
        );
    }
    // The refusals are in the job's warnings.
    let refused = job
        .warnings
        .iter()
        .find(|w| w.contains("the sandbox refused"))
        .unwrap_or_else(|| panic!("{:?}", job.warnings));
    for cmd in ["gcloud", "aws", "gh"] {
        assert!(refused.contains(cmd), "{refused}");
    }
    // The worker's own client.
    let out = git(&s.remote, &["show", "refs/heads/task/web-1:mcp.out"]);
    let err = git(&s.remote, &["show", "refs/heads/task/web-1:mcp.err"]);
    let reply = |id: u64| -> serde_json::Value {
        out.lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v["id"] == id)
            .unwrap_or_else(|| panic!("no reply {id} in\n{out}\nstderr:\n{err}"))
    };
    assert_eq!(
        reply(1)["result"]["serverInfo"]["name"],
        "autobahn-client",
        "{out}"
    );
    let status = &reply(2)["result"];
    assert_eq!(status["isError"], false, "{status}");
    assert_eq!(
        status["structuredContent"]["items"][0]["id"],
        job.id.as_str(),
        "{status}"
    );
    let workers = &reply(3)["result"]["structuredContent"]["items"];
    assert_eq!(workers[0]["name"], "pi-local", "{workers}");
    assert!(err.contains("exit 0"), "{err}");
    assert!(!err.contains("copy has the token"), "{err}");
    // The supervisor's commit of what the worker left ran under the
    // sandbox and went out through the bundle.
    let files = git(
        &s.remote,
        &["ls-tree", "--name-only", "refs/heads/task/web-1"],
    );
    assert!(files.contains("left.txt"), "{files}");
    // The ruleset is in the job's spec.
    let spec =
        autobahn_client::jobfiles::read_spec(&state.join("supervisors").join(&job.id)).unwrap();
    let sb = spec.sandbox.unwrap();
    assert!(sb.ruleset.is_some() && sb.profile.is_empty());
}

#[cfg(target_os = "linux")]
async fn linux_dispatch_refused(hooks: autobahn_client::dispatch::DispatchHooks, want: &str) {
    let s = setup().await;
    let probe = script(
        &s,
        "w.sh",
        "printf '## Goal\\nx\\n' > \"$AUTOBAHN_HANDOFF_PATH\"",
    );
    let mut o = opts(None);
    o.dispatch_hooks = hooks;
    let usable = linux_sandbox_usable();
    let (d, _) = linux_isolated(&s, worker(&probe), o);
    let err = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap_err();
    let err = format!("{err:#}");
    match usable {
        true => assert!(err.contains(want), "{err}"),
        false => assert!(err.contains("Linux sandbox cannot be set up"), "{err}"),
    }
    let t = s.svc.get_task(&s.admin, "WEB-1").await.unwrap();
    assert_eq!(t.task.lease_holder, None);
    assert_eq!(t.task.state, "ready");
}

/// A dispatch whose self-test fails is refused and the task given back:
/// the test hook allows the canary socket in the self-test's ruleset.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_failing_linux_selftest_refuses_the_dispatch() {
    let hooks = autobahn_client::dispatch::DispatchHooks {
        sandbox_selftest_mutant: Some("allow-canary-socket".into()),
        ..Default::default()
    };
    linux_dispatch_refused(hooks, "probe 3 failed").await;
}

/// On a kernel whose Landlock rejects `RESOLVE_UNIX` (the debug-only
/// mutant of `sandbox-run`), the dispatch is refused naming it.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_kernel_without_resolve_unix_refuses_the_dispatch() {
    let hooks = autobahn_client::dispatch::DispatchHooks {
        sandbox_env: vec![(
            autobahn_client::sandbox_linux::MUTANT_ENV.into(),
            "reject-resolve-unix".into(),
        )],
        ..Default::default()
    };
    linux_dispatch_refused(hooks, "RESOLVE_UNIX").await;
}

/// The automatic-work budget (AB-2514): a dispatch of a subscription-billed
/// worker past the automatic share warns on the job and leaves a notice,
/// and the job still runs; one under the share carries neither.
#[tokio::test]
async fn a_subscription_dispatch_over_the_automatic_share_warns_and_proceeds() {
    use autobahn_client::budget::{FakeUsage, Reading};
    use autobahn_client::config::SubscriptionConfig;

    let s = setup().await;
    let good = script(&s, "good.sh", GOOD);
    let mut w = worker(&good);
    w.billing = Billing::Subscription;
    w.subscription = Some("anthropic".into());
    let cfg = || {
        let mut cfg = Config::default();
        cfg.workers.insert("claude".into(), w.clone());
        cfg.subscriptions
            .insert("anthropic".into(), SubscriptionConfig::default());
        cfg
    };
    let with_usage = |used: f64, resets_at_ms: Option<i64>| {
        let mut o = opts(None);
        o.dispatch_hooks.fake_usage = Some(FakeUsage(Arc::new(move |_, _| {
            Ok(Reading {
                used_percent: used,
                resets_at_ms,
                source: None,
            })
        })));
        o
    };
    let notices = || autobahn_client::leads::read_notices(&s.tmp.path().join("state"));

    // Over the default share (0.5): a warning and a notice, and the job runs.
    let d = dispatcher_cfg(&s, cfg(), with_usage(80.0, None));
    let job = d.dispatch("WEB-1", "claude", &s.repo).await.unwrap();
    assert!(
        job.warnings
            .iter()
            .any(|w| w.contains("weekly quota is spent")
                && w.contains("draws on the share reserved for interactive use")),
        "{:?}",
        job.warnings
    );
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert!(
        notices()
            .iter()
            .any(|n| n.kind == "budget-anthropic-spent" && n.message.contains("spent")),
        "{:?}",
        notices()
    );

    // Under the share (a fresh dispatcher, so no cached reading): no budget
    // warning, and the notice clears.
    let d = dispatcher_cfg(&s, cfg(), with_usage(10.0, None));
    let job = d.dispatch("WEB-2", "claude", &s.repo).await.unwrap();
    assert_eq!(but_argv(&job.warnings), Vec::<&String>::new());
    assert!(notices().is_empty(), "{:?}", notices());
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);

    // AB-3628: the warning names which limit applies. A quarter into the
    // week, 20% used is ahead of the paced limit (12.5%), the share not
    // spent; 100% an hour before the reset is the burn window's allowance
    // spent.
    let week = autobahn_client::budget::WINDOW_MS;
    let hour = 3_600_000;
    let at = |used: f64, remaining_ms: i64| {
        let mut o = opts(None);
        o.dispatch_hooks.fake_usage = Some(FakeUsage(Arc::new(move |_, _| {
            Ok(Reading {
                used_percent: used,
                resets_at_ms: Some(chrono::Utc::now().timestamp_millis() + remaining_ms),
                source: None,
            })
        })));
        o
    };
    for (n, used, remaining, says, how, not_how, kind) in [
        (
            3,
            20.0,
            3 * week / 4,
            "paced limit",
            "spends the automatic share ahead of its pace",
            "reserved for interactive use",
            "budget-anthropic-paced",
        ),
        (
            4,
            100.0,
            hour,
            "burn window open",
            "draws on the share reserved for interactive use",
            "ahead of its pace",
            "budget-anthropic-burn-spent",
        ),
    ] {
        s.svc
            .create_task(
                &s.admin,
                NewTask {
                    project: "WEB".into(),
                    title: format!("Budget task {n}"),
                    body: "Create feature.txt.".into(),
                    state: Some(TaskState::Ready),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let d = dispatcher_cfg(&s, cfg(), at(used, remaining));
        let job = d
            .dispatch(&format!("WEB-{n}"), "claude", &s.repo)
            .await
            .unwrap();
        assert!(
            job.warnings
                .iter()
                .any(|w| w.contains(says) && w.contains(how) && !w.contains(not_how)),
            "{:?}",
            job.warnings
        );
        assert!(
            notices()
                .iter()
                .any(|n| n.kind == kind && n.expires_ms.is_some()),
            "{:?}",
            notices()
        );
        let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
        assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    }
}

/// AB-3693: a dispatch of a subscription-billed worker whose budget cannot
/// be read warns on the job, naming the cause, and the job runs. (The
/// leads loop's unattended launches are refused instead; see the leads
/// tests.)
#[tokio::test]
async fn a_dispatch_on_an_unreadable_budget_warns_and_proceeds() {
    use autobahn_client::budget::FakeUsage;
    use autobahn_client::config::SubscriptionConfig;

    let s = setup().await;
    let good = script(&s, "good.sh", GOOD);
    let mut w = worker(&good);
    w.billing = Billing::Subscription;
    w.subscription = Some("anthropic".into());
    let mut cfg = Config::default();
    cfg.workers.insert("claude".into(), w);
    cfg.subscriptions.insert(
        "anthropic".into(),
        SubscriptionConfig {
            automatic_share: Some(0.5),
            ..Default::default()
        },
    );
    let mut o = opts(None);
    o.dispatch_hooks.fake_usage = Some(FakeUsage(Arc::new(|_, _| {
        anyhow::bail!("reading /p/.credentials.json: no such file")
    })));
    let d = dispatcher_cfg(&s, cfg, o);
    let job = d.dispatch("WEB-1", "claude", &s.repo).await.unwrap();
    assert!(
        job.warnings.iter().any(|w| w.contains("could not be read")
            && w.contains("no such file")
            && w.contains("this job runs anyway")),
        "{:?}",
        job.warnings
    );
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
}

/// A writer the test's log lines go to.
#[derive(Clone, Default)]
struct LogBuf(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for LogBuf {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuf {
    type Writer = Self;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// A config with the `billing = "api"` workers `names`, each running
/// `script` with a claude stream-json trajectory on stdout and backed by
/// subscription anthropic's credit ($100, cycle day 14).
fn credit_cfg(script: &Path, names: &[&str]) -> Config {
    use autobahn_client::config::{ApiCreditConfig, SubscriptionConfig};
    let mut w = worker(script);
    w.agent = "claude-code".into();
    w.trajectory_format = Some("claude-stream-json".into());
    w.trajectory_stdout = true;
    w.billing = Billing::Api;
    w.api_credit = Some("anthropic".into());
    let mut cfg = Config {
        allow_api_billing: true,
        ..Default::default()
    };
    for n in names {
        cfg.workers.insert((*n).into(), w.clone());
    }
    cfg.subscriptions.insert(
        "anthropic".into(),
        SubscriptionConfig {
            api_credit: Some(ApiCreditConfig {
                grant_usd: 100.0,
                cycle_day: 14,
                ..Default::default()
            }),
            ..Default::default()
        },
    );
    cfg
}

/// Options whose cost endpoint reports $10 spent, refreshed now: before
/// any job of the test ends, so every job's own cost counts on top.
fn credit_opts() -> Options {
    use autobahn_client::credit::{CostReading, FakeCredit};
    let now = chrono::Utc::now().timestamp_millis();
    let mut o = opts(None);
    o.dispatch_hooks.fake_credit = Some(FakeCredit(Arc::new(move |_, _| {
        Ok(CostReading {
            spent_usd: 10.0,
            refreshed_at_ms: Some(now),
        })
    })));
    o
}

/// gc's options for a sweep 25 hours from now with every retention at a day.
fn gc_a_day_later() -> autobahn_client::gc::Options {
    let day = Duration::from_secs(86_400);
    autobahn_client::gc::Options {
        dry_run: false,
        now_ms: autobahn_client::jobfiles::now_ms() + 25 * 3_600_000,
        worktree_retention: day,
        job_dir_retention: day,
        uploaded_retention: day,
        build_dirs: vec![],
        measure_kept: false,
    }
}

/// Sweep the state directory as gc would 25 hours from now with every
/// retention at a day, and check that job `id`'s directory is gone.
async fn sweep_job_away(s: &Setup, id: &str) {
    let layout = autobahn_client::jobfiles::Layout::new(&s.tmp.path().join("state"));
    let o = gc_a_day_later();
    let t0 = std::time::Instant::now();
    while layout.job_dir(id).exists() && t0.elapsed() < Duration::from_secs(10) {
        autobahn_client::gc::sweep(&layout, &o).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!layout.job_dir(id).exists(), "gc kept job {id}");
}

/// A stream-json result line, with `is_error` and `total_cost_usd`.
fn result_line(is_error: bool, result: &str, cost: f64) -> String {
    format!(
        "printf '%s\\n' '{{\"type\":\"result\",\"is_error\":{is_error},\"result\":\"{result}\",\
         \"total_cost_usd\":{cost}}}'\n"
    )
}

/// AB-3041, AB-3275: a job on the credit's key whose agent ended on the
/// API's "credit balance is too low" error exhausts the credit for the
/// rest of the cycle, though the (lagging) cost reading shows credit
/// left; and it still does once gc has removed the job's directory, from
/// the credit's ledger.
#[tokio::test]
async fn a_credit_too_low_error_refuses_the_next_dispatch_after_gc() {
    let s = setup().await;
    let body = format!(
        "{}{GOOD}",
        result_line(true, "Credit balance is too low", 0.0)
    );
    let sh = script(&s, "too-low.sh", &body);
    let d = dispatcher_cfg(&s, credit_cfg(&sh, &["api"]), credit_opts());
    let job = d.dispatch("WEB-1", "api", &s.repo).await.unwrap();
    d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    sweep_job_away(&s, &job.id).await;
    let e = d.dispatch("WEB-2", "api", &s.repo).await.unwrap_err();
    let msg = format!("{e:#}");
    assert!(msg.contains("credit balance is too low"), "{msg}");
}

/// AB-3041: the cost a credit-backed job reported counts against the credit
/// after gc has removed its directory, and it counts for every worker on
/// the credit, not only the one that ran it.
#[tokio::test]
async fn a_jobs_cost_spends_the_credit_for_every_worker_after_gc() {
    let s = setup().await;
    let body = format!("{}{GOOD}", result_line(false, "done", 95.0));
    let sh = script(&s, "costly.sh", &body);
    let d = dispatcher_cfg(&s, credit_cfg(&sh, &["api-1", "api-2"]), credit_opts());
    let job = d.dispatch("WEB-1", "api-1", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    sweep_job_away(&s, &job.id).await;
    for w in ["api-2", "api-1"] {
        let e = d.dispatch("WEB-2", w, &s.repo).await.unwrap_err();
        let msg = format!("{e:#}");
        assert!(
            msg.contains("is exhausted") && msg.contains("$-5.00"),
            "{msg}"
        );
    }
}

/// AB-3041: only the agent's own terminal error exhausts the credit. A
/// successful job that read a file quoting the error (a tool_result), whose
/// model wrote it in a reply, and whose stderr carries it leaves the credit
/// as it was.
#[tokio::test]
async fn a_job_that_only_quotes_the_credit_error_leaves_the_credit() {
    let s = setup().await;
    let quoted = r#"printf '%s\n' '{"type":"user","message":{"role":"user","content":[{"type":"tool_result","content":"- A job that got the API credit balance is too low error"}]}}'
printf '%s\n' '{"type":"assistant","message":{"model":"claude-opus-5-5","content":[{"type":"text","text":"The changelog says: credit balance is too low."}]}}'
echo 'Credit balance too low' >&2
"#;
    let body = format!("{quoted}{}{GOOD}", result_line(false, "done", 1.0));
    let sh = script(&s, "quotes.sh", &body);
    let d = dispatcher_cfg(&s, credit_cfg(&sh, &["api"]), credit_opts());
    let job = d.dispatch("WEB-1", "api", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let job = d.dispatch("WEB-2", "api", &s.repo).await.unwrap();
    assert_eq!(but_argv(&job.warnings), Vec::<&String>::new());
    d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
}

/// AB-4295: a failed job whose worker's error result only quotes the
/// credit error, in its `errors` array or in the `result` of an error
/// subtype whose `is_error` is not true, has that text in its job error but
/// leaves the credit, both in the entry its supervisor writes to the ledger
/// and when the guard reads the job from its directory.
#[tokio::test]
async fn a_failed_job_whose_error_text_quotes_the_credit_error_leaves_the_credit() {
    let quote = "CHANGELOG.md:302: the credit balance is too low error";
    for line in [
        format!(
            r#"{{"type":"result","subtype":"error_during_execution","is_error":true,"errors":["Error: Shell command failed: {quote}"]}}"#
        ),
        format!(
            r#"{{"type":"result","subtype":"error_during_execution","is_error":false,"result":"Error: Shell command failed: {quote}"}}"#
        ),
    ] {
        let s = setup().await;
        let state = s.tmp.path().join("state");
        let sh = script(
            &s,
            "quotes.sh",
            &format!("printf '%s\\n' '{line}'\nexit 1\n"),
        );
        let d = dispatcher_cfg(&s, credit_cfg(&sh, &["api"]), credit_opts());
        let job = d.dispatch("WEB-1", "api", &s.repo).await.unwrap();
        let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
        assert_eq!(job.state, JobState::Failed, "{line}");
        let error = job.error.clone().unwrap_or_default();
        assert!(error.contains(quote), "{error}");
        let t0 = std::time::Instant::now();
        let entry = loop {
            let ledger = autobahn_client::credit::read_ledger(&state, "anthropic").unwrap();
            if let Some(e) = ledger.into_iter().find(|e| e.job == job.id) {
                break e;
            }
            assert!(t0.elapsed() < Duration::from_secs(10), "no ledger entry");
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert!(!entry.too_low, "{line}");
        let job2 = d.dispatch("WEB-2", "api", &s.repo).await.unwrap();
        assert_eq!(but_argv(&job2.warnings), Vec::<&String>::new());
        d.wait(&job2.id, Duration::from_secs(30)).await.unwrap();
        std::fs::remove_file(autobahn_client::credit::ledger_path(&state, "anthropic")).unwrap();
        let job3 = d.dispatch("WEB-1", "api", &s.repo).await.unwrap();
        assert_eq!(but_argv(&job3.warnings), Vec::<&String>::new());
        d.wait(&job3.id, Duration::from_secs(30)).await.unwrap();
    }
}

/// AB-3041: a credit ledger that cannot be parsed refuses the dispatch: the
/// guard fails closed on its own records as on the reading.
#[tokio::test]
async fn an_unreadable_credit_ledger_refuses_the_dispatch() {
    let s = setup().await;
    let sh = script(&s, "good.sh", GOOD);
    let state = s.tmp.path().join("state");
    let p = autobahn_client::credit::ledger_path(&state, "anthropic");
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, "not json").unwrap();
    let d = dispatcher_cfg(&s, credit_cfg(&sh, &["api"]), credit_opts());
    let e = d.dispatch("WEB-1", "api", &s.repo).await.unwrap_err();
    let msg = format!("{e:#}");
    assert!(
        msg.contains("could not be read") && msg.contains("credit ledger"),
        "{msg}"
    );
}

/// Run one job of credit-backed worker `api` on `script` to its end, wait
/// for its supervisor to write its entry to the credit's ledger, then
/// remove the ledger, so the guard reads the job from its directory alone.
/// Returns the job's id and its control directory.
async fn credit_job_without_ledger(
    s: &Setup,
    d: &Arc<Dispatcher>,
    task: &str,
) -> (String, std::path::PathBuf) {
    let state = s.tmp.path().join("state");
    let job = d.dispatch(task, "api", &s.repo).await.unwrap();
    d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    let t0 = std::time::Instant::now();
    loop {
        let ledger = autobahn_client::credit::read_ledger(&state, "anthropic").unwrap();
        if ledger.iter().any(|e| e.job == job.id) {
            break;
        }
        assert!(t0.elapsed() < Duration::from_secs(10), "no ledger entry");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    std::fs::remove_file(autobahn_client::credit::ledger_path(&state, "anthropic")).unwrap();
    let ctl = autobahn_client::jobfiles::Layout::new(&state).ctl(&job.id);
    (job.id, ctl)
}

/// AB-3983: an ended job of a worker the credit backs now counts against
/// the credit though its spec names no credit (it was dispatched before
/// AB-3041, or before its worker got `api_credit`) and the ledger has no
/// entry for it.
#[tokio::test]
async fn a_backed_workers_job_whose_spec_names_no_credit_spends_the_credit() {
    let s = setup().await;
    let body = format!("{}{GOOD}", result_line(false, "done", 95.0));
    let sh = script(&s, "costly.sh", &body);
    let d = dispatcher_cfg(&s, credit_cfg(&sh, &["api"]), credit_opts());
    let (_, ctl) = credit_job_without_ledger(&s, &d, "WEB-1").await;
    let mut spec = autobahn_client::jobfiles::read_spec(&ctl).unwrap();
    spec.api_credit = None;
    autobahn_client::jobfiles::write_spec(&ctl, &spec).unwrap();
    let e = d.dispatch("WEB-2", "api", &s.repo).await.unwrap_err();
    let msg = format!("{e:#}");
    assert!(
        msg.contains("is exhausted") && msg.contains("$-5.00"),
        "{msg}"
    );
}

/// AB-3983: an ended job whose spec names no credit, of a worker the credit
/// backs now, does not count when the worker ran it on a subscription: its
/// notional cost spent no credit.
#[tokio::test]
async fn a_backed_workers_subscription_job_leaves_the_credit() {
    let s = setup().await;
    let body = format!("{}{GOOD}", result_line(false, "done", 95.0));
    let sh = script(&s, "costly.sh", &body);
    let d = dispatcher_cfg(&s, credit_cfg(&sh, &["api"]), credit_opts());
    let (_, ctl) = credit_job_without_ledger(&s, &d, "WEB-1").await;
    let mut spec = autobahn_client::jobfiles::read_spec(&ctl).unwrap();
    spec.api_credit = None;
    autobahn_client::jobfiles::write_spec(&ctl, &spec).unwrap();
    let mut st = autobahn_client::jobfiles::read_state(&ctl).unwrap();
    st.job.billing = Billing::Subscription;
    autobahn_client::jobfiles::write_state(&ctl, &mut st, false).unwrap();
    let job = d.dispatch("WEB-2", "api", &s.repo).await.unwrap();
    d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
}

/// AB-3983: an ended API-billed job whose spec names no credit, of a worker
/// the credit does not back, does not count against the credit.
#[tokio::test]
async fn an_unbacked_workers_job_whose_spec_names_no_credit_leaves_the_credit() {
    let s = setup().await;
    let body = format!("{}{GOOD}", result_line(false, "done", 95.0));
    let sh = script(&s, "costly.sh", &body);
    let d = dispatcher_cfg(&s, credit_cfg(&sh, &["api"]), credit_opts());
    let (_, ctl) = credit_job_without_ledger(&s, &d, "WEB-1").await;
    let mut spec = autobahn_client::jobfiles::read_spec(&ctl).unwrap();
    spec.api_credit = None;
    autobahn_client::jobfiles::write_spec(&ctl, &spec).unwrap();
    let mut st = autobahn_client::jobfiles::read_state(&ctl).unwrap();
    st.job.worker = "gone".into();
    autobahn_client::jobfiles::write_state(&ctl, &mut st, false).unwrap();
    let job = d.dispatch("WEB-2", "api", &s.repo).await.unwrap();
    d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
}

/// AB-3041, AB-3983: the spec of a credit-backed worker's ended job that
/// cannot be read, with no ledger entry for the job, refuses the dispatch:
/// its cost and credit error are not known.
#[tokio::test]
async fn an_unreadable_spec_of_a_backed_workers_job_refuses_the_dispatch() {
    let s = setup().await;
    let body = format!("{}{GOOD}", result_line(false, "done", 1.0));
    let sh = script(&s, "good.sh", &body);
    let d = dispatcher_cfg(&s, credit_cfg(&sh, &["api"]), credit_opts());
    let (id, ctl) = credit_job_without_ledger(&s, &d, "WEB-1").await;
    std::fs::write(ctl.join(autobahn_client::jobfiles::SPEC_FILE), "not json").unwrap();
    let e = d.dispatch("WEB-2", "api", &s.repo).await.unwrap_err();
    let msg = format!("{e:#}");
    assert!(
        msg.contains(&format!("reading the record of job {id}")) && msg.contains("api"),
        "{msg}"
    );
}

/// AB-3041, AB-3983: a failed job whose error says the credit balance is
/// too low exhausts the credit, though nothing in its trajectory says so.
#[tokio::test]
async fn a_failed_jobs_credit_too_low_error_exhausts_the_credit() {
    let s = setup().await;
    let body = format!("{}{GOOD}", result_line(false, "done", 0.0));
    let sh = script(&s, "good.sh", &body);
    let d = dispatcher_cfg(&s, credit_cfg(&sh, &["api"]), credit_opts());
    let (_, ctl) = credit_job_without_ledger(&s, &d, "WEB-1").await;
    let mut st = autobahn_client::jobfiles::read_state(&ctl).unwrap();
    st.job.state = JobState::Failed;
    st.job.error = Some("Your credit balance is too low to access the Anthropic API.".into());
    autobahn_client::jobfiles::write_state(&ctl, &mut st, false).unwrap();
    let e = d.dispatch("WEB-2", "api", &s.repo).await.unwrap_err();
    let msg = format!("{e:#}");
    assert!(msg.contains("credit balance is too low"), "{msg}");
}

/// AB-3041, AB-3983: gc keeps an ended credit-backed job whose ledger entry
/// it cannot write, so the job's cost stays counted; once the write works,
/// gc writes the entry and removes the job.
#[cfg(unix)]
#[tokio::test]
async fn gc_keeps_a_job_whose_ledger_entry_cannot_be_written() {
    use std::os::unix::fs::PermissionsExt;
    let s = setup().await;
    let body = format!("{}{GOOD}", result_line(false, "done", 95.0));
    let sh = script(&s, "costly.sh", &body);
    let d = dispatcher_cfg(&s, credit_cfg(&sh, &["api"]), credit_opts());
    let (id, _) = credit_job_without_ledger(&s, &d, "WEB-1").await;
    let state = s.tmp.path().join("state");
    let dir = autobahn_client::credit::ledger_path(&state, "anthropic")
        .parent()
        .unwrap()
        .to_path_buf();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    if std::fs::write(dir.join("probe"), "").is_ok() {
        // Root ignores the mode, so the write cannot be made to fail.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        eprintln!("skipped: the ledger's directory stays writable");
        return;
    }
    let layout = autobahn_client::jobfiles::Layout::new(&state);
    let o = gc_a_day_later();
    let mut report = autobahn_client::gc::sweep(&layout, &o).await;
    while report.busy {
        tokio::time::sleep(Duration::from_millis(50)).await;
        report = autobahn_client::gc::sweep(&layout, &o).await;
    }
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        report
            .kept()
            .any(|i| i.job == id && i.reason.contains("ledger entry could not be written")),
        "{}",
        report.render()
    );
    assert!(layout.job_dir(&id).exists());
    sweep_job_away(&s, &id).await;
    let ledger = autobahn_client::credit::read_ledger(&state, "anthropic").unwrap();
    assert!(ledger.iter().any(|e| e.job == id), "{ledger:?}");
}

/// AB-3041: the API-credit guard. A `billing = "api"` worker whose
/// `api_credit` pool is exhausted or unreadable is refused before the
/// claim, with the error naming the explicit override; with
/// `allow_over_credit` the job runs and the override is a job warning;
/// with credit left it runs unwarned.
#[tokio::test]
async fn an_api_worker_on_a_spent_credit_is_refused_without_the_override() {
    use autobahn_client::config::{ApiCreditConfig, SubscriptionConfig};
    use autobahn_client::credit::{CostReading, FakeCredit};

    let s = setup().await;
    let good = script(&s, "good.sh", GOOD);
    let now = chrono::Utc::now().timestamp_millis();
    let reading = move |spent_usd: f64| CostReading {
        spent_usd,
        refreshed_at_ms: Some(now),
    };
    let mut w = worker(&good);
    w.billing = Billing::Api;
    w.api_credit = Some("anthropic".into());
    let cfg = |allow_over_credit: bool| {
        let mut cfg = Config {
            allow_api_billing: true,
            ..Default::default()
        };
        cfg.workers.insert("api".into(), w.clone());
        cfg.subscriptions.insert(
            "anthropic".into(),
            SubscriptionConfig {
                api_credit: Some(ApiCreditConfig {
                    grant_usd: 100.0,
                    cycle_day: 14,
                    allow_over_credit,
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        cfg
    };
    let with_spend = |spent_usd: f64| {
        let mut o = opts(None);
        o.dispatch_hooks.fake_credit =
            Some(FakeCredit(Arc::new(move |_, _| Ok(reading(spent_usd)))));
        o
    };

    // Exhausted: refused, and the error names the override key.
    let d = dispatcher_cfg(&s, cfg(false), with_spend(100.0));
    let e = d.dispatch("WEB-1", "api", &s.repo).await.unwrap_err();
    let msg = format!("{e:#}");
    assert!(
        msg.contains("is exhausted") && msg.contains("allow_over_credit = true"),
        "{msg}"
    );
    // Refused before the claim: the task is as it was, and no job exists.
    let t = s.svc.get_task(&s.admin, "WEB-1").await.unwrap();
    assert_eq!(t.task.state, "ready");
    assert_eq!(t.task.lease_holder, None);
    assert!(!t.history.iter().any(|e| e.kind == "task_claimed"));
    let layout = autobahn_client::jobfiles::Layout::new(&s.tmp.path().join("state"));
    assert!(layout.job_ids().is_empty(), "{:?}", layout.job_ids());

    // Unreadable: the guard fails closed, unlike the weekly budget's
    // warning (AB-3693).
    let mut o = opts(None);
    o.dispatch_hooks.fake_credit = Some(FakeCredit(Arc::new(|_, _| {
        anyhow::bail!("the cost endpoint is unreachable")
    })));
    let d = dispatcher_cfg(&s, cfg(false), o);
    let e = d.dispatch("WEB-1", "api", &s.repo).await.unwrap_err();
    let msg = format!("{e:#}");
    assert!(
        msg.contains("could not be read") && msg.contains("allow_over_credit = true"),
        "{msg}"
    );

    // The explicit override: the job runs, and the override is a warning
    // on the job and a line in the dispatch log.
    let d = dispatcher_cfg(&s, cfg(true), with_spend(100.0));
    let buf = LogBuf::default();
    let log = tracing::Dispatch::new(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(buf.clone())
            .finish(),
    );
    let job = {
        use tracing::instrument::WithSubscriber;
        d.dispatch("WEB-1", "api", &s.repo)
            .with_subscriber(log)
            .await
            .unwrap()
    };
    let logged = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
    assert!(
        logged.contains("dispatching WEB-1 to worker api")
            && logged.contains("allow_over_credit is set"),
        "{logged}"
    );
    assert!(
        job.warnings.iter().any(|w| w.contains("is exhausted")
            && w.contains("allow_over_credit is set")
            && w.contains("bill money past the credit")),
        "{:?}",
        job.warnings
    );
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);

    // Credit left: no credit warning, and the job runs.
    let d = dispatcher_cfg(&s, cfg(false), with_spend(10.0));
    let job = d.dispatch("WEB-2", "api", &s.repo).await.unwrap();
    assert_eq!(but_argv(&job.warnings), Vec::<&String>::new());
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
}

/// AB-3126: an unattended lead dispatches only workers on the subscription
/// it was launched under or local ones. A worker on another subscription is
/// refused, before the claim, with an error naming both; a local worker
/// runs; the same cross-subscription dispatch from another caller warns on
/// the job and runs.
#[tokio::test]
async fn an_unattended_lead_is_refused_a_worker_on_another_subscription() {
    use autobahn_client::config::SubscriptionConfig;

    let s = setup().await;
    let good = script(&s, "good.sh", GOOD);
    let mut other = worker(&good);
    other.billing = Billing::Subscription;
    other.subscription = Some("account-b".into());
    let cfg = || {
        let mut cfg = Config::default();
        cfg.workers.insert("claude-b".into(), other.clone());
        cfg.workers.insert("pi-local".into(), worker(&good));
        for n in ["account-a", "account-b"] {
            cfg.subscriptions
                .insert(n.into(), SubscriptionConfig::default());
        }
        cfg.leads.subscription = Some("account-a".into());
        cfg
    };
    let lead = dispatcher_env(
        &s,
        cfg(),
        opts(None),
        &[
            ("AUTOBAHN_LEAD_UNATTENDED", "1"),
            ("AUTOBAHN_LEAD_SESSION", "lead-session-1"),
            ("AUTOBAHN_LEAD_SUBSCRIPTION", "account-a"),
        ],
    );

    let e = lead
        .dispatch("WEB-1", "claude-b", &s.repo)
        .await
        .unwrap_err();
    let msg = format!("{e:#}");
    assert!(
        msg.contains("unattended lead")
            && msg.contains("\"account-b\"")
            && msg.contains("\"account-a\""),
        "{msg}"
    );
    // Refused before the claim: the task is as it was, and no job exists.
    let t = s.svc.get_task(&s.admin, "WEB-1").await.unwrap();
    assert_eq!(t.task.state, "ready");
    assert_eq!(t.task.lease_holder, None);
    assert!(!t.history.iter().any(|e| e.kind == "task_claimed"));
    let layout = autobahn_client::jobfiles::Layout::new(&s.tmp.path().join("state"));
    assert!(layout.job_ids().is_empty(), "{:?}", layout.job_ids());

    // A local worker runs, for the same lead.
    let job = lead.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    assert!(
        !job.warnings.iter().any(|w| w.contains("AB-3126")),
        "{:?}",
        job.warnings
    );
    let job = lead.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);

    // Another caller: a warning on the job naming both, and it runs.
    let owner = dispatcher_cfg(&s, cfg(), opts(None));
    let job = owner.dispatch("WEB-2", "claude-b", &s.repo).await.unwrap();
    assert!(
        job.warnings.iter().any(|w| w.contains("\"account-b\"")
            && w.contains("\"account-a\"")
            && w.contains("runs anyway")),
        "{:?}",
        job.warnings
    );
    let job = owner.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert!(
        job.warnings.iter().any(|w| w.contains("AB-3126")),
        "the warning stays on the job: {:?}",
        job.warnings
    );
}

/// A dispatch-style claim's agent: the lease's session id is the job's id.
fn dead_job_agent(job: &str) -> autobahn_server::model::AgentInfo {
    autobahn_server::model::AgentInfo {
        agent: "pi".into(),
        model: Some("qwen3-coder".into()),
        session_id: Some(job.into()),
        machine: None,
    }
}

/// The attempt a job's supervisor uploads when its worker fails.
fn dead_job_attempt(s: &Setup, job: &str) -> autobahn_server::model::NewAttempt {
    autobahn_server::model::NewAttempt {
        task: "WEB-1".into(),
        agent: dead_job_agent(job),
        worker: Some("pi-local".into()),
        outcome: autobahn_server::model::AttemptOutcome::Failed,
        error: Some("worker exited with exit status: 3".into()),
        base_commit: git(&s.repo, &["rev-parse", "HEAD"]),
        code: None,
        handoff_id: None,
        duration_ms: None,
        prompt: "p".into(),
        prompt_sources: vec![],
        prompt_template: None,
        prompt_template_version: None,
        trajectory: None,
        trajectory_format: None,
        diff: None,
        usage: None,
        job_id: Some(job.into()),
        served_models: None,
        agent_session_id: None,
        sibling_refs: None,
        default_branch_commit: None,
        delivered_memories: vec![],
        memory_arm: None,
        memory_fetch_status: None,
        idempotency_key: None,
    }
}

/// Leave WEB-1 leased by job `job` of `s.admin`, with a failed attempt
/// recorded and the release skipped — what AB-3995's stalled tasks looked
/// like. Returns the attempt id.
async fn stage_dead_lease(s: &Setup, job: &str) -> String {
    s.svc
        .claim_task(&s.admin, "WEB-1", Some(60), Some(&dead_job_agent(job)))
        .await
        .unwrap();
    // The failure handoff the job wrote before its skipped release.
    s.svc
        .write_handoff(
            &s.admin,
            "WEB-1",
            &autobahn_server::model::NewHandoff {
                body:
                    "## Goal\nCreate feature.txt.\n## Left to do\nfinish the failure handoff work\n"
                        .into(),
                code: None,
                agent: Some(dead_job_agent(job)),
            },
        )
        .await
        .unwrap();
    s.svc
        .record_attempt(&s.admin, &dead_job_attempt(s, job))
        .await
        .unwrap()
        .id
}

/// AB-3995: a lease whose holding job recorded a failed attempt protects
/// nothing. A new dispatch breaks it and runs at once, from the failure
/// handoff; the history shows the break naming the lease and the attempt.
#[tokio::test]
async fn a_dispatch_breaks_the_lease_of_a_job_with_a_failed_attempt() {
    let s = setup().await;
    let dead = "6b000001-77-1-deadbeef";
    let attempt = stage_dead_lease(&s, dead).await;

    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    assert!(
        job.warnings
            .iter()
            .any(|w| w.contains("took the lease over from failed job")
                && w.contains(dead)
                && w.contains(&attempt)),
        "{:?}",
        job.warnings
    );
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);

    // The new job ran from the failure handoff.
    let prompt = std::fs::read_to_string(job.log.parent().unwrap().join("prompt.txt")).unwrap();
    assert!(
        prompt.contains("finish the failure handoff work"),
        "{prompt}"
    );

    // The history shows the lease broken, naming the dead job and its
    // failed attempt, before the new claim.
    let detail = s.svc.get_task(&s.admin, "WEB-1").await.unwrap();
    let kinds: Vec<&str> = detail.history.iter().map(|e| e.kind.as_str()).collect();
    let broke = kinds.iter().position(|k| *k == "lease_broken").unwrap();
    let reclaim = kinds.iter().rposition(|k| *k == "task_claimed").unwrap();
    assert!(broke < reclaim, "{kinds:?}");
    let e = &detail.history[broke];
    assert_eq!(e.data["job"], dead);
    assert_eq!(e.data["attempt_id"], attempt);
    // The job released it into review as usual.
    assert_eq!(detail.task.state, "review");
    assert_eq!(detail.task.lease_holder, None);
}

/// A holder with no terminal attempt may be alive and mid-upload: the
/// dispatch is refused exactly as before, and a succeeded attempt (a job
/// still releasing into review) does not make the lease breakable either.
#[tokio::test]
async fn a_dispatch_leaves_the_lease_of_a_job_without_a_failed_attempt() {
    let s = setup().await;
    let dead = "6b000001-77-1-deadbeef";
    s.svc
        .claim_task(&s.admin, "WEB-1", Some(60), Some(&dead_job_agent(dead)))
        .await
        .unwrap();

    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    let err = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap_err();
    assert!(
        format!("{err:#}").contains("is leased by root; it can be dispatched once released"),
        "{err:#}"
    );
    assert!(d.jobs().await.is_empty());

    // A succeeded attempt does not qualify: only a failed one does.
    let mut attempt = dead_job_attempt(&s, dead);
    attempt.outcome = autobahn_server::model::AttemptOutcome::Succeeded;
    attempt.error = None;
    s.svc.record_attempt(&s.admin, &attempt).await.unwrap();
    let err = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap_err();
    assert!(
        format!("{err:#}").contains("can be dispatched once released"),
        "{err:#}"
    );
    let t = s.svc.resolve_task(&s.admin, "WEB-1").await.unwrap();
    assert_eq!(t.lease_holder.as_deref(), Some("root"));
}

/// Two dispatches racing for one dead lease: exactly one wins; the other
/// gets the normal "already has a job" refusal from the task lock.
#[tokio::test]
async fn concurrent_dispatches_break_a_dead_lease_exactly_once() {
    let s = setup().await;
    let dead = "6b000001-77-1-deadbeef";
    stage_dead_lease(&s, dead).await;

    let slow = script(&s, "slow.sh", "exec sleep 30");
    let d = dispatcher(&s, vec![("pi-local", worker(&slow))]);
    let d2 = dispatcher(&s, vec![("pi-local", worker(&slow))]);
    let (a, b) = tokio::join!(
        d.dispatch("WEB-1", "pi-local", &s.repo),
        d2.dispatch("WEB-1", "pi-local", &s.repo)
    );
    assert_eq!(
        a.is_ok() as u8 + b.is_ok() as u8,
        1,
        "exactly one dispatch wins: {a:?} / {b:?}"
    );
    let err = match (&a, &b) {
        (Err(e), _) => e,
        (_, Err(e)) => e,
        _ => unreachable!(),
    };
    assert!(format!("{err:#}").contains("already has a"), "{err:#}");
    let detail = s.svc.get_task(&s.admin, "WEB-1").await.unwrap();
    assert_eq!(
        detail
            .history
            .iter()
            .filter(|e| e.kind == "lease_broken")
            .count(),
        1
    );
    // Both dispatchers share the state directory, so either cancels the
    // winner's job.
    let winner = a.or(b).unwrap();
    d.cancel(&winner.id).await.unwrap();
}

/// A task claimed from `review` by the dead job goes back to `review` when
/// the job over its broken lease fails too, assigned, as it would after the
/// lease's expiry: the dispatch takes the dead job's origin, not the
/// `in_progress` it read, as the state to give the task back to.
#[tokio::test]
async fn a_failed_job_over_a_broken_lease_returns_a_review_task_to_review() {
    let s = setup().await;
    s.svc
        .claim_task(&s.admin, "WEB-1", None, None)
        .await
        .unwrap();
    s.svc
        .release_task(
            &s.admin,
            "WEB-1",
            Some(autobahn_server::model::TaskState::Review),
            None,
            None,
            false,
        )
        .await
        .unwrap();
    let dead = "6b000001-77-1-deadbeef";
    stage_dead_lease(&s, dead).await;

    let bad = script(&s, "bad.sh", "echo 'compiler exploded'\nexit 3");
    let d = dispatcher(&s, vec![("pi-local", worker(&bad))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Failed);
    let t = s.svc.resolve_task(&s.admin, "WEB-1").await.unwrap();
    assert_eq!(t.state, "review");
    assert!(t.assignee.is_some(), "{t:?}");
    assert_eq!(t.lease_holder, None);
}

/// An unsandboxed worker that points its tree's `.git` at another clone of
/// the same remote, on the job's branch (AB-4850): the finish commit checks
/// the tree first, so it commits nothing in that clone and pushes nothing,
/// the job fails saying its files are kept in the worktree, and the
/// attempt gets no diff, since the tree failed its check.
#[tokio::test]
async fn a_tree_whose_git_names_another_clone_gets_no_finish_commit_there() {
    let s = setup().await;
    s.svc.set_training_opt_in("acme", true).await.unwrap();
    let decoy = s.tmp.path().join("decoy");
    let body = format!(
        "echo work > work.txt\n\
         printf '## Done\\nx\\n' > \"$AUTOBAHN_HANDOFF_PATH\"\n\
         b=$(git symbolic-ref --short HEAD)\n\
         git clone --quiet \"$(git remote get-url origin)\" {d}\n\
         git -C {d} checkout --quiet -b \"$b\"\n\
         echo DECOY-ONLY > {d}/decoy.txt\n\
         printf 'gitdir: %s/.git\\n' {d} > .git",
        d = decoy.display()
    );
    let w = script(&s, "redirect.sh", &body);
    let d = dispatcher(&s, vec![("pi-local", worker(&w))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(300)).await.unwrap();
    assert_eq!(job.state, JobState::Failed, "{job:?}");
    let err = job.error.as_deref().unwrap_or("");
    assert!(err.contains("failed its check"), "{err}");
    assert!(
        err.contains("nothing was committed or pushed")
            && err.contains("the worker's files are kept"),
        "{err}"
    );
    assert!(job.code.is_none(), "{:?}", job.code);
    // The clone's branch did not move, and its file is still uncommitted.
    assert_eq!(
        git(&decoy, &["rev-parse", "HEAD"]),
        git(&decoy, &["rev-parse", "origin/main"])
    );
    let st = git(&decoy, &["status", "--porcelain"]);
    assert!(st.contains("?? decoy.txt"), "{st}");
    // Nothing reached the remote.
    let subjects = git(&s.remote, &["log", "--all", "--format=%s"]);
    assert!(!subjects.contains("worker output"), "{subjects}");
    // The worker's files are kept, and the job says that its build output
    // was not searched, as gc runs no git in a tree that fails its check.
    assert!(job.worktree.join("work.txt").exists());
    assert!(
        job.warnings
            .iter()
            .any(|w| w.contains("was not searched or removed")),
        "{:?}",
        job.warnings
    );
    // The attempt has no diff: the tree failed its check, so none was read,
    // through the clone or otherwise. Read through the clone, it would show
    // `work.txt`, as the clone starts at the same commit.
    let stored = s.svc.training_attempts().await.unwrap();
    assert_eq!(stored.len(), 1);
    let diff = stored[0].diff.as_deref().unwrap_or("");
    assert!(diff.is_empty(), "{diff}");
}

/// The job end removes a sandboxed job's cargo build output from its kept
/// clone, with gc's git run under the job's sandbox (AB-4850). Without the
/// sandbox no git runs in the clone, and `target/` would stay.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test(flavor = "multi_thread")]
async fn the_job_end_removes_a_sandboxed_clones_build_output() {
    let s = setup().await;
    let body = r#"
mkdir -p target/debug
printf 'Signature: 8a477f597d28d172789f06886806bc55\n' > target/CACHEDIR.TAG
echo obj > target/debug/obj
echo work > work.txt
printf '## Goal
probe
' > "$AUTOBAHN_HANDOFF_PATH"
exit 3
"#;
    let probe = script(&s, "build-output.sh", body);
    let Some((d, state)) = sandboxed(&s, &probe) else {
        return;
    };
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(300)).await.unwrap();
    assert_eq!(job.state, JobState::Failed, "{:?}", job.error);
    let wt = state.path().join("jobs").join(&job.id).join("worktree");
    assert!(wt.join("work.txt").exists(), "the worktree was not kept");
    assert!(
        !wt.join("target").exists(),
        "the job end left the build output: {:?}",
        job.warnings
    );
}

/// gc removes a sandboxed job's kept clone once its retention is over and
/// the remote holds its work: rule 5's check asks the remote, with git in
/// the clone under the job's sandbox (AB-4850). Without the sandbox no git
/// runs in the clone, its work is unknown, and it would be kept for ever.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test(flavor = "multi_thread")]
async fn gc_removes_a_pushed_sandboxed_clone_after_its_retention() {
    let s = setup().await;
    let body = r#"
echo work > work.txt
printf '## Goal
probe
' > "$AUTOBAHN_HANDOFF_PATH"
exit 3
"#;
    let probe = script(&s, "pushed.sh", body);
    let Some((d, state)) = sandboxed(&s, &probe) else {
        return;
    };
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(300)).await.unwrap();
    assert_eq!(job.state, JobState::Failed, "{:?}", job.error);
    let code = job.code.clone().expect("the job's work was pushed");
    assert_eq!(
        git(&s.remote, &["rev-parse", code.branch.as_deref().unwrap()]),
        code.commit
    );
    let layout = autobahn_client::jobfiles::Layout::new(state.path());
    let wt = layout.job_dir(&job.id).join("worktree");
    assert!(wt.join(".git").is_dir(), "not an own clone");
    let o = gc_a_day_later();
    let r = autobahn_client::gc::sweep(&layout, &o).await;
    assert!(!wt.exists(), "gc kept the pushed clone: {r:?}");
}

/// gc keeps a sandboxed job's own clone whose HEAD is pushed while another
/// branch in it, or a stash, is on no remote: both go with the clone when
/// it is removed (AB-4850). Each alone keeps it, and both do; with neither
/// it is removed.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test(flavor = "multi_thread")]
async fn gc_keeps_a_sandboxed_clone_with_an_unpushed_branch_or_a_stash() {
    let s = setup().await;
    let body = r#"
echo work > work.txt
printf '## Goal
probe
' > "$AUTOBAHN_HANDOFF_PATH"
exit 3
"#;
    let probe = script(&s, "unpushed-refs.sh", body);
    let Some((d, state)) = sandboxed(&s, &probe) else {
        return;
    };
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(300)).await.unwrap();
    assert_eq!(job.state, JobState::Failed, "{:?}", job.error);
    assert!(job.code.is_some(), "the job's work was not pushed");
    let layout = autobahn_client::jobfiles::Layout::new(state.path());
    let wt = layout.job_dir(&job.id).join("worktree");
    assert!(wt.join(".git").is_dir(), "not an own clone");
    let head = git(&wt, &["rev-parse", "HEAD"]);
    // A second branch with a commit of its own, made without moving HEAD.
    let tree = git(&wt, &["rev-parse", "HEAD^{tree}"]);
    let extra = git(&wt, &["commit-tree", "-p", &head, "-m", "extra", &tree]);
    let stash = || {
        std::fs::write(wt.join("stashed.txt"), "x\n").unwrap();
        git(&wt, &["stash", "push", "-u", "-q", "-m", "kept"]);
    };
    let o = gc_a_day_later();
    let kept = async |what: &str| {
        let r = autobahn_client::gc::sweep(&layout, &o).await;
        assert!(wt.exists(), "gc removed a clone with {what}: {r:?}");
    };
    git(&wt, &["branch", "extra", &extra]);
    kept("an unpushed branch").await;
    git(&wt, &["branch", "-D", "extra"]);
    stash();
    kept("a stash").await;
    git(&wt, &["branch", "extra", &extra]);
    kept("an unpushed branch and a stash").await;
    git(&wt, &["branch", "-D", "extra"]);
    git(&wt, &["update-ref", "-d", "refs/stash"]);
    // Refs that git skips and still exits 0: a truncated branch and stash,
    // and a directory it cannot open.
    let refs = wt.join(".git/refs");
    for name in ["heads/extra", "stash"] {
        std::fs::write(refs.join(name), &extra[..20]).unwrap();
        kept(&format!("a truncated refs/{name}")).await;
        std::fs::remove_file(refs.join(name)).unwrap();
    }
    git(&wt, &["branch", "sub/extra", &extra]);
    let mode = |m| {
        use std::os::unix::fs::PermissionsExt;
        let p = std::fs::Permissions::from_mode(m);
        std::fs::set_permissions(refs.join("heads/sub"), p).unwrap();
    };
    mode(0o000);
    let spec =
        autobahn_client::jobfiles::read_spec(&state.path().join("supervisors").join(&job.id))
            .unwrap();
    let work = autobahn_client::gc::check_work(&wt, Some(&spec), false).await;
    kept("an unreadable directory of branches").await;
    mode(0o755);
    assert!(
        matches!(work, autobahn_client::gc::Work::Unknown(_)),
        "{work:?}"
    );
    git(&wt, &["branch", "-D", "sub/extra"]);
    assert_eq!(git(&wt, &["rev-parse", "HEAD"]), head);
    let r = autobahn_client::gc::sweep(&layout, &o).await;
    assert!(!wt.exists(), "gc kept the pushed clone: {r:?}");
}

/// Make `common` a repository that registered `wt` as its linked worktree
/// `worktree`, as `git worktree add` leaves it, and point `wt/.git` at it.
fn register_in_decoy(wt: &Path, common: &Path) {
    let head = git(wt, &["rev-parse", "HEAD"]);
    git(
        common.parent().unwrap(),
        &["init", "-q", common.to_str().unwrap()],
    );
    let reg = common.join(".git/worktrees/worktree");
    std::fs::create_dir_all(&reg).unwrap();
    std::fs::write(
        reg.join("gitdir"),
        format!("{}\n", wt.join(".git").display()),
    )
    .unwrap();
    std::fs::write(reg.join("commondir"), "../..\n").unwrap();
    std::fs::write(reg.join("HEAD"), format!("{head}\n")).unwrap();
    std::fs::write(wt.join(".git"), format!("gitdir: {}\n", reg.display())).unwrap();
}

/// gc checks an unsandboxed job's linked worktree against the shared
/// repository of the job's spec (AB-4850): a tree whose `.git` names
/// another repository that registered it is refused, and no git runs
/// there. With no spec, a repository inside the job's own directory is
/// refused.
#[tokio::test]
async fn gc_checks_a_linked_worktree_against_its_shared_repository() {
    use autobahn_client::gc::{Work, unpushed_work};
    let s = setup().await;
    let w = script(
        &s,
        "kept.sh",
        "echo work > work.txt\nprintf '## Done\\nx\\n' > \"$AUTOBAHN_HANDOFF_PATH\"\nexit 3",
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&w))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(300)).await.unwrap();
    assert_eq!(job.state, JobState::Failed, "{job:?}");
    let state = s.tmp.path().join("state");
    let spec =
        autobahn_client::jobfiles::read_spec(&state.join("supervisors").join(&job.id)).unwrap();
    assert!(spec.sandbox.is_none());
    let wt = job.worktree.clone();
    // The tree as dispatch made it passes.
    assert!(
        !matches!(unpushed_work(&wt, Some(&spec)).await, Work::Unknown(_)),
        "the job's own tree failed its check"
    );
    let original = std::fs::read_to_string(wt.join(".git")).unwrap();
    // A repository outside the job's directory.
    register_in_decoy(&wt, &s.tmp.path().join("decoy"));
    match unpushed_work(&wt, Some(&spec)).await {
        Work::Unknown(e) => assert!(e.contains("which is not in"), "{e}"),
        w => panic!("gc ran git through another repository: {w:?}"),
    }
    // One inside the job's directory, with no spec.
    std::fs::write(wt.join(".git"), &original).unwrap();
    register_in_decoy(&wt, &wt.parent().unwrap().join("decoy"));
    match unpushed_work(&wt, None).await {
        Work::Unknown(e) => assert!(e.contains("inside the job's own directory"), "{e}"),
        w => panic!("gc ran git through the job's own repository: {w:?}"),
    }
}

/// Recovery of a sandboxed `no_push` job whose worker moved HEAD runs no
/// network git command in the job's own clone, whose config the worker
/// can write (AB-4850): the push check says the job pushed nothing
/// without asking the remote. The worker set `remote.origin.uploadpack` to
/// a command that leaves a marker; `ls-remote` in the clone outside the
/// sandbox runs it. Recovery reaches the push check only after a finish
/// error: the worker leaves a `.git/commondir`, so finish refuses the
/// tree, the supervisor dies after that error, and the test removes the
/// file before recovery runs.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn recovery_of_a_sandboxed_no_push_job_lists_no_remote_from_its_clone() {
    let s = setup().await;
    if !linux_sandbox_usable() {
        return;
    }
    let mark = s.tmp.path().join("upload-pack-ran");
    let body = format!(
        "echo work > work.txt\n\
         git add work.txt\n\
         git -c user.name=t -c user.email=t@example.com commit -q -m work\n\
         git config remote.origin.uploadpack 'touch {m}; git-upload-pack'\n\
         echo . > .git/commondir\n\
         exit 0",
        m = mark.display()
    );
    let probe = script(&s, "uploadpack.sh", &body);
    let mut o = opts(None);
    o.hooks.exit_after = Some("after_finish_error".into());
    let (d, state) = linux_isolated(&s, worker(&probe), o);
    let r = d
        .dispatch_opts(
            "WEB-1",
            "pi-local",
            &s.repo,
            JobOptions {
                no_push: true,
                ..Default::default()
            },
        )
        .await;
    let id = match r {
        Ok(j) => j.id,
        Err(_) => {
            let ids: Vec<String> = std::fs::read_dir(state.path().join("supervisors"))
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().to_string())
                .filter(|n| !n.starts_with('.'))
                .collect();
            assert_eq!(ids.len(), 1, "{ids:?}");
            ids[0].clone()
        }
    };
    let ctl = state.path().join("supervisors").join(&id);
    let exited = ctl.join("hook-exited-after_finish_error");
    let lock = ctl.join("supervisor.lock");
    let t0 = std::time::Instant::now();
    while !(exited.exists()
        && autobahn_client::procs::try_lock_existing(&lock)
            .unwrap()
            .is_some())
    {
        assert!(
            t0.elapsed() < Duration::from_secs(300),
            "the supervisor did not die after its finish error"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let wt = state.path().join("jobs").join(&id).join("worktree");
    assert!(wt.join(".git").is_dir(), "not an own clone");
    std::fs::remove_file(wt.join(".git/commondir")).unwrap();
    let job = d.wait(&id, Duration::from_secs(300)).await.unwrap();
    assert_eq!(job.phase.as_deref(), Some("done"), "{job:?}");
    assert_ne!(
        git(&wt, &["rev-parse", "HEAD"]),
        git(&s.repo, &["rev-parse", "main"]),
        "the worker's commit is not there"
    );
    // Recovery reached the push check: its handoff says nothing was pushed.
    let hs = s.svc.list_handoffs(&s.admin, "WEB-1", 1).await.unwrap();
    let body = &hs[0].body;
    assert!(body.contains("had not pushed the work"), "{body}");
    assert!(
        !mark.exists(),
        "recovery ran git's upload-pack from the clone's config"
    );
    // The setup reaches the marker: `ls-remote` in the clone runs it.
    git(&wt, &["ls-remote", "origin"]);
    assert!(mark.exists(), "the clone's uploadpack was not set");
}

/// Branch cleanup's detach in a sandboxed job's clone runs under the job's
/// sandbox (AB-2546, AB-4850). The worker made the clone's `.git/logs/HEAD`
/// a link to a file outside the job; `update-ref` outside the sandbox
/// appends the reflog line to that file, and under it nothing is written
/// there.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test(flavor = "multi_thread")]
async fn the_sandboxed_detach_writes_no_reflog_outside_the_job() {
    let s = setup().await;
    let outside = s.tmp.path().join("outside-reflog");
    std::fs::write(&outside, "").unwrap();
    let body = r#"
echo work > work.txt
printf '## Goal
probe
' > "$AUTOBAHN_HANDOFF_PATH"
exit 3
"#;
    let probe = script(&s, "detach.sh", body);
    let Some((d, state)) = sandboxed(&s, &probe) else {
        return;
    };
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(300)).await.unwrap();
    assert_eq!(job.state, JobState::Failed, "{:?}", job.error);
    let wt = state.path().join("jobs").join(&job.id).join("worktree");
    let spec =
        autobahn_client::jobfiles::read_spec(&state.path().join("supervisors").join(&job.id))
            .unwrap();
    let sb = spec.sandbox.as_ref().unwrap();
    let logs = wt.join(".git/logs/HEAD");
    let _ = std::fs::remove_file(&logs);
    std::fs::create_dir_all(logs.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&outside, &logs).unwrap();
    let branch = git(&wt, &["symbolic-ref", "--short", "HEAD"]);
    let tip = git(&wt, &["rev-parse", "HEAD"]);
    let common = s.repo.join(".git");
    let _ = autobahn_client::git::detach_job_head(&wt, &common, Some(sb), &branch, &tip).await;
    assert_eq!(
        std::fs::read_to_string(&outside).unwrap(),
        "",
        "the sandboxed detach wrote outside the job"
    );
    // The setup reaches the file: plain `update-ref` appends to it.
    git(&wt, &["update-ref", "--no-deref", "HEAD", &tip]);
    assert!(
        !std::fs::read_to_string(&outside).unwrap().is_empty(),
        "plain update-ref did not follow the link"
    );
}

/// AB-4316: the client.toml keys the supervisor acts on reach the job's
/// spec.json from text read by `Config::load`. The other tests here build
/// the `Config` and `WorkerConfig` structs, which skips the parser; the
/// paper the audit follows (arXiv 2610.02001, Section 4) found a section
/// dropped that way. `[host]` is left out: its memory keys start a systemd
/// scope (`tests/interrupt.rs` reads one through the binary).
#[tokio::test]
async fn client_toml_keys_the_supervisor_reads_reach_spec_json() {
    let s = setup().await;
    let slow = script(&s, "slow-config.sh", "exec sleep 30");
    let token_file = s.tmp.path().join("gateway-token");
    std::fs::write(&token_file, "gw-token\n").unwrap();
    let path = s.tmp.path().join("client.toml");
    std::fs::write(
        &path,
        format!(
            r#"
autobahn_mcp_servers = ["top"]
allow_api_billing = true

[subscriptions.anthropic.api_credit]
grant_usd = 100
cycle_day = 14
reserve_usd = 0

[workers.pi-local]
agent = "pi"
model = "qwen3-coder"
billing = "api"
api_credit = "anthropic"
headless = true
command = ["sh", {slow:?}, "{{prompt}}"]
token_env = "WORKER_TOKEN"
max_minutes = 3
idle_timeout_minutes = 2
result_grace_seconds = 9
trajectory_format = "claude-stream-json"
trajectory_stdout = true
gateway = true
autobahn_mcp_servers = ["own"]

[gateway]
url = "http://127.0.0.1:9"
token_file = {token_file:?}

[gc]
build_dirs = ["out"]

[push]
urls = ["https://push.test/r.git"]
ssh_commands = ["ssh -o X=1"]
receive_packs = ["git-receive-pack"]

[sweep]
keep = ["keep-ab4316"]
engines = ["engine-ab4316"]

[leads]
tmux = "/opt/tmux-ab4316"
"#,
            slow = slow.display().to_string(),
            token_file = token_file.display().to_string(),
        ),
    )
    .unwrap();
    let cfg = Config::load(&path).unwrap();
    let d = dispatcher_cfg(&s, cfg, credit_opts());
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let spec: serde_json::Value = serde_json::from_slice(
        &std::fs::read(
            s.tmp
                .path()
                .join("state/supervisors")
                .join(&job.id)
                .join("spec.json"),
        )
        .unwrap(),
    )
    .unwrap();
    d.cancel(&job.id).await.unwrap();
    assert_eq!(spec["timeout_ms"], 3 * 60_000, "{spec}");
    assert_eq!(spec["idle_timeout_ms"], 2 * 60_000, "{spec}");
    assert_eq!(spec["result_grace_ms"], 9_000, "{spec}");
    assert_eq!(spec["autobahn_mcp_servers"], serde_json::json!(["own"]));
    assert_eq!(spec["api_credit"], "anthropic", "{spec}");
    assert_eq!(spec["gateway"]["url"], "http://127.0.0.1:9", "{spec}");
    assert_eq!(
        spec["gateway"]["token_file"],
        token_file.display().to_string()
    );
    assert_eq!(spec["build_dirs"], serde_json::json!(["out"]));
    assert_eq!(
        spec["push"],
        serde_json::json!({
            "urls": ["https://push.test/r.git"],
            "ssh_commands": ["ssh -o X=1"],
            "receive_packs": ["git-receive-pack"],
        })
    );
    assert_eq!(
        spec["sweep"],
        serde_json::json!({"keep": ["keep-ab4316"], "engines": ["engine-ab4316"]})
    );
    assert_eq!(spec["leads_tmux"], "/opt/tmux-ab4316", "{spec}");
    let w = &spec["worker_config"];
    assert_eq!(w["trajectory_format"], "claude-stream-json", "{spec}");
    assert_eq!(w["trajectory_stdout"], true, "{spec}");
    assert_eq!(w["timeout_minutes"], 3, "{spec}");
}

/// [`record_handoff`] with `code.branch` set.
async fn record_handoff_on(s: &Setup, repo: &str, branch: &str, commit: &str) -> String {
    let (_, latest) = s
        .svc
        .claim_task_with_handoff(&s.admin, "WEB-1", None, None)
        .await
        .unwrap();
    let h = s
        .svc
        .write_handoff(
            &s.admin,
            "WEB-1",
            &autobahn_types::NewHandoff {
                body: latest.map_or("## Goal\nx\n".into(), |h| h.body),
                code: Some(autobahn_types::CodeRef {
                    repo: repo.to_string(),
                    branch: Some(branch.to_string()),
                    commit: commit.to_string(),
                }),
                agent: None,
            },
        )
        .await
        .unwrap();
    s.svc
        .release_task(&s.admin, "WEB-1", None, None, None, false)
        .await
        .unwrap();
    h.id
}

/// Commit a new file `name` in `dir` and return the commit.
fn commit_file(dir: &Path, name: &str) -> String {
    std::fs::write(dir.join(name), format!("{name}\n")).unwrap();
    git(dir, &["add", name]);
    git(dir, &["commit", "--quiet", "-m", name]);
    git(dir, &["rev-parse", "HEAD"])
}

/// A clone of the remote somewhere else, as another person's checkout.
fn other_clone(s: &Setup) -> PathBuf {
    let p = s.tmp.path().join("elsewhere");
    git(
        s.tmp.path(),
        &[
            "clone",
            "--quiet",
            s.remote.to_str().unwrap(),
            p.to_str().unwrap(),
        ],
    );
    git(&p, &["config", "user.name", "bob"]);
    git(&p, &["config", "user.email", "bob@example.com"]);
    p
}

/// Make branch `task/web-1` on the remote with a commit, squash-merge it
/// into main from another checkout and delete it there, as a merged pull
/// request does. This checkout keeps its remote-tracking ref. Returns the
/// branch's commit.
fn squash_merged_and_deleted(s: &Setup) -> String {
    git(&s.repo, &["checkout", "--quiet", "-b", "task/web-1"]);
    let c = commit_file(&s.repo, "merged.txt");
    git(&s.repo, &["push", "--quiet", "origin", "task/web-1"]);
    git(&s.repo, &["checkout", "--quiet", "main"]);
    let o = other_clone(s);
    git(&o, &["merge", "--quiet", "--squash", "origin/task/web-1"]);
    git(&o, &["commit", "--quiet", "-m", "squash"]);
    git(&o, &["push", "--quiet", "origin", "main"]);
    git(&o, &["push", "--quiet", "origin", "--delete", "task/web-1"]);
    assert_eq!(git(&s.remote, &["branch", "--list", "task/web-1"]), "");
    c
}

/// The job's warnings that name `commit`.
fn naming<'a>(job: &'a Job, commit: &str) -> Vec<&'a String> {
    job.warnings.iter().filter(|w| w.contains(commit)).collect()
}

/// A handoff naming the project's repository and a commit pushed only to
/// another repository, whose history shares nothing with the project's, is
/// refused before the worker runs, naming the handoff, the commit and the
/// repository; so is a commit in no repository here (AB-4705).
#[tokio::test]
async fn a_handoff_commit_pushed_only_to_another_repository_is_refused() {
    let s = setup().await;
    set_project_repo(&s, &s.remote).await;
    let head = git(&s.repo, &["rev-parse", "HEAD"]);
    let remote = s.remote.to_str().unwrap();
    let other = bare(&s, "other.git");
    git(&s.repo, &["checkout", "--quiet", "--orphan", "elsewhere"]);
    let foreign = commit_file(&s.repo, "other.txt");
    git(
        &s.repo,
        &["push", "--quiet", other.to_str().unwrap(), "elsewhere:main"],
    );
    git(&s.repo, &["checkout", "--quiet", "main"]);
    let handoff = record_handoff(&s, remote, &foreign).await;
    let marker = s.tmp.path().join("worker-ran");
    let w = script(
        &s,
        "marker.sh",
        &format!("touch {}\n{GOOD}", marker.display()),
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&w))]);
    let err = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap_err();
    let msg = format!("{err:#}");
    for want in [handoff.as_str(), foreign.as_str(), remote] {
        assert!(msg.contains(want), "{want:?} not in {msg}");
    }
    let mut phrases = vec![
        "which is on no branch of",
        "and shares no history with any of them, so it was not pushed there; dispatch would \
         push another repository's history to",
        "If the commit does belong in",
        "also from review or blocked, and dispatch again",
    ];
    phrases.extend(FIX_PHRASES);
    assert_reads_whole(&msg, &phrases);
    assert!(!marker.exists(), "the worker ran");
    assert_eq!(git(&s.remote, &["branch", "--list", "task/*"]), "");
    let task = s.svc.get_task(&s.admin, "WEB-1").await.unwrap();
    assert_eq!(task.task.state, "ready");
    assert_eq!(task.task.lease_holder, None);

    let gone = "0123456789abcdef0123456789abcdef01234567";
    let handoff = record_handoff(&s, remote, gone).await;
    let err = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap_err();
    let msg = format!("{err:#}");
    for want in [handoff.as_str(), gone, remote, "push it to a branch of"] {
        assert!(msg.contains(want), "{want:?} not in {msg}");
    }
    assert_reads_whole(&msg, FIX_PHRASES);
    assert!(!marker.exists(), "the worker ran");

    record_handoff(&s, remote, &head).await;
    assert_dispatches_from_corrected(&s, &d, &head).await;
}

/// A handoff commit on no branch of its repository whose history meets the
/// repository's cannot be told from a branch deleted after a squash merge
/// from this checkout, or force-pushed before this checkout saw it, so it
/// dispatches with a warning naming the handoff, the commit and the
/// repository (AB-4705).
#[tokio::test]
async fn a_handoff_commit_on_no_branch_of_its_repository_gets_a_warning() {
    let s = setup().await;
    set_project_repo(&s, &s.remote).await;
    let remote = s.remote.to_str().unwrap();
    git(&s.repo, &["checkout", "--quiet", "-b", "side"]);
    let local = commit_file(&s.repo, "local.txt");
    git(&s.repo, &["checkout", "--quiet", "main"]);
    let handoff = record_handoff(&s, remote, &local).await;
    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert_eq!(job.base_commit, local);
    let job = d.job(&job.id).await.unwrap();
    let found = naming(&job, &local);
    assert_eq!(found.len(), 1, "{:?}", job.warnings);
    let w = found[0];
    assert!(w.contains(&handoff) && w.contains(remote), "{w}");
    let stop = format!(
        "the job pushes that history to {remote}. If so, stop this job with cancel_job {} (or \
         wait until it ends), then record a corrected one",
        job.id
    );
    let mut phrases = vec![
        "1 of its commits are on none; that is expected when its branch was deleted after a \
         squash merge or force-pushed",
        stop.as_str(),
        "also from review or blocked, and dispatch again",
    ];
    phrases.extend(FIX_PHRASES);
    assert_reads_whole(w, &phrases);
}

/// A handoff whose branch was squash-merged and deleted on the remote
/// dispatches from its commit with a warning; before AB-4705 the fetch of
/// the deleted branch failed. While this checkout has the branch's
/// remote-tracking ref, the warning names it. Once the branch is deleted
/// from this checkout too, the warning does not.
#[tokio::test]
async fn a_handoff_on_a_branch_deleted_after_a_squash_merge_dispatches() {
    let s = setup().await;
    set_project_repo(&s, &s.remote).await;
    let remote = s.remote.to_str().unwrap();
    let merged = squash_merged_and_deleted(&s);
    record_handoff_on(&s, remote, "task/web-1", &merged).await;
    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert_eq!(job.base_commit, merged);
    let job = d.job(&job.id).await.unwrap();
    let found = naming(&job, &merged);
    assert_eq!(found.len(), 1, "{:?}", job.warnings);
    let seen = "(it is on refs/remotes/origin/task/web-1, whose branch origin no longer has)";
    assert!(found[0].contains(seen), "{}", found[0]);

    // The job pushed task/web-1 again; delete it from this checkout, which
    // takes the remote-tracking ref and its reflog with it.
    let pushed = job.code.clone().expect("the job's code").commit;
    git(
        &s.repo,
        &["push", "--quiet", "origin", "--delete", "task/web-1"],
    );
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert_eq!(job.base_commit, pushed);
    let job = d.job(&job.id).await.unwrap();
    let found = naming(&job, &pushed);
    assert_eq!(found.len(), 1, "{:?}", job.warnings);
    assert!(!found[0].contains("it is on refs/"), "{}", found[0]);
}

/// A handoff whose branch was force-pushed away from its commit after this
/// checkout fetched a descendant of it dispatches from the commit with a
/// warning that names the reflog of the branch's remote-tracking ref,
/// which shows the commit was there (AB-4705).
#[tokio::test]
async fn a_handoff_on_a_force_pushed_branch_dispatches() {
    let s = setup().await;
    set_project_repo(&s, &s.remote).await;
    let remote = s.remote.to_str().unwrap();
    git(&s.repo, &["checkout", "--quiet", "-b", "task/web-1"]);
    let before = commit_file(&s.repo, "before.txt");
    commit_file(&s.repo, "later.txt");
    git(&s.repo, &["push", "--quiet", "origin", "task/web-1"]);
    git(&s.repo, &["checkout", "--quiet", "main"]);
    let o = other_clone(&s);
    git(&o, &["checkout", "--quiet", "-B", "task/web-1", "main"]);
    commit_file(&o, "after.txt");
    git(&o, &["push", "--quiet", "--force", "origin", "task/web-1"]);
    let handoff = record_handoff_on(&s, remote, "task/web-1", &before).await;
    let slow = script(&s, "slow.sh", "echo started\nexec sleep 30");
    let d = dispatcher(&s, vec![("pi-local", worker(&slow))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.job(&job.id).await.unwrap();
    assert_eq!(job.base_commit, before);
    let found = naming(&job, &before);
    assert_eq!(found.len(), 1, "{:?}", job.warnings);
    assert!(found[0].contains(&handoff), "{}", found[0]);
    let seen = "(the reflog of refs/remotes/origin/task/web-1 has it, so task/web-1 was moved \
                away from it)";
    assert!(found[0].contains(seen), "{}", found[0]);
    d.cancel(&job.id).await.unwrap();
}

/// A `no_push` job pushes nothing, so a handoff commit that is on no branch
/// of its repository and shares no history with it is not refused
/// (AB-4705).
#[tokio::test]
async fn a_no_push_job_is_not_refused_for_an_unpushed_handoff_commit() {
    let s = setup().await;
    let before = remote_refs(&s);
    git(&s.repo, &["checkout", "--quiet", "--orphan", "elsewhere"]);
    let foreign = commit_file(&s.repo, "other.txt");
    git(&s.repo, &["checkout", "--quiet", "main"]);
    record_handoff(&s, s.remote.to_str().unwrap(), &foreign).await;
    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    let job = d
        .dispatch_opts(
            "WEB-1",
            "pi-local",
            &s.repo,
            JobOptions {
                no_push: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert_eq!(job.base_commit, foreign);
    assert!(naming(&job, &foreign).is_empty(), "{:?}", job.warnings);
    assert_eq!(remote_refs(&s), before, "a ref was pushed");
}

/// A `no_push` job from a commit only in this checkout, whose history
/// meets the repository's, gets no warning either: the warning is about
/// what the job would push (AB-4705).
#[tokio::test]
async fn a_no_push_job_gets_no_warning_for_an_unpushed_handoff_commit() {
    let s = setup().await;
    git(&s.repo, &["checkout", "--quiet", "-b", "side"]);
    let local = commit_file(&s.repo, "local.txt");
    git(&s.repo, &["checkout", "--quiet", "main"]);
    record_handoff(&s, s.remote.to_str().unwrap(), &local).await;
    let slow = script(&s, "slow.sh", "echo started\nexec sleep 30");
    let d = dispatcher(&s, vec![("pi-local", worker(&slow))]);
    let job = d
        .dispatch_opts(
            "WEB-1",
            "pi-local",
            &s.repo,
            JobOptions {
                no_push: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let job = d.job(&job.id).await.unwrap();
    assert_eq!(job.base_commit, local);
    assert!(naming(&job, &local).is_empty(), "{:?}", job.warnings);
    d.cancel(&job.id).await.unwrap();
}

/// A sandboxed job is checked as any other, before its sandbox exists: a
/// handoff on a branch deleted after a squash merge dispatches with the
/// warning, and one whose commit shares no history with the repository is
/// refused (AB-4705).
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test(flavor = "multi_thread")]
async fn a_sandboxed_job_gets_the_handoff_commit_check() {
    let s = setup().await;
    set_project_repo(&s, &s.remote).await;
    let remote = s.remote.to_str().unwrap();
    let body = r#"
echo feature > feature.txt
git add feature.txt
git -c user.name=t -c user.email=t@example.com commit -q -m feature
printf '## Goal
probe
' > "$AUTOBAHN_HANDOFF_PATH"
"#;
    let probe = script(&s, "probe.sh", body);
    let Some((d, _state)) = sandboxed(&s, &probe) else {
        return;
    };
    let merged = squash_merged_and_deleted(&s);
    record_handoff_on(&s, remote, "task/web-1", &merged).await;
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(180)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert_eq!(job.base_commit, merged);
    let job = d.job(&job.id).await.unwrap();
    assert_eq!(naming(&job, &merged).len(), 1, "{:?}", job.warnings);

    git(&s.repo, &["checkout", "--quiet", "--orphan", "elsewhere"]);
    let foreign = commit_file(&s.repo, "other.txt");
    git(&s.repo, &["checkout", "--quiet", "main"]);
    let handoff = record_handoff(&s, remote, &foreign).await;
    let err = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap_err();
    let msg = format!("{err:#}");
    for want in [
        handoff.as_str(),
        foreign.as_str(),
        remote,
        "shares no history",
    ] {
        assert!(msg.contains(want), "{want:?} not in {msg}");
    }
}

/// Point `origin` of this checkout at `other`, push `from` to branch `to`
/// there and fetch it, then point `origin` back at the project's remote: a
/// remote-tracking ref and a reflog entry from another repository.
fn fetched_from_another_repository(s: &Setup, other: &Path, from: &str, to: &str) {
    let project = s.remote.to_str().unwrap();
    git(
        &s.repo,
        &["remote", "set-url", "origin", other.to_str().unwrap()],
    );
    git(
        &s.repo,
        &["push", "--quiet", "origin", &format!("{from}:{to}")],
    );
    git(&s.repo, &["fetch", "--quiet", "origin"]);
    git(&s.repo, &["remote", "set-url", "origin", project]);
}

/// A remote-tracking ref or a reflog entry is not proof that a commit was
/// pushed: `origin` may have pointed at another repository when it was
/// fetched. A commit that shares no history with a live branch is refused
/// although this checkout has it on `refs/remotes/origin/x`, and again
/// once the project has an `x` and only the ref's reflog has it (AB-4705).
#[tokio::test]
async fn a_stale_ref_from_another_repository_is_not_proof() {
    let s = setup().await;
    set_project_repo(&s, &s.remote).await;
    let remote = s.remote.to_str().unwrap();
    let other = bare(&s, "other.git");
    git(&s.repo, &["checkout", "--quiet", "--orphan", "elsewhere"]);
    let foreign = commit_file(&s.repo, "other.txt");
    git(&s.repo, &["checkout", "--quiet", "main"]);
    fetched_from_another_repository(&s, &other, "elsewhere", "x");
    assert_eq!(
        git(&s.repo, &["rev-parse", "refs/remotes/origin/x"]),
        foreign
    );
    let marker = s.tmp.path().join("worker-ran");
    let w = script(
        &s,
        "marker.sh",
        &format!("touch {}\n{GOOD}", marker.display()),
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&w))]);

    let handoff = record_handoff(&s, remote, &foreign).await;
    let err = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap_err();
    let msg = format!("{err:#}");
    for want in [handoff.as_str(), foreign.as_str(), "shares no history"] {
        assert!(msg.contains(want), "{want:?} not in {msg}");
    }

    git(&s.repo, &["push", "--quiet", "origin", "main:x"]);
    let handoff = record_handoff_on(&s, remote, "x", &foreign).await;
    let err = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap_err();
    let msg = format!("{err:#}");
    for want in [handoff.as_str(), foreign.as_str(), "shares no history"] {
        assert!(msg.contains(want), "{want:?} not in {msg}");
    }
    let logged = git(
        &s.repo,
        &[
            "log",
            "--walk-reflogs",
            "--format=%H",
            "refs/remotes/origin/x",
        ],
    );
    assert!(logged.contains(&foreign), "{logged}");
    assert!(!marker.exists(), "the worker ran");
    let refs = git(&s.remote, &["for-each-ref", "--format=%(objectname)"]);
    assert!(!refs.contains(&foreign), "{refs}");
}

/// A commit only in this checkout gets the warning although the handoff's
/// branch is on the remote: the branch is fetched, and the commit is not
/// on it (AB-4705).
#[tokio::test]
async fn a_handoff_commit_not_on_its_live_branch_gets_a_warning() {
    let s = setup().await;
    set_project_repo(&s, &s.remote).await;
    let remote = s.remote.to_str().unwrap();
    git(&s.repo, &["push", "--quiet", "origin", "main:task/web-1"]);
    git(&s.repo, &["checkout", "--quiet", "-b", "side"]);
    let local = commit_file(&s.repo, "local.txt");
    git(&s.repo, &["checkout", "--quiet", "main"]);
    record_handoff_on(&s, remote, "task/web-1", &local).await;
    let slow = script(&s, "slow.sh", "echo started\nexec sleep 30");
    let d = dispatcher(&s, vec![("pi-local", worker(&slow))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.job(&job.id).await.unwrap();
    assert_eq!(job.base_commit, local);
    assert_eq!(naming(&job, &local).len(), 1, "{:?}", job.warnings);
    d.cancel(&job.id).await.unwrap();
}

/// A commit pushed from another clone to a branch the handoff does not
/// name is found by the fetch of every branch, and dispatches with no
/// warning, also when the repository's config fetches other refs than
/// `refs/remotes/origin/*`: a custom refspec is not used, so a local branch
/// of the same name is left alone, and a single-branch clone sees the other
/// branches (AB-4705).
#[tokio::test]
async fn a_handoff_commit_on_another_branch_dispatches_whatever_the_refspec() {
    let s = setup().await;
    set_project_repo(&s, &s.remote).await;
    let remote = s.remote.to_str().unwrap();
    let o = other_clone(&s);
    let slow = script(&s, "slow.sh", "echo started\nexec sleep 30");
    let d = dispatcher(&s, vec![("pi-local", worker(&slow))]);
    let cases = [
        ("feature", None),
        ("custom", Some("+refs/heads/*:refs/heads/*")),
        ("single", Some("+refs/heads/main:refs/remotes/origin/main")),
    ];
    for (name, refspec) in cases {
        git(&s.repo, &["checkout", "--quiet", "-b", name, "main"]);
        let mine = commit_file(&s.repo, &format!("mine-{name}.txt"));
        git(&s.repo, &["checkout", "--quiet", "main"]);
        if let Some(r) = refspec {
            git(&s.repo, &["config", "remote.origin.fetch", r]);
        }
        git(&o, &["checkout", "--quiet", "-B", name, "main"]);
        let theirs = commit_file(&o, &format!("{name}.txt"));
        git(&o, &["push", "--quiet", "origin", name]);
        record_handoff(&s, remote, &theirs).await;
        let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
        let job = d.job(&job.id).await.unwrap();
        assert_eq!(job.base_commit, theirs, "{name}");
        assert!(
            naming(&job, &theirs).is_empty(),
            "{name}: {:?}",
            job.warnings
        );
        d.cancel(&job.id).await.unwrap();
        d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
        let now = git(&s.repo, &["rev-parse", &format!("refs/heads/{name}")]);
        assert_eq!(now, mine, "{name}: the local branch was overwritten");
    }
}

/// A remote with no branches has nothing to share history with, so a
/// commit only in this checkout gets the warning, not the refusal
/// (AB-4705).
#[tokio::test]
async fn a_handoff_commit_on_a_remote_with_no_branches_gets_a_warning() {
    let s = setup().await;
    set_project_repo(&s, &s.remote).await;
    let remote = s.remote.to_str().unwrap();
    git(&s.repo, &["checkout", "--quiet", "-b", "side"]);
    let local = commit_file(&s.repo, "local.txt");
    git(&s.repo, &["checkout", "--quiet", "main"]);
    git(&s.remote, &["update-ref", "-d", "refs/heads/main"]);
    assert_eq!(git(&s.remote, &["for-each-ref", "refs/heads/"]), "");
    record_handoff(&s, remote, &local).await;
    let slow = script(&s, "slow.sh", "echo started\nexec sleep 30");
    let d = dispatcher(&s, vec![("pi-local", worker(&slow))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.job(&job.id).await.unwrap();
    assert_eq!(job.base_commit, local);
    assert_eq!(naming(&job, &local).len(), 1, "{:?}", job.warnings);
    d.cancel(&job.id).await.unwrap();
}

/// A fetch that fails is an error with git's message, and the task is
/// released; a remote-tracking ref of a deleted branch that is in the way
/// of a new branch is named with the fix (AB-4705).
#[tokio::test]
async fn a_failed_fetch_of_the_handoffs_repository_is_an_error() {
    let s = setup().await;
    set_project_repo(&s, &s.remote).await;
    let remote = s.remote.to_str().unwrap();
    let head = git(&s.repo, &["rev-parse", "HEAD"]);
    record_handoff(&s, remote, &head).await;
    let good = script(&s, "good.sh", GOOD);
    let d = dispatcher(&s, vec![("pi-local", worker(&good))]);
    let away = s.tmp.path().join("away.git");
    std::fs::rename(&s.remote, &away).unwrap();
    let err = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap_err();
    std::fs::rename(&away, &s.remote).unwrap();
    let msg = format!("{err:#}");
    for want in [
        "fetching the branches of origin",
        head.as_str(),
        "git fetch",
    ] {
        assert!(msg.contains(want), "{want:?} not in {msg}");
    }
    let task = s.svc.get_task(&s.admin, "WEB-1").await.unwrap();
    assert_eq!(task.task.state, "ready");
    assert_eq!(task.task.lease_holder, None);

    git(&s.repo, &["push", "--quiet", "origin", "main:t"]);
    git(&s.repo, &["fetch", "--quiet", "origin"]);
    let o = other_clone(&s);
    git(&o, &["push", "--quiet", "origin", "--delete", "t"]);
    git(&o, &["checkout", "--quiet", "-b", "t/sub", "main"]);
    let sub = commit_file(&o, "sub.txt");
    git(&o, &["push", "--quiet", "origin", "t/sub"]);
    record_handoff_on(&s, remote, "t/sub", &sub).await;
    let err = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap_err();
    let msg = format!("{err:#}");
    for want in ["cannot lock ref", "run `git remote prune origin` in"] {
        assert!(msg.contains(want), "{want:?} not in {msg}");
    }
    git(&s.repo, &["remote", "prune", "origin"]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    assert_eq!(job.base_commit, sub);
}

/// Make `origin` of this checkout run `body`, a shell script given the
/// remote as `$1`, in place of `git-upload-pack` for each fetch and
/// `git ls-remote`.
fn upload_pack(s: &Setup, name: &str, body: &str) {
    let p = script(s, name, body);
    git(
        &s.repo,
        &["config", "remote.origin.uploadpack", p.to_str().unwrap()],
    );
}

/// A branch that moves between the fetch and the list of live branches
/// still counts: a handoff commit on `main` dispatches with no warning
/// although `main` has moved on, and although the remote's other branch
/// shares no history with it (AB-4705).
#[tokio::test]
async fn a_handoff_commit_on_a_branch_that_moves_during_the_check_dispatches() {
    let s = setup().await;
    set_project_repo(&s, &s.remote).await;
    let remote = s.remote.to_str().unwrap();
    git(&s.repo, &["checkout", "--quiet", "--orphan", "pages"]);
    commit_file(&s.repo, "page.txt");
    git(&s.repo, &["push", "--quiet", "origin", "pages"]);
    git(&s.repo, &["checkout", "--quiet", "main"]);
    let head = git(&s.repo, &["rev-parse", "HEAD"]);
    record_handoff(&s, remote, &head).await;
    // Every request finds `main` one commit further on.
    let moves = s.tmp.path().join("moves");
    upload_pack(
        &s,
        "moving.sh",
        &format!(
            r#"c=$(git --git-dir="$1" -c user.name=t -c user.email=t@example.com \
    commit-tree -p main -m moved 'main^{{tree}}') || exit 1
git --git-dir="$1" update-ref refs/heads/main "$c" || exit 1
echo "$c" >> '{}'
exec git-upload-pack "$@""#,
            moves.display()
        ),
    );
    let slow = script(&s, "slow.sh", "echo started\nexec sleep 30");
    let d = dispatcher(&s, vec![("pi-local", worker(&slow))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.job(&job.id).await.unwrap();
    assert_eq!(job.base_commit, head);
    assert!(naming(&job, &head).is_empty(), "{:?}", job.warnings);
    d.cancel(&job.id).await.unwrap();
    // The fetch and the list each saw another `main`.
    let moved = std::fs::read_to_string(&moves).unwrap();
    assert!(moved.lines().count() >= 2, "{moved}");
}

/// A fetch that fails because another one moved a ref is run once more,
/// and the job starts; when that fails too, the error has git's message
/// and no advice to prune, as no ref is in the way (AB-4705).
#[tokio::test]
async fn a_failed_fetch_of_a_ref_moved_by_another_fetch_runs_once_more() {
    let s = setup().await;
    set_project_repo(&s, &s.remote).await;
    let remote = s.remote.to_str().unwrap();
    let head = git(&s.repo, &["rev-parse", "HEAD"]);
    record_handoff(&s, remote, &head).await;
    // git's message for the race, for as many requests as `left` has
    // lines; after that, the remote.
    let left = s.tmp.path().join("left");
    upload_pack(
        &s,
        "racing.sh",
        &format!(
            r#"if [ -s '{0}' ]; then
    sed -i.bak 1d '{0}'
    echo "error: cannot lock ref 'refs/remotes/origin/main': is at 1 but expected 2" >&2
    exit 1
fi
exec git-upload-pack "$@""#,
            left.display()
        ),
    );
    let slow = script(&s, "slow.sh", "echo started\nexec sleep 30");
    let d = dispatcher(&s, vec![("pi-local", worker(&slow))]);

    std::fs::write(&left, "x\nx\nx\n").unwrap();
    let err = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap_err();
    let msg = format!("{err:#}");
    for want in ["fetching the branches of origin", "but expected"] {
        assert!(msg.contains(want), "{want:?} not in {msg}");
    }
    assert!(!msg.contains("prune origin"), "{msg}");
    let rest = std::fs::read_to_string(&left).unwrap();
    assert_eq!(rest, "x\n", "the fetch runs twice");

    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let job = d.job(&job.id).await.unwrap();
    assert_eq!(job.base_commit, head);
    assert!(naming(&job, &head).is_empty(), "{:?}", job.warnings);
    d.cancel(&job.id).await.unwrap();
}

/// In a shallow clone the history that would meet the remote's branches
/// can be cut off, so a commit whose known history shares nothing with
/// them gets the warning, not the refusal (AB-4705).
#[tokio::test]
async fn a_handoff_commit_in_a_shallow_clone_gets_a_warning() {
    let s = setup().await;
    set_project_repo(&s, &s.remote).await;
    let remote = s.remote.to_str().unwrap();
    let o = other_clone(&s);
    git(&o, &["checkout", "--quiet", "-b", "feat", "main"]);
    commit_file(&o, "feat.txt");
    git(&o, &["push", "--quiet", "origin", "feat"]);
    git(&o, &["checkout", "--quiet", "main"]);
    commit_file(&o, "main.txt");
    git(&o, &["push", "--quiet", "origin", "main"]);
    let shallow = s.tmp.path().join("shallow");
    git(
        s.tmp.path(),
        &[
            "clone",
            "--quiet",
            "--depth=1",
            "--no-single-branch",
            &format!("file://{remote}"),
            shallow.to_str().unwrap(),
        ],
    );
    git(&shallow, &["remote", "set-url", "origin", remote]);
    git(&shallow, &["config", "user.name", "carol"]);
    git(&shallow, &["config", "user.email", "carol@example.com"]);
    git(
        &shallow,
        &["checkout", "--quiet", "-b", "mine", "origin/feat"],
    );
    let local = commit_file(&shallow, "local.txt");
    git(&o, &["push", "--quiet", "origin", "--delete", "feat"]);
    record_handoff(&s, remote, &local).await;
    let slow = script(&s, "slow.sh", "echo started\nexec sleep 30");
    let d = dispatcher(&s, vec![("pi-local", worker(&slow))]);
    let job = d.dispatch("WEB-1", "pi-local", &shallow).await.unwrap();
    let job = d.job(&job.id).await.unwrap();
    assert_eq!(job.base_commit, local);
    assert_eq!(naming(&job, &local).len(), 1, "{:?}", job.warnings);
    d.cancel(&job.id).await.unwrap();
}
