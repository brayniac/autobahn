//! `commit_all` refuses a rebase that is in progress and accepts one that
//! finished. git can leave REBASE_HEAD behind after a rebase has finished
//! (when its last pick stopped on a conflict), so the check must not rely
//! on it.

use std::path::Path;

use autobahn_client::git::Repo;

fn git(dir: &Path, args: &[&str]) -> bool {
    hygiene::git_command(dir, args)
        .env("GIT_EDITOR", "true")
        .output()
        .unwrap()
        .status
        .success()
}

fn git_ok(dir: &Path, args: &[&str]) {
    assert!(git(dir, args), "git {args:?} failed");
}

/// A repo on `topic` with `main` one conflicting commit ahead.
fn conflicted(dir: &Path) {
    git_ok(dir, &["init", "--quiet", "-b", "main"]);
    git_ok(dir, &["config", "user.email", "t@example.com"]);
    git_ok(dir, &["config", "user.name", "t"]);
    git_ok(dir, &["config", "commit.gpgsign", "false"]);
    std::fs::write(dir.join("f"), "base\n").unwrap();
    git_ok(dir, &["add", "f"]);
    git_ok(dir, &["commit", "--quiet", "-m", "base"]);
    git_ok(dir, &["switch", "--quiet", "-c", "topic"]);
    std::fs::write(dir.join("f"), "topic\n").unwrap();
    git_ok(dir, &["commit", "--quiet", "-am", "topic"]);
    git_ok(dir, &["switch", "--quiet", "main"]);
    std::fs::write(dir.join("f"), "main\n").unwrap();
    git_ok(dir, &["commit", "--quiet", "-am", "main"]);
    git_ok(dir, &["switch", "--quiet", "topic"]);
}

/// `dir` is on `topic`, which conflicts with main when rebased.
async fn run_case(dir: &Path) {
    assert!(!git(dir, &["rebase", "main"]), "rebase should conflict");
    let repo = Repo::open(dir).await.unwrap();
    std::fs::write(dir.join("g"), "x\n").unwrap();
    let err = repo.commit_all("topic", "m", true, &[]).await.unwrap_err();
    assert!(
        format!("{err:#}").contains("rebase is in progress"),
        "{err:#}"
    );
    std::fs::remove_file(dir.join("g")).unwrap();
    std::fs::write(dir.join("f"), "resolved\n").unwrap();
    git_ok(dir, &["add", "f"]);
    git_ok(dir, &["rebase", "--continue"]);
    // The premise: git left REBASE_HEAD although the rebase is over.
    assert!(git(dir, &["rev-parse", "-q", "--verify", "REBASE_HEAD"]));
    std::fs::write(dir.join("g"), "x\n").unwrap();
    repo.commit_all("topic", "m", true, &[]).await.unwrap();
}

#[tokio::test]
async fn finished_rebase_passes_and_stopped_rebase_fails() {
    let tmp = tempfile::tempdir().unwrap();
    conflicted(tmp.path());
    run_case(tmp.path()).await;
}

#[tokio::test]
async fn same_in_a_linked_worktree() {
    let tmp = tempfile::tempdir().unwrap();
    let main = tmp.path().join("main");
    std::fs::create_dir(&main).unwrap();
    conflicted(&main);
    git_ok(&main, &["switch", "--quiet", "main"]);
    let wt = tmp.path().join("wt");
    git_ok(
        &main,
        &["worktree", "add", "--quiet", wt.to_str().unwrap(), "topic"],
    );
    run_case(&wt).await;
}

/// A stopped `git am` uses rebase-apply; it is named as a git am.
#[tokio::test]
async fn stopped_git_am_is_refused_with_the_am_message() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    conflicted(dir);
    let patch = hygiene::git_command(dir, &["format-patch", "--stdout", "main..topic"])
        .output()
        .unwrap()
        .stdout;
    std::fs::write(dir.join("p.mbox"), patch).unwrap();
    git_ok(dir, &["switch", "--quiet", "main"]);
    assert!(!git(dir, &["am", "p.mbox"]), "am should conflict");
    let repo = Repo::open(dir).await.unwrap();
    let err = repo.commit_all("main2", "m", true, &[]).await.unwrap_err();
    assert!(
        format!("{err:#}").contains("git am is in progress"),
        "{err:#}"
    );
}

/// A stopped `git rebase --apply` also uses rebase-apply; it is a rebase.
#[tokio::test]
async fn stopped_rebase_apply_is_named_a_rebase() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    conflicted(dir);
    assert!(
        !git(dir, &["rebase", "--apply", "main"]),
        "rebase should conflict"
    );
    let repo = Repo::open(dir).await.unwrap();
    let err = repo.commit_all("topic", "m", true, &[]).await.unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("rebase is in progress"), "{msg}");
    assert!(!msg.contains("git am"), "{msg}");
}

/// A range cherry-pick resolved with `git commit` leaves .git/sequencer.
#[tokio::test]
async fn unfinished_cherry_pick_sequence_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    conflicted(dir);
    // Two commits on topic; the first conflicts with main.
    std::fs::write(dir.join("h"), "h\n").unwrap();
    git_ok(dir, &["add", "h"]);
    git_ok(dir, &["commit", "--quiet", "-m", "second"]);
    git_ok(dir, &["switch", "--quiet", "main"]);
    assert!(
        !git(dir, &["cherry-pick", "main..topic"]),
        "should conflict"
    );
    std::fs::write(dir.join("f"), "resolved\n").unwrap();
    git_ok(dir, &["add", "f"]);
    git_ok(dir, &["commit", "--quiet", "-m", "resolved"]);
    assert!(!git(
        dir,
        &["rev-parse", "-q", "--verify", "CHERRY_PICK_HEAD"]
    ));
    let repo = Repo::open(dir).await.unwrap();
    std::fs::write(dir.join("g"), "x\n").unwrap();
    let err = repo.commit_all("main2", "m", true, &[]).await.unwrap_err();
    assert!(
        format!("{err:#}").contains("sequence has picks left"),
        "{err:#}"
    );
}

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;
