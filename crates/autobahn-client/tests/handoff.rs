//! End to end: a real autobahn-server, a bare git remote, and two clones
//! standing in for two machines. alice's claude-code agent works on one and
//! hands off; bob's codex agent picks up on the other.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use autobahn_client::tracker::Tracker;
use autobahn_client::{CheckpointArgs, Client, PickupArgs};
use autobahn_server::api;
use autobahn_server::model::TaskState;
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
    _tmp: tempfile::TempDir,
    /// Keeps the file-backed database alive (see `setup()`).
    _db_tmp: tempfile::TempDir,
    remote: PathBuf,
    alice_dir: PathBuf,
    bob_dir: PathBuf,
    alice: Client,
    bob: Client,
    base: String,
    bob_tok: String,
}

async fn setup() -> Setup {
    // A file database: `stdio_calls` runs the client binary as a subprocess
    // over HTTP against this in-process server, and a subprocess that exits
    // with a request in flight closes its connection. The server drops the
    // query, and with `sqlite::memory:` that can close the pool's one
    // connection and the database with it ("no such table: actors"). Same
    // reason as in `dispatch.rs`.
    let db_tmp = tempfile::tempdir().unwrap();
    let svc = Service::open(&format!(
        "sqlite://{}",
        db_tmp.path().join("db.sqlite").display()
    ))
    .await
    .unwrap();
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
        state_dir: None,
    };
    let bob = Client {
        tracker: Tracker::new(&base, &bob_tok),
        agent: "codex".into(),
        default_dir: bob_dir.clone(),
        machine: Some("desktop".into()),
        state_dir: None,
    };
    Setup {
        svc,
        _tmp: tmp,
        _db_tmp: db_tmp,
        remote,
        alice_dir,
        bob_dir,
        alice,
        bob,
        base,
        bob_tok,
    }
}

#[tokio::test]
async fn handoff_across_users_agents_and_clones() {
    let s = setup().await;

    // alice picks up a fresh task: claimed, and put on its own branch at
    // the remote's main.
    let main = git(&s.remote, &["rev-parse", "main"]);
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
    let c = p.checked_out.unwrap();
    assert_eq!(c.branch.as_deref(), Some("task/web-1"));
    assert_eq!(c.commit, main);
    assert_eq!(
        git(&s.alice_dir, &["symbolic-ref", "--short", "HEAD"]),
        "task/web-1"
    );

    // Checkpoints refuse main.
    git(&s.alice_dir, &["switch", "--quiet", "main"]);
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
    // The result names the handoff but does not echo its body.
    let sent = serde_json::to_value(&rel).unwrap();
    assert!(sent["handoff"]["id"].is_string(), "{sent}");
    assert!(!sent.to_string().contains("logout button"), "{sent}");
    // The released task is the brief: no body or acceptance.
    let t = rel.task.as_ref().unwrap();
    assert!(
        t.get("body").is_none() && t.get("acceptance").is_none(),
        "{t}"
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

/// pickup of a task a held actor proposed returns the server's refusal and
/// leaves the repository alone (AB-155).
#[tokio::test]
async fn pickup_of_a_proposed_task_returns_the_servers_refusal() {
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
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let head = git(&s.alice_dir, &["rev-parse", "--abbrev-ref", "HEAD"]);
    let err = s
        .alice
        .pickup(PickupArgs {
            task: t.reference.clone(),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("waiting for acceptance"),
        "{err:#}"
    );
    assert_eq!(
        git(&s.alice_dir, &["rev-parse", "--abbrev-ref", "HEAD"]),
        head
    );
}

/// pickup by an actor whose can_claim setting is off returns the server's
/// refusal and leaves the repository alone (AB-155).
#[tokio::test]
async fn pickup_by_an_actor_that_cannot_claim_returns_the_servers_refusal() {
    let s = setup().await;
    s.svc
        .set_actor_can_claim("alice", Some("claude-code"), false)
        .await
        .unwrap();
    let head = git(&s.alice_dir, &["rev-parse", "--abbrev-ref", "HEAD"]);
    let err = s
        .alice
        .pickup(PickupArgs {
            task: "WEB-1".into(),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("can_claim"), "{err:#}");
    assert_eq!(
        git(&s.alice_dir, &["rev-parse", "--abbrev-ref", "HEAD"]),
        head
    );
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
    git(&s.alice_dir, &["switch", "--quiet", "main"]);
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
    let status = hygiene::git_command(d, &["merge", "--quiet", "other"])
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
        !hygiene::git_command(
            &s.remote,
            &["rev-parse", "--verify", "-q", "refs/heads/login"]
        )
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
    write_exe::write_exe(&hook, "#!/bin/sh\necho 'hook says no'\nexit 1\n");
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
    // pickup put alice on the task branch.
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

/// Run the client binary as bob's codex agent over stdio, send each
/// `(tool, arguments, _meta)` call, and return each response's `result`.
async fn stdio_calls(s: &Setup, calls: Vec<(&'static str, Value, Value)>) -> Vec<Value> {
    let tok = s.bob_tok.clone();
    stdio_calls_as(s, "codex", &tok, None, calls).await
}

/// [`stdio_calls`] with the `--agent` the client works for and the token it
/// is given, and with `bin` prepended to its `PATH` for a test that puts a
/// stand-in for another program where it looks programs up.
async fn stdio_calls_as(
    s: &Setup,
    agent: &str,
    tok: &str,
    bin: Option<&Path>,
    calls: Vec<(&'static str, Value, Value)>,
) -> Vec<Value> {
    let (base, dir) = (s.base.clone(), s.bob_dir.clone());
    let (agent, tok) = (agent.to_string(), tok.to_string());
    let path = bin.map(|b| {
        let mut p = b.as_os_str().to_os_string();
        p.push(":");
        p.push(std::env::var_os("PATH").unwrap_or_default());
        p
    });
    tokio::task::spawn_blocking(move || {
        let state = tempfile::tempdir().unwrap();
        let config = state.path().join("client.toml");
        std::fs::write(&config, "").unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_autobahn-client"));
        cmd.args(["--agent", &agent, "--machine", "desktop", "--token", &tok])
            .args(["--server", &base])
            .arg("--config")
            .arg(&config)
            .arg("--state-dir")
            .arg(state.path().join("state"))
            .arg("--repo")
            .arg(&dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(p) = &path {
            cmd.env("PATH", p);
        }
        let mut child = cmd.spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut send = |v: Value| writeln!(stdin, "{v}").unwrap();
        let mut recv = |id: u64| loop {
            let mut line = String::new();
            assert!(stdout.read_line(&mut line).unwrap() > 0, "client exited");
            let v: Value = serde_json::from_str(&line).unwrap();
            if v["id"] == id {
                return v["result"].clone();
            }
        };
        send(
            json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{
            "protocolVersion":"2025-06-18","capabilities":{},
            "clientInfo":{"name":"codex-mcp-client","version":"0.173.0"}}}),
        );
        recv(0);
        send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        let mut out = Vec::new();
        for (i, (tool, args, meta)) in calls.into_iter().enumerate() {
            let id = i as u64 + 1;
            send(json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
                "params":{"_meta":meta,"name":tool,"arguments":args}}));
            out.push(recv(id));
        }
        drop(stdin);
        let _ = child.kill();
        let _ = child.wait();
        out
    })
    .await
    .unwrap()
}

/// The `_meta` codex-cli 0.173.0 sent with a tools/call (captured with a
/// probe MCP server), trimmed to the keys that identify the session.
fn codex_meta(id: &str) -> Value {
    json!({
        "callId": "exec-b05a06b0-7cfe-4f6e-828e-086aff90566c",
        "x-codex-turn-metadata": {
            "session_id": id,
            "thread_id": id,
            "turn_id": "01a23933-bb94-7ec3-a477-2d1629bc865a",
            "model": "gpt-6.1-sol",
            "codex_version": "0.173.0"
        },
        "threadId": id,
        "sessionId": id,
        "progressToken": 1
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_codex_session_id_in_the_request_metadata_is_recorded() {
    let s = setup().await;
    let thread = "01a23933-b856-7a70-ae1f-8359c9b23d29";
    git(&s.bob_dir, &["switch", "--quiet", "-c", "login"]);
    std::fs::write(s.bob_dir.join("login.rs"), "fn login() {}\n").unwrap();
    // Each round is a pickup and a checkpoint with release, both given the
    // same session_id argument (or none) and the same metadata, so each
    // round records one claim and one handoff.
    let rounds = [
        // No session_id argument: the metadata's is used.
        (json!({}), codex_meta(thread)),
        // The metadata wins over an explicit session_id.
        (json!({"session_id": "guessed"}), codex_meta(thread)),
        // Without the metadata, the argument is used.
        (json!({"session_id": "given"}), json!({})),
        // An empty argument counts as none.
        (json!({"session_id": ""}), json!({})),
        // An empty id in the metadata counts as none.
        (json!({"session_id": "given"}), codex_meta("")),
        // No metadata and no argument: none.
        (json!({}), json!({})),
    ];
    let mut calls = Vec::new();
    for (extra, meta) in &rounds {
        let mut pickup = json!({"task": "WEB-1"});
        let mut checkpoint = json!({"task": "WEB-1", "body": "## Goal\nlogin",
            "include_untracked": true, "release": true});
        for (k, v) in extra.as_object().unwrap() {
            pickup[k] = v.clone();
            checkpoint[k] = v.clone();
        }
        calls.push(("pickup", pickup, meta.clone()));
        calls.push(("checkpoint", checkpoint, meta.clone()));
    }
    let r = stdio_calls(&s, calls).await;
    for v in &r {
        assert_ne!(v["isError"], true, "{v}");
    }
    let want = [
        json!(thread),
        json!(thread),
        json!("given"),
        Value::Null,
        json!("given"),
        Value::Null,
    ];
    let handoffs: Vec<Value> = [1, 3, 5, 7, 9, 11]
        .iter()
        .map(|&i| r[i]["structuredContent"]["handoff"]["agent"]["session_id"].clone())
        .collect();
    assert_eq!(handoffs, want);

    let viewer = s.svc.create_user("viewer", "V", true).await.unwrap();
    let d = s.svc.get_task(&viewer, "WEB-1").await.unwrap();
    let claims: Vec<Value> = d
        .history
        .iter()
        .filter(|e| e.kind == "task_claimed")
        .map(|e| e.data["agent"]["session_id"].clone())
        .collect();
    assert_eq!(claims, want);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_codex_model_in_the_request_metadata_is_recorded() {
    let s = setup().await;
    git(&s.bob_dir, &["switch", "--quiet", "-c", "login"]);
    std::fs::write(s.bob_dir.join("login.rs"), "fn login() {}\n").unwrap();
    // Each round is a pickup and a checkpoint with release, both given the
    // same model argument (or none) and the same metadata.
    let rounds = [
        // No model argument: the metadata's is used.
        (json!({}), codex_meta("thread")),
        // The metadata wins over an explicit model.
        (json!({"model": "guessed"}), codex_meta("thread")),
        // Without the metadata, the argument is used.
        (json!({"model": "given"}), json!({})),
        // An empty argument counts as none.
        (json!({"model": ""}), json!({})),
        // An empty model in the metadata counts as none.
        (json!({"model": "given"}), codex_meta_model("")),
        // No metadata and no argument: none.
        (json!({}), json!({})),
    ];
    let mut calls = Vec::new();
    for (extra, meta) in &rounds {
        let mut pickup = json!({"task": "WEB-1"});
        let mut checkpoint = json!({"task": "WEB-1", "body": "## Goal\nlogin",
            "include_untracked": true, "release": true});
        for (k, v) in extra.as_object().unwrap() {
            pickup[k] = v.clone();
            checkpoint[k] = v.clone();
        }
        calls.push(("pickup", pickup, meta.clone()));
        calls.push(("checkpoint", checkpoint, meta.clone()));
    }
    let r = stdio_calls(&s, calls).await;
    for v in &r {
        assert_ne!(v["isError"], true, "{v}");
    }
    let want = [
        json!("gpt-6.1-sol"),
        json!("gpt-6.1-sol"),
        json!("given"),
        Value::Null,
        json!("given"),
        Value::Null,
    ];
    let handoffs: Vec<Value> = [1, 3, 5, 7, 9, 11]
        .iter()
        .map(|&i| r[i]["structuredContent"]["handoff"]["agent"]["model"].clone())
        .collect();
    assert_eq!(handoffs, want);

    let viewer = s.svc.create_user("viewer", "V", true).await.unwrap();
    let d = s.svc.get_task(&viewer, "WEB-1").await.unwrap();
    let claims: Vec<Value> = d
        .history
        .iter()
        .filter(|e| e.kind == "task_claimed")
        .map(|e| e.data["agent"]["model"].clone())
        .collect();
    assert_eq!(claims, want);
}

/// `codex_meta` with the model replaced, for the empty-model round.
fn codex_meta_model(model: &str) -> Value {
    let mut m = codex_meta("thread");
    m["x-codex-turn-metadata"]["model"] = json!(model);
    m
}

/// A stand-in `agy` that prints rows in the shape `agy models` prints them
/// (captured 2026-12-19): one `<id>\t<display name>` line per model on
/// stdout. It counts the times it was asked, and one row is invented, so
/// that a run on a machine with a real agy cannot pass on that machine's own
/// list.
const FAKE_AGY: &str = concat!(
    "#!/bin/sh\n",
    "[ \"$1\" = models ] || exit 1\n",
    "printf 'x\\n' >> \"$(dirname \"$0\")/asked\"\n",
    "printf 'gemini-4-hydrogen-high\tGemini Hydrogen (High)\\n'\n",
    "printf 'gemini-4-neon-high\tGemini Neon (High)\\n'\n",
    "printf 'tungsten-x9-high\tTungsten X9 (High)\\n'\n",
);

/// An interactive Antigravity session is told its model by the name agy
/// shows it and writes that name in the `model` argument, so AB-533's round
/// trip recorded "Gemini 4 Hydrogen (High)" on its claim and its handoff
/// (docs/agents.md). The client now maps the name to the id `agy models`
/// gives it (AB-1393).
#[tokio::test(flavor = "multi_thread")]
async fn an_agy_session_records_the_model_id_not_the_name_agy_shows() {
    let s = setup().await;
    let (_, agy_tok) = s
        .svc
        .create_token("bob", Some("antigravity"), "")
        .await
        .unwrap();
    let bin = tempfile::tempdir().unwrap();
    write_exe::write_exe(&bin.path().join("agy"), FAKE_AGY);
    git(&s.bob_dir, &["switch", "--quiet", "-c", "login"]);
    std::fs::write(s.bob_dir.join("login.rs"), "fn login() {}\n").unwrap();
    // Each round is a pickup and a checkpoint with release naming the model
    // the way the session was told it: (what it sent, what is recorded).
    let rounds = [
        // The name agy shows today.
        ("Gemini Hydrogen (High)", "gemini-4-hydrogen-high"),
        // The name agy showed when AB-533 ran, no longer in its list; the id
        // still carries the 4 that name quoted.
        ("Gemini 4 Hydrogen (High)", "gemini-4-hydrogen-high"),
        // A name only this stand-in's list has, so the round fails if the
        // machine's own agy answered instead.
        ("Tungsten X9 (High)", "tungsten-x9-high"),
        // The id itself, recorded as it stands.
        ("gemini-4-hydrogen-high", "gemini-4-hydrogen-high"),
        // A name the list does not name, kept as given rather than dropped.
        ("Gemini Lithium (High)", "Gemini Lithium (High)"),
    ];
    let mut calls = Vec::new();
    for (given, _) in rounds {
        calls.push((
            "pickup",
            json!({"task": "WEB-1", "model": given}),
            json!({}),
        ));
        calls.push((
            "checkpoint",
            json!({"task": "WEB-1", "body": "## Goal\nlogin", "model": given,
                   "include_untracked": true, "release": true}),
            json!({}),
        ));
    }
    let r = stdio_calls_as(&s, "antigravity", &agy_tok, Some(bin.path()), calls).await;
    for v in &r {
        assert_ne!(v["isError"], true, "{v}");
    }
    let want: Vec<Value> = rounds.iter().map(|(_, id)| json!(id)).collect();
    let handoffs: Vec<Value> = (0..rounds.len())
        .map(|i| r[2 * i + 1]["structuredContent"]["handoff"]["agent"]["model"].clone())
        .collect();
    assert_eq!(handoffs, want);

    let viewer = s.svc.create_user("viewer", "V", true).await.unwrap();
    let d = s.svc.get_task(&viewer, "WEB-1").await.unwrap();
    let claimed: Vec<&Value> = d
        .history
        .iter()
        .filter(|e| e.kind == "task_claimed")
        .map(|e| &e.data)
        .collect();
    let claims: Vec<Value> = claimed
        .iter()
        .map(|data| data["agent"]["model"].clone())
        .collect();
    assert_eq!(claimed.len(), rounds.len());
    assert_eq!(claims, want);
    // and it is the antigravity actor that recorded them.
    let agents: Vec<Value> = claimed
        .iter()
        .map(|data| data["agent"]["agent"].clone())
        .collect();
    assert_eq!(agents, vec![json!("antigravity"); claimed.len()]);
    // and agy was asked for its list once for the session, not once per call
    // that named a model: four of these rounds named one by name.
    let asked = std::fs::read_to_string(bin.path().join("asked")).unwrap();
    assert_eq!(asked.lines().count(), 1);
}

/// Make an uncommitted change on a task branch in alice's clone and return
/// HEAD, for checking that a refused checkpoint commits and pushes nothing.
fn dirty_task_branch(s: &Setup) -> String {
    git(&s.alice_dir, &["switch", "--quiet", "-c", "login"]);
    std::fs::write(s.alice_dir.join("README.md"), "web\nlogin\n").unwrap();
    git(&s.alice_dir, &["rev-parse", "HEAD"])
}

/// Assert that a refused checkpoint left alice's clone and the remote alone:
/// HEAD unchanged, the change still uncommitted, no remote branch.
fn assert_nothing_committed_or_pushed(s: &Setup, head: &str, err: &anyhow::Error, want: &str) {
    let msg = format!("{err:#}");
    assert!(
        msg.contains("nothing committed") && msg.contains(want),
        "{msg}"
    );
    assert_eq!(git(&s.alice_dir, &["rev-parse", "HEAD"]), head);
    assert_eq!(git(&s.alice_dir, &["status", "--porcelain"]), "M README.md");
    assert_eq!(git(&s.remote, &["branch", "--list", "login"]), "");
}

#[tokio::test]
async fn checkpoint_of_an_unknown_task_commits_and_pushes_nothing() {
    let s = setup().await;
    claimed(&s).await;
    let head = dirty_task_branch(&s);
    let err = s
        .alice
        .checkpoint(CheckpointArgs {
            task: "WEB-999".into(),
            ..cp("x")
        })
        .await
        .unwrap_err();
    assert_nothing_committed_or_pushed(&s, &head, &err, "not found");
}

#[tokio::test]
async fn checkpoint_of_a_task_leased_to_another_actor_commits_and_pushes_nothing() {
    let s = setup().await;
    s.bob
        .pickup(PickupArgs {
            task: "WEB-1".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let head = dirty_task_branch(&s);
    for release in [false, true] {
        let err = s
            .alice
            .checkpoint(CheckpointArgs { release, ..cp("x") })
            .await
            .unwrap_err();
        assert_nothing_committed_or_pushed(&s, &head, &err, "leased by bob/codex");
    }
}

#[tokio::test]
async fn checkpoint_without_a_lease_follows_the_servers_rules() {
    let s = setup().await;
    let head = dirty_task_branch(&s);
    // Never claimed: the server would refuse the handoff.
    let err = s.alice.checkpoint(cp("x")).await.unwrap_err();
    assert_nothing_committed_or_pushed(&s, &head, &err, "were not its last holder");

    // Claimed and released: alice is the last claimant, so a handoff
    // without release is accepted, and a release is refused.
    claimed(&s).await;
    s.svc
        .release_task(
            &s.svc.create_user("admin", "A", true).await.unwrap(),
            "WEB-1",
            None,
            None,
            None,
            true,
        )
        .await
        .unwrap();
    let err = s
        .alice
        .checkpoint(CheckpointArgs {
            release: true,
            ..cp("x")
        })
        .await
        .unwrap_err();
    assert_nothing_committed_or_pushed(&s, &head, &err, "no lease to release");
    let done = s.alice.checkpoint(cp("x")).await.unwrap();
    assert!(done.committed.is_some());
    assert_eq!(
        git(&s.remote, &["rev-parse", "refs/heads/login"]),
        done.code.commit
    );
}

/// Commit a change to `file` in `dir` and push it to the remote's `to`.
fn commit_and_push(dir: &Path, file: &str, to: &str) -> String {
    std::fs::write(dir.join(file), format!("{file}\n")).unwrap();
    git(dir, &["add", file]);
    git(dir, &["commit", "--quiet", "-m", file]);
    git(dir, &["push", "--quiet", "origin", &format!("HEAD:{to}")]);
    git(dir, &["rev-parse", "HEAD"])
}

async fn bob_pickup(s: &Setup) -> autobahn_client::PickupResult {
    s.bob
        .pickup(PickupArgs {
            task: "WEB-1".into(),
            ..Default::default()
        })
        .await
        .unwrap()
}

fn current_branch(dir: &Path) -> String {
    git(dir, &["symbolic-ref", "--short", "HEAD"])
}

#[tokio::test]
async fn pickup_without_a_handoff_starts_the_task_branch_at_the_remotes_main() {
    let s = setup().await;
    // main moves on after bob cloned, so his local main is stale.
    let tip = commit_and_push(&s.alice_dir, "other.txt", "main");
    let p = bob_pickup(&s).await;
    assert_eq!(p.checkout_skipped, None);
    let c = p.checked_out.unwrap();
    assert_eq!(c.branch.as_deref(), Some("task/web-1"));
    assert_eq!(c.commit, tip);
    assert_eq!(current_branch(&s.bob_dir), "task/web-1");
    assert_eq!(git(&s.bob_dir, &["rev-parse", "HEAD"]), tip);
    let how = p.task_branch.unwrap();
    assert!(how.contains("created task/web-1 at origin/main"), "{how}");

    // checkpoint pushes the new branch under its own name.
    std::fs::write(s.bob_dir.join("README.md"), "web\nbob\n").unwrap();
    let cp = s.bob.checkpoint(cp("x")).await.unwrap();
    assert_eq!(cp.code.branch.as_deref(), Some("task/web-1"));
    assert_eq!(
        git(&s.remote, &["rev-parse", "refs/heads/task/web-1"]),
        cp.code.commit
    );
}

#[tokio::test]
async fn pickup_without_a_handoff_switches_to_an_existing_local_task_branch() {
    let s = setup().await;
    git(&s.bob_dir, &["switch", "--quiet", "-c", "task/web-1"]);
    std::fs::write(s.bob_dir.join("local.txt"), "local\n").unwrap();
    git(&s.bob_dir, &["add", "local.txt"]);
    git(&s.bob_dir, &["commit", "--quiet", "-m", "local"]);
    let local = git(&s.bob_dir, &["rev-parse", "HEAD"]);
    git(&s.bob_dir, &["switch", "--quiet", "main"]);
    // The remote's main moves on; the local branch is not moved.
    commit_and_push(&s.alice_dir, "other.txt", "main");
    let p = bob_pickup(&s).await;
    assert_eq!(p.checkout_skipped, None);
    assert_eq!(p.checked_out.unwrap().commit, local);
    assert_eq!(current_branch(&s.bob_dir), "task/web-1");
    assert_eq!(git(&s.bob_dir, &["rev-parse", "HEAD"]), local);
    assert!(p.task_branch.unwrap().contains("existing local branch"));
}

#[tokio::test]
async fn pickup_without_a_handoff_continues_a_task_branch_on_the_remote() {
    let s = setup().await;
    // Someone pushed task/web-1 without recording a handoff.
    git(&s.alice_dir, &["switch", "--quiet", "-c", "pushed"]);
    let pushed = commit_and_push(&s.alice_dir, "pushed.txt", "task/web-1");
    let p = bob_pickup(&s).await;
    assert_eq!(p.checkout_skipped, None);
    assert_eq!(p.checked_out.unwrap().commit, pushed);
    assert_eq!(current_branch(&s.bob_dir), "task/web-1");
    assert!(
        p.task_branch
            .unwrap()
            .contains("created task/web-1 at origin/task/web-1")
    );
    assert_eq!(
        git(&s.bob_dir, &["config", "branch.task/web-1.merge"]),
        "refs/heads/task/web-1"
    );
}

#[tokio::test]
async fn pickup_without_a_handoff_leaves_a_dirty_tree_alone() {
    let s = setup().await;
    git(&s.bob_dir, &["switch", "--quiet", "-c", "previous"]);
    std::fs::write(s.bob_dir.join("README.md"), "uncommitted\n").unwrap();
    let head = git(&s.bob_dir, &["rev-parse", "HEAD"]);
    let p = bob_pickup(&s).await;
    // The claim stands; the tree is not moved.
    assert_eq!(p.task["lease_holder"], "bob/codex");
    assert!(p.checked_out.is_none());
    assert!(p.task_branch.is_none());
    let why = p.checkout_skipped.unwrap();
    assert!(why.contains("uncommitted changes"), "{why}");
    assert_eq!(current_branch(&s.bob_dir), "previous");
    assert_eq!(git(&s.bob_dir, &["rev-parse", "HEAD"]), head);
    assert_eq!(git(&s.bob_dir, &["status", "--porcelain"]), "M README.md");
    assert!(
        hygiene::git_command(&s.bob_dir, &["rev-parse", "--verify", "-q", "task/web-1"])
            .output()
            .unwrap()
            .stdout
            .is_empty()
    );
}

#[tokio::test]
async fn pickup_without_a_handoff_leaves_a_previous_task_branch() {
    let s = setup().await;
    // bob is on another task's branch with a commit main does not have.
    git(&s.bob_dir, &["switch", "--quiet", "-c", "task/web-0"]);
    std::fs::write(s.bob_dir.join("zero.txt"), "zero\n").unwrap();
    git(&s.bob_dir, &["add", "zero.txt"]);
    git(&s.bob_dir, &["commit", "--quiet", "-m", "zero"]);
    let zero = git(&s.bob_dir, &["rev-parse", "HEAD"]);
    let main = git(&s.remote, &["rev-parse", "main"]);
    let p = bob_pickup(&s).await;
    assert_eq!(p.checked_out.unwrap().commit, main);
    assert_eq!(current_branch(&s.bob_dir), "task/web-1");
    assert!(!s.bob_dir.join("zero.txt").exists());
    assert_eq!(git(&s.bob_dir, &["rev-parse", "task/web-0"]), zero);
}

#[tokio::test]
async fn checkpoint_after_someone_else_claimed_later_is_refused() {
    let s = setup().await;
    let head = dirty_task_branch(&s);
    let admin = s.svc.create_user("admin", "A", true).await.unwrap();
    let force_release = || async {
        s.svc
            .release_task(&admin, "WEB-1", None, None, None, true)
            .await
            .unwrap();
    };
    // alice claimed first, bob claimed after her; neither holds it now.
    claimed(&s).await;
    force_release().await;
    bob_pickup(&s).await;
    force_release().await;
    let err = s.alice.checkpoint(cp("x")).await.unwrap_err();
    assert_nothing_committed_or_pushed(&s, &head, &err, "were not its last holder");
}

#[tokio::test]
async fn pickup_again_on_the_task_branch_keeps_uncommitted_work() {
    let s = setup().await;
    let first = bob_pickup(&s).await;
    assert_eq!(current_branch(&s.bob_dir), "task/web-1");
    std::fs::write(s.bob_dir.join("README.md"), "work in progress\n").unwrap();
    let again = bob_pickup(&s).await;
    assert!(
        again.checkout_skipped.is_none(),
        "{:?}",
        again.checkout_skipped
    );
    assert_eq!(again.task_branch.as_deref(), Some("already on task/web-1"));
    assert_eq!(
        again.checked_out.unwrap().commit,
        first.checked_out.unwrap().commit
    );
    assert_eq!(current_branch(&s.bob_dir), "task/web-1");
    assert_eq!(git(&s.bob_dir, &["status", "--porcelain"]), "M README.md");
}

#[tokio::test]
async fn pickup_without_a_handoff_refuses_a_branch_differing_only_in_case() {
    let s = setup().await;
    git(&s.bob_dir, &["branch", "task/WEB-1"]);
    git(&s.bob_dir, &["pack-refs", "--all"]);
    let head = git(&s.bob_dir, &["rev-parse", "HEAD"]);
    let before = current_branch(&s.bob_dir);
    let p = bob_pickup(&s).await;
    assert!(p.checked_out.is_none());
    let why = p.checkout_skipped.unwrap();
    assert!(
        why.contains("task/WEB-1") && why.contains("only in case"),
        "{why}"
    );
    assert_eq!(current_branch(&s.bob_dir), before);
    assert_eq!(git(&s.bob_dir, &["rev-parse", "HEAD"]), head);
}

#[tokio::test]
async fn pickup_without_a_handoff_leaves_a_clone_of_another_repository_alone() {
    let s = setup().await;
    let admin = s.svc.create_user("admin", "A", true).await.unwrap();
    s.svc
        .update_project(
            &admin,
            "WEB",
            None,
            None,
            None,
            Some("https://example.invalid/other.git"),
            None,
            None,
        )
        .await
        .unwrap();
    let head = git(&s.bob_dir, &["rev-parse", "HEAD"]);
    let before = current_branch(&s.bob_dir);
    let p = bob_pickup(&s).await;
    assert_eq!(p.task["lease_holder"], "bob/codex");
    assert!(p.checked_out.is_none());
    let why = p.checkout_skipped.unwrap();
    assert!(why.contains("example.invalid/other.git"), "{why}");
    assert_eq!(current_branch(&s.bob_dir), before);
    assert_eq!(git(&s.bob_dir, &["rev-parse", "HEAD"]), head);
}

#[tokio::test]
async fn pickup_without_a_handoff_uses_the_remote_of_the_projects_repository() {
    let s = setup().await;
    let admin = s.svc.create_user("admin", "A", true).await.unwrap();
    // bob's clone has a second remote, made the current branch's upstream;
    // the project names the first.
    let other = s.bob_dir.parent().unwrap().join("other.git");
    git(
        s.bob_dir.parent().unwrap(),
        &["init", "--quiet", "--bare", other.to_str().unwrap()],
    );
    git(
        &s.bob_dir,
        &["remote", "add", "other", other.to_str().unwrap()],
    );
    git(&s.bob_dir, &["push", "--quiet", "other", "HEAD:main"]);
    let b = current_branch(&s.bob_dir);
    git(
        &s.bob_dir,
        &["config", &format!("branch.{b}.remote"), "other"],
    );
    let origin = git(&s.bob_dir, &["remote", "get-url", "origin"]);
    s.svc
        .update_project(&admin, "WEB", None, None, None, Some(&origin), None, None)
        .await
        .unwrap();
    let p = bob_pickup(&s).await;
    assert!(p.checkout_skipped.is_none(), "{:?}", p.checkout_skipped);
    assert_eq!(current_branch(&s.bob_dir), "task/web-1");
    assert_eq!(
        git(&s.bob_dir, &["config", "branch.task/web-1.remote"]),
        "origin"
    );
}

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;

#[path = "../../../test-support/write_exe.rs"]
mod write_exe;

fn pickup_as(session: &str, take_over: bool) -> PickupArgs {
    PickupArgs {
        task: "WEB-1".into(),
        session_id: Some(session.into()),
        take_over,
        ..Default::default()
    }
}

async fn task_detail(s: &Setup) -> Value {
    s.alice
        .tracker
        .call("get_task", json!({ "task": "WEB-1", "detail": "full" }))
        .await
        .unwrap()
}

// AB-3660: two sessions under one actor token (an attended lead and an
// unattended one) look the same to the server's lease check.
#[tokio::test]
async fn pickup_refuses_a_lease_held_by_another_session_of_the_same_actor() {
    let s = setup().await;
    s.alice.pickup(pickup_as("sess-a", false)).await.unwrap();
    s.alice
        .tracker
        .call::<Value>(
            "log_progress",
            json!({ "task": "WEB-1", "note": "round-2 verification in progress" }),
        )
        .await
        .unwrap();
    let err = format!(
        "{:#}",
        s.alice
            .pickup(pickup_as("sess-b", false))
            .await
            .unwrap_err()
    );
    assert!(err.contains("another session, sess-a"), "{err}");
    assert!(err.contains("round-2 verification in progress"), "{err}");
    assert!(err.contains("take_over"), "{err}");
    let t = task_detail(&s).await;
    assert_eq!(t["task"]["lease_session_id"], "sess-a");

    // The same session picking it up again renews its own lease.
    s.alice.pickup(pickup_as("sess-a", false)).await.unwrap();
    // Another actor's lease is still the server's refusal.
    let err = format!(
        "{:#}",
        s.bob.pickup(pickup_as("sess-a", true)).await.unwrap_err()
    );
    assert!(err.contains("alice/claude-code"), "{err}");
    assert!(!err.contains("another session"), "{err}");
}

#[tokio::test]
async fn pickup_with_take_over_claims_another_sessions_lease_and_says_so() {
    let s = setup().await;
    s.alice.pickup(pickup_as("sess-a", false)).await.unwrap();
    let p = s.alice.pickup(pickup_as("sess-b", true)).await.unwrap();
    assert_eq!(p.taken_over_from.as_deref(), Some("sess-a"));
    assert_eq!(p.task["lease_session_id"], "sess-b");
    let t = task_detail(&s).await;
    let notes: Vec<&str> = t["history"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "progress")
        .filter_map(|e| e["data"]["note"].as_str())
        .collect();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains("take_over"), "{}", notes[0]);
    assert!(notes[0].contains("session sess-a"), "{}", notes[0]);
    // A take_over with nothing to take records nothing.
    let p = s.alice.pickup(pickup_as("sess-b", true)).await.unwrap();
    assert_eq!(p.taken_over_from, None);
}

// The flows where a lead and a job's supervisor share an actor: the lead
// picks the task up, dispatch claims it for the job (session = job id), the
// supervisor renews and releases it, and the lead picks it up to review.
#[tokio::test]
async fn a_jobs_supervisor_lease_keeps_working_beside_the_leads_session() {
    let s = setup().await;
    let job = "19a2b3c4-100-1-0a1b2c3d";
    s.alice.pickup(pickup_as("sess-lead", false)).await.unwrap();
    let claim = json!({ "task": "WEB-1", "agent": { "agent": "claude-code", "session_id": job } });
    // Dispatch's claim, then the supervisor's renewal.
    for _ in 0..2 {
        let c: Value = s
            .alice
            .tracker
            .call("claim_task", claim.clone())
            .await
            .unwrap();
        assert_eq!(c["task"]["lease_session_id"], job);
    }
    // While the job holds it, the lead's pickup is the server's job refusal,
    // take_over or not.
    for take_over in [false, true] {
        let err = format!(
            "{:#}",
            s.alice
                .pickup(pickup_as("sess-lead", take_over))
                .await
                .unwrap_err()
        );
        assert!(err.contains(&format!("held for job {job}")), "{err}");
        assert!(!err.contains("another session"), "{err}");
    }
    s.alice
        .tracker
        .call::<Value>(
            "release_task",
            json!({ "task": "WEB-1", "state": "review", "note": format!("autobahn job {job}"),
                    "job": job }),
        )
        .await
        .unwrap();
    let p = s.alice.pickup(pickup_as("sess-lead", false)).await.unwrap();
    assert_eq!(p.task["lease_session_id"], "sess-lead");
    assert_eq!(p.taken_over_from, None);
}
