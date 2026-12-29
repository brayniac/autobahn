//! End to end: a real autobahn-server, a real tmux (each test is skipped
//! when tmux is not installed) and a stub lead command. The leads loop
//! launches the stub, which plays the lead's part through the server, and
//! classifies a clean and a died exit; the service binary is killed and
//! started again while a lead runs, and the new service adopts it.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use autobahn_client::config::Config;
use autobahn_client::leads::server::TrackerServer;
use autobahn_client::leads::state::ProjectDir;
use autobahn_client::leads::tmux::Tmux;
use autobahn_client::leads::{Loop, SystemClock, Timing, registry};
use autobahn_client::tracker::Tracker;
use autobahn_server::api;
use autobahn_server::model::{Actor, TaskState};
use autobahn_server::service::leads::{NewLeadClaim, NewLeadRelease};
use autobahn_server::service::{DocScope, NewTask, Service, TaskPatch};
use autobahn_types::lead::{LeadWindow, NewLeadUsage};
use autobahn_types::usage::Usage;

fn have_tmux() -> bool {
    let ok = Command::new("tmux")
        .arg("-V")
        .output()
        .is_ok_and(|o| o.status.success());
    if !ok {
        eprintln!("skipped: tmux is not installed");
    }
    ok
}

/// The stub lead: says what it was started with, shows a prompt, records
/// each line typed into it, and exits with the status in
/// `exit-<session>` once that file exists.
const STUB: &str = r#"#!/usr/bin/env bash
echo "stub lead session=$AUTOBAHN_LEAD_SESSION unattended=$AUTOBAHN_LEAD_UNATTENDED client=$AUTOBAHN_LEAD_CLIENT"
echo "prompt: $*"
printf '> '
while :; do
  f="exit-$AUTOBAHN_LEAD_SESSION"
  if [ -f "$f" ]; then exit "$(cat "$f")"; fi
  if read -r -t 0.2 line; then
    echo "$line" >> "typed-$AUTOBAHN_LEAD_SESSION"
    echo "got: $line"
    printf '> '
  fi
done
"#;

struct World {
    svc: Service,
    lead: Actor,
    alice: Actor,
    base: String,
    token: String,
    tmp: tempfile::TempDir,
}

impl World {
    async fn new() -> World {
        let tmp = tempfile::tempdir().unwrap();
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
                ui_exclude_projects: vec![],
                researcher_url: None,
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let alice = svc.create_user("alice", "Alice", false).await.unwrap();
        svc.create_customer(None, "acme", "Acme").await.unwrap();
        svc.add_member("acme", "alice").await.unwrap();
        svc.create_project(&alice, "acme", "AB", "Autobahn", "", None)
            .await
            .unwrap();
        let (lead, token) = svc
            .create_token("alice", Some("claude-code"), "")
            .await
            .unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let stub = tmp.path().join("stub-lead");
        std::fs::write(&stub, STUB).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        World {
            svc,
            lead,
            alice,
            base,
            token,
            tmp,
        }
    }

    fn state_dir(&self) -> PathBuf {
        self.tmp.path().join("s")
    }

    fn repo(&self) -> PathBuf {
        self.tmp.path().join("repo")
    }

    fn config_text(&self) -> String {
        format!(
            "[leads]\nenabled = true\n[leads.projects.AB]\nrepo = \"{}\"\ncommand = [\"{}\"]\n\
             start_after_minutes = 0\nmin_gap_minutes = 0\n",
            self.repo().display(),
            self.tmp.path().join("stub-lead").display()
        )
    }

    fn pd(&self) -> ProjectDir {
        ProjectDir::new(&self.state_dir(), "AB")
    }

    fn tmux(&self) -> Command {
        let mut c = Command::new("tmux");
        c.arg("-S")
            .arg(autobahn_client::leads::state::socket(&self.state_dir()));
        c
    }

    fn has_session(&self) -> bool {
        self.tmux()
            .args(["has-session", "-t", "=lead-AB"])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    /// A task in review: demand.
    async fn review_task(&self, title: &str) -> String {
        let r = self
            .svc
            .create_task(
                &self.alice,
                NewTask {
                    project: "AB".into(),
                    title: title.into(),
                    state: Some(TaskState::Ready),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .reference;
        self.svc
            .update_task(
                &self.alice,
                &r,
                TaskPatch {
                    state: Some(TaskState::Review),
                    force: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        r
    }

    /// The lead's step 0: its claim converts the reservation.
    async fn claim(&self, session: &str) {
        let client = registry::client_id(&self.state_dir()).unwrap();
        let c = self
            .svc
            .claim_lead(
                &self.lead,
                "AB",
                &NewLeadClaim {
                    session: session.into(),
                    client: Some(client),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(c.converted, "the launch reserved the lease");
    }

    /// lead-suspend: the handoff doc, the usage, the release.
    async fn suspend(&self, session: &str) {
        let doc = self
            .svc
            .write_doc(
                &self.lead,
                &DocScope {
                    customer: None,
                    project: Some("AB".into()),
                },
                "handoffs/lead-2026-12-27",
                "Lead handoff 2026-12-27",
                "## Next dispatches, in order\n\nNone.\n",
                "suspend",
                None,
            )
            .await
            .unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        self.svc
            .record_lead_usage(
                &self.lead,
                "AB",
                &NewLeadUsage {
                    session_id: session.into(),
                    agent_id: None,
                    windows: vec![LeadWindow {
                        started_at: now - 1000,
                        ended_at: now,
                        model: Some("claude-opus-5-5".into()),
                        usage: Usage {
                            input_tokens: Some(1),
                            output_tokens: Some(1),
                            turns: Some(1),
                            ..Default::default()
                        },
                    }],
                },
            )
            .await
            .unwrap();
        self.svc
            .release_lead(
                &self.lead,
                "AB",
                &NewLeadRelease {
                    session: session.into(),
                    handoff_path: Some("handoffs/lead-2026-12-27".into()),
                    handoff_version: Some(doc.version),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }

    fn exit(&self, session: &str, status: i32) {
        std::fs::write(
            self.repo().join(format!("exit-{session}")),
            status.to_string(),
        )
        .unwrap();
    }

    fn typed(&self, session: &str) -> String {
        std::fs::read_to_string(self.repo().join(format!("typed-{session}"))).unwrap_or_default()
    }

    fn kill_tmux(&self) {
        let _ = self
            .tmux()
            .arg("kill-server")
            .stderr(Stdio::null())
            .status();
    }
}

async fn until(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let end = std::time::Instant::now() + Duration::from_secs(secs);
    while !f() {
        assert!(
            std::time::Instant::now() < end,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn log_text(pd: &ProjectDir, session: &str) -> String {
    let rd = std::fs::read_dir(&pd.dir).unwrap();
    let p = rd
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            p.extension().is_some_and(|x| x == "log") && p.to_string_lossy().contains(session)
        })
        .expect("a scrollback log");
    std::fs::read_to_string(p).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_real_tmux_lead_is_launched_and_its_clean_and_died_exits_classified() {
    if !have_tmux() {
        return;
    }
    let w = World::new().await;
    let sd = w.state_dir();
    let cfg: Config = toml::from_str(&w.config_text()).unwrap();
    let server = TrackerServer::new(Tracker::new(&w.base, &w.token), None, sd.clone());
    let mux = Tmux {
        bin: "tmux".into(),
        socket: autobahn_client::leads::state::socket(&sd),
    };
    let client = registry::client_id(&sd).unwrap();
    let mut lp = Loop::new(
        server,
        mux,
        SystemClock,
        sd.clone(),
        client.clone(),
        "test-box".into(),
        Timing::default(),
    );
    w.review_task("first").await;
    let first = lp.round(&cfg).await;
    assert!(!w.has_session(), "one pass of demand: {first:?}");
    let did = lp.round(&cfg).await;
    assert!(w.has_session(), "{did:?}");
    let cur = w.pd().current().unwrap();
    let s = cur.session.clone();

    // A clean suspend.
    w.claim(&s).await;
    lp.round(&cfg).await;
    assert!(w.pd().current().unwrap().converted);
    w.suspend(&s).await;
    w.exit(&s, 0);
    until("the stub to exit", 10, || {
        w.tmux()
            .args(["list-panes", "-t", "=lead-AB:", "-F", "#{pane_dead}"])
            .output()
            .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "1")
    })
    .await;
    let did = lp.round(&cfg).await;
    assert!(did.iter().any(|l| l.contains("ended clean")), "{did:?}");
    assert!(!w.has_session());
    assert!(w.pd().current().is_none());
    let end = w.pd().last_end().unwrap();
    assert!(end.clean && end.session == s);
    let log = log_text(&w.pd(), &s);
    assert!(
        log.contains(&format!(
            "stub lead session={s} unattended=1 client={client}"
        )),
        "{log}"
    );
    assert!(log.contains("lead-resume skill"), "{log}");

    // New demand after the suspend: a second lead, which dies.
    tokio::time::sleep(Duration::from_millis(5)).await;
    w.review_task("second").await;
    lp.round(&cfg).await;
    lp.round(&cfg).await;
    assert!(w.has_session());
    let s2 = w.pd().current().unwrap().session;
    assert_ne!(s2, s);
    w.claim(&s2).await;
    w.exit(&s2, 3);
    until("the second stub to exit", 10, || {
        w.tmux()
            .args(["list-panes", "-t", "=lead-AB:", "-F", "#{pane_dead}"])
            .output()
            .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "1")
    })
    .await;
    let did = lp.round(&cfg).await;
    assert!(
        did.iter().any(|l| l.contains("died (exit status 3)")),
        "{did:?}"
    );
    assert_eq!(w.pd().deaths().count, 1);
    assert!(!w.pd().last_end().unwrap().clean);
    assert!(log_text(&w.pd(), &s2).contains(&s2));
    // The client released the dead session's lease.
    let d = w
        .svc
        .lead_demand(&w.lead, "AB", &Default::default())
        .await
        .unwrap();
    assert!(d.lead_lease.is_none(), "{:?}", d.lead_lease);
    w.kill_tmux();
}

fn spawn_service(w: &World) -> std::process::Child {
    use std::os::unix::process::CommandExt;
    let cfg = w.tmp.path().join("client.toml");
    Command::new(env!("CARGO_BIN_EXE_autobahn-client"))
        .arg("service")
        .arg("--config")
        .arg(&cfg)
        .arg("--state-dir")
        .arg(w.state_dir())
        .arg("--server")
        .arg(&w.base)
        .arg("--token")
        .arg(&w.token)
        .args(["--every", "1"])
        .env("HOME", w.tmp.path())
        .env_remove("AUTOBAHN_CONFIG")
        .env_remove("AUTOBAHN_WORKER")
        .env_remove("CLAUDE_CONFIG_DIR")
        .env("AUTOBAHN_TEST_LEADS_EVERY_MS", "200")
        .env("AUTOBAHN_TEST_LEADS_MINUTE_MS", "2000")
        .env("RUST_LOG", "warn")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        // Its own process group, killed whole below: more than systemd's
        // KillMode=process takes.
        .process_group(0)
        .spawn()
        .unwrap()
}

fn kill_group(child: &mut std::process::Child) {
    // SAFETY: kill(2) on the child's process group.
    unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
    let _ = child.wait();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lead_survives_a_service_restart_and_the_new_service_adopts_it() {
    if !have_tmux() {
        return;
    }
    let w = World::new().await;
    std::fs::write(w.tmp.path().join("client.toml"), w.config_text()).unwrap();
    w.review_task("to review").await;
    let mut svc1 = spawn_service(&w);
    until("a launch", 30, || w.pd().current().is_some()).await;
    let s = w.pd().current().unwrap().session;
    w.claim(&s).await;
    until("the conversion to be seen", 10, || {
        w.pd().current().is_some_and(|c| c.converted)
    })
    .await;

    kill_group(&mut svc1);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(w.has_session(), "the lead outlived the service");

    let mut svc2 = spawn_service(&w);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(
        w.pd().current().unwrap().session,
        s,
        "adopted, not replaced"
    );
    assert_eq!(w.pd().launches().times_ms.len(), 1, "no second launch");

    // The new service watches it: `leads stop` winds it down.
    let out = Command::new(env!("CARGO_BIN_EXE_autobahn-client"))
        .args(["leads", "stop", "AB", "--state-dir"])
        .arg(w.state_dir())
        .output()
        .unwrap();
    assert!(out.status.success());
    until("the suspend instruction", 30, || {
        w.typed(&s)
            .contains("Suspend now with the lead-suspend skill.")
    })
    .await;
    w.suspend(&s).await;
    w.exit(&s, 0);
    until("the clean end", 30, || {
        w.pd().current().is_none() && w.pd().last_end().is_some()
    })
    .await;
    assert!(w.pd().last_end().unwrap().clean);
    let list = Command::new(env!("CARGO_BIN_EXE_autobahn-client"))
        .args(["leads", "list", "--state-dir"])
        .arg(w.state_dir())
        .arg("--config")
        .arg(w.tmp.path().join("client.toml"))
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&list.stdout);
    assert!(
        text.contains("ended clean") && text.contains("AB: listed"),
        "{text}"
    );
    kill_group(&mut svc2);
    w.kill_tmux();
}

/// The stub for the AB-4113 test, installed as `claude` so the launch is
/// preflighted as a claude lead: it prints its CLAUDE_CONFIG_DIR (or that
/// it has none) and waits.
const ENV_STUB: &str = r#"#!/usr/bin/env bash
echo "config_dir=${CLAUDE_CONFIG_DIR-unset} session=$AUTOBAHN_LEAD_SESSION"
while :; do sleep 0.2; done
"#;

/// The lead's tools in a profile: the MCP servers in `global`, the plugin
/// in `settings`, and a login in `creds_dir`.
fn tools(global: &std::path::Path, settings: &std::path::Path, creds_dir: &std::path::Path) {
    for p in [global, settings] {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    }
    std::fs::create_dir_all(creds_dir).unwrap();
    std::fs::write(
        global,
        r#"{"mcpServers":{"autobahn":{"type":"http"},"autobahn-client":{"command":"c"}}}"#,
    )
    .unwrap();
    std::fs::write(
        settings,
        r#"{"enabledPlugins":{"autobahn-skills@autobahn":true}}"#,
    )
    .unwrap();
    let far = chrono::Utc::now().timestamp_millis() + 30 * 86_400_000;
    std::fs::write(
        creds_dir.join(".credentials.json"),
        format!(
            r#"{{"claudeAiOauth":{{"accessToken":"a","expiresAt":{far},"refreshToken":"r","refreshTokenExpiresAt":{far}}}}}"#
        ),
    )
    .unwrap();
}

/// AB-4113: with two subscriptions, one whose profile is `~/.claude` and
/// one another directory, a lead launched under the first has no
/// CLAUDE_CONFIG_DIR — though the leads' tmux server holds one in its
/// environment — and its preflight seeded `$HOME/.claude.json`; under the
/// second the variable is that directory. Through a real tmux on the
/// leads' own socket.
#[tokio::test(flavor = "multi_thread")]
async fn a_default_profile_lead_has_no_claude_config_dir_in_a_real_tmux() {
    if !have_tmux() {
        return;
    }
    for (first, want_main) in [("main", true), ("work", false)] {
        let w = World::new().await;
        let sd = w.state_dir();
        let home = w.tmp.path().join("home");
        let other = w.tmp.path().join("other");
        let service_profile = w.tmp.path().join("service-profile");
        std::fs::create_dir_all(&service_profile).unwrap();
        tools(
            &home.join(".claude.json"),
            &home.join(".claude/settings.json"),
            &home.join(".claude"),
        );
        tools(
            &other.join(".claude.json"),
            &other.join("settings.json"),
            &other,
        );
        let bin = w.tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let stub = bin.join("claude");
        std::fs::write(&stub, ENV_STUB).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let order = if first == "main" {
            "\"main\", \"work\""
        } else {
            "\"work\", \"main\""
        };
        let cfg: Config = toml::from_str(&format!(
            "[leads]\nenabled = true\nsubscriptions = [{order}]\n\
             [leads.projects.AB]\nrepo = \"{}\"\ncommand = [\"{}\"]\n\
             start_after_minutes = 0\nmin_gap_minutes = 0\n\
             [subscriptions.main]\nautomatic_share = 1\nprofile = \"~/.claude\"\n\
             [subscriptions.work]\nautomatic_share = 1\nprofile = \"{}\"\n",
            w.repo().display(),
            stub.display(),
            other.display()
        ))
        .unwrap();
        // The leads' tmux server, started with a CLAUDE_CONFIG_DIR in its
        // environment, which every session it starts would inherit.
        let socket = autobahn_client::leads::state::socket(&sd);
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let ok = Command::new("tmux")
            .arg("-S")
            .arg(&socket)
            .args(["new-session", "-d", "-s", "keep", "sleep", "600"])
            .env("CLAUDE_CONFIG_DIR", &service_profile)
            .status()
            .unwrap();
        assert!(ok.success());
        let server = TrackerServer::new(Tracker::new(&w.base, &w.token), None, sd.clone());
        let mux = Tmux {
            bin: "tmux".into(),
            socket: socket.clone(),
        };
        let client = registry::client_id(&sd).unwrap();
        let mut lp = Loop::new(
            server,
            mux,
            SystemClock,
            sd.clone(),
            client,
            "test-box".into(),
            Timing::default(),
        );
        // The service's own environment names a profile too.
        lp.preflight = Some(autobahn_client::leads::preflight::LeadEnv {
            config_dir: Some(service_profile.clone()),
            home: Some(home.clone()),
            oauth_token: false,
            keychain: false,
        });
        w.review_task("first").await;
        lp.round(&cfg).await;
        let did = lp.round(&cfg).await;
        assert!(w.has_session(), "{did:?}");
        let mut screen = String::new();
        until("the stub to print its env", 10, || {
            screen = w
                .tmux()
                .args(["capture-pane", "-p", "-t", "=lead-AB:"])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                .unwrap_or_default();
            screen.contains("config_dir=")
        })
        .await;
        let cur = w.pd().current().unwrap();
        if want_main {
            assert_eq!(cur.subscription.as_deref(), Some("main"));
            assert!(screen.contains("config_dir=unset"), "{screen}");
            assert_eq!(cur.profile, None);
            // The preflight read and seeded the global config the CLI reads
            // with no CLAUDE_CONFIG_DIR.
            let v: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(home.join(".claude.json")).unwrap())
                    .unwrap();
            let repo = std::fs::canonicalize(w.repo()).unwrap();
            assert_eq!(
                v["projects"][repo.to_str().unwrap()]["hasTrustDialogAccepted"],
                true,
                "{v}"
            );
            assert!(!home.join(".claude/.claude.json").exists());
        } else {
            assert_eq!(cur.subscription.as_deref(), Some("work"));
            assert!(
                screen.contains(&format!("config_dir={}", other.display())),
                "{screen}"
            );
        }
        assert!(
            !screen.contains(&service_profile.display().to_string()),
            "{screen}"
        );
        w.kill_tmux();
    }
}
