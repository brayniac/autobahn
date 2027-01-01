//! Client shared-memory delivery in `pickup`, `dispatch`, and `attempt_groups`
//! (`docs/memory.md` Sections 3, 4, 6, 8 and 10 item 7; AB-1086).
//!
//! All customers, people, repositories, and memories here are invented.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use autobahn_client::config::{Billing, Config, MemoryConfig, WorkerConfig};
use autobahn_client::dispatch::{
    Dispatcher, HANDOFF_FILE, JobOptions, JobState, Options, PROMPT_FILE, render_prompt,
};
use autobahn_client::groups::{self, GroupArgs, HandoffChoice};
use autobahn_client::tracker::Tracker;
use autobahn_client::{Client, PickupArgs};
use autobahn_server::api;
use autobahn_server::model::{
    Actor, MemoryAuthority, MemoryScope, MemorySourceKind, MemoryType, TaskState,
};
use autobahn_server::service::{ActorSettings, MemoryRoute, NewMemory, NewTask, Service};
use autobahn_types::memory::{MemoryArm, MemoryFetchStatus};

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;

#[path = "../../../test-support/write_exe.rs"]
mod write_exe;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = hygiene::git_command(dir, args).output().unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Fault modes for `GET /api/memories/context` injected via middleware.
#[derive(Clone)]
enum ContextFault {
    None,
    NotFound,
    ServiceUnavailable,
    Delay(Duration),
}

/// Bound concurrent server+git+supervisor test setups in this binary so
/// macOS's default 256-fd soft limit is never exhausted when all tests run
/// in parallel.
static CONCURRENT_SETUPS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

struct Setup {
    svc: Service,
    alice: Actor,
    lead: Actor,
    lead_token: String,
    worker_token: String,
    can_accept_token: String,
    tmp: tempfile::TempDir,
    repo: PathBuf,
    base: String,
    context_calls: Arc<AtomicUsize>,
    server_handle: tokio::task::JoinHandle<()>,
    _permit: tokio::sync::SemaphorePermit<'static>,
}

impl Drop for Setup {
    fn drop(&mut self) {
        self.server_handle.abort();
    }
}

async fn setup_with_fault(fault: ContextFault) -> Setup {
    let permit = CONCURRENT_SETUPS.acquire().await.unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let svc = Service::open(&format!(
        "sqlite://{}",
        tmp.path().join("db.sqlite").display()
    ))
    .await
    .unwrap();
    let context_calls = Arc::new(AtomicUsize::new(0));
    let calls = context_calls.clone();
    let fault_clone = fault.clone();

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
    )
    .layer(axum::middleware::from_fn(
        move |req: axum::extract::Request, next: axum::middleware::Next| {
            let calls = calls.clone();
            let fault = fault_clone.clone();
            async move {
                if req.uri().path() == "/api/memories/context" {
                    calls.fetch_add(1, Ordering::SeqCst);
                    match fault {
                        ContextFault::None => {}
                        ContextFault::NotFound => {
                            return (
                                axum::http::StatusCode::NOT_FOUND,
                                axum::Json(serde_json::json!({ "error": "no such route" })),
                            )
                                .into_response();
                        }
                        ContextFault::ServiceUnavailable => {
                            return (
                                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                                axum::Json(serde_json::json!({ "error": "busy" })),
                            )
                                .into_response();
                        }
                        ContextFault::Delay(d) => {
                            tokio::time::sleep(d).await;
                        }
                    }
                }
                next.run(req).await
            }
        },
    ));
    use axum::response::IntoResponse;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let alice = svc.create_user("alice", "Alice", true).await.unwrap();
    svc.create_customer(None, "northwind", "Northwind")
        .await
        .unwrap();
    svc.add_member("northwind", "alice").await.unwrap();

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
    git(&repo, &["config", "user.email", "alice@example.invalid"]);
    std::fs::write(repo.join("README.md"), "billing\n").unwrap();
    git(&repo, &["add", "README.md"]);
    git(&repo, &["commit", "--quiet", "-m", "init"]);
    git(
        &repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&repo, &["push", "--quiet", "-u", "origin", "main"]);

    svc.create_project(
        &alice,
        "northwind",
        "NW",
        "Billing API",
        "",
        Some(remote.to_str().unwrap()),
    )
    .await
    .unwrap();
    svc.create_task(
        &alice,
        NewTask {
            project: "NW".into(),
            title: "Configure staging Postgres port".into(),
            body: "Update staging Postgres connection and check migration settings.".into(),
            acceptance: "Tests pass on staging Postgres.".into(),
            state: Some(TaskState::Ready),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let (lead, lead_token) = svc
        .create_token("alice", Some("claude-code"), "lead")
        .await
        .unwrap();
    let (_, worker_token) = svc
        .create_token_with(
            "alice",
            Some("pi-worker"),
            "worker",
            ActorSettings {
                can_accept: false,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let (_, can_accept_token) = svc
        .create_token("alice", Some("bad-worker"), "can-accept")
        .await
        .unwrap();

    Setup {
        svc,
        alice,
        lead,
        lead_token,
        worker_token,
        can_accept_token,
        tmp,
        repo,
        base,
        context_calls,
        server_handle,
        _permit: permit,
    }
}

async fn setup() -> Setup {
    setup_with_fault(ContextFault::None).await
}

/// Write an executable script named `name` (e.g. `pi`, `claude`, `codex`,
/// `agy`) inside a fresh subdir under `s.tmp` so `file_name()` matches the
/// agent binary name while still running as a shell script.
fn fake_binary(s: &Setup, subdir: &str, name: &str) -> PathBuf {
    let dir = s.tmp.path().join("bin").join(subdir);
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join(name);
    let body = format!(
        "#!/bin/sh\n\
         echo ok > work.txt\n\
         git add work.txt\n\
         git commit -q -m 'work'\n\
         printf '## Goal\\nDone.\\n## Done\\nWorked.\\n## Decisions (and why)\\nNone.\\n## Ruled out\\nNone.\\n## Left to do\\nNone.\\n## Open questions\\nNone.\\n## How to verify\\nNone.\\n' > {HANDOFF_FILE}\n"
    );
    write_exe::write_exe(&p, &body);
    p
}

fn base_worker(agent: &str, command: Vec<String>, token_env: &str) -> WorkerConfig {
    WorkerConfig {
        agent: agent.into(),
        model: Some("test-model".into()),
        billing: Billing::Local,
        subscription: None,
        api_credit: None,
        headless: true,
        command,
        token: None,
        token_env: Some(token_env.into()),
        env: vec![],
        set_env: Default::default(),
        set_env_from_file: Default::default(),
        max_minutes: Some(1),
        idle_timeout_minutes: None,
        result_grace_seconds: None,
        max_jobs: None,
        gateway: false,
        needs_lease: false,
        notes: None,
        trajectory_format: None,
        trajectory_stdout: false,
        attribution: None,
        model_name: None,
        autobahn_mcp_servers: None,
    }
}

fn dispatcher(
    s: &Setup,
    memory_enabled: bool,
    workers: Vec<(&str, WorkerConfig)>,
) -> Arc<Dispatcher> {
    let mut map = BTreeMap::new();
    for (k, v) in workers {
        map.insert(k.to_string(), v);
    }
    let cfg = Config {
        server: Some(s.base.clone()),
        memory: MemoryConfig {
            enabled: memory_enabled,
            ..Default::default()
        },
        workers: map,
        ..Default::default()
    };
    dispatcher_of(s, cfg, vec![])
}

fn dispatcher_of(s: &Setup, cfg: Config, extra: Vec<(String, String)>) -> Arc<Dispatcher> {
    let mut env: Vec<(String, String)> = std::env::vars().collect();
    env.extend(extra);
    env.push(("WORKER_TOKEN".into(), s.worker_token.clone()));
    env.push(("BAD_WORKER_TOKEN".into(), s.can_accept_token.clone()));
    let state_dir = s.tmp.path().join("state");
    Dispatcher::with_options(
        cfg,
        s.base.clone(),
        state_dir,
        env,
        Some("test-host".into()),
        Options {
            retry_delays: Some(vec![Duration::from_millis(10)]),
            supervisor_program: Some(PathBuf::from(env!("CARGO_BIN_EXE_autobahn-client"))),
            hooks: autobahn_client::supervisor::Hooks {
                retry_first_delay_ms: Some(10),
                retry_budget_ms: Some(200),
                owner_pid: Some(std::process::id() as i32),
                ..Default::default()
            },
            ..Options::default()
        },
    )
}

async fn wait_job_done(d: &Dispatcher, id: &str) -> autobahn_client::dispatch::Job {
    let j = d.wait(id, Duration::from_secs(30)).await.unwrap();
    assert_ne!(
        j.state,
        JobState::Running,
        "job {id} still running: phase={:?} err={:?}",
        j.phase,
        j.error
    );
    j
}

async fn seed_owner_and_agent_memories(s: &Setup) -> (String, String) {
    let owner = s
        .svc
        .write_memory(
            &s.alice,
            NewMemory {
                scope: MemoryScope::Project,
                customer: None,
                project: Some("NW".into()),
                repo: None,
                mem_type: MemoryType::Feedback,
                authority: Some(MemoryAuthority::Owner),
                description: "Always run migration rollback checks".into(),
                body: "Every schema change in billing must include a rollback test.".into(),
                source_kind: MemorySourceKind::Conversation,
                source_ref: "session:owner-1".into(),
                task: None,
                expires_with_source_task: false,
                model: None,
                reverify_after_days: None,
                supersedes_id: None,
                confirm_supersede_owner: false,
                allow_similar: true,
                distinct_reason: Some("test seed".into()),
                route: MemoryRoute::Api,
            },
        )
        .await
        .unwrap();

    let agent = s
        .svc
        .write_memory(
            &s.lead,
            NewMemory {
                scope: MemoryScope::Project,
                customer: None,
                project: Some("NW".into()),
                repo: None,
                mem_type: MemoryType::Project,
                authority: Some(MemoryAuthority::Agent),
                description: "Staging Postgres listens on port 5433".into(),
                body: "Connect staging Postgres integration tests to port 5433.".into(),
                source_kind: MemorySourceKind::Task,
                source_ref: "NW-1".into(),
                task: Some("NW-1".into()),
                expires_with_source_task: false,
                model: Some("claude-sonnet-5-5".into()),
                reverify_after_days: None,
                supersedes_id: None,
                confirm_supersede_owner: false,
                allow_similar: true,
                distinct_reason: Some("test seed".into()),
                route: MemoryRoute::Api,
            },
        )
        .await
        .unwrap();

    (owner.id, agent.id)
}

fn read_job_prompt(s: &Setup, job_id: &str) -> String {
    std::fs::read_to_string(
        s.tmp
            .path()
            .join("state")
            .join("jobs")
            .join(job_id)
            .join(PROMPT_FILE),
    )
    .unwrap()
}

/// Disabled-by-default switch makes zero `/api/memories/context` requests and
/// leaves prompts byte-for-byte identical in both `pickup` and `dispatch`.
#[tokio::test]
async fn disabled_by_default_makes_zero_context_calls_and_leaves_prompt_unchanged() {
    let s = setup().await;
    seed_owner_and_agent_memories(&s).await;

    // 1. Pickup with memory_enabled = false (the default).
    let client = Client {
        tracker: Tracker::new(&s.base, &s.lead_token),
        agent: "claude-code".into(),
        default_dir: s.repo.clone(),
        machine: Some("test-host".into()),
        state_dir: None,
    };
    let picked = client
        .pickup(PickupArgs {
            task: "NW-1".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(picked.memories.is_none());
    assert!(picked.memory_warnings.is_empty());
    let picked_json = serde_json::to_value(&picked).unwrap();
    assert!(picked_json.get("memories").is_none(), "{picked_json}");
    assert!(
        picked_json.get("memory_warnings").is_none(),
        "{picked_json}"
    );
    assert_eq!(s.context_calls.load(Ordering::SeqCst), 0);

    // Release NW-1 so dispatch can claim it.
    let _: serde_json::Value = client
        .tracker
        .call(
            "release_task",
            serde_json::json!({ "task": "NW-1", "state": "ready" }),
        )
        .await
        .unwrap();

    // 2. Dispatch with [memory] enabled = false.
    let pi_bin = fake_binary(&s, "pi-off", "pi");
    let pi_w = base_worker(
        "pi",
        vec![
            pi_bin.display().to_string(),
            "--no-mcp".into(),
            "{prompt}".into(),
        ],
        "WORKER_TOKEN",
    );
    let d = dispatcher(&s, false, vec![("pi-local", pi_w)]);
    let job = d.dispatch("NW-1", "pi-local", &s.repo).await.unwrap();
    let done = wait_job_done(&d, &job.id).await;
    assert_eq!(done.state, JobState::Succeeded, "{done:?}");
    assert_eq!(s.context_calls.load(Ordering::SeqCst), 0);

    // Byte-for-byte match with render_prompt(None).
    let detail: serde_json::Value = client
        .tracker
        .call(
            "get_task",
            serde_json::json!({ "task": "NW-1", "detail": "full" }),
        )
        .await
        .unwrap();
    let expected = render_prompt("NW-1", &detail["task"], None);
    let actual = read_job_prompt(&s, &job.id);
    assert_eq!(actual, expected);

    // Attempt recorded with None memory fields.
    let attempts = s.svc.list_attempts(&s.alice, "NW-1").await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert!(attempts[0].delivered_memories.is_empty());
    assert_eq!(attempts[0].memory_arm, None);
    assert_eq!(attempts[0].memory_fetch_status, None);
}

/// Enabled pickup delivers owner rules and agent memories in two separate
/// blocks, and Stage 1 override (`JobOptions.memory_enabled = Some(true)`)
/// enables delivery in dispatch even when `[memory] enabled = false`.
#[tokio::test]
async fn pickup_and_dispatch_deliver_two_separate_blocks_and_record_attempt() {
    let s = setup().await;
    let (owner_id, agent_id) = seed_owner_and_agent_memories(&s).await;

    // 1. Pickup with memory_enabled = true.
    let client = Client {
        tracker: Tracker::new(&s.base, &s.lead_token),
        agent: "claude-code".into(),
        default_dir: s.repo.clone(),
        machine: Some("test-host".into()),
        state_dir: None,
    };
    let picked = client
        .pickup(PickupArgs {
            task: "NW-1".into(),
            memory_enabled: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let mems = picked.memories.as_ref().expect("pickup returned memories");
    assert_eq!(mems.owner_rules.len(), 1);
    assert_eq!(mems.owner_rules[0].id, owner_id);
    assert_eq!(mems.agent_memories.len(), 1);
    assert_eq!(mems.agent_memories[0].id, agent_id);
    assert!(mems.rendered.contains("<autobahn-owner-rules>"));
    assert!(mems.rendered.contains("</autobahn-owner-rules>"));
    assert!(mems.rendered.contains("<autobahn-agent-memories>"));
    assert!(mems.rendered.contains("</autobahn-agent-memories>"));
    assert!(
        mems.rendered
            .contains("Always run migration rollback checks")
    );
    assert!(
        mems.rendered
            .contains("Staging Postgres listens on port 5433")
    );
    assert_eq!(s.context_calls.load(Ordering::SeqCst), 1);

    let _: serde_json::Value = client
        .tracker
        .call(
            "release_task",
            serde_json::json!({ "task": "NW-1", "state": "ready" }),
        )
        .await
        .unwrap();

    // 2. Dispatch with [memory] enabled = false in config, overridden per job
    // for Stage 1 harness (`memory_enabled: Some(true)`).
    let pi_bin = fake_binary(&s, "pi-on", "pi");
    let pi_w = base_worker(
        "pi",
        vec![
            pi_bin.display().to_string(),
            "--no-mcp".into(),
            "{prompt}".into(),
        ],
        "WORKER_TOKEN",
    );
    let d = dispatcher(&s, false, vec![("pi-local", pi_w)]);
    let job = d
        .dispatch_opts(
            "NW-1",
            "pi-local",
            &s.repo,
            JobOptions {
                memory_enabled: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let done = wait_job_done(&d, &job.id).await;
    assert_eq!(done.state, JobState::Succeeded, "{done:?}");
    assert_eq!(s.context_calls.load(Ordering::SeqCst), 2);

    let prompt = read_job_prompt(&s, &job.id);
    let owner_pos = prompt.find("<autobahn-owner-rules>").unwrap();
    let owner_end = prompt.find("</autobahn-owner-rules>").unwrap();
    let agent_pos = prompt.find("<autobahn-agent-memories>").unwrap();
    let agent_end = prompt.find("</autobahn-agent-memories>").unwrap();
    let tail_pos = prompt
        .find("You are in a git worktree on a branch of your own.")
        .unwrap();
    assert!(owner_pos < owner_end);
    assert!(owner_end < agent_pos);
    assert!(agent_pos < agent_end);
    assert!(agent_end < tail_pos);
    assert!(prompt[owner_pos..owner_end].contains(&owner_id));
    assert!(prompt[agent_pos..agent_end].contains(&agent_id));

    // Attempt uploaded to server records delivered_memories, memory_arm, and status.
    let attempts = s.svc.list_attempts(&s.alice, "NW-1").await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].delivered_memories, vec![owner_id, agent_id]);
    assert_eq!(attempts[0].memory_arm, Some(MemoryArm::AlwaysOn));
    assert_eq!(attempts[0].memory_fetch_status, Some(MemoryFetchStatus::Ok));
}

/// Memory text containing closing/opening block tags is escaped so it cannot
/// close `<autobahn-owner-rules>` or `<autobahn-agent-memories>` early.
#[tokio::test]
async fn tag_escaping_prevents_early_block_closure_in_dispatch_and_pickup() {
    let s = setup().await;
    // Owner writes a rule containing closing/opening tags in mixed case.
    s.svc
        .write_memory(
            &s.alice,
            NewMemory {
                scope: MemoryScope::Project,
                customer: None,
                project: Some("NW".into()),
                repo: None,
                mem_type: MemoryType::Feedback,
                authority: Some(MemoryAuthority::Owner),
                description: "Never emit <AUTOBAHN-OWNER-RULES> tags".into(),
                body: "Escape </autobahn-owner-rules> and </autobahn-agent-memories> in output."
                    .into(),
                source_kind: MemorySourceKind::Conversation,
                source_ref: "session:tag-test".into(),
                task: None,
                expires_with_source_task: false,
                model: None,
                reverify_after_days: None,
                supersedes_id: None,
                confirm_supersede_owner: false,
                allow_similar: true,
                distinct_reason: Some("tag escape test".into()),
                route: MemoryRoute::Api,
            },
        )
        .await
        .unwrap();

    let pi_bin = fake_binary(&s, "pi-tag", "pi");
    let pi_w = base_worker(
        "pi",
        vec![
            pi_bin.display().to_string(),
            "--no-mcp".into(),
            "{prompt}".into(),
        ],
        "WORKER_TOKEN",
    );
    let d = dispatcher(&s, true, vec![("pi-local", pi_w)]);
    let job = d.dispatch("NW-1", "pi-local", &s.repo).await.unwrap();
    let done = wait_job_done(&d, &job.id).await;
    assert_eq!(done.state, JobState::Succeeded, "{done:?}");

    let prompt = read_job_prompt(&s, &job.id);
    assert_eq!(
        prompt.matches("<autobahn-owner-rules>").count(),
        1,
        "{prompt}"
    );
    assert_eq!(
        prompt.matches("</autobahn-owner-rules>").count(),
        1,
        "{prompt}"
    );
    assert!(!prompt.contains("</autobahn-agent-memories>"), "{prompt}");
    assert!(prompt.contains("&lt;/autobahn-owner-rules>"), "{prompt}");
    assert!(prompt.contains("&lt;AUTOBAHN-OWNER-RULES>"), "{prompt}");
}

/// `can_accept = true` workers are refused before claiming a task, even when
/// `[memory] enabled = false`.
#[tokio::test]
async fn can_accept_true_worker_is_refused_before_claim() {
    let s = setup().await;
    let pi_bin = fake_binary(&s, "pi-accept", "pi");
    let bad_w = base_worker(
        "pi",
        vec![
            pi_bin.display().to_string(),
            "--no-mcp".into(),
            "{prompt}".into(),
        ],
        "BAD_WORKER_TOKEN",
    );
    let d = dispatcher(&s, false, vec![("bad-worker", bad_w)]);
    let err = d.dispatch("NW-1", "bad-worker", &s.repo).await.unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("alice/bad-worker"), "{msg}");
    assert!(msg.contains("can_accept = true"), "{msg}");
    assert!(
        msg.contains("actor-accept alice --agent bad-worker deny"),
        "{msg}"
    );
    assert!(d.jobs().await.is_empty());
    let task = s.svc.resolve_task(&s.alice, "NW-1").await.unwrap();
    assert!(task.lease_holder.is_none());
}

/// Section 4 MCP checks:
/// - Claude Code with `--strict-mcp-config` + autobahn HTTP server with
///   worker's token receives memories (with `search_knowledge` footer hint).
/// - Claude Code failing the check receives no memories (zero context calls).
/// - pi without `--no-mcp` receives no memories (zero context calls).
/// - Codex receives no memories (zero context calls).
/// - Antigravity (`agy`) receives no memories (zero context calls).
#[tokio::test]
async fn worker_mcp_checks_gate_claude_pi_codex_and_antigravity() {
    let s = setup().await;
    let (owner_id, agent_id) = seed_owner_and_agent_memories(&s).await;

    let claude_bin = fake_binary(&s, "claude-ok", "claude");
    let pi_bin = fake_binary(&s, "pi-nomcp", "pi");
    let codex_bin = fake_binary(&s, "codex-w", "codex");
    let agy_bin = fake_binary(&s, "agy-w", "agy");

    let valid_mcp = format!(
        r#"{{"mcpServers":{{"autobahn":{{"type":"http","url":"{}/mcp","headers":{{"Authorization":"Bearer {}"}}}}}}}}"#,
        s.base, s.worker_token
    );
    let wrong_tok_mcp = format!(
        r#"{{"mcpServers":{{"autobahn":{{"type":"http","url":"{}/mcp","headers":{{"Authorization":"Bearer wrong"}}}}}}}}"#,
        s.base
    );

    let workers = vec![
        (
            "claude-ok",
            base_worker(
                "claude-code",
                vec![
                    claude_bin.display().to_string(),
                    "-p".into(),
                    "--strict-mcp-config".into(),
                    "--mcp-config".into(),
                    valid_mcp,
                    "--verbose".into(),
                    "{prompt}".into(),
                ],
                "WORKER_TOKEN",
            ),
        ),
        (
            "claude-no-strict",
            base_worker(
                "claude-code",
                vec![
                    claude_bin.display().to_string(),
                    "-p".into(),
                    "{prompt}".into(),
                ],
                "WORKER_TOKEN",
            ),
        ),
        (
            "claude-wrong-tok",
            base_worker(
                "claude-code",
                vec![
                    claude_bin.display().to_string(),
                    "-p".into(),
                    "--strict-mcp-config".into(),
                    "--mcp-config".into(),
                    wrong_tok_mcp,
                    "--verbose".into(),
                    "{prompt}".into(),
                ],
                "WORKER_TOKEN",
            ),
        ),
        (
            "pi-with-mcp",
            base_worker(
                "pi",
                vec![pi_bin.display().to_string(), "-p".into(), "{prompt}".into()],
                "WORKER_TOKEN",
            ),
        ),
        (
            "codex",
            base_worker(
                "codex",
                vec![
                    codex_bin.display().to_string(),
                    "exec".into(),
                    "{prompt}".into(),
                ],
                "WORKER_TOKEN",
            ),
        ),
        (
            "agy",
            base_worker(
                "antigravity",
                vec![
                    agy_bin.display().to_string(),
                    "-p".into(),
                    "{prompt}".into(),
                ],
                "WORKER_TOKEN",
            ),
        ),
    ];
    let d = dispatcher(&s, true, workers);

    // Every ineligible worker runs, gets zero memories, makes zero context calls,
    // and records a warning explaining why.
    for (name, expect_warn) in [
        ("claude-no-strict", "--strict-mcp-config"),
        ("claude-wrong-tok", "Authorization header"),
        ("pi-with-mcp", "--no-mcp"),
        ("codex", "Codex"),
        ("agy", "Antigravity"),
    ] {
        let t = s
            .svc
            .create_task(
                &s.alice,
                NewTask {
                    project: "NW".into(),
                    title: format!("Staging Postgres check for {name}"),
                    body: "Check staging Postgres port.".into(),
                    state: Some(TaskState::Ready),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let calls_before = s.context_calls.load(Ordering::SeqCst);
        let job = d.dispatch(&t.reference, name, &s.repo).await.unwrap();
        let done = wait_job_done(&d, &job.id).await;
        assert_eq!(done.state, JobState::Succeeded, "{name}: {done:?}");
        assert_eq!(
            s.context_calls.load(Ordering::SeqCst),
            calls_before,
            "{name} should make zero /api/memories/context calls"
        );
        let prompt = read_job_prompt(&s, &job.id);
        assert!(
            !prompt.contains("<autobahn-owner-rules>"),
            "{name} received owner rules"
        );
        assert!(
            !prompt.contains("<autobahn-agent-memories>"),
            "{name} received agent memories"
        );
        assert!(
            done.warnings.iter().any(|w| w.contains(expect_warn)),
            "{name}: warnings={:?}",
            done.warnings
        );
        let attempts = s.svc.list_attempts(&s.alice, &t.reference).await.unwrap();
        assert!(attempts[0].delivered_memories.is_empty());
        assert_eq!(attempts[0].memory_arm, None);
        assert_eq!(attempts[0].memory_fetch_status, None);
    }

    // Eligible Claude Code worker receives both blocks.
    let job = d.dispatch("NW-1", "claude-ok", &s.repo).await.unwrap();
    let done = wait_job_done(&d, &job.id).await;
    assert_eq!(done.state, JobState::Succeeded, "{done:?}");
    let prompt = read_job_prompt(&s, &job.id);
    assert!(prompt.contains(&owner_id), "{prompt}");
    assert!(prompt.contains(&agent_id), "{prompt}");
    let attempts = s.svc.list_attempts(&s.alice, "NW-1").await.unwrap();
    assert_eq!(attempts[0].delivered_memories, vec![owner_id, agent_id]);
    assert_eq!(attempts[0].memory_fetch_status, Some(MemoryFetchStatus::Ok));
}

/// 404 on an older server proceeds without memories (no retry), records a
/// warning, and sets `memory_fetch_status = Unsupported`.
#[tokio::test]
async fn older_server_404_falls_back_without_retry_in_pickup_and_dispatch() {
    let s = setup_with_fault(ContextFault::NotFound).await;

    let client = Client {
        tracker: Tracker::new(&s.base, &s.lead_token),
        agent: "claude-code".into(),
        default_dir: s.repo.clone(),
        machine: Some("test-host".into()),
        state_dir: None,
    };
    let picked = client
        .pickup(PickupArgs {
            task: "NW-1".into(),
            memory_enabled: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(picked.memories.is_none());
    assert!(
        picked
            .memory_warnings
            .iter()
            .any(|w| w.contains("404") && w.contains("proceeding without memories")),
        "{:?}",
        picked.memory_warnings
    );
    assert_eq!(
        s.context_calls.load(Ordering::SeqCst),
        1,
        "404 must not retry"
    );

    let _: serde_json::Value = client
        .tracker
        .call(
            "release_task",
            serde_json::json!({ "task": "NW-1", "state": "ready" }),
        )
        .await
        .unwrap();

    let pi_bin = fake_binary(&s, "pi-404", "pi");
    let pi_w = base_worker(
        "pi",
        vec![
            pi_bin.display().to_string(),
            "--no-mcp".into(),
            "{prompt}".into(),
        ],
        "WORKER_TOKEN",
    );
    let d = dispatcher(&s, true, vec![("pi-local", pi_w)]);
    let job = d.dispatch("NW-1", "pi-local", &s.repo).await.unwrap();
    let done = wait_job_done(&d, &job.id).await;
    assert_eq!(done.state, JobState::Succeeded, "{done:?}");
    assert_eq!(
        s.context_calls.load(Ordering::SeqCst),
        2,
        "404 must not retry"
    );
    assert!(
        done.warnings
            .iter()
            .any(|w| w.contains("server does not support /api/memories/context (404)")),
        "{:?}",
        done.warnings
    );
    let attempts = s.svc.list_attempts(&s.alice, "NW-1").await.unwrap();
    assert_eq!(
        attempts[0].memory_fetch_status,
        Some(MemoryFetchStatus::Unsupported)
    );
    assert_eq!(attempts[0].memory_arm, Some(MemoryArm::AlwaysOn));
    assert!(attempts[0].delivered_memories.is_empty());
}

/// 503 retries at most once (2 tries total), then falls back with
/// `memory_fetch_status = Error`.
#[tokio::test]
async fn server_503_retries_once_and_falls_back_with_error_status() {
    let s = setup_with_fault(ContextFault::ServiceUnavailable).await;
    let pi_bin = fake_binary(&s, "pi-503", "pi");
    let pi_w = base_worker(
        "pi",
        vec![
            pi_bin.display().to_string(),
            "--no-mcp".into(),
            "{prompt}".into(),
        ],
        "WORKER_TOKEN",
    );
    let d = dispatcher(&s, true, vec![("pi-local", pi_w)]);
    let job = d.dispatch("NW-1", "pi-local", &s.repo).await.unwrap();
    let done = wait_job_done(&d, &job.id).await;
    assert_eq!(done.state, JobState::Succeeded, "{done:?}");
    assert_eq!(
        s.context_calls.load(Ordering::SeqCst),
        2,
        "at most one retry on 5xx"
    );
    assert!(
        done.warnings
            .iter()
            .any(|w| w.contains("fetching /api/memories/context failed")),
        "{:?}",
        done.warnings
    );
    let attempts = s.svc.list_attempts(&s.alice, "NW-1").await.unwrap();
    assert_eq!(
        attempts[0].memory_fetch_status,
        Some(MemoryFetchStatus::Error)
    );
}

/// A stalled `/api/memories/context` hits the 5-second timeout and continues
/// dispatch without memories rather than stalling for `RetryPolicy::INTERACTIVE`'s
/// 60 seconds.
#[tokio::test]
async fn stalled_context_endpoint_times_out_at_five_seconds_and_continues() {
    let s = setup_with_fault(ContextFault::Delay(Duration::from_secs(15))).await;
    let pi_bin = fake_binary(&s, "pi-slow", "pi");
    let pi_w = base_worker(
        "pi",
        vec![
            pi_bin.display().to_string(),
            "--no-mcp".into(),
            "{prompt}".into(),
        ],
        "WORKER_TOKEN",
    );
    let d = dispatcher(&s, true, vec![("pi-local", pi_w)]);
    let started = Instant::now();
    let job = d.dispatch("NW-1", "pi-local", &s.repo).await.unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_secs(4) && elapsed < Duration::from_secs(12),
        "dispatch should time out memory fetch around 5 s, took {elapsed:?}"
    );
    let done = wait_job_done(&d, &job.id).await;
    assert_eq!(done.state, JobState::Succeeded, "{done:?}");
    assert!(
        done.warnings
            .iter()
            .any(|w| w.contains("timed out") && w.contains("proceeding without memories")),
        "{:?}",
        done.warnings
    );
    let attempts = s.svc.list_attempts(&s.alice, "NW-1").await.unwrap();
    assert_eq!(
        attempts[0].memory_fetch_status,
        Some(MemoryFetchStatus::Error)
    );
}

/// End-to-end `MAX_ARG_PROMPT` trimming in `dispatch`: when task + memories
/// exceeds 96 KiB for an argv-mode worker, Tier 2 memories drop first and
/// surviving Tier 1 rules remain, recording `Trimmed` and a warning.
#[tokio::test]
async fn max_arg_prompt_trims_tier2_first_in_dispatch_and_records_trimmed() {
    let s = setup().await;
    let owner_rule = s
        .svc
        .write_memory(
            &s.alice,
            NewMemory {
                scope: MemoryScope::Project,
                customer: None,
                project: Some("NW".into()),
                repo: None,
                mem_type: MemoryType::Feedback,
                authority: Some(MemoryAuthority::Owner),
                description: "Keep staging Postgres rollback rule".into(),
                body: "Owner rule body that must survive trimming.".into(),
                source_kind: MemorySourceKind::Conversation,
                source_ref: "session:trim-owner".into(),
                task: None,
                expires_with_source_task: false,
                model: None,
                reverify_after_days: None,
                supersedes_id: None,
                confirm_supersede_owner: false,
                allow_similar: true,
                distinct_reason: Some("trim test".into()),
                route: MemoryRoute::Api,
            },
        )
        .await
        .unwrap();

    // Create a ~3 KiB agent memory matching the task so owner + agent pushes
    // an ~93 KiB task prompt over 96 KiB (98,304 bytes), while owner alone fits.
    let big_agent = s
        .svc
        .write_memory(
            &s.lead,
            NewMemory {
                scope: MemoryScope::Project,
                customer: None,
                project: Some("NW".into()),
                repo: None,
                mem_type: MemoryType::Project,
                authority: Some(MemoryAuthority::Agent),
                description: "Staging Postgres verbose tuning notes".into(),
                body: format!("Staging Postgres details: {}", "x".repeat(3200)),
                source_kind: MemorySourceKind::Conversation,
                source_ref: "session:trim-agent".into(),
                task: None,
                expires_with_source_task: false,
                model: Some("claude-sonnet-5-5".into()),
                reverify_after_days: None,
                supersedes_id: None,
                confirm_supersede_owner: false,
                allow_similar: true,
                distinct_reason: Some("trim test".into()),
                route: MemoryRoute::Api,
            },
        )
        .await
        .unwrap();

    // Size the task body so base prompt + owner rule fits in 98,304 B,
    // while base prompt + owner rule + 3.2 KiB agent memory exceeds 98,304 B.
    let padding = "p".repeat(93_500);
    let task = s
        .svc
        .create_task(
            &s.alice,
            NewTask {
                project: "NW".into(),
                title: "Staging Postgres large task".into(),
                body: format!("Staging Postgres work:\n{padding}"),
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let pi_bin = fake_binary(&s, "pi-trim", "pi");
    let pi_w = base_worker(
        "pi",
        vec![
            pi_bin.display().to_string(),
            "--no-mcp".into(),
            "{prompt}".into(),
        ],
        "WORKER_TOKEN",
    );
    let d = dispatcher(&s, true, vec![("pi-local", pi_w)]);
    let job = d
        .dispatch(&task.reference, "pi-local", &s.repo)
        .await
        .unwrap();
    let done = wait_job_done(&d, &job.id).await;
    assert_eq!(done.state, JobState::Succeeded, "{done:?}");

    let prompt = read_job_prompt(&s, &job.id);
    assert!(prompt.len() <= 96 * 1024, "len={}", prompt.len());
    assert!(prompt.contains(&owner_rule.id), "Tier 1 owner rule kept");
    assert!(
        !prompt.contains(&big_agent.id),
        "Tier 2 agent memory dropped"
    );
    assert!(
        done.warnings
            .iter()
            .any(|w| w.contains("memories trimmed for MAX_ARG_PROMPT: dropped 1 of 2")),
        "{:?}",
        done.warnings
    );

    let attempts = s
        .svc
        .list_attempts(&s.alice, &task.reference)
        .await
        .unwrap();
    assert_eq!(attempts[0].delivered_memories, vec![owner_rule.id]);
    assert_eq!(
        attempts[0].memory_fetch_status,
        Some(MemoryFetchStatus::Trimmed)
    );
}

/// Attempt groups snapshot memories once at `create_group` so every slot
/// shares `prompt_sha256` even if a new memory becomes active between slots,
/// and `add_slots` refuses adding an ineligible worker to a memory-bearing group.
#[tokio::test]
async fn attempt_groups_snapshot_memories_and_share_prompt_sha256() {
    let s = setup().await;
    let (owner_id, agent_id) = seed_owner_and_agent_memories(&s).await;

    let pi_bin = fake_binary(&s, "pi-grp", "pi");
    let claude_bin = fake_binary(&s, "claude-grp", "claude");
    let agy_bin = fake_binary(&s, "agy-grp", "agy");

    let pi_w = base_worker(
        "pi",
        vec![
            pi_bin.display().to_string(),
            "--no-mcp".into(),
            "{prompt}".into(),
        ],
        "WORKER_TOKEN",
    );
    let claude_w = base_worker(
        "claude-code",
        vec![
            claude_bin.display().to_string(),
            "-p".into(),
            "--strict-mcp-config".into(),
            "--mcp-config".into(),
            r#"{"mcpServers":{}}"#.into(),
            "--verbose".into(),
            "{prompt}".into(),
        ],
        "WORKER_TOKEN",
    );
    let agy_w = base_worker(
        "antigravity",
        vec![
            agy_bin.display().to_string(),
            "-p".into(),
            "{prompt}".into(),
        ],
        "WORKER_TOKEN",
    );

    let d = dispatcher(
        &s,
        true,
        vec![
            ("pi-local", pi_w),
            ("claude-nomcp", claude_w),
            ("agy", agy_w),
        ],
    );
    let lead_tracker = Tracker::new(&s.base, &s.lead_token);

    let group = d
        .dispatch_group(
            &lead_tracker,
            "NW-1",
            &s.repo,
            GroupArgs {
                workers: vec!["pi-local".into(), "claude-nomcp".into()],
                samples: None,
                base: None,
                handoff: HandoffChoice::None,
                repo_url: None,
            },
        )
        .await
        .unwrap();
    let slot0_id = group.jobs[0].id.clone();
    let slot0 = wait_job_done(&d, &slot0_id).await;
    assert_eq!(slot0.state, JobState::Succeeded, "{slot0:?}");

    // Add a NEW active memory on the server before slot 1 runs.
    let late_mem = s
        .svc
        .write_memory(
            &s.alice,
            NewMemory {
                scope: MemoryScope::Project,
                customer: None,
                project: Some("NW".into()),
                repo: None,
                mem_type: MemoryType::Feedback,
                authority: Some(MemoryAuthority::Owner),
                description: "Rule added after group creation".into(),
                body: "Must not alter slot 1 prompt_sha256.".into(),
                source_kind: MemorySourceKind::Conversation,
                source_ref: "session:late".into(),
                task: None,
                expires_with_source_task: false,
                model: None,
                reverify_after_days: None,
                supersedes_id: None,
                confirm_supersede_owner: false,
                allow_similar: true,
                distinct_reason: Some("late group memory".into()),
                route: MemoryRoute::Api,
            },
        )
        .await
        .unwrap();

    // Advance group to slot 1.
    let group2 = d
        .dispatch_slot(&lead_tracker, "NW-1", &group.group)
        .await
        .unwrap();
    let slot1_id = group2.jobs[1].id.clone();
    let slot1 = wait_job_done(&d, &slot1_id).await;
    assert_eq!(slot1.state, JobState::Succeeded, "{slot1:?}");

    // Both slots ran with the exact same prompt (no late_mem) and same memories.
    let p0 = read_job_prompt(&s, &slot0_id);
    let p1 = read_job_prompt(&s, &slot1_id);
    assert_eq!(p0, p1);
    assert!(p0.contains(&owner_id));
    assert!(p0.contains(&agent_id));
    assert!(!p0.contains(&late_mem.id));
    assert_eq!(
        s.context_calls.load(Ordering::SeqCst),
        1,
        "group fetches memories once at create_group"
    );

    // Server's attempts both record the same delivered_memories and identical prompt_sha256.
    let attempts = s.svc.list_attempts(&s.alice, "NW-1").await.unwrap();
    assert_eq!(attempts.len(), 2);
    assert_eq!(
        attempts[0].delivered_memories,
        vec![owner_id.clone(), agent_id.clone()]
    );
    assert_eq!(attempts[1].delivered_memories, vec![owner_id, agent_id]);
    assert_eq!(attempts[0].memory_arm, Some(MemoryArm::AlwaysOn));
    assert_eq!(attempts[1].memory_arm, Some(MemoryArm::AlwaysOn));
    let server_group = s.svc.get_group(&s.alice, &group.group).await.unwrap();
    assert_eq!(server_group.group.slots.len(), 2);
    // Verify both stored attempts share the group's exact prompt_sha256.
    let hashes: Vec<String> =
        sqlx::query_scalar("SELECT prompt_sha256 FROM attempts ORDER BY created_at")
            .fetch_all(s.svc.pool())
            .await
            .unwrap();
    assert_eq!(hashes.len(), 2);
    assert_eq!(hashes[0], hashes[1]);
    assert_eq!(hashes[0], server_group.group.prompt_sha256);

    // Adding an Antigravity worker to a group whose prompt holds memories is refused.
    let err = d
        .add_slots(
            &lead_tracker,
            "NW-1",
            &group.group,
            vec!["agy".into()],
            None,
        )
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("Antigravity"), "{err:#}");

    // Clean up any leftover group state.
    let _ = groups::sweep(&d, &s.lead_token).await;
}

/// An Antigravity (`agy` / `antigravity`) worker receives no shared memories
/// even when `[memory] enabled = true`, makes zero `/api/memories/context`
/// requests, and records a warning explaining why.
#[tokio::test]
async fn antigravity_worker_receives_no_memories() {
    let s = setup().await;
    seed_owner_and_agent_memories(&s).await;

    let agy_bin = fake_binary(&s, "agy-dedicated", "agy");
    let mut agy_w = base_worker(
        "antigravity",
        vec![
            agy_bin.display().to_string(),
            "--output-format".into(),
            "stream-json".into(),
            "{prompt}".into(),
        ],
        "WORKER_TOKEN",
    );
    agy_w.trajectory_format = Some(autobahn_types::ANTIGRAVITY_STREAM.into());
    agy_w.trajectory_stdout = true;

    let d = dispatcher(&s, true, vec![("agy", agy_w)]);
    let job = d.dispatch("NW-1", "agy", &s.repo).await.unwrap();
    let done = wait_job_done(&d, &job.id).await;
    assert_eq!(done.state, JobState::Succeeded, "{done:?}");
    assert_eq!(
        s.context_calls.load(Ordering::SeqCst),
        0,
        "Antigravity worker must make zero /api/memories/context calls"
    );
    let prompt = read_job_prompt(&s, &job.id);
    assert!(!prompt.contains("<autobahn-owner-rules>"), "{prompt}");
    assert!(!prompt.contains("<autobahn-agent-memories>"), "{prompt}");
    assert!(
        done.warnings
            .iter()
            .any(|w| w.contains("Antigravity") && w.contains("shared memories not delivered")),
        "{:?}",
        done.warnings
    );
    let attempts = s.svc.list_attempts(&s.alice, "NW-1").await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert!(attempts[0].delivered_memories.is_empty());
    assert_eq!(attempts[0].memory_arm, None);
    assert_eq!(attempts[0].memory_fetch_status, None);
}

/// An argv-mode prompt that still exceeds `MAX_ARG_PROMPT` after dropping all
/// memories is refused with the existing error (and leaves no lease).
#[tokio::test]
async fn over_max_arg_prompt_even_without_memories_is_still_refused() {
    let s = setup().await;
    seed_owner_and_agent_memories(&s).await;
    let huge = "z".repeat(99_000);
    let task = s
        .svc
        .create_task(
            &s.alice,
            NewTask {
                project: "NW".into(),
                title: "Too large even without memories".into(),
                body: huge,
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let pi_bin = fake_binary(&s, "pi-huge", "pi");
    let pi_w = base_worker(
        "pi",
        vec![
            pi_bin.display().to_string(),
            "--no-mcp".into(),
            "{prompt}".into(),
        ],
        "WORKER_TOKEN",
    );
    let d = dispatcher(&s, true, vec![("pi-local", pi_w)]);
    let err = d
        .dispatch(&task.reference, "pi-local", &s.repo)
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("too long for a command-line argument"),
        "{err:#}"
    );
    let after = s.svc.resolve_task(&s.alice, &task.reference).await.unwrap();
    assert!(after.lease_holder.is_none());
}

/// A group containing a `can_accept = true` worker is refused before creating
/// the group on the server, and a group mixing an eligible and ineligible
/// worker delivers zero memories to all slots so they still share
/// `prompt_sha256`.
#[tokio::test]
async fn group_refuses_can_accept_worker_and_skips_memories_when_any_worker_ineligible() {
    let s = setup().await;
    seed_owner_and_agent_memories(&s).await;

    let pi_bin = fake_binary(&s, "pi-mix", "pi");
    let codex_bin = fake_binary(&s, "codex-mix", "codex");
    let pi_ok = base_worker(
        "pi",
        vec![
            pi_bin.display().to_string(),
            "--no-mcp".into(),
            "{prompt}".into(),
        ],
        "WORKER_TOKEN",
    );
    let pi_bad = base_worker(
        "pi",
        vec![
            pi_bin.display().to_string(),
            "--no-mcp".into(),
            "{prompt}".into(),
        ],
        "BAD_WORKER_TOKEN",
    );
    let codex_w = base_worker(
        "codex",
        vec![
            codex_bin.display().to_string(),
            "exec".into(),
            "{prompt}".into(),
        ],
        "WORKER_TOKEN",
    );

    let d = dispatcher(
        &s,
        true,
        vec![("pi-ok", pi_ok), ("pi-bad", pi_bad), ("codex", codex_w)],
    );
    let lead_tracker = Tracker::new(&s.base, &s.lead_token);

    // 1. Group with a can_accept = true worker is refused before creating any group.
    let err = d
        .dispatch_group(
            &lead_tracker,
            "NW-1",
            &s.repo,
            GroupArgs {
                workers: vec!["pi-ok".into(), "pi-bad".into()],
                samples: None,
                base: None,
                handoff: HandoffChoice::None,
                repo_url: None,
            },
        )
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("can_accept = true"), "{err:#}");
    assert!(
        s.svc
            .list_groups(&s.alice, None, Some("NW-1"), None)
            .await
            .unwrap()
            .is_empty()
    );

    // 2. Group mixing pi-ok and codex skips memories for both slots so they
    // share prompt_sha256 and Codex receives no memories.
    let group = d
        .dispatch_group(
            &lead_tracker,
            "NW-1",
            &s.repo,
            GroupArgs {
                workers: vec!["pi-ok".into(), "codex".into()],
                samples: None,
                base: None,
                handoff: HandoffChoice::None,
                repo_url: None,
            },
        )
        .await
        .unwrap();
    assert!(
        group
            .warnings
            .iter()
            .any(|w| w.contains("shared memories not delivered to group") && w.contains("Codex")),
        "{:?}",
        group.warnings
    );
    assert_eq!(s.context_calls.load(Ordering::SeqCst), 0);
    let slot0_id = group.jobs[0].id.clone();
    let slot0 = wait_job_done(&d, &slot0_id).await;
    assert_eq!(slot0.state, JobState::Succeeded, "{slot0:?}");
    let p0 = read_job_prompt(&s, &slot0_id);
    assert!(!p0.contains("<autobahn-owner-rules>"));
    assert!(!p0.contains("<autobahn-agent-memories>"));

    let _ = d.cancel_group(&lead_tracker, &group.group).await;
    let _ = groups::sweep(&d, &s.lead_token).await;
}

/// An attempt group with an argv-mode worker (`{prompt}` in command) trims
/// memories to fit `MAX_ARG_PROMPT`, while a stdin-only group (no `{prompt}`)
/// delivers all memories without trimming.
#[tokio::test]
async fn attempt_group_max_arg_prompt_trims_argv_and_keeps_stdin() {
    let s = setup().await;
    let owner_rule = s
        .svc
        .write_memory(
            &s.alice,
            NewMemory {
                scope: MemoryScope::Project,
                customer: None,
                project: Some("NW".into()),
                repo: None,
                mem_type: MemoryType::Feedback,
                authority: Some(MemoryAuthority::Owner),
                description: "Group trim test owner rule".into(),
                body: "Keep this Tier 1 rule in argv groups.".into(),
                source_kind: MemorySourceKind::Conversation,
                source_ref: "session:group-trim-owner".into(),
                task: None,
                expires_with_source_task: false,
                model: None,
                reverify_after_days: None,
                supersedes_id: None,
                confirm_supersede_owner: false,
                allow_similar: true,
                distinct_reason: Some("group trim test".into()),
                route: MemoryRoute::Api,
            },
        )
        .await
        .unwrap();
    let big_agent = s
        .svc
        .write_memory(
            &s.alice,
            NewMemory {
                scope: MemoryScope::Project,
                customer: None,
                project: Some("NW".into()),
                repo: None,
                mem_type: MemoryType::Project,
                authority: Some(MemoryAuthority::Agent),
                description: "Staging Postgres group trim notes".into(),
                body: format!("Staging Postgres details: {}", "x".repeat(3200)),
                source_kind: MemorySourceKind::Conversation,
                source_ref: "session:group-trim-agent".into(),
                task: None,
                expires_with_source_task: false,
                model: Some("claude-sonnet-5-5".into()),
                reverify_after_days: None,
                supersedes_id: None,
                confirm_supersede_owner: false,
                allow_similar: true,
                distinct_reason: Some("group trim test".into()),
                route: MemoryRoute::Api,
            },
        )
        .await
        .unwrap();

    // Base prompt + owner rule fits in 98,304 B; adding the 3.2 KiB agent
    // memory pushes it over 98,304 B.
    let padding = "p".repeat(93_500);
    let task_argv = s
        .svc
        .create_task(
            &s.alice,
            NewTask {
                project: "NW".into(),
                title: "Staging Postgres large group argv task".into(),
                body: format!("Staging Postgres work:\n{padding}"),
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let task_stdin = s
        .svc
        .create_task(
            &s.alice,
            NewTask {
                project: "NW".into(),
                title: "Staging Postgres large group stdin task".into(),
                body: format!("Staging Postgres work:\n{padding}"),
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let pi_bin = fake_binary(&s, "pi-group-trim", "pi");
    let pi_argv = base_worker(
        "pi",
        vec![
            pi_bin.display().to_string(),
            "--no-mcp".into(),
            "{prompt}".into(),
        ],
        "WORKER_TOKEN",
    );
    let pi_stdin = base_worker(
        "pi",
        vec![pi_bin.display().to_string(), "--no-mcp".into()],
        "WORKER_TOKEN",
    );
    let d = dispatcher(&s, true, vec![("pi-argv", pi_argv), ("pi-stdin", pi_stdin)]);
    let lead_tracker = Tracker::new(&s.base, &s.lead_token);

    // 1. Argv group trims Tier 2 to fit MAX_ARG_PROMPT and keeps Tier 1.
    let g_argv = d
        .dispatch_group(
            &lead_tracker,
            &task_argv.reference,
            &s.repo,
            GroupArgs {
                workers: vec!["pi-argv".into()],
                samples: Some(2),
                base: None,
                handoff: HandoffChoice::None,
                repo_url: None,
            },
        )
        .await
        .unwrap();
    let job_argv = wait_job_done(&d, &g_argv.jobs[0].id).await;
    assert_eq!(job_argv.state, JobState::Succeeded, "{job_argv:?}");
    let prompt_argv = read_job_prompt(&s, &g_argv.jobs[0].id);
    assert!(prompt_argv.len() <= 96 * 1024, "len={}", prompt_argv.len());
    assert!(prompt_argv.contains(&owner_rule.id));
    assert!(!prompt_argv.contains(&big_agent.id));
    assert!(
        g_argv
            .warnings
            .iter()
            .any(|w| w.contains("memories trimmed for MAX_ARG_PROMPT: dropped 1 of 2")),
        "{:?}",
        g_argv.warnings
    );
    let argv_attempts = s
        .svc
        .list_attempts(&s.alice, &task_argv.reference)
        .await
        .unwrap();
    assert_eq!(
        argv_attempts[0].delivered_memories,
        vec![owner_rule.id.clone()]
    );
    assert_eq!(
        argv_attempts[0].memory_fetch_status,
        Some(MemoryFetchStatus::Trimmed)
    );

    // 2. Stdin-only group does NOT trim for MAX_ARG_PROMPT and keeps both memories.
    let g_stdin = d
        .dispatch_group(
            &lead_tracker,
            &task_stdin.reference,
            &s.repo,
            GroupArgs {
                workers: vec!["pi-stdin".into()],
                samples: Some(2),
                base: None,
                handoff: HandoffChoice::None,
                repo_url: None,
            },
        )
        .await
        .unwrap();
    let job_stdin = wait_job_done(&d, &g_stdin.jobs[0].id).await;
    assert_eq!(job_stdin.state, JobState::Succeeded, "{job_stdin:?}");
    let prompt_stdin = read_job_prompt(&s, &g_stdin.jobs[0].id);
    assert!(prompt_stdin.len() > 96 * 1024, "len={}", prompt_stdin.len());
    assert!(prompt_stdin.contains(&owner_rule.id));
    assert!(prompt_stdin.contains(&big_agent.id));
    let stdin_attempts = s
        .svc
        .list_attempts(&s.alice, &task_stdin.reference)
        .await
        .unwrap();
    assert_eq!(
        stdin_attempts[0].delivered_memories,
        vec![owner_rule.id, big_agent.id]
    );
    assert_eq!(
        stdin_attempts[0].memory_fetch_status,
        Some(MemoryFetchStatus::Ok)
    );

    let _ = d.cancel_group(&lead_tracker, &g_argv.group).await;
    let _ = d.cancel_group(&lead_tracker, &g_stdin.group).await;
    let _ = groups::sweep(&d, &s.lead_token).await;
}

/// A worker dispatched with a role whose MCP file names only the autobahn
/// server gets memories: the check compares the job's own MCP file with the
/// job's worker token. One whose file also names autobahn-client gets none,
/// as without a role.
#[tokio::test]
async fn a_role_worker_with_only_the_autobahn_server_gets_memories() {
    let s = setup().await;
    let (owner_id, agent_id) = seed_owner_and_agent_memories(&s).await;
    let (_, role_token) = s
        .svc
        .create_role_token(
            "alice",
            Some("auditor"),
            "",
            autobahn_server::model::Role::Auditor,
        )
        .await
        .unwrap();
    let http = serde_json::json!({ "type": "http", "url": format!("{}/mcp", s.base),
        "headers": { "Authorization": format!("Bearer {}", s.worker_token) } });
    let client = serde_json::json!({ "command": "/opt/bin/autobahn-client" });
    let file = |name: &str, servers: serde_json::Value| {
        let p = s.tmp.path().join(name);
        std::fs::write(&p, serde_json::json!({ "mcpServers": servers }).to_string()).unwrap();
        p.display().to_string()
    };
    let bin = fake_binary(&s, "claude-role", "claude");
    let claude = |mcp: String| {
        let command = [
            &bin.display().to_string(),
            "--strict-mcp-config",
            "--mcp-config",
            &mcp,
            "-p",
            "--verbose",
            "{prompt}",
        ];
        base_worker(
            "claude-code",
            command.map(String::from).to_vec(),
            "WORKER_TOKEN",
        )
    };
    let tracker = claude(file("one.json", serde_json::json!({ "autobahn": http })));
    let both = claude(file(
        "two.json",
        serde_json::json!({ "autobahn": http, "autobahn-client": client }),
    ));
    let cfg = Config {
        memory: MemoryConfig {
            enabled: true,
            ..Default::default()
        },
        workers: BTreeMap::from([("both".to_string(), both), ("tracker".to_string(), tracker)]),
        roles: BTreeMap::from([(
            "auditor".to_string(),
            autobahn_client::config::RoleConfig {
                token_env: Some("AUDITOR_TOKEN".into()),
                ..Default::default()
            },
        )]),
        ..Default::default()
    };
    let d = dispatcher_of(&s, cfg, vec![("AUDITOR_TOKEN".into(), role_token)]);
    for (worker, gets) in [("both", false), ("tracker", true)] {
        let opts = JobOptions {
            role: Some("auditor".into()),
            ..Default::default()
        };
        let job = d
            .dispatch_opts("NW-1", worker, &s.repo, opts)
            .await
            .unwrap();
        let done = wait_job_done(&d, &job.id).await;
        assert_eq!(done.state, JobState::Succeeded, "{done:?}");
        let prompt = read_job_prompt(&s, &job.id);
        assert_eq!(prompt.contains(&owner_id), gets, "{worker}");
        assert_eq!(prompt.contains(&agent_id), gets, "{worker}");
        let warned = done.warnings.iter().any(|w| w.contains("not delivered"));
        assert_eq!(warned, !gets, "{:?}", done.warnings);
    }
}

/// AB-4316, switch completeness: `[memory] enabled = false` turns delivery
/// off in an attempt group too (`groups.rs` reads the switch on its own, not
/// through `JobOptions`). Neither slot fetches, neither prompt names a
/// memory, and neither attempt records one. The switch is read from
/// client.toml text, not set on the struct.
#[tokio::test]
async fn memory_off_in_client_toml_makes_an_attempt_group_fetch_nothing() {
    let s = setup().await;
    let (owner_id, agent_id) = seed_owner_and_agent_memories(&s).await;
    let worker = |name: &str| {
        let bin = fake_binary(&s, &format!("pi-{name}"), "pi");
        base_worker(
            "pi",
            vec![
                bin.display().to_string(),
                "--no-mcp".into(),
                "{prompt}".into(),
            ],
            "WORKER_TOKEN",
        )
    };
    let mut cfg: Config = toml::from_str("[memory]\nenabled = false\n").unwrap();
    cfg.server = Some(s.base.clone());
    cfg.workers.insert("pi-a".into(), worker("off-a"));
    cfg.workers.insert("pi-b".into(), worker("off-b"));
    let d = dispatcher_of(&s, cfg, vec![]);
    let lead_tracker = Tracker::new(&s.base, &s.lead_token);
    let group = d
        .dispatch_group(
            &lead_tracker,
            "NW-1",
            &s.repo,
            GroupArgs {
                workers: vec!["pi-a".into(), "pi-b".into()],
                samples: None,
                base: None,
                handoff: HandoffChoice::None,
                repo_url: None,
            },
        )
        .await
        .unwrap();
    let slot0 = wait_job_done(&d, &group.jobs[0].id).await;
    assert_eq!(slot0.state, JobState::Succeeded, "{slot0:?}");
    let group2 = d
        .dispatch_slot(&lead_tracker, "NW-1", &group.group)
        .await
        .unwrap();
    let slot1 = wait_job_done(&d, &group2.jobs[1].id).await;
    assert_eq!(slot1.state, JobState::Succeeded, "{slot1:?}");
    assert_eq!(s.context_calls.load(Ordering::SeqCst), 0);
    for id in [&slot0.id, &slot1.id] {
        let p = read_job_prompt(&s, id);
        assert!(!p.contains(&owner_id) && !p.contains(&agent_id), "{p}");
    }
    let attempts = s.svc.list_attempts(&s.alice, "NW-1").await.unwrap();
    assert_eq!(attempts.len(), 2);
    for a in &attempts {
        assert!(
            a.delivered_memories.is_empty(),
            "{:?}",
            a.delivered_memories
        );
        assert_eq!(a.memory_arm, None);
    }
}
