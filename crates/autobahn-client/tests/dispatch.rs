//! Dispatching headless workers: policy, environment filtering, and the
//! claim → worktree → run → push → handoff cycle, with shell scripts
//! standing in for agent CLIs.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use autobahn_client::config::{Billing, Config, WorkerConfig};
use autobahn_client::dispatch::{Dispatcher, HANDOFF_FILE, JobState};
use autobahn_server::api;
use autobahn_server::model::{Actor, TaskState};
use autobahn_server::service::{NewTask, Service};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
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
    let svc = Service::open("sqlite::memory:").await.unwrap();
    let app = api::router(
        svc.clone(),
        api::Config {
            allowed_hosts: vec![],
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
        .create_token("alice", Some("pi-local"), "")
        .await
        .unwrap();

    let tmp = tempfile::tempdir().unwrap();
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
    }
}

fn script(s: &Setup, name: &str, body: &str) -> PathBuf {
    let p = s.tmp.path().join(name);
    std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
    p
}

fn worker(script: &Path) -> WorkerConfig {
    WorkerConfig {
        agent: "pi".into(),
        model: Some("qwen3-coder".into()),
        billing: Billing::Local,
        headless: true,
        command: vec!["sh".into(), script.display().to_string(), "{prompt}".into()],
        token: None,
        token_env: Some("WORKER_TOKEN".into()),
        env: vec![],
        timeout_minutes: Some(1),
        notes: Some("test worker".into()),
        trajectory_format: None,
        trajectory_stdout: false,
    }
}

fn dispatcher(s: &Setup, workers: Vec<(&str, WorkerConfig)>) -> Arc<Dispatcher> {
    let mut cfg = Config::default();
    for (n, w) in workers {
        cfg.workers.insert(n.into(), w);
    }
    let mut env: Vec<(String, String)> = std::env::vars().collect();
    env.push(("WORKER_TOKEN".into(), s.token.clone()));
    // Present in the client's environment; must not reach a non-API worker.
    env.push(("ANTHROPIC_API_KEY".into(), "sk-leak".into()));
    env.push(("UNLISTED_VAR".into(), "x".into()));
    Dispatcher::new(
        cfg,
        s.base.clone(),
        s.tmp.path().join("state"),
        env,
        Some("box".into()),
    )
}

const GOOD: &str = r#"
env > "$AUTOBAHN_JOB_DIR/env.txt"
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
    let env = std::fs::read_to_string(job_dir.join("env.txt")).unwrap();
    assert!(env.contains("PATH="));
    assert!(
        env.lines()
            .any(|l| l.strip_prefix("AUTOBAHN_WORKER=") == Some(job.id.as_str())),
        "AUTOBAHN_WORKER missing or not the job id: {env}"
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
    let info = d.workers();
    assert!(info.iter().all(|w| !w.dispatchable && w.refused.is_some()));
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
    let d = Dispatcher::new(cfg, s.base.clone(), s.tmp.path().join("state"), env, None);
    let we = d.worker_env(&api);
    assert!(
        we.iter()
            .any(|(k, v)| k == "ANTHROPIC_API_KEY" && v == "sk-ok")
    );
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

fn alive(pid: &str) -> bool {
    Command::new("kill")
        .args(["-0", pid])
        .status()
        .unwrap()
        .success()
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
    // Reaped by init after SIGKILL; give it a moment.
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
        "sleep 30 >/dev/null 2>&1 &\necho $! > \"$AUTOBAHN_JOB_DIR/child.pid\"\nexit 0",
    );
    let d = dispatcher(&s, vec![("pi-local", worker(&bg))]);
    let job = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap();
    let pid_file = job.log.parent().unwrap().join("child.pid");
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    let pid = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .to_string();
    // SIGKILLed and reaped by init; give it a moment.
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
    let err = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap_err();
    assert!(format!("{err:#}").contains("running job"), "{err:#}");
    // A second client process (no shared job map) is refused by the lease.
    let d2 = dispatcher(&s, vec![("pi-local", worker(&slow))]);
    let err = d2.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap_err();
    assert!(format!("{err:#}").contains("is leased by"), "{err:#}");
    d.cancel(&job.id).await.unwrap();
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
    assert!(job.warnings.is_empty(), "{:?}", job.warnings);
    let job = d.wait(&job.id, Duration::from_secs(30)).await.unwrap();
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error);
    // The other task's commit is not in the worker's branch.
    let files = git(
        &s.remote,
        &["ls-tree", "--name-only", "refs/heads/task/web-1"],
    );
    assert!(!files.contains("other.txt"), "{files}");
}

/// A worker that commits its handoff file along with its work. The file is
/// still read as the handoff, and the branch tip does not contain it.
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
    assert!(job.warnings.is_empty(), "{:?}", job.warnings);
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
            },
        )
        .await
        .unwrap();
    let out = s.tmp.path().join("dataset");
    let opts = autobahn_server::dataset::Options {
        exclude_models: vec![],
        check_prompts: true,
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
    assert!(job.warnings.is_empty(), "{:?}", job.warnings);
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

/// A worker that commits a directory at the handoff path itself and makes
/// it unremovable: the client's commit takes it out of the index, so the
/// pushed tip has nothing there even though the directory is still on disk.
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
/// shared config; neither worker touches config, so neither reports it.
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
    std::fs::write(&hook, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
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
