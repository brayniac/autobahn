//! End to end: a real autobahn-server, a bare git remote, and two clones
//! standing in for two machines. alice's claude-code agent works on one and
//! hands off; bob's codex agent picks up on the other.

use std::path::{Path, PathBuf};
use std::process::Command;

use autobahn_client::tracker::Tracker;
use autobahn_client::{CheckpointArgs, Client, PickupArgs};
use autobahn_server::api;
use autobahn_server::model::TaskState;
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
    _tmp: tempfile::TempDir,
    remote: PathBuf,
    alice_dir: PathBuf,
    bob_dir: PathBuf,
    alice: Client,
    bob: Client,
}

async fn setup() -> Setup {
    let svc = Service::open("sqlite::memory:").await.unwrap();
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
    let (_, bob_tok) = svc.create_token("bob", Some("codex"), "").await.unwrap();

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
    let bob_dir = clone("bob");

    let alice = Client {
        tracker: Tracker::new(&base, &alice_tok),
        agent: "claude-code".into(),
        default_dir: alice_dir.clone(),
        machine: Some("laptop".into()),
    };
    let bob = Client {
        tracker: Tracker::new(&base, &bob_tok),
        agent: "codex".into(),
        default_dir: bob_dir.clone(),
        machine: Some("desktop".into()),
    };
    Setup {
        svc,
        _tmp: tmp,
        remote,
        alice_dir,
        bob_dir,
        alice,
        bob,
    }
}

#[tokio::test]
async fn handoff_across_users_agents_and_clones() {
    let s = setup().await;

    // alice picks up a fresh task: claimed, nothing to check out.
    let p = s
        .alice
        .pickup(PickupArgs {
            task: "WEB-1".into(),
            model: Some("claude-opus-5-5".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(p.task["lease_holder"], "alice/claude-code");
    assert!(p.latest_handoff.is_none());
    assert!(p.checked_out.is_none());

    // Checkpoints refuse main.
    let err = s
        .alice
        .checkpoint(CheckpointArgs {
            task: "WEB-1".into(),
            body: "x".into(),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("refusing to checkpoint on main"),
        "{err:#}"
    );

    // Work on a branch; an untracked file is refused unless included.
    git(&s.alice_dir, &["switch", "--quiet", "-c", "login"]);
    std::fs::write(s.alice_dir.join("README.md"), "web\nlogin\n").unwrap();
    std::fs::write(s.alice_dir.join("login.rs"), "fn login() {}\n").unwrap();
    let args = CheckpointArgs {
        task: "WEB-1".into(),
        body: "## Goal\nlogin\n## Left to do\nlogout".into(),
        model: Some("claude-opus-5-5".into()),
        session_id: Some("sess-a".into()),
        ..Default::default()
    };
    let err = s.alice.checkpoint(args.clone()).await.unwrap_err();
    assert!(format!("{err:#}").contains("login.rs"), "{err:#}");

    let cp = s
        .alice
        .checkpoint(CheckpointArgs {
            include_untracked: true,
            ..args.clone()
        })
        .await
        .unwrap();
    let head = git(&s.alice_dir, &["rev-parse", "HEAD"]);
    assert_eq!(cp.committed.as_deref(), Some(head.as_str()));
    assert_eq!(cp.code.commit, head);
    assert_eq!(cp.code.branch.as_deref(), Some("login"));
    assert_eq!(git(&s.remote, &["rev-parse", "refs/heads/login"]), head);
    let h = cp.handoff.unwrap();
    assert_eq!(h.author, "alice/claude-code");
    assert_eq!(h.agent.as_ref().unwrap().machine.as_deref(), Some("laptop"));
    assert_eq!(h.code.as_ref().unwrap().commit, head);

    // Releasing with a clean tree makes no commit and still records a handoff.
    let rel = s
        .alice
        .checkpoint(CheckpointArgs {
            release: true,
            note: Some("end of day".into()),
            body: "## Goal\nlogin\n## Left to do\nlogout button".into(),
            ..args.clone()
        })
        .await
        .unwrap();
    assert_eq!(rel.committed, None);
    assert_eq!(rel.task.as_ref().unwrap()["state"], "ready");
    assert_eq!(
        rel.handoff.unwrap().body,
        "## Goal\nlogin\n## Left to do\nlogout button"
    );

    // bob, on another clone with a different agent, picks it up.
    let p = s
        .bob
        .pickup(PickupArgs {
            task: "WEB-1".into(),
            model: Some("gpt-5.5-codex".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(p.task["lease_holder"], "bob/codex");
    let h = p.latest_handoff.unwrap();
    assert_eq!(h.body, "## Goal\nlogin\n## Left to do\nlogout button");
    assert_eq!(
        h.agent.as_ref().unwrap().session_id.as_deref(),
        Some("sess-a")
    );
    assert_eq!(p.checkout_skipped, None);
    assert_eq!(p.checked_out.unwrap().commit, head);
    assert_eq!(git(&s.bob_dir, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        git(&s.bob_dir, &["symbolic-ref", "--short", "HEAD"]),
        "login"
    );
    assert!(s.bob_dir.join("login.rs").exists());

    // The server's history shows both agents.
    let bob_actor = s.svc.create_user("viewer", "V", true).await.unwrap();
    let d = s.svc.get_task(&bob_actor, "WEB-1").await.unwrap();
    let claims: Vec<String> = d
        .history
        .iter()
        .filter(|e| e.kind == "task_claimed")
        .map(|e| e.data["agent"]["agent"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(claims, ["claude-code", "codex"]);
}

#[tokio::test]
async fn pickup_keeps_the_claim_when_checkout_is_not_possible() {
    let s = setup().await;
    s.alice
        .pickup(PickupArgs {
            task: "WEB-1".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    git(&s.alice_dir, &["switch", "--quiet", "-c", "login"]);
    std::fs::write(s.alice_dir.join("README.md"), "changed\n").unwrap();
    s.alice
        .checkpoint(CheckpointArgs {
            task: "WEB-1".into(),
            body: "notes".into(),
            release: true,
            ..Default::default()
        })
        .await
        .unwrap();

    // bob has uncommitted changes: the claim succeeds, the checkout is
    // skipped, and the result says why.
    std::fs::write(s.bob_dir.join("README.md"), "bob's edit\n").unwrap();
    let p = s
        .bob
        .pickup(PickupArgs {
            task: "WEB-1".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(p.task["lease_holder"], "bob/codex");
    assert!(p.checked_out.is_none());
    let why = p.checkout_skipped.unwrap();
    assert!(why.contains("uncommitted changes"), "{why}");
    assert_eq!(
        git(&s.bob_dir, &["symbolic-ref", "--short", "HEAD"]),
        "main"
    );
}

#[tokio::test]
async fn pickup_refuses_to_move_a_diverged_local_branch() {
    let s = setup().await;
    s.alice
        .pickup(PickupArgs {
            task: "WEB-1".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    git(&s.alice_dir, &["switch", "--quiet", "-c", "login"]);
    std::fs::write(s.alice_dir.join("a.txt"), "a\n").unwrap();
    s.alice
        .checkpoint(CheckpointArgs {
            task: "WEB-1".into(),
            body: "notes".into(),
            include_untracked: true,
            release: true,
            ..Default::default()
        })
        .await
        .unwrap();

    // bob already has a local "login" branch with his own commit.
    git(&s.bob_dir, &["switch", "--quiet", "-c", "login"]);
    std::fs::write(s.bob_dir.join("b.txt"), "b\n").unwrap();
    git(&s.bob_dir, &["add", "b.txt"]);
    git(&s.bob_dir, &["commit", "--quiet", "-m", "bob's work"]);
    let bob_head = git(&s.bob_dir, &["rev-parse", "HEAD"]);
    git(&s.bob_dir, &["switch", "--quiet", "main"]);

    let p = s
        .bob
        .pickup(PickupArgs {
            task: "WEB-1".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let why = p.checkout_skipped.unwrap();
    assert!(why.contains("diverged"), "{why}");
    // bob's commit is untouched.
    assert_eq!(
        git(&s.bob_dir, &["rev-parse", "refs/heads/login"]),
        bob_head
    );
}

async fn claimed(s: &Setup) {
    s.alice
        .pickup(PickupArgs {
            task: "WEB-1".into(),
            ..Default::default()
        })
        .await
        .unwrap();
}

fn cp(body: &str) -> CheckpointArgs {
    CheckpointArgs {
        task: "WEB-1".into(),
        body: body.into(),
        include_untracked: true,
        ..Default::default()
    }
}

#[tokio::test]
async fn checkpoint_on_main_makes_no_commit() {
    let s = setup().await;
    claimed(&s).await;
    let before = git(&s.alice_dir, &["rev-parse", "HEAD"]);
    std::fs::write(s.alice_dir.join("README.md"), "edited\n").unwrap();
    assert!(s.alice.checkpoint(cp("x")).await.is_err());
    assert_eq!(git(&s.alice_dir, &["rev-parse", "HEAD"]), before);
}

#[tokio::test]
async fn checkpoint_refuses_a_merge_in_progress() {
    let s = setup().await;
    claimed(&s).await;
    let d = &s.alice_dir;
    git(d, &["switch", "--quiet", "-c", "other"]);
    std::fs::write(d.join("README.md"), "other\n").unwrap();
    git(d, &["commit", "--quiet", "-am", "other"]);
    git(d, &["switch", "--quiet", "-c", "login", "main"]);
    std::fs::write(d.join("README.md"), "login\n").unwrap();
    git(d, &["commit", "--quiet", "-am", "login"]);
    // Conflicting merge leaves MERGE_HEAD and markers in README.md.
    let status = Command::new("git")
        .arg("-C")
        .arg(d)
        .args(["merge", "--quiet", "other"])
        .output()
        .unwrap()
        .status;
    assert!(!status.success());
    let err = s.alice.checkpoint(cp("x")).await.unwrap_err();
    assert!(
        format!("{err:#}").contains("merge is in progress"),
        "{err:#}"
    );
    // Nothing reached the remote.
    assert!(
        !Command::new("git")
            .arg("-C")
            .arg(&s.remote)
            .args(["rev-parse", "--verify", "-q", "refs/heads/login"])
            .output()
            .unwrap()
            .status
            .success()
    );
}

#[tokio::test]
async fn checkpoint_pushes_to_a_differently_named_upstream() {
    let s = setup().await;
    claimed(&s).await;
    let d = &s.alice_dir;
    git(
        d,
        &["push", "--quiet", "origin", "main:refs/heads/team-feat"],
    );
    git(d, &["fetch", "--quiet", "origin"]);
    git(
        d,
        &[
            "switch",
            "--quiet",
            "-c",
            "mywork",
            "--track",
            "origin/team-feat",
        ],
    );
    std::fs::write(d.join("README.md"), "mine\n").unwrap();
    let r = s.alice.checkpoint(cp("x")).await.unwrap();
    assert_eq!(r.code.branch.as_deref(), Some("team-feat"));
    let head = git(d, &["rev-parse", "HEAD"]);
    assert_eq!(git(&s.remote, &["rev-parse", "refs/heads/team-feat"]), head);
    // The user's upstream config is untouched.
    assert_eq!(
        git(d, &["config", "--get", "branch.mywork.merge"]),
        "refs/heads/team-feat"
    );
}

#[tokio::test]
async fn branch_that_inherited_mains_upstream_gets_its_own() {
    let s = setup().await;
    claimed(&s).await;
    let d = &s.alice_dir;
    // As with branch.autoSetupMerge=inherit: login tracks origin/main.
    git(
        d,
        &["switch", "--quiet", "-c", "login", "--track", "origin/main"],
    );
    std::fs::write(d.join("README.md"), "login\n").unwrap();
    let r = s.alice.checkpoint(cp("x")).await.unwrap();
    assert_eq!(r.code.branch.as_deref(), Some("login"));
    let main_before = git(&s.remote, &["rev-parse", "refs/heads/main"]);
    assert_ne!(main_before, git(d, &["rev-parse", "HEAD"]));
    assert_eq!(
        git(d, &["config", "--get", "branch.login.merge"]),
        "refs/heads/login"
    );
}

#[tokio::test]
async fn failed_commit_hook_unstages_untracked_files() {
    let s = setup().await;
    claimed(&s).await;
    let d = &s.alice_dir;
    git(d, &["switch", "--quiet", "-c", "login"]);
    let hook = d.join(".git/hooks/pre-commit");
    std::fs::write(&hook, "#!/bin/sh\necho 'hook says no'\nexit 1\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(d.join("new.rs"), "x\n").unwrap();
    let err = s.alice.checkpoint(cp("x")).await.unwrap_err();
    assert!(format!("{err:#}").contains("hook says no"), "{err:#}");
    // new.rs is untracked again, so a later call without include_untracked
    // refuses instead of committing it.
    assert_eq!(git(d, &["status", "--porcelain"]), "?? new.rs");
}

#[tokio::test]
async fn checkout_rejects_a_branch_name_that_is_an_option() {
    let s = setup().await;
    let repo = autobahn_client::git::Repo::open(&s.bob_dir).await.unwrap();
    let head = git(&s.bob_dir, &["rev-parse", "HEAD"]);
    let marker = s.bob_dir.join("PWNED");
    let evil = format!("--upload-pack=touch {};git-upload-pack", marker.display());
    let err = repo
        .checkout_handoff("origin", Some(&evil), &head)
        .await
        .unwrap_err();
    // Rejected by the client's own check, before any git command runs.
    assert!(format!("{err:#}").starts_with("handoff branch"), "{err:#}");
    assert!(!marker.exists());
}

#[tokio::test]
async fn pickup_refuses_a_commit_that_is_only_local() {
    let s = setup().await;
    let d = &s.bob_dir;
    std::fs::write(d.join("local.txt"), "x\n").unwrap();
    git(d, &["add", "local.txt"]);
    git(d, &["commit", "--quiet", "-m", "local only"]);
    let local = git(d, &["rev-parse", "HEAD"]);
    git(d, &["switch", "--quiet", "--detach", "HEAD~1"]);
    let repo = autobahn_client::git::Repo::open(d).await.unwrap();
    let err = repo
        .checkout_handoff("origin", None, &local)
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("was it pushed"), "{err:#}");
}

/// After the project key changes (WEB to SITE), pickup by the new ref checks
/// out the handoff's branch task/web-1, and the next checkpoint pushes to it;
/// no task/site-1 appears.
#[tokio::test]
async fn pickup_after_a_project_rename_continues_the_old_branch() {
    let s = setup().await;
    s.alice
        .pickup(PickupArgs {
            task: "WEB-1".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    git(&s.alice_dir, &["switch", "--quiet", "-c", "task/web-1"]);
    std::fs::write(s.alice_dir.join("README.md"), "web\nlogin\n").unwrap();
    let cp = s
        .alice
        .checkpoint(CheckpointArgs {
            task: "WEB-1".into(),
            body: "## Goal\nlogin".into(),
            release: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let head = cp.code.commit.clone();
    assert_eq!(cp.code.branch.as_deref(), Some("task/web-1"));

    s.svc.rename_project("WEB", "SITE", false).await.unwrap();

    let p = s
        .bob
        .pickup(PickupArgs {
            task: "SITE-1".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(p.task["ref"], "SITE-1");
    assert_eq!(p.checkout_skipped, None);
    assert_eq!(git(&s.bob_dir, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        git(&s.bob_dir, &["symbolic-ref", "--short", "HEAD"]),
        "task/web-1"
    );
    std::fs::write(s.bob_dir.join("README.md"), "web\nlogin\nlogout\n").unwrap();
    let cp = s
        .bob
        .checkpoint(CheckpointArgs {
            task: "SITE-1".into(),
            body: "## Goal\nlogout".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(cp.code.branch.as_deref(), Some("task/web-1"));
    assert_eq!(
        git(&s.remote, &["rev-parse", "refs/heads/task/web-1"]),
        cp.code.commit
    );
    assert_eq!(
        git(&s.remote, &["branch", "--list", "task/*"]),
        "task/web-1"
    );
}
