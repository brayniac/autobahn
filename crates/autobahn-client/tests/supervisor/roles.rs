//! Jobs dispatched with a factory role (docs/design.md, "Tokens and
//! authorization by role", and the test list of "Rollout", stage 1): the
//! job's tokens, its MCP file, the refusals before the claim, the worker's
//! fixed environment, and the lease of another job of the same actor.

use super::*;
use autobahn_client::dispatch::JobOptions;
use autobahn_client::roles::{self, JobAuth};
use autobahn_client::service;
use autobahn_client::tracker::RetryPolicy;
use autobahn_server::model::Role;

/// A role worker: copies the MCP file it was started with and its
/// environment into the job directory, then runs the test's script.
const SEEN: &str = r#"
cp "$3" "$AUTOBAHN_JOB_DIR/mcp-seen.json"
env > "$AUTOBAHN_JOB_DIR/env"
"#;

struct Roles {
    s: Setup,
    /// The long-lived token of alice/integrator.
    role_token: String,
}

async fn roles_on(clock: Clock) -> Roles {
    let s = setup_with_clock(clock).await;
    let (_, role_token) = s
        .svc
        .create_role_token("alice", Some("integrator"), "", Role::Integrator)
        .await
        .unwrap();
    Roles { s, role_token }
}

fn integrator() -> JobOptions {
    JobOptions {
        role: Some("integrator".into()),
        ..Default::default()
    }
}

impl Roles {
    /// The worker's own `--mcp-config` file: the autobahn server under
    /// another name with a lower-case header, and autobahn-client.
    fn mcp_file(&self) -> PathBuf {
        let p = self.s.tmp.path().join("worker-mcp.json");
        let v = json!({ "mcpServers": {
            "tracker": { "type": "http", "url": format!("{}/mcp", self.s.base),
                "headers": { "authorization": format!("Bearer {}", self.s.token) } },
            "git-side": { "command": "/opt/bin/autobahn-client", "args": ["--agent", "claude-code"],
                "env": { "AUTOBAHN_TOKEN": self.s.token, "AUTOBAHN_URL": self.s.base } },
        }});
        std::fs::write(&p, v.to_string()).unwrap();
        p
    }

    /// A Claude Code worker running `body` after [`SEEN`].
    fn claude(&self, body: &str) -> WorkerConfig {
        let bin = self.s.tmp.path().join("claude");
        write_exe::write_exe(&bin, &format!("#!/bin/sh\n{SEEN}\n{body}\n"));
        let mcp = self.mcp_file().display().to_string();
        WorkerConfig {
            agent: "claude-code".into(),
            command: vec![
                bin.display().to_string(),
                "--strict-mcp-config".into(),
                "--mcp-config".into(),
                mcp,
                "-p".into(),
                "--verbose".into(),
                "{prompt}".into(),
            ],
            ..worker(&bin)
        }
    }

    fn gated(&self) -> WorkerConfig {
        self.claude(&gated_script())
    }

    /// A dispatcher with `[roles.integrator]` and its token.
    fn d(&self, w: WorkerConfig) -> D {
        let mut d = D::new(w);
        d.roles.insert(
            "integrator".into(),
            RoleConfig {
                token_env: Some("INTEGRATOR_TOKEN".into()),
                extra_mcp_servers: Vec::new(),
            },
        );
        d.extra_env
            .push(("INTEGRATOR_TOKEN".into(), self.role_token.clone()));
        d
    }

    async fn start(&self, d: &Arc<Dispatcher>, t: &str) -> String {
        let j = d
            .dispatch_opts(t, "pi-local", &self.s.repo, integrator())
            .await
            .unwrap();
        assert_eq!(j.role.as_deref(), Some("integrator"));
        j.id
    }

    async fn started(&self, id: &str) {
        wait_file(&job_dir(&self.s, id).join("started"), 30).await;
    }

    fn go(&self, id: &str) {
        std::fs::write(job_dir(&self.s, id).join("go"), "").unwrap();
    }

    /// The tokens stored in the job's control directory: the supervisor's
    /// and the worker's.
    fn stored(&self, id: &str) -> (String, String) {
        let b = std::fs::read(ctl(&self.s, id).join("tokens.json")).unwrap();
        let v: Value = serde_json::from_slice(&b).unwrap();
        let of = |k: &str| v[k].as_str().unwrap().to_string();
        (of("supervisor_token"), of("worker_token"))
    }

    /// (minted, still unrevoked) job tokens on the server.
    async fn job_tokens(&self) -> (i64, i64) {
        use sqlx::Row;
        let r = sqlx::query(
            "SELECT COUNT(*), COALESCE(SUM(revoked_at IS NULL), 0) FROM tokens \
             WHERE job_id IS NOT NULL",
        )
        .fetch_one(self.s.svc.pool())
        .await
        .unwrap();
        (r.get(0), r.get(1))
    }

    /// Wait until the job's tokens are revoked and its files are gone, which
    /// its owner does after it wrote `done`.
    async fn assert_revoked(&self, id: &str) {
        let c = ctl(&self.s, id);
        let left = || c.join("tokens.json").exists() || c.join("mcp.json").exists();
        let t0 = std::time::Instant::now();
        while left() || self.job_tokens().await.1 > 0 {
            assert!(
                t0.elapsed() < Duration::from_secs(15),
                "files left: {}, tokens {:?}{}",
                left(),
                self.job_tokens().await,
                job_report(&self.s.tmp.path().join("state"), id)
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// `task` was refused with nothing claimed, made or left valid.
    async fn assert_untouched(&self, t: &str) {
        let v = task(&self.s, t).await;
        assert_eq!(v["task"]["state"], "ready");
        assert!(
            !v["history"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["kind"] == "task_claimed"),
            "{v}"
        );
        let made = std::fs::read_dir(self.s.tmp.path().join("state/supervisors"))
            .map(|d| {
                d.flatten()
                    .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
                    .count()
            })
            .unwrap_or(0);
        assert_eq!(made, 0, "a control directory was made");
        assert_eq!(self.job_tokens().await.1, 0, "a job token is still valid");
    }

    async fn refused(&self, d: &Arc<Dispatcher>, opts: JobOptions) -> String {
        let e = d
            .dispatch_opts("WEB-1", "pi-local", &self.s.repo, opts)
            .await
            .unwrap_err();
        self.assert_untouched("WEB-1").await;
        format!("{e:#}")
    }
}

fn mode(p: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}

async fn whoami(s: &Setup, token: &str) -> anyhow::Result<Value> {
    Tracker::new(&s.base, token).call("whoami", json!({})).await
}

/// A role job from dispatch to its end: both tokens are the job's, the
/// worker's MCP file holds the worker's token and no other, and nothing is
/// left valid afterwards.
#[tokio::test]
async fn a_role_job_runs_under_its_own_tokens_and_revokes_them() {
    let r = roles_on(Clock::System).await;
    let s = &r.s;
    let d = r.d(r.gated()).build(s);
    let id = r.start(&d, "WEB-1").await;
    r.started(&id).await;

    let c = ctl(s, &id);
    assert_eq!(mode(&c.join("tokens.json")), 0o600);
    assert_eq!(mode(&c.join("mcp.json")), 0o600);
    let st = state(s, &id);
    assert_eq!(
        (&st["schema"], &st["role"]),
        (&json!(4), &json!("integrator"))
    );
    let t = task(s, "WEB-1").await;
    assert_eq!(t["task"]["lease_session_id"], json!(id));
    assert_eq!(t["task"]["lease_holder"], "alice/integrator");

    // The file the worker was started with.
    let (sup, wt) = r.stored(&id);
    let seen = std::fs::read_to_string(job_dir(s, &id).join("mcp-seen.json")).unwrap();
    let v: Value = serde_json::from_str(&seen).unwrap();
    assert_eq!(
        v["mcpServers"]["tracker"]["headers"],
        json!({ "Authorization": format!("Bearer {wt}") })
    );
    assert_eq!(
        v["mcpServers"]["git-side"]["env"]["AUTOBAHN_TOKEN"],
        json!(wt)
    );
    for other in [&s.token, &sup, &r.role_token] {
        assert!(!seen.contains(other.as_str()));
    }
    for f in ["spec.json", "state.json"] {
        let text = std::fs::read_to_string(c.join(f)).unwrap();
        for tok in [&s.token, &sup, &wt, &r.role_token] {
            assert!(!text.contains(tok.as_str()), "a token in {f}");
        }
    }
    let env = std::fs::read_to_string(job_dir(s, &id).join("env")).unwrap();
    assert!(!env.contains(&r.role_token) && !env.contains(&s.token));

    // What the worker's agent reports about itself.
    let me = whoami(s, &wt).await.unwrap();
    assert_eq!(me["actor"]["job_id"], json!(id));
    assert_eq!(me["actor"]["job_side"], "worker");
    assert_eq!(me["actor"]["role"], "integrator");

    r.go(&id);
    let j = wait_done(&d, &id, 60).await;
    assert_eq!(j.end.as_deref(), Some("succeeded"), "{j:?}");
    r.assert_revoked(&id).await;
    assert_eq!(r.job_tokens().await, (2, 0));
    let t = task(s, "WEB-1").await;
    assert_eq!(t["task"]["state"], "review");
    let a = attempts(s, "WEB-1").await;
    assert_eq!(a.len(), 1);
    assert_eq!(a[0].job_id.as_deref(), Some(id.as_str()));
    let e = whoami(s, &wt).await.unwrap_err();
    assert!(autobahn_client::tracker::is_unauthorized(&e), "{e:#}");
}

/// AB-4852: a role job whose tokens are refused (401) before the push, its
/// supervisor token and the role's own, with which it mints a new one,
/// names the variable `[roles.<role>].token_env` and the service's env
/// file in its warning and its `supervisor_gone` notice, without a token.
#[tokio::test]
async fn a_role_jobs_refused_token_names_the_roles_variable() {
    let r = roles_on(Clock::System).await;
    let s = &r.s;
    let mut d = r.d(r.gated());
    d.hooks.retry_first_delay_ms = Some(50);
    d.hooks.retry_budget_ms = Some(500);
    let d = d.build(s);
    let id = r.start(&d, "WEB-1").await;
    r.started(&id).await;
    for t in s.svc.list_tokens(Some("alice"), false).await.unwrap() {
        s.svc.revoke_token_by_id(&t.id).await.unwrap();
    }
    r.go(&id);
    let (w, notice) = left_to_recovery(s, &id).await;
    let advice = "the server refused the token before the push (HTTP 401); correct the variable \
                  that [roles.integrator].token_env names in client.toml, and restart the client \
                  (for the installed service, run `autobahn-client service install` again with \
                  the same options, in a shell that has every token, then the commands it \
                  prints); the next recovery retries";
    assert!(w.starts_with(advice), "{w}");
    assert!(notice.contains(advice), "{notice}");
    let (sup, wt) = r.stored(&id);
    for text in [&w, &notice, &state(s, &id).to_string()] {
        assert!(!text.contains("WORKER_TOKEN"), "{text}");
        for tok in [&s.token, &sup, &wt, &r.role_token] {
            assert!(!text.contains(tok.as_str()), "a token in a message");
        }
    }
}

/// Dispatch with a role is refused before the claim, and before anything is
/// minted, when the role has no token or the worker cannot be given one.
#[tokio::test]
async fn a_role_is_refused_before_the_claim() {
    let r = roles_on(Clock::System).await;
    let s = &r.s;

    let none = D::new(r.gated()).build(s);
    let e = r.refused(&none, integrator()).await;
    assert!(e.contains("no [roles.integrator]"), "{e}");

    let mut d = r.d(r.gated());
    d.roles.get_mut("integrator").unwrap().token_env = None;
    let e = r.refused(&d.build(s), integrator()).await;
    assert!(e.contains("sets no token_env"), "{e}");

    for value in [None, Some("")] {
        let mut d = r.d(r.gated());
        d.extra_env.clear();
        if let Some(v) = value {
            d.extra_env.push(("INTEGRATOR_TOKEN".into(), v.into()));
        }
        let e = r.refused(&d.build(s), integrator()).await;
        assert!(e.contains("INTEGRATOR_TOKEN is not set"), "{e}");
    }

    for agent in ["codex", "pi", "antigravity"] {
        let w = WorkerConfig {
            agent: agent.into(),
            ..r.gated()
        };
        let e = r.refused(&r.d(w).build(s), integrator()).await;
        assert!(e.contains("only a claude-code worker"), "{e}");
    }

    for var in ["WORKER_TOKEN", "INTEGRATOR_TOKEN"] {
        let w = WorkerConfig {
            env: vec![var.into()],
            ..r.gated()
        };
        let e = r.refused(&r.d(w).build(s), integrator()).await;
        assert!(e.contains(&format!("its env passes {var}")), "{e}");
    }

    // A value the client holds as a token, reaching the worker another way.
    let f = s.tmp.path().join("fixed-value");
    std::fs::write(&f, format!("x{}\n", s.token)).unwrap();
    let mut w = r.gated();
    w.set_env_from_file.insert("LAB_KEY".into(), f);
    let e = r.refused(&r.d(w).build(s), integrator()).await;
    assert!(e.contains("LAB_KEY") && !e.contains(&s.token), "{e}");
    let mut w = r.gated();
    w.set_env
        .insert("LAB_KEY".into(), "own-token-0123456789".into());
    let mut d = r.d(w);
    d.own_token = Some("own-token-0123456789".into());
    let e = r.refused(&d.build(s), integrator()).await;
    assert!(e.contains("LAB_KEY") && !e.contains("0123456789"), "{e}");

    assert_eq!(r.job_tokens().await.0, 0, "something was minted");
}

/// The role's token is another role's, or a job with no role would run under
/// a role's token.
#[tokio::test]
async fn a_job_whose_actor_has_another_role_is_refused() {
    let r = roles_on(Clock::System).await;
    let s = &r.s;
    let mut d = r.d(r.gated());
    let table = d.roles.remove("integrator").unwrap();
    d.roles.insert("auditor".into(), table);
    let opts = JobOptions {
        role: Some("auditor".into()),
        ..Default::default()
    };
    let e = r.refused(&d.build(s), opts).await;
    assert!(
        e.contains("role auditor") && e.contains("role integrator"),
        "{e}"
    );
    assert_eq!(r.job_tokens().await, (2, 0));

    let mut d = D::new(r.gated());
    d.extra_env
        .push(("WORKER_TOKEN".into(), r.role_token.clone()));
    let e = r.refused(&d.build(s), JobOptions::default()).await;
    assert!(e.contains("has role integrator"), "{e}");
}

/// An attempt group takes no role.
#[tokio::test]
async fn a_group_dispatch_with_a_role_is_refused() {
    let r = roles_on(Clock::System).await;
    let mut c = McpProc::start(&r.s, &client_toml(&r.s)).await;
    for args in [
        json!({ "task": "WEB-1", "workers": ["pi-local", "pi-local"], "role": "integrator" }),
        json!({ "task": "WEB-1", "group": "g6b20d219-76631-34-7259dacc", "role": "integrator" }),
    ] {
        let v = c.call_raw("dispatch", args).await;
        assert_eq!(v["isError"], true, "{v}");
        assert!(v.to_string().contains("takes no role"), "{v}");
    }
    r.assert_untouched("WEB-1").await;
    c.stdin = None;
    let _ = c.child.wait().await;
}

/// A server that lists no `mint_job_token` gets no other call.
#[tokio::test]
async fn a_server_without_job_tokens_refuses_a_role() {
    use axum::Json;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;

    let mut r = roles_on(Clock::System).await;
    let calls: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    let seen = calls.clone();
    let app = axum::Router::new().route(
        "/mcp",
        axum::routing::post(move |Json(q): Json<Value>| async move {
            let method = q["method"].as_str().unwrap_or_default().to_string();
            seen.lock().unwrap().push(method.clone());
            let result = match method.as_str() {
                "initialize" => json!({
                    "protocolVersion": q["params"]["protocolVersion"],
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "old", "version": "0.1.34" },
                }),
                "tools/list" => json!({ "tools": [
                    { "name": "claim_task", "inputSchema": { "type": "object" } }
                ]}),
                _ => return StatusCode::ACCEPTED.into_response(),
            };
            Json(json!({ "jsonrpc": "2.0", "id": q["id"], "result": result })).into_response()
        }),
    );
    let old = ServerThread::start(app);
    r.s.base = old.base.clone();
    let d = r.d(r.gated()).build(&r.s);
    let e = r.refused(&d, integrator()).await;
    assert!(e.contains("no mint_job_token tool"), "{e}");
    let calls = calls.lock().unwrap();
    assert!(calls.contains(&"tools/list".to_string()), "{calls:?}");
    assert!(!calls.contains(&"tools/call".to_string()), "{calls:?}");
}

/// The claim fails after the tokens were minted: they are revoked, and no
/// file of the job is left.
#[tokio::test]
async fn a_failed_claim_revokes_the_tokens() {
    let r = roles_on(Clock::System).await;
    let s = &r.s;
    let pause = s.tmp.path().join("claim");
    let mut d = r.d(r.gated());
    d.dhooks.pause_before_claim = Some(pause.clone());
    let d = d.build(s);
    let (d2, repo) = (d.clone(), s.repo.clone());
    let run = tokio::spawn(async move {
        d2.dispatch_opts("WEB-1", "pi-local", &repo, integrator())
            .await
    });
    wait_file(&pause.with_extension("paused"), 30).await;
    assert_eq!(r.job_tokens().await, (2, 2));
    let _: Value = other_tracker(s)
        .call("claim_task", json!({ "task": "WEB-1" }))
        .await
        .unwrap();
    std::fs::write(&pause, "").unwrap();
    let e = run.await.unwrap().unwrap_err();
    assert!(format!("{e:#}").contains("alice/other"), "{e:#}");
    assert_eq!(r.job_tokens().await, (2, 0));
    for dir in ["state/supervisors", "state/jobs"] {
        let left: Vec<_> = std::fs::read_dir(s.tmp.path().join(dir))
            .map(|d| d.flatten().map(|e| e.file_name()).collect())
            .unwrap_or_default();
        assert!(left.is_empty(), "{dir}: {left:?}");
    }
}

/// Move the expiry of every job's tokens into the past.
async fn expire_tokens(s: &Setup) {
    sqlx_exec(
        s,
        "UPDATE tokens SET expires_at = 1 WHERE job_id IS NOT NULL",
    )
    .await;
}

async fn revoke_tokens(s: &Setup) {
    sqlx_exec(
        s,
        "UPDATE tokens SET revoked_at = 1 WHERE job_id IS NOT NULL",
    )
    .await;
}

/// A role job whose supervisor was killed is finished by the next client,
/// whatever is left of its tokens, and nothing stays valid.
#[tokio::test]
async fn a_dead_role_job_is_recovered_with_what_is_left_of_its_tokens() {
    for case in ["stored", "expired", "revoked", "files gone"] {
        eprintln!("case: {case}");
        let r = roles_on(Clock::System).await;
        let s = &r.s;
        let d = r.d(r.gated()).build(s);
        let id = r.start(&d, "WEB-1").await;
        kill_supervisor_and_finish(s, &id).await;
        let mut d2 = r.d(r.gated());
        match case {
            // The stored token is enough while it is valid.
            "stored" => d2.extra_env.clear(),
            "expired" => expire_tokens(s).await,
            "revoked" => revoke_tokens(s).await,
            _ => {
                revoke_tokens(s).await;
                for f in ["tokens.json", "mcp.json"] {
                    std::fs::remove_file(ctl(s, &id).join(f)).unwrap();
                }
            }
        }
        let d2 = d2.build(s);
        d2.recover_dead_jobs().await;
        let j = wait_done(&d2, &id, 60).await;
        assert_eq!(j.end.as_deref(), Some("supervisor_lost"), "{case}: {j:?}");
        assert_eq!(task(s, "WEB-1").await["task"]["state"], "review", "{case}");
        assert_eq!(attempts(s, "WEB-1").await.len(), 1, "{case}");
        r.assert_revoked(&id).await;
        let minted = r.job_tokens().await.0;
        match case {
            "stored" => assert_eq!(minted, 2, "{case}"),
            // The worker token was only expired, so it was kept.
            "expired" => assert_eq!(minted, 3, "{case}"),
            _ => assert_eq!(minted, 4, "{case}"),
        }
    }
}

/// With neither the job's files nor the role's token a client leaves a dead
/// role job alone, though it has the worker's own token.
#[tokio::test]
async fn a_dead_role_job_waits_for_a_client_with_the_roles_token() {
    let r = roles_on(Clock::System).await;
    let s = &r.s;
    let d = r.d(r.gated()).build(s);
    let id = r.start(&d, "WEB-1").await;
    kill_supervisor_and_finish(s, &id).await;
    std::fs::remove_file(ctl(s, &id).join("tokens.json")).unwrap();
    let mut without = r.d(r.gated());
    without.extra_env.clear();
    let without = without.build(s);
    assert_eq!(
        without.recover_dead_jobs_with_tokens().await,
        std::slice::from_ref(&id)
    );
    without.recover_dead_jobs().await;
    without.job(&id).await.unwrap();
    let j = without.job(&id).await.unwrap();
    assert_eq!(state(s, &id)["phase"], "running");
    assert_eq!(task(s, "WEB-1").await["task"]["state"], "in_progress");
    // The reason is in the job's warnings, once however often it is looked at.
    let why = |w: &String| w.contains("not recovered") && w.contains("role integrator");
    assert_eq!(j.warnings.iter().filter(|w| why(w)).count(), 1, "{j:?}");

    let d2 = r.d(r.gated()).build(s);
    assert!(d2.recover_dead_jobs_with_tokens().await.is_empty());
    wait_done(&d2, &id, 60).await;
    assert_eq!(task(s, "WEB-1").await["task"]["state"], "review");
    r.assert_revoked(&id).await;
}

/// A dead role job that no client can recover ends when it is canceled, with
/// its task left leased.
#[tokio::test]
async fn an_unrecoverable_role_job_can_be_canceled() {
    let r = roles_on(Clock::System).await;
    let s = &r.s;
    let d = r.d(r.gated()).build(s);
    let id = r.start(&d, "WEB-1").await;
    kill_supervisor_and_finish(s, &id).await;
    std::fs::remove_file(ctl(s, &id).join("tokens.json")).unwrap();
    let mut without = r.d(r.gated());
    without.extra_env.clear();
    let without = without.build(s);
    without.recover_dead_jobs().await;
    let j = without.cancel(&id).await.unwrap();
    assert_eq!(state(s, &id)["phase"], "done");
    let e = j.error.unwrap_or_default();
    assert!(e.contains("canceled") && e.contains("stays leased"), "{e}");
    assert_eq!(task(s, "WEB-1").await["task"]["state"], "in_progress");
}

/// Canceling a dead role job that no client can recover kills its worker if
/// it is still running. A live worker could otherwise keep its lease and
/// token alive with `log_progress` after the job's slot is freed.
#[tokio::test]
async fn canceling_an_unrecoverable_role_job_kills_its_live_worker() {
    let r = roles_on(Clock::System).await;
    let s = &r.s;
    let d = r.d(r.gated()).build(s);
    let id = r.start(&d, "WEB-1").await;
    kill_supervisor(s, &id).await;
    let wp = worker_pid(s, &id);
    std::fs::remove_file(ctl(s, &id).join("tokens.json")).unwrap();
    let mut without = r.d(r.gated());
    without.extra_env.clear();
    let without = without.build(s);
    without.recover_dead_jobs().await;
    assert!(!gone(wp), "the gated worker exited before the cancel");
    let j = without.cancel(&id).await.unwrap();
    assert_eq!(state(s, &id)["phase"], "done", "{j:?}");
    assert!(wait_gone(wp, 10).await, "the worker outlived the cancel");
}

/// A kept release and attempt of a role job are completed with its stored
/// token, or through a new one once that was refused; the tokens are revoked
/// only then.
#[tokio::test]
async fn a_kept_release_of_a_role_job_completes_through_a_new_token() {
    for case in ["expired", "revoked"] {
        eprintln!("case: {case}");
        let mut r = roles_on(Clock::System).await;
        let proxy = behind_proxy(&mut r.s).await;
        let s = &r.s;
        let mut d = r.d(r.gated());
        d.hooks.retry_first_delay_ms = Some(50);
        d.hooks.retry_budget_ms = Some(500);
        d.hooks.stage1_keep_release = true;
        let d = d.build(s);
        let id = r.start(&d, "WEB-1").await;
        r.started(&id).await;
        proxy.stop().await;
        r.go(&id);
        wait_done(&d, &id, 60).await;
        let c = ctl(s, &id);
        // Under names a client from before roles does not read: one would
        // send them with the worker's own token and set them aside.
        assert!(c.join("role-release.pending.json").is_file());
        assert!(c.join("role-attempt.pending.json").is_file());
        assert!(!c.join("release.pending.json").exists());
        assert!(!c.join("attempt.pending.json").exists());
        proxy.restart().await;
        let before = r.stored(&id);
        match case {
            "expired" => expire_tokens(s).await,
            _ => revoke_tokens(s).await,
        }
        // Without the role's token the release is kept, not set aside.
        let mut without = r.d(r.gated());
        without.extra_env.clear();
        assert!(without.build(s).resume_pending_releases().await.is_empty());
        assert!(c.join("role-release.pending.json").is_file(), "{case}");

        let d2 = r.d(r.gated()).build(s);
        // The supervisor may still hold its lock just after `done`.
        let t0 = std::time::Instant::now();
        while d2.resume_pending_releases().await.is_empty() {
            assert!(
                t0.elapsed() < Duration::from_secs(15),
                "{case}: not completed"
            );
        }
        assert_ne!(r.stored(&id).0, before.0, "{case}: no new token");
        // The attempt still needs the tokens.
        let policy = d2.running_resume_policy();
        d2.revoke_finished_jobs(policy).await;
        assert!(c.join("tokens.json").exists());
        assert_eq!(d2.resume_pending_attempts().await.len(), 1, "{case}");
        assert_eq!(task(s, "WEB-1").await["task"]["state"], "review");
        assert_eq!(
            attempts(s, "WEB-1").await[0].recorded_by,
            "alice/integrator"
        );
        d2.revoke_finished_jobs(policy).await;
        assert!(!c.join("tokens.json").exists() && !c.join("mcp.json").exists());
        assert_eq!(r.job_tokens().await.1, 0, "{case}");
    }
}

/// A job that waits in its worker's queue for longer than its tokens were
/// first valid keeps them, because each renewal of the lease extends them.
#[tokio::test]
async fn a_long_queued_role_job_keeps_its_tokens() {
    let start = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    let clock = Clock::manual(start.as_millis() as i64);
    let r = roles_on(clock.clone()).await;
    let s = &r.s;
    let mut w = r.gated();
    w.max_jobs = Some(1);
    let mut d = r.d(w);
    d.hooks.renew_every_ms = Some(200);
    let d = d.build(s);
    let a = r.start(&d, "WEB-1").await;
    r.started(&a).await;
    let b = r.start(&d, "WEB-2").await;
    assert_eq!(state(s, &b)["phase"], "queued");
    let tokens = r.stored(&b);
    let renewals = async |t: &str| {
        let v = task(s, t).await;
        let h = v["history"].as_array().unwrap();
        h.iter().filter(|e| e["kind"] == "progress").count()
    };
    // The claim's lease is 60 minutes; five steps of 25 pass it twice.
    for _ in 0..5 {
        clock.advance(25 * 60 * 1000);
        for t in ["WEB-1", "WEB-2"] {
            let n = renewals(t).await;
            let t0 = std::time::Instant::now();
            while renewals(t).await < n + 2 {
                assert!(t0.elapsed() < Duration::from_secs(20), "{t} is not renewed");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
    r.go(&a);
    wait_done(&d, &a, 60).await;
    r.started(&b).await;
    assert_eq!(r.stored(&b), tokens, "a token was replaced");
    let me = whoami(s, &tokens.1).await.unwrap();
    assert_eq!(me["actor"]["job_id"], json!(b));
    r.go(&b);
    let j = wait_done(&d, &b, 60).await;
    assert_eq!(j.end.as_deref(), Some("succeeded"), "{j:?}");
    r.assert_revoked(&b).await;
    assert_eq!(r.job_tokens().await, (4, 0));
}

/// A job canceled while queued, with a role or without, gives its task back,
/// and a role job's tokens are revoked.
#[tokio::test]
async fn a_job_canceled_while_queued_releases_its_task() {
    let r = roles_on(Clock::System).await;
    let s = &r.s;
    let mut w = r.gated();
    w.max_jobs = Some(1);
    let d = r.d(w).build(s);
    let a = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap().id;
    r.started(&a).await;
    for (t, opts) in [("WEB-2", integrator()), ("WEB-3", JobOptions::default())] {
        let j = d.dispatch_opts(t, "pi-local", &s.repo, opts).await.unwrap();
        assert_eq!(j.phase.as_deref(), Some("queued"));
        let j = d.cancel(&j.id).await.unwrap();
        assert_eq!(j.end.as_deref(), Some("canceled"), "{j:?}");
        let v = task(s, t).await;
        assert_eq!(v["task"]["state"], "ready", "{v}");
        assert_eq!(v["task"]["lease_holder"], Value::Null);
        r.assert_revoked(&j.id).await;
    }
    r.go(&a);
    wait_done(&d, &a, 60).await;
}

/// `set_env` and `set_env_from_file` reach the worker, with a role and
/// without, and are in no file of the job. A file that cannot be read
/// refuses the dispatch before the claim.
#[tokio::test]
async fn fixed_values_reach_the_worker_and_no_job_file() {
    let r = roles_on(Clock::System).await;
    let s = &r.s;
    let dir = |n: &str| {
        let p = s.tmp.path().join(n);
        std::fs::create_dir_all(&p).unwrap();
        p.display().to_string()
    };
    let (home, profile) = (dir("fixed-home"), dir("fixed-profile"));
    let file = s.tmp.path().join("oauth");
    std::fs::write(&file, "value-from-the-file\n").unwrap();
    let mut w = r.gated();
    w.set_env = BTreeMap::from([
        ("HOME".into(), home.clone()),
        ("CLAUDE_CONFIG_DIR".into(), profile.clone()),
        ("WAIT_MS".into(), "literal-value-600000".into()),
        ("CARGO_TARGET_DIR".into(), "/fixed/target".into()),
    ]);
    w.set_env_from_file = BTreeMap::from([("CLAUDE_CODE_OAUTH_TOKEN".into(), file.clone())]);
    let d = r.d(w.clone()).build(s);
    for (t, opts) in [("WEB-1", integrator()), ("WEB-2", JobOptions::default())] {
        let id = d
            .dispatch_opts(t, "pi-local", &s.repo, opts)
            .await
            .unwrap()
            .id;
        r.started(&id).await;
        let env = std::fs::read_to_string(job_dir(s, &id).join("env")).unwrap();
        for want in [
            format!("HOME={home}"),
            format!("CLAUDE_CONFIG_DIR={profile}"),
            "WAIT_MS=literal-value-600000".into(),
            "CARGO_TARGET_DIR=/fixed/target".into(),
            "CLAUDE_CODE_OAUTH_TOKEN=value-from-the-file".into(),
            format!("AUTOBAHN_WORKER={id}"),
        ] {
            assert!(env.lines().any(|l| l == want), "{want} missing from\n{env}");
        }
        for f in std::fs::read_dir(ctl(s, &id)).unwrap().flatten() {
            let text = String::from_utf8_lossy(&std::fs::read(f.path()).unwrap()).to_string();
            for secret in ["set_env", "literal-value", "value-from-the-file"] {
                assert!(!text.contains(secret), "{secret} in {:?}", f.path());
            }
        }
        r.go(&id);
        wait_done(&d, &id, 60).await;
    }

    std::fs::remove_file(&file).unwrap();
    for opts in [integrator(), JobOptions::default()] {
        let e = d
            .dispatch_opts("WEB-3", "pi-local", &s.repo, opts)
            .await
            .unwrap_err();
        let e = format!("{e:#}");
        assert!(
            e.contains("CLAUDE_CODE_OAUTH_TOKEN") && e.contains("oauth"),
            "{e}"
        );
    }
    let v = task(s, "WEB-3").await;
    assert_eq!(v["task"]["state"], "ready");
    assert!(!v.to_string().contains("task_claimed"), "{v}");
}

fn session_client(s: &Setup) -> autobahn_client::Client {
    autobahn_client::Client {
        tracker: worker_tracker(s),
        agent: "claude-code".into(),
        default_dir: s.repo.clone(),
        machine: None,
        state_dir: None,
    }
}

/// `checkpoint` by a session of the worker's own actor, on a task one of its
/// jobs holds or held last, is refused before it commits.
#[tokio::test]
async fn a_checkpoint_on_a_jobs_task_commits_nothing() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let id = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap().id;
    wait_file(&job_dir(&s, &id).join("started"), 30).await;
    git(&s.repo, &["switch", "-q", "-c", "task/other"]);
    std::fs::write(s.repo.join("README.md"), "changed\n").unwrap();
    let head = git(&s.repo, &["rev-parse", "HEAD"]);
    let refused = async |what: &str| {
        let e = session_client(&s)
            .checkpoint(autobahn_client::CheckpointArgs {
                task: "WEB-1".into(),
                body: "## Goal\nx\n".into(),
                session_id: Some("0b8f6d1e-1111-4222-8333-444455556666".into()),
                ..Default::default()
            })
            .await
            .unwrap_err();
        let e = format!("{e:#}");
        assert!(
            e.contains("nothing committed") && e.contains(&id),
            "{what}: {e}"
        );
        assert_eq!(git(&s.repo, &["rev-parse", "HEAD"]), head, "{what}");
        assert!(
            !git(&s.repo, &["status", "--porcelain"]).is_empty(),
            "{what}"
        );
        assert!(!branch_on_remote(&s, "task/other"), "{what}");
    };
    refused("while the job runs").await;
    std::fs::write(job_dir(&s, &id).join("go"), "").unwrap();
    wait_done(&d, &id, 60).await;
    refused("after the job").await;
}

/// The periodic renewal finds the lease lost when the task it returns is
/// leased to another session of the worker's actor.
#[tokio::test]
async fn a_renewal_that_returns_another_sessions_lease_finds_it_lost() {
    let s = setup().await;
    let mut d = D::new(gated(&s));
    d.hooks.renew_every_ms = Some(200);
    let d = d.build(&s);
    let id = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap().id;
    wait_file(&job_dir(&s, &id).join("started"), 30).await;
    // A server without the column's value (0.1.34 omits it) loses nothing.
    leases_without_session(&s).await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(state(&s, &id)["lease_lost"], Value::Null);
    sqlx_exec(
        &s,
        "UPDATE tasks SET lease_session_id = '19a2b3c4-100-1-0a1b2c3d' \
         WHERE lease_actor_id IS NOT NULL",
    )
    .await;
    let t0 = std::time::Instant::now();
    while state(&s, &id)["lease_lost"].is_null() {
        assert!(t0.elapsed() < Duration::from_secs(20), "not found lost");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(state(&s, &id)["phase"], "running");
    std::fs::write(job_dir(&s, &id).join("go"), "").unwrap();
    wait_done(&d, &id, 60).await;
    assert_eq!(task(&s, "WEB-1").await["task"]["state"], "in_progress");
}

// Tests that each fail when one guard is removed (the mutation list in
// docs/journal/2026-12-21-role-dispatch-client.md).

/// A job id no dispatch made, for the tests that mint directly.
const JOB: &str = "19a2b3c4-100-1-0a1b2c3d";

impl Roles {
    fn minter(&self) -> Tracker {
        Tracker::new(&self.s.base, &self.role_token)
    }

    /// A private directory to keep a job's token files in.
    fn ctl_dir(&self, name: &str) -> PathBuf {
        let p = self.s.tmp.path().join(name);
        std::fs::create_dir_all(&p).unwrap();
        p
    }
}

/// The first response of a mint was lost, so the server returns no worker
/// token to the next one: the client revokes what the lost try made and mints
/// again, and only the pair it returns is valid.
#[tokio::test]
async fn a_mint_whose_first_response_was_lost_is_made_again() {
    let r = roles_on(Clock::System).await;
    let role = r.minter();
    let lost: Value = role
        .call("mint_job_token", json!({ "task": "WEB-1", "job": JOB }))
        .await
        .unwrap();
    assert!(lost["worker_token"].is_string());
    let t = roles::mint(&role, "WEB-1", JOB).await.unwrap();
    assert_eq!(r.job_tokens().await.1, 2);
    let wt = t.worker_token.unwrap();
    for (token, side) in [(&wt, "worker"), (&t.supervisor_token, "supervisor")] {
        let who = whoami(&r.s, token).await.unwrap();
        assert_eq!(who["actor"]["job_id"], JOB);
        assert_eq!(who["actor"]["job_side"], side);
    }
}

/// A revocation that gets no answer keeps the files for a later try; one
/// that is answered removes them.
#[tokio::test]
async fn a_revocation_without_an_answer_keeps_the_files() {
    let r = roles_on(Clock::System).await;
    let t = roles::mint(&r.minter(), "WEB-1", JOB).await.unwrap();
    let ctl = r.ctl_dir("ctl-revoke");
    roles::write_tokens(&ctl, &t).unwrap();
    std::fs::write(ctl.join(roles::MCP_FILE), "{}").unwrap();
    let auth = JobAuth {
        token: Some(t.supervisor_token.clone()),
        role_token: Some(r.role_token.clone()),
    };
    let left = |c: &Path| c.join(roles::TOKENS_FILE).exists() || c.join(roles::MCP_FILE).exists();
    let policy = RetryPolicy::INTERACTIVE;
    // Nothing listens on the discard port.
    assert!(!roles::revoke("http://127.0.0.1:9", &auth, policy, JOB, &ctl, None).await);
    assert!(ctl.join(roles::TOKENS_FILE).exists() && ctl.join(roles::MCP_FILE).exists());
    assert_eq!(r.job_tokens().await.1, 2);
    assert!(roles::revoke(&r.s.base, &auth, policy, JOB, &ctl, None).await);
    assert!(!left(&ctl));
    assert_eq!(r.job_tokens().await.1, 0);
}

/// Another process replaced the job's supervisor token and stored the new
/// one: a tracker that still sends the old one takes the stored one on the
/// 401, and mints nothing.
#[tokio::test]
async fn a_replaced_token_is_taken_from_the_file_before_minting() {
    let r = roles_on(Clock::System).await;
    let role = r.minter();
    let old = roles::mint(&role, "WEB-1", JOB).await.unwrap();
    let new: Value = role
        .call("mint_job_token", json!({ "task": "WEB-1", "job": JOB }))
        .await
        .unwrap();
    let new = new["supervisor_token"].as_str().unwrap().to_string();
    let ctl = r.ctl_dir("ctl-replaced");
    roles::write_tokens(
        &ctl,
        &roles::StoredTokens {
            supervisor_token: new.clone(),
            worker_token: old.worker_token.clone(),
        },
    )
    .unwrap();
    let minted = r.job_tokens().await.0;
    let auth = JobAuth {
        token: Some(old.supervisor_token.clone()),
        role_token: Some(r.role_token.clone()),
    };
    let t = auth
        .tracker(
            &r.s.base,
            RetryPolicy::INTERACTIVE,
            &ctl,
            "WEB-1",
            JOB,
            None,
        )
        .unwrap();
    let who: Value = t.call("whoami", json!({})).await.unwrap();
    assert_eq!(who["actor"]["job_side"], "supervisor");
    assert_eq!(r.job_tokens().await.0, minted, "a token was minted");
    assert_eq!(roles::read_tokens(&ctl).unwrap().supervisor_token, new);
}

/// Token files that a revocation without an answer left on a done role job
/// are revoked by the next service pass and by a running client's pass, also
/// when a child forked from this process holds a copy of the job's lock as
/// the one-shot passes start (AB-3651).
#[tokio::test]
async fn token_files_left_on_a_done_job_are_revoked_by_a_later_pass() {
    for pass in ["service", "client start", "running client"] {
        eprintln!("pass: {pass}");
        let r = roles_on(Clock::System).await;
        let s = &r.s;
        let d = r.d(r.gated()).build(s);
        let id = r.start(&d, "WEB-1").await;
        r.go(&id);
        wait_done(&d, &id, 60).await;
        r.assert_revoked(&id).await;
        // What a server that did not answer the revocation leaves.
        let t = roles::mint(&r.minter(), "WEB-1", &id).await.unwrap();
        roles::write_tokens(&ctl(s, &id), &t).unwrap();
        assert_eq!(r.job_tokens().await.1, 2);
        let own = Tracker::new(&s.base, &s.token);
        let state_dir = s.tmp.path().join("state");
        // A pass's earlier steps take and drop the job's lock, and a child
        // that another test forks meanwhile keeps a copy until its exec. The
        // revocation that follows must wait for it, not skip the job.
        let lock = ctl(s, &id).join("supervisor.lock");
        match pass {
            "service" => {
                let mode = service::Mode::Service(d.running_resume_policy());
                let child = held_by_a_forked_child(&lock, 400);
                service::pass(&d, &state_dir, &s.base, &own, mode).await;
                reap(child);
            }
            "client start" => {
                let child = held_by_a_forked_child(&lock, 400);
                service::pass(&d, &state_dir, &s.base, &own, service::Mode::ClientStart).await;
                reap(child);
            }
            _ => {
                let d2 = d.clone();
                let h = tokio::spawn(async move {
                    d2.resume_kept_releases_every(Duration::from_millis(100))
                        .await
                });
                r.assert_revoked(&id).await;
                h.abort();
            }
        }
        r.assert_revoked(&id).await;
    }
}

/// A role job's kept release, whose stored token was revoked and whose new
/// mint the server refuses with a tool error, stays kept: the refusal is of
/// the mint, not of the release.
#[tokio::test]
async fn a_refused_mint_leaves_a_kept_release_kept() {
    let mut r = roles_on(Clock::System).await;
    let proxy = behind_proxy(&mut r.s).await;
    let s = &r.s;
    let mut d = r.d(r.gated());
    d.hooks.retry_first_delay_ms = Some(50);
    d.hooks.retry_budget_ms = Some(500);
    d.hooks.stage1_keep_release = true;
    let d = d.build(s);
    let id = r.start(&d, "WEB-1").await;
    r.started(&id).await;
    proxy.stop().await;
    r.go(&id);
    wait_done(&d, &id, 60).await;
    let c = ctl(s, &id);
    assert!(c.join("role-release.pending.json").is_file());
    proxy.restart().await;
    revoke_tokens(s).await;
    // Tokens of the job on another task: the server refuses a mint on
    // WEB-1 for it with a conflict.
    let _: Value = r
        .minter()
        .call("mint_job_token", json!({ "task": "WEB-2", "job": id }))
        .await
        .unwrap();
    let d2 = r.d(r.gated()).build(s);
    for _ in 0..3 {
        assert!(d2.resume_pending_releases().await.is_empty());
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    assert!(c.join("role-release.pending.json").is_file());
    assert!(!c.join("release.rejected.json").exists());
    assert_eq!(task(s, "WEB-1").await["task"]["state"], "in_progress");
}

/// A job leaving its worker's queue finds the lease lost when `log_progress`
/// returns it held for another session of the same actor.
#[tokio::test]
async fn a_job_leaving_the_queue_checks_the_leases_session() {
    let s = setup().await;
    let mut w = gated(&s);
    w.max_jobs = Some(1);
    let d = D::new(w).build(&s);
    let a = d.dispatch("WEB-1", "pi-local", &s.repo).await.unwrap().id;
    wait_file(&job_dir(&s, &a).join("started"), 30).await;
    let b = d.dispatch("WEB-2", "pi-local", &s.repo).await.unwrap();
    assert_eq!(b.phase.as_deref(), Some("queued"));
    sqlx_exec(
        &s,
        "UPDATE tasks SET lease_session_id = '19a2b3c4-100-1-0a1b2c3d' \
         WHERE number = 2",
    )
    .await;
    std::fs::write(job_dir(&s, &a).join("go"), "").unwrap();
    wait_done(&d, &a, 60).await;
    let j = wait_done(&d, &b.id, 60).await;
    assert!(
        !job_dir(&s, &b.id).join("started").exists(),
        "the worker ran: {j:?}"
    );
    let e = j.error.unwrap_or_default();
    assert!(e.contains("lease"), "{e}");
}

/// A dead role job whose token files are gone, in the slot that a queued
/// role job waits for, is recovered by that job's supervisor, which has the
/// role's token from the dispatching client.
#[tokio::test]
async fn a_queued_supervisor_recovers_a_dead_role_job_with_the_roles_token() {
    let r = roles_on(Clock::System).await;
    let s = &r.s;
    let mut w = r.gated();
    w.max_jobs = Some(1);
    let d = r.d(w).build(s);
    let a = r.start(&d, "WEB-1").await;
    r.started(&a).await;
    kill_supervisor_and_finish(s, &a).await;
    std::fs::remove_file(ctl(s, &a).join("tokens.json")).unwrap();
    let b = d
        .dispatch_opts("WEB-2", "pi-local", &s.repo, integrator())
        .await
        .unwrap();
    // From the state file: this test's client, which has the role's token,
    // would recover the job itself when asked for it.
    let st = wait_done_record(s, &a, 60).await;
    assert_eq!(st["owner"]["kind"], "recovery", "{st}");
    assert_eq!(task(s, "WEB-1").await["task"]["state"], "review");
    r.started(&b.id).await;
    r.go(&b.id);
    wait_done(&d, &b.id, 60).await;
    r.assert_revoked(&a).await;
    r.assert_revoked(&b.id).await;
}

/// A live supervisor whose token the server revoked mid-run mints another
/// and finishes the job under it.
#[tokio::test]
async fn a_live_supervisor_whose_token_is_revoked_mints_another() {
    let r = roles_on(Clock::System).await;
    let s = &r.s;
    let d = r.d(r.gated()).build(s);
    let id = r.start(&d, "WEB-1").await;
    r.started(&id).await;
    sqlx_exec(
        s,
        "UPDATE tokens SET revoked_at = 1 WHERE job_side = 'supervisor'",
    )
    .await;
    r.go(&id);
    wait_done(&d, &id, 60).await;
    assert_eq!(task(s, "WEB-1").await["task"]["state"], "review");
    assert_eq!(
        attempts(s, "WEB-1").await[0].recorded_by,
        "alice/integrator"
    );
    let j = d.job(&id).await.unwrap();
    assert!(j.error.is_none(), "{j:?}");
    r.assert_revoked(&id).await;
    assert!(r.job_tokens().await.0 > 2, "no token was minted");
}

/// The experiment the parked role jobs below wait on.
const PARK_ID: &str = "01a251f1-1111-7222-8333-444455556666";

/// SystemsLab with every experiment finished.
struct Finished;

impl autobahn_client::experiment::Lab for Finished {
    fn state(&self, _: &str) -> anyhow::Result<String> {
        Ok("success".into())
    }
}

impl Roles {
    /// A ready task labelled `experiment`.
    async fn experiment_task(&self) -> String {
        self.s
            .svc
            .create_task(
                &self.s.admin,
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
            .unwrap()
            .reference
    }

    /// A role worker that parks on [`PARK_ID`] the first time it runs, and
    /// on later runs waits for `go`, as [`Self::gated`] does, and writes its
    /// results.
    fn parks_once(&self) -> WorkerConfig {
        let marker = self.s.tmp.path().join("parked-once");
        self.claude(&format!(
            "if [ -f '{m}' ]; then\n\
               touch \"$AUTOBAHN_JOB_DIR/started\"\n\
               while [ ! -f \"$AUTOBAHN_JOB_DIR/go\" ]; do sleep 0.1; done\n\
               printf '## Done\\nwrote the results\\n' > \"$AUTOBAHN_HANDOFF_PATH\"\n\
             else\n\
               touch '{m}'\n\
               printf '## Done\\nsubmitted\\n\\nautobahn-park: systemslab {PARK_ID}\\n' \
                 > \"$AUTOBAHN_HANDOFF_PATH\"\n\
             fi",
            m = marker.display()
        ))
    }

    /// Dispatch `t` with the role and let its job park it.
    async fn park(&self, d: &Arc<Dispatcher>, t: &str) -> String {
        let id = self.start(d, t).await;
        let j = wait_done(d, &id, 60).await;
        assert_eq!(j.end.as_deref(), Some("succeeded"), "{j:?}");
        let v = task(&self.s, t).await;
        assert_eq!(v["task"]["state"], "blocked", "{v}");
        assert!(v["task"]["lease_holder"].is_null(), "{v}");
        self.assert_revoked(&id).await;
        id
    }

    /// The resume pass's backend on `d`, with the client's own token, as
    /// `resume_configured` makes it.
    fn live(&self, d: &Arc<Dispatcher>) -> autobahn_client::experiment::Live {
        autobahn_client::experiment::Live {
            tracker: Tracker::new(&self.s.base, &self.s.token),
            dispatcher: d.clone(),
            worker: "pi-local".into(),
            repo_dir: self.s.repo.clone(),
        }
    }

    async fn resume(&self, d: &Arc<Dispatcher>) -> Vec<autobahn_client::experiment::Outcome> {
        let state_dir = self.s.tmp.path().join("state");
        autobahn_client::experiment::resume(&Finished, &self.live(d), &state_dir, "WEB")
            .await
            .unwrap()
            .unwrap()
    }

    /// The job ids that have job tokens on the server, with how many each.
    async fn tokens_by_job(&self) -> BTreeMap<String, i64> {
        use sqlx::Row;
        sqlx::query("SELECT job_id, COUNT(*) FROM tokens WHERE job_id IS NOT NULL GROUP BY job_id")
            .fetch_all(self.s.svc.pool())
            .await
            .unwrap()
            .iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect()
    }

    /// The task's progress notes.
    async fn notes(&self, t: &str) -> Vec<String> {
        task(&self.s, t).await["history"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == "progress")
            .filter_map(|e| e["data"]["note"].as_str().map(str::to_string))
            .collect()
    }
}

/// AB-2258: a role job parks its task on an experiment; when the experiment
/// finishes, the resume pass dispatches the task again with the same role,
/// and the resumed job runs under job tokens of its own, minted for it, not
/// under the worker's own token.
#[tokio::test]
async fn a_parked_role_job_is_resumed_with_its_role_and_its_own_job_tokens() {
    use autobahn_client::experiment::Outcome;
    let r = roles_on(Clock::System).await;
    let s = &r.s;
    let t = r.experiment_task().await;
    let d = r.d(r.parks_once()).build(s);
    let first = r.park(&d, &t).await;
    let h = s.svc.list_handoffs(&s.admin, &t, 1).await.unwrap();
    assert_eq!(h[0].role.as_deref(), Some("integrator"), "{h:?}");
    assert!(h[0].body.contains(PARK_ID));

    let out = r.resume(&d).await;
    let [Outcome::Dispatched { job, .. }] = out.as_slice() else {
        panic!("{out:?}");
    };
    assert_ne!(job, &first);
    r.started(job).await;
    let st = state(s, job);
    assert_eq!(
        (&st["schema"], &st["role"]),
        (&json!(4), &json!("integrator"))
    );
    let v = task(s, &t).await;
    assert_eq!(v["task"]["lease_holder"], "alice/integrator");
    assert_eq!(v["task"]["lease_session_id"], json!(job));
    // The resumed job's tokens are its own: bound to it, of the role, and
    // the worker was given the worker's and no other token.
    let (sup, wt) = r.stored(job);
    for (tok, side) in [(&sup, "supervisor"), (&wt, "worker")] {
        let me = whoami(s, tok).await.unwrap();
        assert_eq!(me["actor"]["job_id"], json!(job), "{me}");
        assert_eq!(me["actor"]["job_side"], side);
        assert_eq!(me["actor"]["role"], "integrator");
    }
    let seen = std::fs::read_to_string(job_dir(s, job).join("mcp-seen.json")).unwrap();
    assert!(seen.contains(&wt));
    for other in [&s.token, &sup, &r.role_token] {
        assert!(!seen.contains(other.as_str()));
    }
    let by_job = r.tokens_by_job().await;
    assert_eq!(
        by_job,
        BTreeMap::from([(first.clone(), 2), (job.clone(), 2)])
    );

    r.go(job);
    let j = wait_done(&d, job, 60).await;
    assert_eq!(j.end.as_deref(), Some("succeeded"), "{j:?}");
    assert_eq!(task(s, &t).await["task"]["state"], "review");
    r.assert_revoked(job).await;
    assert_eq!(r.job_tokens().await, (4, 0));
    let a = attempts(s, &t).await;
    assert_eq!(a.len(), 2);
    assert!(a.iter().any(|a| a.job_id.as_deref() == Some(job.as_str())));
    let h = s.svc.list_handoffs(&s.admin, &t, 1).await.unwrap();
    assert_eq!(h[0].role.as_deref(), Some("integrator"));
    assert!(r.resume(&d).await.is_empty());
    wait_supervisor_exit(s, job, 30).await;
}

/// AB-2258: a parked role job whose role has no token where the resume pass
/// runs is refused and reported (one note on the task, the pass's exit
/// status), with nothing claimed, minted or started, and no run with no role
/// in its place. No try is counted, so the same pass on a client with the
/// token dispatches it, with the role.
#[tokio::test]
async fn a_resume_whose_role_has_no_token_is_refused_and_starts_no_worker() {
    use autobahn_client::experiment::{Outcome, exit_status};
    let r = roles_on(Clock::System).await;
    let s = &r.s;
    let t = r.experiment_task().await;
    let d = r.d(r.parks_once()).build(s);
    let first = r.park(&d, &t).await;
    let claims = |v: &Value| {
        v["history"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == "task_claimed")
            .count()
    };
    let claimed = claims(&task(s, &t).await);

    let mut b = r.d(r.parks_once());
    b.extra_env.clear();
    let without = b.build(s);
    for _ in 0..autobahn_client::experiment::MAX_TRIES + 1 {
        let out = r.resume(&without).await;
        assert!(
            matches!(out.as_slice(), [Outcome::RoleRefused { role, why, .. }]
                if role == "integrator" && why.contains("INTEGRATOR_TOKEN is not set")),
            "{out:?}"
        );
        assert_eq!(exit_status(&out), 1);
    }
    let v = task(s, &t).await;
    assert_eq!(v["task"]["state"], "blocked", "{v}");
    assert!(v["task"]["lease_holder"].is_null(), "{v}");
    assert_eq!(claims(&v), claimed, "the task was claimed again");
    let notes = r.notes(&t).await;
    let refused: Vec<_> = notes
        .iter()
        .filter(|n| n.contains("had role integrator"))
        .collect();
    assert_eq!(refused.len(), 1, "{notes:?}");
    assert!(refused[0].contains("INTEGRATOR_TOKEN"), "{}", refused[0]);
    let jobs: Vec<_> = std::fs::read_dir(s.tmp.path().join("state/supervisors"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !n.starts_with('.'))
        .collect();
    assert_eq!(jobs, vec![first.clone()], "a job was made");
    assert_eq!(r.job_tokens().await, (2, 0), "something was minted");
    assert_eq!(attempts(s, &t).await.len(), 1);

    let out = r.resume(&d).await;
    let [Outcome::Dispatched { job, .. }] = out.as_slice() else {
        panic!("{out:?}");
    };
    r.started(job).await;
    assert_eq!(state(s, job)["role"], "integrator");
    r.go(job);
    let j = wait_done(&d, job, 60).await;
    assert_eq!(j.end.as_deref(), Some("succeeded"), "{j:?}");
    r.assert_revoked(job).await;
    wait_supervisor_exit(s, job, 30).await;
}

/// A second experiment, for a later handoff that parks on other ids.
const PARK_ID2: &str = "01a251f1-2222-7333-8444-555566667777";

impl Roles {
    /// alice's actor `name` with `settings`, as its token authenticates.
    async fn actor_with(&self, name: &str, settings: ActorSettings) -> Actor {
        let (_, tok) = self
            .s
            .svc
            .create_token_with("alice", Some(name), "", settings)
            .await
            .unwrap();
        self.s.svc.authenticate(&tok).await.unwrap()
    }

    /// `a` claims the parked task `t` and releases it to `blocked` with a
    /// handoff of its own, with no job token: `body` and the latest
    /// handoff's code, as a lead or a worker with no role can. Its id.
    async fn repark(&self, a: &Actor, t: &str, body: &str) -> String {
        let svc = &self.s.svc;
        let code = svc.list_handoffs(&self.s.admin, t, 1).await.unwrap()[0]
            .code
            .clone();
        svc.claim_task(a, t, None, None).await.unwrap();
        let h = autobahn_server::model::NewHandoff {
            body: body.into(),
            code,
            agent: None,
        };
        svc.release_task(a, t, Some(TaskState::Blocked), None, Some(&h), false)
            .await
            .unwrap();
        let latest = svc.list_handoffs(&self.s.admin, t, 1).await.unwrap();
        assert_eq!(latest[0].role, None);
        latest[0].id.clone()
    }

    /// The job ids with a supervisor directory; none before the first job.
    fn jobs(&self) -> Vec<String> {
        std::fs::read_dir(self.s.tmp.path().join("state/supervisors"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| !n.starts_with('.'))
            .collect()
    }

    /// The resume pass refuses `t`, whose latest handoff `latest` has no
    /// role, for the role of the job that wrote `parked_by`: no claim, no
    /// mint, no job, and one note naming both handoffs, also after more
    /// passes than `MAX_TRIES`. `--dry-run` says so as well.
    async fn assert_role_missing(&self, d: &Arc<Dispatcher>, t: &str, latest: &str, by: &str) {
        use autobahn_client::experiment::{MissingRole, Outcome, exit_status};
        let s = &self.s;
        let jobs = self.jobs();
        let tokens = self.job_tokens().await;
        let want = Outcome::RoleMissing {
            task: t.to_string(),
            handoff: latest.to_string(),
            missing: MissingRole::Earlier {
                role: "integrator".into(),
                handoff: by.to_string(),
            },
        };
        let dry = autobahn_client::experiment::dry_run(&Finished, &self.live(d), "WEB")
            .await
            .unwrap();
        assert!(dry.contains(&want), "{dry:?}");
        for _ in 0..autobahn_client::experiment::MAX_TRIES + 1 {
            let out = self.resume(d).await;
            assert_eq!(out, vec![want.clone()]);
            assert_eq!(exit_status(&out), 1);
        }
        let v = task(s, t).await;
        assert_eq!(v["task"]["state"], "blocked", "{v}");
        assert!(v["task"]["lease_holder"].is_null(), "{v}");
        assert_eq!(self.jobs(), jobs, "a job was made");
        assert_eq!(self.job_tokens().await, tokens, "something was minted");
        let notes = self.notes(t).await;
        let named: Vec<_> = notes
            .iter()
            .filter(|n| n.contains(latest) && n.contains(by))
            .collect();
        assert_eq!(named.len(), 1, "{notes:?}");
    }
}

/// AB-4670, path 1, a trusted actor: a lead claims the task a role job
/// parked and releases it to `blocked` with a handoff of its own that keeps
/// the park line. The pass refuses it rather than dispatch it with no role.
/// Once a trusted actor's handoff drops the role on purpose, it is
/// dispatched with none.
#[tokio::test]
async fn a_trusted_actors_later_handoff_does_not_drop_a_parked_role() {
    use autobahn_client::experiment::{DROP_ROLE_LINE, Outcome};
    let r = roles_on(Clock::System).await;
    let s = &r.s;
    let t = r.experiment_task().await;
    let d = r.d(r.parks_once()).build(s);
    r.park(&d, &t).await;
    let by = s.svc.list_handoffs(&s.admin, &t, 1).await.unwrap()[0]
        .id
        .clone();
    let lead = s.svc.authenticate(&s.other_token).await.unwrap();
    assert!(!lead.is_held() && lead.can_accept);
    let park = format!("## Done\nkept parked\n\nautobahn-park: systemslab {PARK_ID}\n");
    let latest = r.repark(&lead, &t, &park).await;
    r.assert_role_missing(&d, &t, &latest, &by).await;

    let dropped = r
        .repark(&lead, &t, &format!("{park}{DROP_ROLE_LINE}\n"))
        .await;
    let h = s.svc.list_handoffs(&s.admin, &t, 1).await.unwrap();
    assert_eq!(h[0].id, dropped);
    assert!(h[0].drops_role, "{h:?}");
    let out = r.resume(&d).await;
    let [Outcome::Dispatched { job, .. }] = out.as_slice() else {
        panic!("{out:?}");
    };
    r.started(job).await;
    assert!(state(s, job)["role"].is_null());
    r.go(job);
    let j = wait_done(&d, job, 60).await;
    assert_eq!(j.end.as_deref(), Some("succeeded"), "{j:?}");
    wait_supervisor_exit(s, job, 30).await;
}

/// AB-4670, path 1, a held worker actor running with no role under its own
/// token: its later handoff is refused the same way, and its drop line is
/// text, since a held actor may not drop a role.
#[tokio::test]
async fn a_held_workers_later_handoff_does_not_drop_a_parked_role() {
    use autobahn_client::experiment::DROP_ROLE_LINE;
    let r = roles_on(Clock::System).await;
    let s = &r.s;
    let t = r.experiment_task().await;
    let d = r.d(r.parks_once()).build(s);
    r.park(&d, &t).await;
    let by = s.svc.list_handoffs(&s.admin, &t, 1).await.unwrap()[0]
        .id
        .clone();
    let held = r
        .actor_with(
            "held-pi",
            ActorSettings {
                held: true,
                can_accept: false,
                can_claim: true,
            },
        )
        .await;
    assert!(held.is_held() && held.role.is_none());
    let body =
        format!("## Done\nkept parked\n\nautobahn-park: systemslab {PARK_ID}\n{DROP_ROLE_LINE}\n");
    let latest = r.repark(&held, &t, &body).await;
    let h = s.svc.list_handoffs(&s.admin, &t, 1).await.unwrap();
    assert!(!h[0].drops_role, "{h:?}");
    r.assert_role_missing(&d, &t, &latest, &by).await;
}

/// AB-4670, path 1, a changed list of ids: a later handoff that adds an id,
/// and then one that leaves the role job's id out, are refused the same way,
/// each with a note of its own.
#[tokio::test]
async fn a_later_handoff_on_other_ids_does_not_drop_a_parked_role() {
    let r = roles_on(Clock::System).await;
    let s = &r.s;
    let t = r.experiment_task().await;
    let d = r.d(r.parks_once()).build(s);
    r.park(&d, &t).await;
    let by = s.svc.list_handoffs(&s.admin, &t, 1).await.unwrap()[0]
        .id
        .clone();
    let lead = s.svc.authenticate(&s.other_token).await.unwrap();
    let added = format!(
        "## Done\nmore\n\nautobahn-park: systemslab {PARK_ID}\nautobahn-park: systemslab {PARK_ID2}\n"
    );
    let latest = r.repark(&lead, &t, &added).await;
    r.assert_role_missing(&d, &t, &latest, &by).await;
    let other = format!("## Done\nother\n\nautobahn-park: systemslab {PARK_ID2}\n");
    let latest = r.repark(&lead, &t, &other).await;
    r.assert_role_missing(&d, &t, &latest, &by).await;
}

/// AB-4670, path 2: a dispatch with no role of a task a role job parked is
/// refused before the claim, also after a later handoff with no role, and
/// names the role; with the role it is dispatched.
#[tokio::test]
async fn a_dispatch_with_no_role_of_a_role_parked_task_is_refused() {
    let r = roles_on(Clock::System).await;
    let s = &r.s;
    let t = r.experiment_task().await;
    let d = r.d(r.parks_once()).build(s);
    let first = r.park(&d, &t).await;
    let by = s.svc.list_handoffs(&s.admin, &t, 1).await.unwrap()[0]
        .id
        .clone();
    let lead = s.svc.authenticate(&s.other_token).await.unwrap();
    for later in [false, true] {
        if later {
            let park = format!("## Done\nkept\n\nautobahn-park: systemslab {PARK_ID}\n");
            r.repark(&lead, &t, &park).await;
        }
        let e = d
            .dispatch_opts(&t, "pi-local", &s.repo, JobOptions::default())
            .await
            .unwrap_err();
        let msg = format!("{e:#}");
        assert!(
            msg.contains("parked by a job with role integrator") && msg.contains(&by),
            "{msg}"
        );
        let v = task(s, &t).await;
        assert_eq!(v["task"]["state"], "blocked", "{v}");
        assert!(v["task"]["lease_holder"].is_null(), "{v}");
        assert_eq!(r.jobs(), vec![first.clone()], "a job was made");
    }
    let job = r.start(&d, &t).await;
    r.started(&job).await;
    r.go(&job);
    let j = wait_done(&d, &job, 60).await;
    assert_eq!(j.end.as_deref(), Some("succeeded"), "{j:?}");
    r.assert_revoked(&job).await;
    wait_supervisor_exit(s, &job, 30).await;
}

/// AB-4670: a blocked experiment task with a full window of handoffs
/// ([`ROLE_LOOKBACK`]), none written by a role job and none dropping a role,
/// the latest parked: an older one may have had a role. The resume pass
/// refuses it, starts no worker and notes it, and a dispatch with no role is
/// refused before the claim.
///
/// [`ROLE_LOOKBACK`]: autobahn_client::experiment::ROLE_LOOKBACK
#[tokio::test]
async fn a_full_window_of_handoffs_without_a_role_is_refused() {
    use autobahn_client::experiment::{MissingRole, Outcome, ROLE_LOOKBACK, exit_status};
    let r = roles_on(Clock::System).await;
    let s = &r.s;
    let t = r.experiment_task().await;
    let d = r.d(r.parks_once()).build(s);
    let lead = s.svc.authenticate(&s.other_token).await.unwrap();
    s.svc.claim_task(&lead, &t, None, None).await.unwrap();
    let h = |body: &str| autobahn_server::model::NewHandoff {
        body: body.into(),
        code: None,
        agent: None,
    };
    for n in 1..ROLE_LOOKBACK {
        s.svc
            .write_handoff(&lead, &t, &h(&format!("## Done\nstep {n}\n")))
            .await
            .unwrap();
    }
    let park = format!("## Done\nparked\n\nautobahn-park: systemslab {PARK_ID}\n");
    s.svc
        .release_task(
            &lead,
            &t,
            Some(TaskState::Blocked),
            None,
            Some(&h(&park)),
            false,
        )
        .await
        .unwrap();
    let all = s.svc.list_handoffs(&s.admin, &t, 200).await.unwrap();
    assert_eq!(all.len(), ROLE_LOOKBACK);
    assert!(all.iter().all(|h| h.role.is_none() && !h.drops_role));
    let latest = all[0].id.clone();

    let want = Outcome::RoleMissing {
        task: t.clone(),
        handoff: latest.clone(),
        missing: MissingRole::Unknown {
            read: ROLE_LOOKBACK,
        },
    };
    let jobs = r.jobs();
    let out = r.resume(&d).await;
    assert_eq!(out, vec![want]);
    assert_eq!(exit_status(&out), 1);
    assert_eq!(r.jobs(), jobs, "a job was made");
    let notes = r.notes(&t).await;
    assert!(
        notes
            .iter()
            .any(|n| n.contains(&latest) && n.contains("none of its latest 100 handoffs")),
        "{notes:?}"
    );

    let e = d
        .dispatch_opts(&t, "pi-local", &s.repo, JobOptions::default())
        .await
        .unwrap_err();
    let msg = format!("{e:#}");
    assert!(msg.contains("none of the latest 100 handoffs"), "{msg}");
    let v = task(s, &t).await;
    assert_eq!(v["task"]["state"], "blocked", "{v}");
    assert!(v["task"]["lease_holder"].is_null(), "{v}");
    assert_eq!(r.jobs(), jobs, "a job was made");
}

/// AB-4670: an attempt group runs with no role, so a group dispatch of a
/// task a role job parked is refused before the group is made, also once
/// the task has no `experiment` label: no group on the server, no group
/// file and no job.
#[tokio::test]
async fn a_group_dispatch_of_a_role_parked_task_makes_no_group() {
    use autobahn_client::groups::GroupArgs;
    let r = roles_on(Clock::System).await;
    let s = &r.s;
    let t = r.experiment_task().await;
    let d = r.d(r.parks_once()).build(s);
    let first = r.park(&d, &t).await;
    let by = s.svc.list_handoffs(&s.admin, &t, 1).await.unwrap()[0]
        .id
        .clone();
    s.svc
        .update_task(
            &s.admin,
            &t,
            autobahn_server::service::TaskPatch {
                labels: Some(vec![]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let args = GroupArgs {
        workers: vec!["pi-local".into()],
        samples: Some(2),
        repo_url: Some(s.remote.display().to_string()),
        ..Default::default()
    };
    let e = d
        .dispatch_group(&other_tracker(s), &t, &s.repo, args)
        .await
        .unwrap_err();
    let msg = format!("{e:#}");
    assert!(
        msg.contains("parked by a job with role integrator") && msg.contains(&by),
        "{msg}"
    );
    let groups = s
        .svc
        .list_groups(&s.admin, None, Some(&t), None)
        .await
        .unwrap();
    assert!(groups.is_empty(), "{groups:?}");
    let files = s.tmp.path().join("state/groups");
    let made: Vec<_> = std::fs::read_dir(&files)
        .map(|d| d.flatten().map(|e| e.file_name()).collect())
        .unwrap_or_default();
    assert!(made.is_empty(), "{made:?}");
    assert_eq!(r.jobs(), vec![first], "a job was made");
    let v = task(s, &t).await;
    assert_eq!(v["task"]["state"], "blocked", "{v}");
    assert!(v["task"]["lease_holder"].is_null(), "{v}");
}
