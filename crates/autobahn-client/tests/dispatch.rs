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
    let env = std::fs::read_to_string(job_dir.join("env.txt")).unwrap();
    assert!(env.contains("PATH="));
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
