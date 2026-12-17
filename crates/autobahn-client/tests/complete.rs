//! `complete` deletes the task's merged branches and keeps the rest. A real
//! autobahn-server, a bare git remote and a clone.

use std::path::{Path, PathBuf};

use autobahn_client::tracker::Tracker;
use autobahn_client::{CheckpointArgs, Client, CompleteArgs, PickupArgs};
use autobahn_server::api;
use autobahn_server::model::TaskState;
use autobahn_server::service::{NewTask, Service};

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
    _tmp: tempfile::TempDir,
    remote: PathBuf,
    alice_dir: PathBuf,
    alice: Client,
}

async fn setup() -> Setup {
    // In memory is safe here: every request to the server below is made by
    // this test task, which awaits it. Nothing spawns a subprocess or drops a
    // connection with a query in flight, so the pool's one connection is
    // never closed out from under a running query (the failure mode that
    // `dispatch.rs` documents for `sqlite::memory:`).
    let svc = Service::open("sqlite::memory:").await.unwrap();
    let app = api::router(
        svc.clone(),
        api::Config {
            allowed_hosts: vec![],
            metrics_exclude_projects: vec![],
            ui_exclude_projects: vec![],
            researcher_url: None,
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let alice_user = svc.create_user("alice", "Alice", false).await.unwrap();
    svc.create_user("bob", "Bob", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.add_member("acme", "bob").await.unwrap();
    svc.create_project(&alice_user, "acme", "WEB", "Website", "", None)
        .await
        .unwrap();
    svc.create_task(
        &alice_user,
        NewTask {
            project: "WEB".into(),
            title: "Add login".into(),
            state: Some(TaskState::Ready),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let (_, alice_tok) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();

    // A bare remote with one commit on main, and two clones.
    let tmp = tempfile::tempdir().unwrap();
    let remote = tmp.path().join("remote.git");
    let seed = tmp.path().join("seed");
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
        &["init", "--quiet", "-b", "main", seed.to_str().unwrap()],
    );
    std::fs::write(seed.join("README.md"), "web\n").unwrap();
    git(&seed, &["add", "README.md"]);
    git(
        &seed,
        &[
            "-c",
            "user.name=seed",
            "-c",
            "user.email=s@example.com",
            "commit",
            "--quiet",
            "-m",
            "init",
        ],
    );
    git(
        &seed,
        &["push", "--quiet", remote.to_str().unwrap(), "main"],
    );
    let clone = |name: &str| {
        let d = tmp.path().join(name);
        git(
            tmp.path(),
            &[
                "clone",
                "--quiet",
                remote.to_str().unwrap(),
                d.to_str().unwrap(),
            ],
        );
        git(&d, &["config", "user.name", name]);
        git(
            &d,
            &["config", "user.email", &format!("{name}@example.com")],
        );
        d
    };
    let alice_dir = clone("alice");

    let alice = Client {
        tracker: Tracker::new(&base, &alice_tok),
        agent: "claude-code".into(),
        default_dir: alice_dir.clone(),
        machine: Some("laptop".into()),
        state_dir: Some(tmp.path().join("state")),
    };
    Setup {
        _tmp: tmp,
        remote,
        alice_dir,
        alice,
    }
}

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;

/// Pick WEB-1 up, commit `file` on its branch and checkpoint it.
async fn work(s: &Setup, file: &str) -> String {
    s.alice
        .pickup(PickupArgs {
            task: "WEB-1".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    std::fs::write(s.alice_dir.join(file), "x\n").unwrap();
    git(&s.alice_dir, &["add", file]);
    git(&s.alice_dir, &["commit", "--quiet", "-m", file]);
    s.alice
        .checkpoint(CheckpointArgs {
            task: "WEB-1".into(),
            body: "h".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    git(&s.alice_dir, &["rev-parse", "HEAD"])
}

async fn complete(s: &Setup) -> autobahn_client::CompleteResult {
    s.alice
        .complete(CompleteArgs {
            task: "WEB-1".into(),
            summary: "done".into(),
            ..Default::default()
        })
        .await
        .unwrap()
}

fn has_branch(dir: &Path, r: &str) -> bool {
    hygiene::git_command(dir, &["show-ref", "--verify", "--quiet", r])
        .status()
        .unwrap()
        .success()
}

#[tokio::test]
async fn a_fast_forward_merged_branch_is_deleted_everywhere() {
    let s = setup().await;
    work(&s, "a.txt").await;
    git(
        &s.alice_dir,
        &["push", "--quiet", "origin", "task/web-1:main"],
    );
    git(&s.alice_dir, &["switch", "--quiet", "main"]);
    let r = complete(&s).await;
    assert_eq!(r.task["state"], "done");
    // The result names the task and its state; it does not echo the body.
    assert_eq!(r.task["ref"], "WEB-1");
    assert!(r.task.get("body").is_none() && r.task.get("acceptance").is_none());
    let g = r.git.unwrap();
    assert_eq!(
        g.deleted_remote_branch.as_deref(),
        Some("origin/task/web-1")
    );
    assert_eq!(g.deleted_local_branches, vec!["task/web-1"]);
    assert!(g.warnings.is_empty(), "{:?}", g.warnings);
    assert!(!has_branch(&s.remote, "refs/heads/task/web-1"));
    assert!(!has_branch(&s.alice_dir, "refs/heads/task/web-1"));
    // Calling it again is not an error.
    complete(&s).await;
}

#[tokio::test]
async fn a_squash_merged_branch_is_deleted() {
    let s = setup().await;
    work(&s, "a.txt").await;
    std::fs::write(s.alice_dir.join("b.txt"), "x\n").unwrap();
    git(&s.alice_dir, &["add", "b.txt"]);
    git(&s.alice_dir, &["commit", "--quiet", "-m", "b"]);
    git(&s.alice_dir, &["push", "--quiet", "origin", "task/web-1"]);
    git(&s.alice_dir, &["switch", "--quiet", "main"]);
    git(
        &s.alice_dir,
        &["merge", "--quiet", "--squash", "task/web-1"],
    );
    git(&s.alice_dir, &["commit", "--quiet", "-m", "squash"]);
    // Main moves on after the squash, in another file.
    std::fs::write(s.alice_dir.join("c.txt"), "x\n").unwrap();
    git(&s.alice_dir, &["add", "c.txt"]);
    git(&s.alice_dir, &["commit", "--quiet", "-m", "later"]);
    git(&s.alice_dir, &["push", "--quiet", "origin", "main"]);
    let g = complete(&s).await.git.unwrap();
    assert_eq!(
        g.deleted_remote_branch.as_deref(),
        Some("origin/task/web-1")
    );
    assert_eq!(g.deleted_local_branches, vec!["task/web-1"]);
    assert!(!has_branch(&s.remote, "refs/heads/task/web-1"));
    assert!(!has_branch(&s.alice_dir, "refs/heads/task/web-1"));
}

#[tokio::test]
async fn an_unmerged_branch_is_kept_and_named_in_a_warning() {
    let s = setup().await;
    let tip = work(&s, "a.txt").await;
    git(&s.alice_dir, &["switch", "--quiet", "main"]);
    let g = complete(&s).await.git.unwrap();
    assert_eq!(g.deleted_remote_branch, None);
    assert!(has_branch(&s.remote, "refs/heads/task/web-1"));
    let w = g.warnings.join("\n");
    assert!(w.contains("task/web-1") && w.contains(&tip), "{w}");
}

#[tokio::test]
async fn a_job_branch_with_an_uncommitted_worktree_is_kept() {
    let s = setup().await;
    work(&s, "a.txt").await;
    git(
        &s.alice_dir,
        &["push", "--quiet", "origin", "task/web-1:main"],
    );
    git(&s.alice_dir, &["switch", "--quiet", "main"]);
    let jobs = s._tmp.path().join("state").join("jobs");
    let add = |id: &str| {
        let wt = jobs.join(id).join("worktree");
        std::fs::create_dir_all(jobs.join(id)).unwrap();
        git(
            &s.alice_dir,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                &format!("task/web-1-{id}"),
                wt.to_str().unwrap(),
                "main",
            ],
        );
        wt
    };
    let dirty = add("dirty");
    let clean = add("clean");
    std::fs::write(dirty.join("scratch.txt"), "wip\n").unwrap();
    let g = complete(&s).await.git.unwrap();
    assert!(dirty.exists());
    assert!(has_branch(&s.alice_dir, "refs/heads/task/web-1-dirty"));
    assert!(
        g.warnings.join("\n").contains("uncommitted"),
        "{:?}",
        g.warnings
    );
    assert!(!clean.exists());
    assert!(!has_branch(&s.alice_dir, "refs/heads/task/web-1-clean"));
    assert_eq!(g.removed_worktrees.len(), 1);
}

#[tokio::test]
async fn a_local_branch_with_an_unpushed_commit_is_kept() {
    let s = setup().await;
    work(&s, "a.txt").await;
    // The remote task branch is merged; the local one has one more commit
    // that was never pushed.
    git(
        &s.alice_dir,
        &["push", "--quiet", "origin", "task/web-1:main"],
    );
    std::fs::write(s.alice_dir.join("extra.txt"), "x\n").unwrap();
    git(&s.alice_dir, &["add", "extra.txt"]);
    git(&s.alice_dir, &["commit", "--quiet", "-m", "extra"]);
    let tip = git(&s.alice_dir, &["rev-parse", "HEAD"]);
    git(&s.alice_dir, &["switch", "--quiet", "main"]);
    let g = complete(&s).await.git.unwrap();
    assert_eq!(
        g.deleted_remote_branch.as_deref(),
        Some("origin/task/web-1")
    );
    assert!(g.deleted_local_branches.is_empty());
    assert!(has_branch(&s.alice_dir, "refs/heads/task/web-1"));
    let w = g.warnings.join("\n");
    assert!(w.contains("task/web-1") && w.contains(&tip), "{w}");
}

#[tokio::test]
async fn a_clean_job_worktree_on_the_task_branch_is_removed_with_it() {
    let s = setup().await;
    work(&s, "a.txt").await;
    git(
        &s.alice_dir,
        &["push", "--quiet", "origin", "task/web-1:main"],
    );
    // Dispatch names the job branch task/<ref> when that name is free.
    git(&s.alice_dir, &["switch", "--quiet", "main"]);
    git(&s.alice_dir, &["branch", "--quiet", "-D", "task/web-1"]);
    let wt = s._tmp.path().join("state/jobs/j1/worktree");
    std::fs::create_dir_all(wt.parent().unwrap()).unwrap();
    git(
        &s.alice_dir,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "task/web-1",
            wt.to_str().unwrap(),
            "origin/main",
        ],
    );
    let g = complete(&s).await.git.unwrap();
    assert!(!wt.exists(), "{:?}", g.warnings);
    assert!(!has_branch(&s.alice_dir, "refs/heads/task/web-1"));
    assert_eq!(g.deleted_local_branches, vec!["task/web-1"]);
}

/// A clean worktree on `task/<ref>` outside the jobs directory, such as a
/// lead's review checkout, is kept, and so is its branch.
#[tokio::test]
async fn a_clean_worktree_outside_the_jobs_dir_is_kept() {
    let s = setup().await;
    work(&s, "a.txt").await;
    git(
        &s.alice_dir,
        &["push", "--quiet", "origin", "task/web-1:main"],
    );
    git(&s.alice_dir, &["switch", "--quiet", "main"]);
    git(&s.alice_dir, &["branch", "--quiet", "-D", "task/web-1"]);
    let wt = s._tmp.path().join("review/web-1");
    std::fs::create_dir_all(wt.parent().unwrap()).unwrap();
    git(
        &s.alice_dir,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "task/web-1",
            wt.to_str().unwrap(),
            "origin/main",
        ],
    );
    let g = complete(&s).await.git.unwrap();
    assert!(wt.exists(), "{:?}", g.warnings);
    assert!(has_branch(&s.alice_dir, "refs/heads/task/web-1"));
    assert!(
        g.warnings.iter().any(|w| w.contains("checked out")),
        "{:?}",
        g.warnings
    );
}

/// The record dispatch wrote for a job branch goes with the branch.
#[tokio::test]
async fn deleting_a_job_branch_removes_its_record() {
    let s = setup().await;
    work(&s, "a.txt").await;
    git(
        &s.alice_dir,
        &["push", "--quiet", "origin", "task/web-1:main"],
    );
    git(&s.alice_dir, &["switch", "--quiet", "main"]);
    let repo = autobahn_client::git::Repo::open(&s.alice_dir)
        .await
        .unwrap();
    autobahn_client::shared_state::register_job_branch(
        &repo,
        "task/web-1",
        "origin",
        "refs/heads/task/web-1",
    )
    .await
    .unwrap();
    assert!(autobahn_client::shared_state::has_job_branch_record(&repo, "task/web-1").await);
    let g = complete(&s).await.git.unwrap();
    assert_eq!(g.deleted_local_branches, vec!["task/web-1"]);
    assert!(!autobahn_client::shared_state::has_job_branch_record(&repo, "task/web-1").await);
}

/// `complete` writes a removal marker for a job branch it deletes, so an
/// overlapping job does not report the removal on its informational line
/// (AB-560).
#[tokio::test]
async fn complete_writes_a_removal_marker_for_a_deleted_job_branch() {
    let s = setup().await;
    work(&s, "a.txt").await;
    git(
        &s.alice_dir,
        &["push", "--quiet", "origin", "task/web-1:main"],
    );
    git(&s.alice_dir, &["switch", "--quiet", "main"]);
    let repo = autobahn_client::git::Repo::open(&s.alice_dir)
        .await
        .unwrap();
    autobahn_client::shared_state::register_job_branch(
        &repo,
        "task/web-1",
        "origin",
        "refs/heads/task/web-1",
    )
    .await
    .unwrap();
    let before = autobahn_client::shared_state::Snapshot::take(&repo)
        .await
        .unwrap();
    let g = complete(&s).await.git.unwrap();
    assert_eq!(g.deleted_local_branches, vec!["task/web-1"]);
    assert!(!autobahn_client::shared_state::has_job_branch_record(&repo, "task/web-1").await);
    let hex: String = "task/web-1".bytes().map(|b| format!("{b:02x}")).collect();
    let common = PathBuf::from(git(
        &s.alice_dir,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    ));
    let marker = common
        .join("autobahn-job-branches")
        .join(format!("{hex}.removed"));
    let body = std::fs::read_to_string(&marker).expect("complete wrote no removal marker");
    assert!(
        body.starts_with("removed "),
        "unexpected removal marker body: {body:?}"
    );
    let after = autobahn_client::shared_state::Snapshot::take(&repo)
        .await
        .unwrap();
    assert!(
        after.changes_since(&before).is_empty(),
        "{:?}",
        after.changes_since(&before)
    );
    assert!(
        after.removed_since(&before).is_empty(),
        "{:?}",
        after.removed_since(&before)
    );
}
