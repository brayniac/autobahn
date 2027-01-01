//! `complete` deletes the task's merged branches and keeps the rest. A real
//! autobahn-server, a bare git remote and a clone.

use std::path::{Path, PathBuf};

use autobahn_client::tracker::Tracker;
use autobahn_client::{CheckpointArgs, Client, CompleteArgs, PickupArgs, SelectAttemptArgs};
use autobahn_server::api;
use autobahn_server::model::{
    Actor, AgentInfo, AttemptOutcome, CodeRef, NewAttempt, NewHandoff, NewReview, TaskState,
    Verdict,
};
use autobahn_server::service::{GroupClaim, NewGroup, NewTask, Service};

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
    svc: Service,
    lead: Actor,
    worker_a: Actor,
    worker_b: Actor,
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
            researcher_token: None,
            web_auth: None,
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
    let (lead, alice_tok) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    let (worker_a, _) = svc
        .create_token("alice", Some("pi-local"), "worker")
        .await
        .unwrap();
    let (worker_b, _) = svc
        .create_token("alice", Some("claude-worker"), "worker")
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
        svc,
        lead,
        worker_a,
        worker_b,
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

/// A decoy repository outside the job, with a committed file, a stat
/// change with the same contents (so `git status` there would rewrite its
/// index) and an untracked file (so it would report dirty). Returns it and
/// its index.
fn decoy_repo(s: &Setup) -> (PathBuf, Vec<u8>) {
    let decoy = s._tmp.path().join("decoy");
    git(
        s._tmp.path(),
        &["init", "--quiet", "-b", "main", decoy.to_str().unwrap()],
    );
    std::fs::write(decoy.join("d.txt"), "d\n").unwrap();
    git(&decoy, &["add", "d.txt"]);
    git(
        &decoy,
        &[
            "-c",
            "user.name=d",
            "-c",
            "user.email=d@example.com",
            "commit",
            "--quiet",
            "-m",
            "d",
        ],
    );
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    std::fs::File::options()
        .write(true)
        .open(decoy.join("d.txt"))
        .unwrap()
        .set_modified(old)
        .unwrap();
    std::fs::write(decoy.join("untracked.txt"), "u\n").unwrap();
    let index = std::fs::read(decoy.join(".git/index")).unwrap();
    (decoy, index)
}

/// Point the job worktree `wt`'s `.git` at `decoy` in the way `kind`
/// names (AB-2546): `plain`, a `gitdir:` line naming it; `space`, a
/// trailing space after a name that, without it, links to the registered
/// directory; `two lines`, a second line after such a name.
fn redirect(kind: &str, wt: &Path, decoy: &Path) {
    let dot = wt.join(".git");
    let original = std::fs::read_to_string(&dot).unwrap();
    let registered = PathBuf::from(original.trim_end().strip_prefix("gitdir: ").unwrap());
    let job = wt.parent().unwrap();
    let text = match kind {
        "plain" => format!("gitdir: {}\n", decoy.join(".git").display()),
        "space" => {
            std::os::unix::fs::symlink(&registered, job.join("l")).unwrap();
            std::os::unix::fs::symlink(decoy.join(".git"), job.join("l ")).unwrap();
            format!("gitdir: {} \n", job.join("l").display())
        }
        "two lines" => {
            std::os::unix::fs::symlink(&registered, job.join("l")).unwrap();
            std::os::unix::fs::symlink(decoy.join(".git"), job.join("l\nx")).unwrap();
            format!("gitdir: {}\nx\n", job.join("l").display())
        }
        other => panic!("{other}"),
    };
    std::fs::write(&dot, text).unwrap();
    // Plain git in the tree now reads the decoy.
    assert_eq!(
        git(wt, &["rev-parse", "HEAD"]),
        git(decoy, &["rev-parse", "HEAD"]),
        "{kind}"
    );
}

/// A job worktree whose `.git` the worker rewrote, by `kind`
/// ([`redirect`]), to name a decoy repository is kept, and `complete` runs
/// no git in the decoy (AB-2546): the decoy's index, which `git status`
/// there would refresh, is unchanged, and its status (dirty) is not what
/// keeps the worktree.
async fn a_redirected_job_worktree_runs_no_git(kind: &str, why: &str) {
    let s = setup().await;
    work(&s, "a.txt").await;
    git(
        &s.alice_dir,
        &["push", "--quiet", "origin", "task/web-1:main"],
    );
    git(&s.alice_dir, &["switch", "--quiet", "main"]);
    let wt = s._tmp.path().join("state/jobs/redir/worktree");
    std::fs::create_dir_all(wt.parent().unwrap()).unwrap();
    git(
        &s.alice_dir,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "task/web-1-redir",
            wt.to_str().unwrap(),
            "main",
        ],
    );
    let (decoy, index) = decoy_repo(&s);
    redirect(kind, &wt, &decoy);
    let g = complete(&s).await.git.unwrap();
    let w = g.warnings.join("\n");
    assert!(wt.exists(), "{w}");
    assert!(w.contains(why), "{w}");
    assert!(!w.contains("uncommitted"), "{w}");
    assert!(g.removed_worktrees.is_empty(), "{w}");
    assert_eq!(std::fs::read(decoy.join(".git/index")).unwrap(), index);
}

#[tokio::test]
async fn a_job_worktree_whose_git_file_was_redirected_runs_no_git() {
    a_redirected_job_worktree_runs_no_git("plain", "is not in").await;
}

#[tokio::test]
async fn a_job_worktree_whose_gitdir_has_a_trailing_space_runs_no_git() {
    a_redirected_job_worktree_runs_no_git("space", "is not in").await;
}

#[tokio::test]
async fn a_job_worktree_whose_git_file_has_two_lines_runs_no_git() {
    a_redirected_job_worktree_runs_no_git("two lines", "more than one line").await;
}

/// A job worktree with a submodule whose `.git` names a decoy repository
/// (AB-4850): `complete`'s status looks into the submodule, where git
/// starts without the checked directories and reads the decoy, but with
/// no optional locks, so the decoy's index, which a status there would
/// refresh, is unchanged.
#[tokio::test]
async fn a_submodule_naming_another_repository_keeps_its_index() {
    let s = setup().await;
    work(&s, "a.txt").await;
    git(
        &s.alice_dir,
        &["push", "--quiet", "origin", "task/web-1:main"],
    );
    git(&s.alice_dir, &["switch", "--quiet", "main"]);
    let wt = s._tmp.path().join("state/jobs/sub/worktree");
    std::fs::create_dir_all(wt.parent().unwrap()).unwrap();
    git(
        &s.alice_dir,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "task/web-1-sub",
            wt.to_str().unwrap(),
            "main",
        ],
    );
    let (decoy, index) = decoy_repo(&s);
    let head = git(&decoy, &["rev-parse", "HEAD"]);
    // The submodule's work tree is `sub`: a `d.txt` there with the decoy's
    // contents and a newer mtime is what a status would refresh into the
    // decoy's index.
    std::fs::create_dir(wt.join("sub")).unwrap();
    std::fs::write(wt.join("sub/d.txt"), "d\n").unwrap();
    std::fs::write(
        wt.join("sub/.git"),
        format!("gitdir: {}\n", decoy.join(".git").display()),
    )
    .unwrap();
    git(
        &wt,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{head},sub"),
        ],
    );
    git(
        &wt,
        &[
            "-c",
            "user.name=w",
            "-c",
            "user.email=w@example.com",
            "commit",
            "--quiet",
            "-m",
            "sub",
        ],
    );
    let g = complete(&s).await.git.unwrap();
    let w = g.warnings.join("\n");
    assert!(wt.exists(), "{w}");
    assert_eq!(
        std::fs::read(decoy.join(".git/index")).unwrap(),
        index,
        "complete's status rewrote the submodule's index in the decoy"
    );
    // Plain status there does rewrite it: the setup reaches the decoy.
    git(&wt, &["status", "--porcelain"]);
    assert_ne!(std::fs::read(decoy.join(".git/index")).unwrap(), index);
}

/// A clean job worktree on `task/web-1-<name>` under the jobs directory,
/// made from `main` once WEB-1's work is merged there. Returns it and its
/// registered git directory.
async fn clean_job_worktree(s: &Setup, name: &str) -> (PathBuf, PathBuf) {
    work(s, "a.txt").await;
    git(
        &s.alice_dir,
        &["push", "--quiet", "origin", "task/web-1:main"],
    );
    git(&s.alice_dir, &["switch", "--quiet", "main"]);
    let wt = s._tmp.path().join(format!("state/jobs/{name}/worktree"));
    std::fs::create_dir_all(wt.parent().unwrap()).unwrap();
    git(
        &s.alice_dir,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            &format!("task/web-1-{name}"),
            wt.to_str().unwrap(),
            "main",
        ],
    );
    let gd = git(&wt, &["rev-parse", "--path-format=absolute", "--git-dir"]);
    (wt, PathBuf::from(gd))
}

/// An fsmonitor program that leaves `mark` when git starts it.
fn fsmonitor(s: &Setup, mark: &Path) -> PathBuf {
    let prog = s._tmp.path().join("fsmonitor.sh");
    std::fs::write(
        &prog,
        format!("#!/bin/sh\necho ran >> {}\nexit 1\n", mark.display()),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&prog, std::fs::Permissions::from_mode(0o755)).unwrap();
    prog
}

/// `complete`'s clean check of a job worktree is its own status, with the
/// checked directories and the job-tree config, and not `git worktree
/// remove`'s, which starts from the tree's `.git` with neither (AB-5865):
/// an fsmonitor the registered directory's `config.worktree` names is not
/// started, and the clean tree is still removed.
#[tokio::test]
async fn the_clean_check_runs_no_fsmonitor_of_the_registered_directory() {
    let s = setup().await;
    let (wt, gd) = clean_job_worktree(&s, "fsm").await;
    let mark = s._tmp.path().join("fsmonitor-ran");
    let prog = fsmonitor(&s, &mark);
    git(
        &s.alice_dir,
        &["config", "extensions.worktreeConfig", "true"],
    );
    std::fs::write(
        gd.join("config.worktree"),
        format!("[core]\n\tfsmonitor = {}\n", prog.display()),
    )
    .unwrap();
    let g = complete(&s).await.git.unwrap();
    assert!(!mark.exists(), "complete started the fsmonitor");
    assert!(!wt.exists(), "{:?}", g.warnings);
    assert!(
        g.removed_worktrees
            .iter()
            .any(|p| p.ends_with("fsm/worktree"))
    );
}

/// A job worktree whose registered directory's `commondir` names another
/// repository, with the job's branch at the same commit (AB-5865), is kept
/// and no git runs there: the other repository's fsmonitor does not start.
/// `git worktree remove`'s own status followed the `commondir` there.
#[tokio::test]
async fn a_registered_directory_naming_another_repository_is_kept() {
    let s = setup().await;
    let (wt, gd) = clean_job_worktree(&s, "cd").await;
    let decoy = s._tmp.path().join("decoy");
    git(
        s._tmp.path(),
        &[
            "clone",
            "--quiet",
            s.alice_dir.to_str().unwrap(),
            decoy.to_str().unwrap(),
        ],
    );
    git(&decoy, &["branch", "task/web-1-cd", "origin/task/web-1-cd"]);
    let mark = s._tmp.path().join("fsmonitor-ran");
    let prog = fsmonitor(&s, &mark);
    git(
        &decoy,
        &["config", "core.fsmonitor", prog.to_str().unwrap()],
    );
    std::fs::write(
        gd.join("commondir"),
        format!("{}\n", decoy.join(".git").display()),
    )
    .unwrap();
    let g = complete(&s).await.git.unwrap();
    let w = g.warnings.join("\n");
    assert!(
        !mark.exists(),
        "complete started the other repository's fsmonitor"
    );
    assert!(wt.exists(), "{w}");
    assert!(w.contains("does not name"), "{w}");
}

/// A clean job worktree with a submodule checked out is kept, with its
/// submodule's repository, as `git worktree remove` without `--force`
/// kept it (AB-5865).
#[tokio::test]
async fn a_clean_job_worktree_with_a_submodule_is_kept() {
    let s = setup().await;
    let (wt, gd) = clean_job_worktree(&s, "sm").await;
    let sub = s._tmp.path().join("subrepo");
    git(
        s._tmp.path(),
        &["init", "--quiet", "-b", "main", sub.to_str().unwrap()],
    );
    git(
        &sub,
        &[
            "-c",
            "user.name=d",
            "-c",
            "user.email=d@example.com",
            "commit",
            "--quiet",
            "--allow-empty",
            "-m",
            "s",
        ],
    );
    git(
        &wt,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "--quiet",
            sub.to_str().unwrap(),
            "sub",
        ],
    );
    git(
        &wt,
        &[
            "-c",
            "user.name=w",
            "-c",
            "user.email=w@example.com",
            "commit",
            "--quiet",
            "-m",
            "sub",
        ],
    );
    assert_eq!(git(&wt, &["status", "--porcelain"]), "");
    let g = complete(&s).await.git.unwrap();
    let w = g.warnings.join("\n");
    assert!(wt.exists(), "{w}");
    assert!(gd.join("modules/sub/HEAD").is_file(), "{w}");
    assert!(w.contains("submodule"), "{w}");
}

/// Options for a commit in a test's tree.
const AS_W: [&str; 4] = ["-c", "user.name=w", "-c", "user.email=w@example.com"];

/// Commit what is staged at `dir`, or an empty commit.
fn commit_as_w(dir: &Path) {
    let mut args = AS_W.to_vec();
    args.extend(["commit", "--quiet", "--allow-empty", "-m", "c"]);
    git(dir, &args);
}

/// A clean job worktree with a nested repository, its own `.git` directory
/// in it, at a path that is not UTF-8 is kept (AB-5865): the repository's
/// only commit is on no remote. Linux only: macOS file systems refuse such
/// a name.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_nested_repository_at_a_path_that_is_not_utf8_is_kept() {
    use std::os::unix::ffi::OsStrExt;
    let s = setup().await;
    let (wt, _gd) = clean_job_worktree(&s, "nu").await;
    let sub = wt.join(std::ffi::OsStr::from_bytes(b"s\xffb"));
    std::fs::create_dir(&sub).unwrap();
    git(&sub, &["init", "--quiet", "-b", "main"]);
    commit_as_w(&sub);
    git(&wt, &["add", "."]);
    commit_as_w(&wt);
    assert_eq!(git(&wt, &["status", "--porcelain"]), "");
    let g = complete(&s).await.git.unwrap();
    let w = g.warnings.join("\n");
    assert!(sub.join(".git/HEAD").is_file(), "{w}");
    assert!(w.contains("is checked out"), "{w}");
}

/// A clean job worktree whose submodule was deinitialised is kept
/// (AB-5865): git leaves the submodule's repository in the registered
/// directory's `modules`, and a commit there can be on no remote.
#[tokio::test]
async fn a_deinitialised_submodules_repository_is_kept() {
    let s = setup().await;
    let (wt, gd) = clean_job_worktree(&s, "di").await;
    let origin = s._tmp.path().join("subrepo");
    git(
        s._tmp.path(),
        &["init", "--quiet", "-b", "main", origin.to_str().unwrap()],
    );
    commit_as_w(&origin);
    git(
        &wt,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "--quiet",
            origin.to_str().unwrap(),
            "sub",
        ],
    );
    commit_as_w(&wt.join("sub"));
    let only_here = git(&wt.join("sub"), &["rev-parse", "HEAD"]);
    git(&wt, &["add", "sub"]);
    commit_as_w(&wt);
    git(&wt, &["submodule", "--quiet", "deinit", "sub"]);
    assert!(!wt.join("sub/.git").exists());
    assert_eq!(git(&wt, &["status", "--porcelain"]), "");
    let g = complete(&s).await.git.unwrap();
    let w = g.warnings.join("\n");
    let modules = gd.join("modules/sub");
    assert!(modules.is_dir(), "{w}");
    assert_eq!(git(&modules, &["cat-file", "-t", &only_here]), "commit");
    assert!(w.contains("has submodule repositories"), "{w}");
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

fn gid(n: u32) -> String {
    format!("g19a2b3c4-100-{n}-0a1b2c3d")
}

fn jid(n: u32) -> String {
    format!("19a2b3c4-100-{n}-0a1b2c3d")
}

struct SlotAttempt {
    attempt_id: String,
    job_id: String,
    branch: String,
    commit: String,
}

async fn create_group(s: &Setup, group_id: &str, workers: &[&str]) {
    let base = git(&s.alice_dir, &["rev-parse", "origin/main"]);
    s.svc
        .create_group(
            &s.lead,
            &NewGroup {
                task: "WEB-1".into(),
                group: group_id.into(),
                repo: s.remote.to_str().unwrap().into(),
                base_commit: base,
                handoff_id: None,
                prompt_sha256: "a".repeat(64),
                task_text_sha256: "b".repeat(64),
                workers: workers.iter().map(|w| (*w).to_string()).collect(),
            },
        )
        .await
        .unwrap();
}

/// Claim `slot` of `group_id`, commit `file` onto `task/web-1-<group>-<job>`,
/// push it to `origin` (keeping the local branch), release with a group
/// handoff, and record a succeeded attempt.
async fn run_slot(
    s: &Setup,
    worker: &Actor,
    group_id: &str,
    slot: i64,
    job_id: &str,
    file: &str,
) -> SlotAttempt {
    let agent = AgentInfo {
        agent: "pi".into(),
        model: Some("qwen".into()),
        session_id: Some(job_id.into()),
        machine: Some("laptop".into()),
    };
    s.svc
        .claim_task_in(
            worker,
            "WEB-1",
            None,
            Some(&agent),
            Some(&GroupClaim {
                group: group_id.into(),
                slot,
            }),
        )
        .await
        .unwrap();
    let base = git(&s.alice_dir, &["rev-parse", "origin/main"]);
    let branch = format!("task/web-1-{group_id}-{job_id}");
    git(
        &s.alice_dir,
        &["switch", "--quiet", "-c", &branch, "origin/main"],
    );
    std::fs::write(s.alice_dir.join(file), format!("{file}\n")).unwrap();
    git(&s.alice_dir, &["add", file]);
    git(&s.alice_dir, &["commit", "--quiet", "-m", file]);
    let commit = git(&s.alice_dir, &["rev-parse", "HEAD"]);
    git(&s.alice_dir, &["push", "--quiet", "origin", &branch]);
    git(&s.alice_dir, &["switch", "--quiet", "main"]);

    let code = CodeRef {
        repo: s.remote.to_str().unwrap().into(),
        branch: Some(branch.clone()),
        commit: commit.clone(),
    };
    s.svc
        .release_task_job(
            worker,
            "WEB-1",
            Some(TaskState::Review),
            None,
            Some(&NewHandoff {
                body: format!("## Goal\n{file}"),
                code: Some(code.clone()),
                agent: Some(agent.clone()),
            }),
            false,
            Some(job_id),
            None,
        )
        .await
        .unwrap();
    let attempt = s
        .svc
        .record_attempt(
            worker,
            &NewAttempt {
                task: "WEB-1".into(),
                agent,
                worker: Some(worker.display.clone()),
                outcome: AttemptOutcome::Succeeded,
                error: None,
                base_commit: base,
                code: Some(code),
                handoff_id: None,
                duration_ms: Some(100),
                prompt: "p".into(),
                prompt_sources: vec![],
                prompt_template: None,
                prompt_template_version: None,
                trajectory: None,
                trajectory_format: None,
                diff: None,
                usage: None,
                job_id: Some(job_id.into()),
                served_models: None,
                agent_session_id: None,
                idempotency_key: None,
                sibling_refs: None,
                default_branch_commit: None,
                delivered_memories: vec![],
                memory_arm: None,
                memory_fetch_status: None,
            },
        )
        .await
        .unwrap();
    SlotAttempt {
        attempt_id: attempt.id,
        job_id: job_id.into(),
        branch,
        commit,
    }
}

async fn accept_attempt(s: &Setup, attempt_id: &str) {
    s.svc
        .review_attempt(
            &s.lead,
            "WEB-1",
            attempt_id,
            &NewReview {
                verdict: Verdict::Accept,
                findings: vec![],
                claims: vec![],
                corrected_handoff: None,
                corrected_by: None,
                agent: Some(AgentInfo {
                    agent: "claude-code".into(),
                    model: Some("claude-opus-5-5".into()),
                    session_id: None,
                    machine: None,
                }),
                prompt_template: None,
                prompt_template_version: None,
                usage: None,
                usage_window: None,
                usage_omitted: Some("test".into()),
            },
        )
        .await
        .unwrap();
}

/// Add a detached job worktree under `state/jobs/<job_id>/worktree` (matching
/// `forget_group_branch` at the end of a real group job).
fn add_detached_job_worktree(s: &Setup, job_id: &str, commit: &str) -> PathBuf {
    let wt = s
        ._tmp
        .path()
        .join("state/jobs")
        .join(job_id)
        .join("worktree");
    std::fs::create_dir_all(wt.parent().unwrap()).unwrap();
    git(
        &s.alice_dir,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            wt.to_str().unwrap(),
            commit,
        ],
    );
    wt
}

#[tokio::test]
async fn select_attempt_via_client_records_selection_and_deletes_no_branches() {
    let s = setup().await;
    let g1 = gid(1);
    create_group(&s, &g1, &["pi-local", "claude-worker"]).await;
    let a1 = run_slot(&s, &s.worker_a, &g1, 0, &jid(1), "a.txt").await;
    let a2 = run_slot(&s, &s.worker_b, &g1, 1, &jid(2), "b.txt").await;
    accept_attempt(&s, &a1.attempt_id).await;
    accept_attempt(&s, &a2.attempt_id).await;

    let ack = s
        .alice
        .select_attempt(SelectAttemptArgs {
            group: g1.clone(),
            chosen: Some(a1.attempt_id.clone()),
            ranking: None,
            reason: "a1 is simpler".into(),
            agent: None,
            model: "claude-opus-5-5".into(),
        })
        .await
        .unwrap();
    assert_eq!(ack.group, g1);
    assert_eq!(ack.task, "WEB-1");
    assert_eq!(ack.chosen.as_deref(), Some(a1.attempt_id.as_str()));
    assert_eq!(
        ack.ranking,
        vec![vec![a1.attempt_id.clone()], vec![a2.attempt_id.clone()]]
    );
    assert!(ack.handoff_id.is_some());

    // select_attempt deletes no branches so a later selection can name any
    // attempt.
    for b in [&a1.branch, &a2.branch] {
        assert!(has_branch(&s.remote, &format!("refs/heads/{b}")), "{b}");
        assert!(has_branch(&s.alice_dir, &format!("refs/heads/{b}")), "{b}");
    }

    // Re-selecting a2 succeeds, and selecting none moves the task to ready.
    let ack2 = s
        .alice
        .select_attempt(SelectAttemptArgs {
            group: g1.clone(),
            chosen: Some(a2.attempt_id.clone()),
            ranking: Some(vec![
                vec![a2.attempt_id.clone()],
                vec![a1.attempt_id.clone()],
            ]),
            reason: "a2 handles edge cases".into(),
            agent: Some("claude-code".into()),
            model: "claude-opus-5-5".into(),
        })
        .await
        .unwrap();
    assert_eq!(ack2.chosen.as_deref(), Some(a2.attempt_id.as_str()));

    let ack3 = s
        .alice
        .select_attempt(SelectAttemptArgs {
            group: g1.clone(),
            chosen: None,
            ranking: None,
            reason: "start over".into(),
            agent: None,
            model: "claude-opus-5-5".into(),
        })
        .await
        .unwrap();
    assert_eq!(ack3.chosen, None);
    assert_eq!(ack3.task_state, "ready");
    for b in [&a1.branch, &a2.branch] {
        assert!(has_branch(&s.remote, &format!("refs/heads/{b}")), "{b}");
        assert!(has_branch(&s.alice_dir, &format!("refs/heads/{b}")), "{b}");
    }
}

#[tokio::test]
async fn complete_after_selection_deletes_chosen_and_not_chosen_group_branches_everywhere() {
    let s = setup().await;
    let g1 = gid(1);
    create_group(&s, &g1, &["pi-local", "claude-worker"]).await;
    let a1 = run_slot(&s, &s.worker_a, &g1, 0, &jid(1), "a.txt").await;
    let a2 = run_slot(&s, &s.worker_b, &g1, 1, &jid(2), "b.txt").await;
    accept_attempt(&s, &a1.attempt_id).await;
    accept_attempt(&s, &a2.attempt_id).await;

    // Clean detached job worktrees (as left by forget_group_branch) and a job
    // branch record for a2.
    let wt1 = add_detached_job_worktree(&s, &a1.job_id, &a1.commit);
    let wt2 = add_detached_job_worktree(&s, &a2.job_id, &a2.commit);
    let repo = autobahn_client::git::Repo::open(&s.alice_dir)
        .await
        .unwrap();
    autobahn_client::shared_state::register_job_branch(
        &repo,
        &a2.branch,
        "origin",
        &format!("refs/heads/{}", a2.branch),
    )
    .await
    .unwrap();

    s.alice
        .select_attempt(SelectAttemptArgs {
            group: g1.clone(),
            chosen: Some(a1.attempt_id.clone()),
            ranking: None,
            reason: "a1 wins".into(),
            agent: None,
            model: "claude-opus-5-5".into(),
        })
        .await
        .unwrap();

    // Merge the chosen branch into main.
    git(
        &s.alice_dir,
        &["push", "--quiet", "origin", &format!("{}:main", a1.branch)],
    );

    let g = complete(&s).await.git.unwrap();
    assert!(g.warnings.is_empty(), "{:?}", g.warnings);
    assert!(
        g.deleted_remote_group_branches
            .contains(&format!("origin/{}", a1.branch)),
        "{:?}",
        g.deleted_remote_group_branches
    );
    assert!(
        g.deleted_remote_group_branches
            .contains(&format!("origin/{}", a2.branch)),
        "{:?}",
        g.deleted_remote_group_branches
    );
    assert!(
        g.deleted_local_branches.contains(&a1.branch),
        "{:?}",
        g.deleted_local_branches
    );
    assert!(
        g.deleted_local_branches.contains(&a2.branch),
        "{:?}",
        g.deleted_local_branches
    );
    for b in [&a1.branch, &a2.branch] {
        assert!(!has_branch(&s.remote, &format!("refs/heads/{b}")), "{b}");
        assert!(!has_branch(&s.alice_dir, &format!("refs/heads/{b}")), "{b}");
        assert!(
            !has_branch(&s.alice_dir, &format!("refs/remotes/origin/{b}")),
            "tracking ref kept for {b}"
        );
    }
    assert!(!wt1.exists());
    assert!(!wt2.exists());
    assert_eq!(g.removed_worktrees.len(), 2);
    assert!(!autobahn_client::shared_state::has_job_branch_record(&repo, &a2.branch).await);
}

#[tokio::test]
async fn complete_with_no_selection_keeps_all_group_branches() {
    let s = setup().await;
    let g1 = gid(1);
    create_group(&s, &g1, &["pi-local", "claude-worker"]).await;
    let a1 = run_slot(&s, &s.worker_a, &g1, 0, &jid(1), "a.txt").await;
    let a2 = run_slot(&s, &s.worker_b, &g1, 1, &jid(2), "b.txt").await;
    // Even if a1 is already in main, with no selection complete deletes none
    // of the group branches (neither remotely nor locally) and keeps job
    // worktrees.
    git(
        &s.alice_dir,
        &["push", "--quiet", "origin", &format!("{}:main", a1.branch)],
    );
    let wt1 = add_detached_job_worktree(&s, &a1.job_id, &a1.commit);
    let wt2 = add_detached_job_worktree(&s, &a2.job_id, &a2.commit);

    let g = complete(&s).await.git.unwrap();
    assert!(
        g.deleted_remote_group_branches.is_empty(),
        "{:?}",
        g.deleted_remote_group_branches
    );
    assert!(
        g.deleted_local_branches.is_empty(),
        "{:?}",
        g.deleted_local_branches
    );
    assert!(g.removed_worktrees.is_empty(), "{:?}", g.removed_worktrees);
    for b in [&a1.branch, &a2.branch] {
        assert!(has_branch(&s.remote, &format!("refs/heads/{b}")), "{b}");
        assert!(has_branch(&s.alice_dir, &format!("refs/heads/{b}")), "{b}");
    }
    assert!(wt1.exists());
    assert!(wt2.exists());
    let w = g.warnings.join("\n");
    assert!(w.contains("no selection"), "{w}");
}

#[tokio::test]
async fn complete_never_deletes_chosen_branch_before_it_is_in_default() {
    let s = setup().await;
    let g1 = gid(1);
    create_group(&s, &g1, &["pi-local", "claude-worker"]).await;
    let a1 = run_slot(&s, &s.worker_a, &g1, 0, &jid(1), "a.txt").await;
    let a2 = run_slot(&s, &s.worker_b, &g1, 1, &jid(2), "b.txt").await;
    accept_attempt(&s, &a1.attempt_id).await;
    accept_attempt(&s, &a2.attempt_id).await;

    s.alice
        .select_attempt(SelectAttemptArgs {
            group: g1.clone(),
            chosen: Some(a1.attempt_id.clone()),
            ranking: None,
            reason: "a1 wins".into(),
            agent: None,
            model: "claude-opus-5-5".into(),
        })
        .await
        .unwrap();

    // Chosen branch is NOT merged into main yet.
    let g = complete(&s).await.git.unwrap();
    assert!(
        g.deleted_remote_group_branches.is_empty(),
        "{:?}",
        g.deleted_remote_group_branches
    );
    assert!(
        g.deleted_local_branches.is_empty(),
        "{:?}",
        g.deleted_local_branches
    );
    assert!(has_branch(&s.remote, &format!("refs/heads/{}", a1.branch)));
    assert!(has_branch(
        &s.alice_dir,
        &format!("refs/heads/{}", a1.branch)
    ));
    // Not-chosen branch is also kept until the chosen one is merged.
    assert!(has_branch(&s.remote, &format!("refs/heads/{}", a2.branch)));
    assert!(has_branch(
        &s.alice_dir,
        &format!("refs/heads/{}", a2.branch)
    ));
    let w = g.warnings.join("\n");
    assert!(w.contains(&a1.branch) && w.contains(&a1.commit), "{w}");
    assert!(w.contains(&a2.branch) && w.contains(&a2.commit), "{w}");

    // Now squash-merge a1 into main and re-run complete (idempotent on a done
    // task): both branches are deleted everywhere.
    git(&s.alice_dir, &["switch", "--quiet", "main"]);
    git(&s.alice_dir, &["merge", "--quiet", "--squash", &a1.branch]);
    git(&s.alice_dir, &["commit", "--quiet", "-m", "squash a1"]);
    git(&s.alice_dir, &["push", "--quiet", "origin", "main"]);

    let g2 = complete(&s).await.git.unwrap();
    assert!(g2.warnings.is_empty(), "{:?}", g2.warnings);
    for b in [&a1.branch, &a2.branch] {
        assert!(!has_branch(&s.remote, &format!("refs/heads/{b}")), "{b}");
        assert!(!has_branch(&s.alice_dir, &format!("refs/heads/{b}")), "{b}");
    }
}

#[tokio::test]
async fn complete_keeps_not_chosen_branch_that_moved_since_attempt() {
    let s = setup().await;
    let g1 = gid(1);
    create_group(&s, &g1, &["pi-local", "claude-worker"]).await;
    let a1 = run_slot(&s, &s.worker_a, &g1, 0, &jid(1), "a.txt").await;
    let a2 = run_slot(&s, &s.worker_b, &g1, 1, &jid(2), "b.txt").await;
    accept_attempt(&s, &a1.attempt_id).await;
    accept_attempt(&s, &a2.attempt_id).await;

    s.alice
        .select_attempt(SelectAttemptArgs {
            group: g1.clone(),
            chosen: Some(a1.attempt_id.clone()),
            ranking: None,
            reason: "a1 wins".into(),
            agent: None,
            model: "claude-opus-5-5".into(),
        })
        .await
        .unwrap();

    // Push a new commit onto a2's branch after the attempt was recorded.
    git(&s.alice_dir, &["switch", "--quiet", &a2.branch]);
    std::fs::write(s.alice_dir.join("extra.txt"), "extra\n").unwrap();
    git(&s.alice_dir, &["add", "extra.txt"]);
    git(&s.alice_dir, &["commit", "--quiet", "-m", "extra"]);
    let moved_tip = git(&s.alice_dir, &["rev-parse", "HEAD"]);
    git(&s.alice_dir, &["push", "--quiet", "origin", &a2.branch]);
    git(&s.alice_dir, &["switch", "--quiet", "main"]);

    git(
        &s.alice_dir,
        &["push", "--quiet", "origin", &format!("{}:main", a1.branch)],
    );

    let g = complete(&s).await.git.unwrap();
    assert!(!has_branch(&s.remote, &format!("refs/heads/{}", a1.branch)));
    assert!(!has_branch(
        &s.alice_dir,
        &format!("refs/heads/{}", a1.branch)
    ));
    // a2 moved beyond its recorded commit: kept both remotely and locally.
    assert!(has_branch(&s.remote, &format!("refs/heads/{}", a2.branch)));
    assert!(has_branch(
        &s.alice_dir,
        &format!("refs/heads/{}", a2.branch)
    ));
    let w = g.warnings.join("\n");
    assert!(w.contains(&a2.branch) && w.contains(&moved_tip), "{w}");
}

#[tokio::test]
async fn complete_deletes_earlier_groups_and_ignores_never_ran_newer_group() {
    let s = setup().await;
    // Group 1: selected none.
    let g1 = gid(1);
    create_group(&s, &g1, &["pi-local", "claude-worker"]).await;
    let a1 = run_slot(&s, &s.worker_a, &g1, 0, &jid(1), "g1a.txt").await;
    let a2 = run_slot(&s, &s.worker_b, &g1, 1, &jid(2), "g1b.txt").await;
    accept_attempt(&s, &a1.attempt_id).await;
    accept_attempt(&s, &a2.attempt_id).await;
    s.alice
        .select_attempt(SelectAttemptArgs {
            group: g1.clone(),
            chosen: None,
            ranking: None,
            reason: "retry with second group".into(),
            agent: None,
            model: "claude-opus-5-5".into(),
        })
        .await
        .unwrap();

    // Group 2: selected b1.
    let g2 = gid(2);
    create_group(&s, &g2, &["pi-local", "claude-worker"]).await;
    let b1 = run_slot(&s, &s.worker_a, &g2, 0, &jid(3), "g2a.txt").await;
    let b2 = run_slot(&s, &s.worker_b, &g2, 1, &jid(4), "g2b.txt").await;
    accept_attempt(&s, &b1.attempt_id).await;
    accept_attempt(&s, &b2.attempt_id).await;
    s.alice
        .select_attempt(SelectAttemptArgs {
            group: g2.clone(),
            chosen: Some(b1.attempt_id.clone()),
            ranking: None,
            reason: "b1 wins".into(),
            agent: None,
            model: "claude-opus-5-5".into(),
        })
        .await
        .unwrap();

    // Group 3: created and abandoned before any job ran (never ran -> ignored).
    let g3 = gid(3);
    create_group(&s, &g3, &["pi-local", "claude-worker"]).await;
    s.svc
        .abandon_group(&s.lead, &g3, "created by mistake")
        .await
        .unwrap();

    git(
        &s.alice_dir,
        &["push", "--quiet", "origin", &format!("{}:main", b1.branch)],
    );

    let g = complete(&s).await.git.unwrap();
    assert!(g.warnings.is_empty(), "{:?}", g.warnings);
    for b in [&a1.branch, &a2.branch, &b1.branch, &b2.branch] {
        assert!(!has_branch(&s.remote, &format!("refs/heads/{b}")), "{b}");
        assert!(!has_branch(&s.alice_dir, &format!("refs/heads/{b}")), "{b}");
    }
}

#[tokio::test]
async fn complete_keeps_group_branches_when_newer_group_has_no_selection() {
    let s = setup().await;
    // Group 1 has a selection (and its chosen branch is merged).
    let g1 = gid(1);
    create_group(&s, &g1, &["pi-local", "claude-worker"]).await;
    let a1 = run_slot(&s, &s.worker_a, &g1, 0, &jid(1), "g1a.txt").await;
    let a2 = run_slot(&s, &s.worker_b, &g1, 1, &jid(2), "g1b.txt").await;
    accept_attempt(&s, &a1.attempt_id).await;
    accept_attempt(&s, &a2.attempt_id).await;
    s.alice
        .select_attempt(SelectAttemptArgs {
            group: g1.clone(),
            chosen: Some(a1.attempt_id.clone()),
            ranking: None,
            reason: "a1 wins".into(),
            agent: None,
            model: "claude-opus-5-5".into(),
        })
        .await
        .unwrap();
    git(
        &s.alice_dir,
        &["push", "--quiet", "origin", &format!("{}:main", a1.branch)],
    );

    // Group 2 ran after Group 1 and has NO selection yet.
    let g2 = gid(2);
    create_group(&s, &g2, &["pi-local", "claude-worker"]).await;
    let b1 = run_slot(&s, &s.worker_a, &g2, 0, &jid(3), "g2a.txt").await;
    let b2 = run_slot(&s, &s.worker_b, &g2, 1, &jid(4), "g2b.txt").await;

    let g = complete(&s).await.git.unwrap();
    assert!(g.deleted_remote_group_branches.is_empty());
    assert!(g.deleted_local_branches.is_empty());
    for b in [&a1.branch, &a2.branch, &b1.branch, &b2.branch] {
        assert!(has_branch(&s.remote, &format!("refs/heads/{b}")), "{b}");
        assert!(has_branch(&s.alice_dir, &format!("refs/heads/{b}")), "{b}");
    }
    let w = g.warnings.join("\n");
    assert!(w.contains(&g2) && w.contains("no selection"), "{w}");
}

#[tokio::test]
async fn complete_after_selection_of_none_deletes_group_branches() {
    let s = setup().await;
    let g1 = gid(1);
    create_group(&s, &g1, &["pi-local", "claude-worker"]).await;
    let a1 = run_slot(&s, &s.worker_a, &g1, 0, &jid(1), "a.txt").await;
    let a2 = run_slot(&s, &s.worker_b, &g1, 1, &jid(2), "b.txt").await;
    accept_attempt(&s, &a1.attempt_id).await;
    accept_attempt(&s, &a2.attempt_id).await;

    s.alice
        .select_attempt(SelectAttemptArgs {
            group: g1.clone(),
            chosen: None,
            ranking: None,
            reason: "implementing manually on task branch".into(),
            agent: None,
            model: "claude-opus-5-5".into(),
        })
        .await
        .unwrap();

    // Lead does the work on task/web-1 and merges it.
    work(&s, "manual.txt").await;
    git(
        &s.alice_dir,
        &["push", "--quiet", "origin", "task/web-1:main"],
    );
    git(&s.alice_dir, &["switch", "--quiet", "main"]);

    let g = complete(&s).await.git.unwrap();
    assert!(g.warnings.is_empty(), "{:?}", g.warnings);
    assert_eq!(
        g.deleted_remote_branch.as_deref(),
        Some("origin/task/web-1")
    );
    for b in ["task/web-1", &a1.branch, &a2.branch] {
        assert!(!has_branch(&s.remote, &format!("refs/heads/{b}")), "{b}");
        assert!(!has_branch(&s.alice_dir, &format!("refs/heads/{b}")), "{b}");
    }
}

#[tokio::test]
async fn complete_deletes_not_chosen_when_chosen_remote_was_already_deleted_on_merge() {
    let s = setup().await;
    let g1 = gid(1);
    create_group(&s, &g1, &["pi-local", "claude-worker"]).await;
    let a1 = run_slot(&s, &s.worker_a, &g1, 0, &jid(1), "a.txt").await;
    let a2 = run_slot(&s, &s.worker_b, &g1, 1, &jid(2), "b.txt").await;
    accept_attempt(&s, &a1.attempt_id).await;
    accept_attempt(&s, &a2.attempt_id).await;

    s.alice
        .select_attempt(SelectAttemptArgs {
            group: g1.clone(),
            chosen: Some(a1.attempt_id.clone()),
            ranking: None,
            reason: "a1 wins".into(),
            agent: None,
            model: "claude-opus-5-5".into(),
        })
        .await
        .unwrap();

    // Merge a1 into main, then delete a1 on the remote (as GitHub
    // delete-on-merge does) before complete runs.
    git(
        &s.alice_dir,
        &["push", "--quiet", "origin", &format!("{}:main", a1.branch)],
    );
    git(
        &s.alice_dir,
        &["push", "--quiet", "origin", "--delete", &a1.branch],
    );

    let g = complete(&s).await.git.unwrap();
    assert!(g.warnings.is_empty(), "{:?}", g.warnings);
    assert_eq!(
        g.deleted_remote_group_branches,
        vec![format!("origin/{}", a2.branch)]
    );
    for b in [&a1.branch, &a2.branch] {
        assert!(!has_branch(&s.remote, &format!("refs/heads/{b}")), "{b}");
        assert!(!has_branch(&s.alice_dir, &format!("refs/heads/{b}")), "{b}");
    }
}

#[tokio::test]
async fn complete_keeps_dirty_group_worktree_and_checked_out_local_branch() {
    let s = setup().await;
    let g1 = gid(1);
    create_group(&s, &g1, &["pi-local", "claude-worker"]).await;
    let a1 = run_slot(&s, &s.worker_a, &g1, 0, &jid(1), "a.txt").await;
    let a2 = run_slot(&s, &s.worker_b, &g1, 1, &jid(2), "b.txt").await;
    accept_attempt(&s, &a1.attempt_id).await;
    accept_attempt(&s, &a2.attempt_id).await;

    s.alice
        .select_attempt(SelectAttemptArgs {
            group: g1.clone(),
            chosen: Some(a1.attempt_id.clone()),
            ranking: None,
            reason: "a1 wins".into(),
            agent: None,
            model: "claude-opus-5-5".into(),
        })
        .await
        .unwrap();

    // Clean detached worktree for a1; dirty worktree checking out a2.
    let wt1 = add_detached_job_worktree(&s, &a1.job_id, &a1.commit);
    let wt2 = s
        ._tmp
        .path()
        .join("state/jobs")
        .join(&a2.job_id)
        .join("worktree");
    std::fs::create_dir_all(wt2.parent().unwrap()).unwrap();
    git(
        &s.alice_dir,
        &[
            "worktree",
            "add",
            "--quiet",
            wt2.to_str().unwrap(),
            &a2.branch,
        ],
    );
    std::fs::write(wt2.join("scratch.txt"), "wip\n").unwrap();

    git(
        &s.alice_dir,
        &["push", "--quiet", "origin", &format!("{}:main", a1.branch)],
    );

    let g = complete(&s).await.git.unwrap();
    assert!(!wt1.exists());
    assert!(wt2.exists());
    assert!(!has_branch(&s.remote, &format!("refs/heads/{}", a1.branch)));
    assert!(!has_branch(&s.remote, &format!("refs/heads/{}", a2.branch)));
    assert!(!has_branch(
        &s.alice_dir,
        &format!("refs/heads/{}", a1.branch)
    ));
    assert!(has_branch(
        &s.alice_dir,
        &format!("refs/heads/{}", a2.branch)
    ));
    let w = g.warnings.join("\n");
    assert!(
        w.contains("uncommitted") && w.contains("checked out"),
        "{w}"
    );
}

#[tokio::test]
async fn complete_keeps_detached_group_worktree_with_unpushed_commit() {
    let s = setup().await;
    let g1 = gid(1);
    create_group(&s, &g1, &["pi-local", "claude-worker"]).await;
    let a1 = run_slot(&s, &s.worker_a, &g1, 0, &jid(1), "a.txt").await;
    let a2 = run_slot(&s, &s.worker_b, &g1, 1, &jid(2), "b.txt").await;
    accept_attempt(&s, &a1.attempt_id).await;
    accept_attempt(&s, &a2.attempt_id).await;

    s.alice
        .select_attempt(SelectAttemptArgs {
            group: g1.clone(),
            chosen: Some(a1.attempt_id.clone()),
            ranking: None,
            reason: "a1 wins".into(),
            agent: None,
            model: "claude-opus-5-5".into(),
        })
        .await
        .unwrap();

    // Clean detached worktree for a1 at its recorded commit; clean detached
    // worktree for a2 with an extra unpushed commit beyond a2.commit.
    let wt1 = add_detached_job_worktree(&s, &a1.job_id, &a1.commit);
    let wt2 = add_detached_job_worktree(&s, &a2.job_id, &a2.commit);
    std::fs::write(wt2.join("wip_idea.txt"), "extra detached commit\n").unwrap();
    git(&wt2, &["add", "wip_idea.txt"]);
    git(&wt2, &["commit", "--quiet", "-m", "wip on detached HEAD"]);
    let wip_tip = git(&wt2, &["rev-parse", "HEAD"]);

    git(
        &s.alice_dir,
        &["push", "--quiet", "origin", &format!("{}:main", a1.branch)],
    );

    let g = complete(&s).await.git.unwrap();
    assert!(!wt1.exists());
    assert!(
        wt2.exists(),
        "detached worktree with unpushed commit must be kept"
    );
    let w = g.warnings.join("\n");
    assert!(
        w.contains("detached HEAD") && w.contains(&wip_tip),
        "warning should name detached HEAD commit: {w}"
    );
}

/// The chosen attempt's detached worktree, whose `.git` the worker rewrote
/// to name a decoy, is kept: its detached HEAD is read only after the
/// check (AB-2546), so the warning says the read failed, not what the
/// decoy's HEAD holds.
#[tokio::test]
async fn complete_reads_no_detached_head_through_a_redirected_git_file() {
    let s = setup().await;
    let g1 = gid(1);
    create_group(&s, &g1, &["pi-local", "claude-worker"]).await;
    let a1 = run_slot(&s, &s.worker_a, &g1, 0, &jid(1), "a.txt").await;
    let a2 = run_slot(&s, &s.worker_b, &g1, 1, &jid(2), "b.txt").await;
    accept_attempt(&s, &a1.attempt_id).await;
    accept_attempt(&s, &a2.attempt_id).await;
    s.alice
        .select_attempt(SelectAttemptArgs {
            group: g1.clone(),
            chosen: Some(a1.attempt_id.clone()),
            ranking: None,
            reason: "a1 wins".into(),
            agent: None,
            model: "claude-opus-5-5".into(),
        })
        .await
        .unwrap();
    let wt1 = add_detached_job_worktree(&s, &a1.job_id, &a1.commit);
    git(
        &s.alice_dir,
        &["push", "--quiet", "origin", &format!("{}:main", a1.branch)],
    );
    let (decoy, _) = decoy_repo(&s);
    let decoy_head = git(&decoy, &["rev-parse", "HEAD"]);
    redirect("plain", &wt1, &decoy);
    let g = complete(&s).await.git.unwrap();
    let w = g.warnings.join("\n");
    assert!(wt1.exists(), "{w}");
    assert!(w.contains("reading detached HEAD failed"), "{w}");
    assert!(!w.contains(&decoy_head), "{w}");
}

/// Call `select_attempt` through the real `autobahn-client` stdio MCP binary
/// against a real `autobahn-server`, verifying tool wiring, default `agent`,
/// Codex `_meta` model precedence, and that branches stay intact.
#[tokio::test]
async fn select_attempt_mcp_tool_calls_server_and_prefers_codex_model_metadata() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};

    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("autobahn.db");
    let svc = Service::open(db_path.to_str().unwrap()).await.unwrap();
    let app = api::router(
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
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.create_project(&alice, "acme", "WEB", "Website", "", None)
        .await
        .unwrap();
    svc.create_task(
        &alice,
        NewTask {
            project: "WEB".into(),
            title: "MCP select test".into(),
            state: Some(TaskState::Ready),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let (lead, lead_tok) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    let (worker_a, _) = svc
        .create_token("alice", Some("pi-local"), "worker")
        .await
        .unwrap();

    let g1 = gid(10);
    let j1 = jid(10);
    let commit = "1234567890abcdef1234567890abcdef12345678";
    let branch = format!("task/web-1-{g1}-{j1}");
    svc.create_group(
        &lead,
        &NewGroup {
            task: "WEB-1".into(),
            group: g1.clone(),
            repo: "https://example.com/acme/web.git".into(),
            base_commit: "0000000000000000000000000000000000000001".into(),
            handoff_id: None,
            prompt_sha256: "a".repeat(64),
            task_text_sha256: "b".repeat(64),
            workers: vec!["pi-local".into()],
        },
    )
    .await
    .unwrap();
    let agent = AgentInfo {
        agent: "pi".into(),
        model: Some("qwen".into()),
        session_id: Some(j1.clone()),
        machine: None,
    };
    svc.claim_task_in(
        &worker_a,
        "WEB-1",
        None,
        Some(&agent),
        Some(&GroupClaim {
            group: g1.clone(),
            slot: 0,
        }),
    )
    .await
    .unwrap();
    let code = CodeRef {
        repo: "https://example.com/acme/web.git".into(),
        branch: Some(branch),
        commit: commit.into(),
    };
    svc.release_task_job(
        &worker_a,
        "WEB-1",
        Some(TaskState::Review),
        None,
        Some(&NewHandoff {
            body: "## Goal\nfix".into(),
            code: Some(code.clone()),
            agent: Some(agent.clone()),
        }),
        false,
        Some(&j1),
        None,
    )
    .await
    .unwrap();
    let attempt = svc
        .record_attempt(
            &worker_a,
            &NewAttempt {
                task: "WEB-1".into(),
                agent,
                worker: Some("pi-local".into()),
                outcome: AttemptOutcome::Succeeded,
                error: None,
                base_commit: "0000000000000000000000000000000000000001".into(),
                code: Some(code),
                handoff_id: None,
                duration_ms: Some(10),
                prompt: "p".into(),
                prompt_sources: vec![],
                prompt_template: None,
                prompt_template_version: None,
                trajectory: None,
                trajectory_format: None,
                diff: None,
                usage: None,
                job_id: Some(j1),
                served_models: None,
                agent_session_id: None,
                idempotency_key: None,
                sibling_refs: None,
                default_branch_commit: None,
                delivered_memories: vec![],
                memory_arm: None,
                memory_fetch_status: None,
            },
        )
        .await
        .unwrap();
    svc.review_attempt(
        &lead,
        "WEB-1",
        &attempt.id,
        &NewReview {
            verdict: Verdict::Accept,
            findings: vec![],
            claims: vec![],
            corrected_handoff: None,
            corrected_by: None,
            agent: Some(AgentInfo {
                agent: "claude-code".into(),
                model: Some("claude-opus-5-5".into()),
                session_id: None,
                machine: None,
            }),
            prompt_template: None,
            prompt_template_version: None,
            usage: None,
            usage_window: None,
            usage_omitted: Some("test".into()),
        },
    )
    .await
    .unwrap();

    let config_path = tmp.path().join("client.toml");
    std::fs::write(&config_path, "").unwrap();
    let base_clone = base.clone();
    let state_dir = tmp.path().join("state");
    let repo_dir = tmp.path().to_path_buf();
    let attempt_id = attempt.id.clone();
    let g1_clone = g1.clone();
    let resp = tokio::task::spawn_blocking(move || {
        let mut child = Command::new(env!("CARGO_BIN_EXE_autobahn-client"))
            .args([
                "--agent",
                "codex",
                "--token",
                &lead_tok,
                "--server",
                &base_clone,
            ])
            .arg("--config")
            .arg(&config_path)
            .arg("--state-dir")
            .arg(&state_dir)
            .arg("--repo")
            .arg(&repo_dir)
            .env_remove("AUTOBAHN_WORKER")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut send = |v: serde_json::Value| writeln!(stdin, "{v}").unwrap();
        let mut recv = |id: u64| loop {
            let mut line = String::new();
            assert!(stdout.read_line(&mut line).unwrap() > 0, "client exited");
            let v: serde_json::Value = serde_json::from_str(&line).unwrap();
            if v["id"] == id {
                return v;
            }
        };
        send(serde_json::json!({
            "jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "test", "version": "0"}
            }
        }));
        recv(0);
        send(serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        send(serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "select_attempt",
                "arguments": {
                    "group": g1_clone,
                    "chosen": attempt_id,
                    "reason": "good patch",
                    "model": "guessed-model"
                },
                "_meta": {
                    "x-codex-turn-metadata": {
                        "model": "gpt-6.1-sol"
                    }
                }
            }
        }));
        let out = recv(1);
        drop(stdin);
        let _ = child.kill();
        let _ = child.wait();
        out
    })
    .await
    .unwrap();

    assert_ne!(resp["result"]["isError"], true, "{resp}");
    let detail = svc.get_group(&lead, &g1).await.unwrap();
    let sel = detail.selection.expect("selection recorded");
    assert_eq!(sel.chosen.as_deref(), Some(attempt.id.as_str()));
    assert_eq!(sel.agent.as_deref(), Some("codex"));
    assert_eq!(sel.model.as_deref(), Some("gpt-6.1-sol"));
}
