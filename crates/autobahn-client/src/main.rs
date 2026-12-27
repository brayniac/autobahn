use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::Parser;
use rmcp::ServiceExt;

use autobahn_client::Client;
use autobahn_client::config::Config;
use autobahn_client::dispatch::Dispatcher;
use autobahn_client::mcp::Mcp;
use autobahn_client::supervisor;
use autobahn_client::tracker::Tracker;

/// Local MCP server for one agent: couples git checkpoint and pickup with
/// the autobahn tracker. Speaks MCP over stdio; logs go to stderr.
///
/// Register it once per agent, with that agent's token, e.g.
/// `claude mcp add autobahn-client -e AUTOBAHN_TOKEN=... -- autobahn-client --agent claude-code`
///
/// `autobahn-client notices` prints the jobs dispatched from this machine
/// that ended other than succeeded, are overdue, lost their supervisor, or
/// have a kept release that could not be sent; see `notices --help`.
/// `autobahn-client gc [--dry-run]` removes finished jobs' build output,
/// scratch, and worktrees and job directories past their retention; see
/// `gc --help`. `autobahn-client maintain <PROJECT>` sweeps a project's
/// GitHub repositories and dispatches a triage worker when anything is new;
/// see `maintain --help`. A running client dispatches parked experiment
/// tasks of the projects in client.toml's `[resume.projects]` again once
/// their SystemsLab experiments finish; `autobahn-client resume <PROJECT>`
/// runs one such pass; see `resume --help`. `autobahn-client review-tier
/// <BASE> [HEAD]` prints the review tier of a diff; see `review-tier --help`.
/// `autobahn-client service` runs recovery, pending uploads and resume on
/// an interval with no MCP session, and `service install` installs it as a
/// launchd agent or systemd user unit; see `service --help`.
/// `autobahn-client journal-sync --project <KEY> --repo <PATH>` copies the
/// `docs/journal` entries of a project's repository to the server, where
/// `search_knowledge` finds them; see `journal-sync --help`.
/// `autobahn-client memory-pending`, `memory-approve` and `memory-verify`
/// review, approve, retract and verify shared memories using a human actor's
/// token; see `<cmd> --help`.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Agent program this server acts for, e.g. claude-code, codex, pi.
    #[arg(long, env = "AUTOBAHN_AGENT")]
    agent: String,
    /// autobahn-server base URL. Default: the config file's `server`, else
    /// http://127.0.0.1:7400.
    #[arg(long, env = "AUTOBAHN_URL")]
    server: Option<String>,
    /// Client config (workers and billing policy). Default:
    /// $AUTOBAHN_CONFIG, else ~/.config/autobahn/client.toml.
    #[arg(long)]
    config: Option<PathBuf>,
    /// Where job worktrees and logs go. Default: ~/.local/state/autobahn.
    #[arg(long, env = "AUTOBAHN_STATE_DIR")]
    state_dir: Option<PathBuf>,
    /// Bearer token for this agent's actor on the server.
    #[arg(long, env = "AUTOBAHN_TOKEN", hide_env_values = true)]
    token: String,
    /// Default repository directory. Default: the current directory.
    #[arg(long)]
    repo: Option<PathBuf>,
    /// Machine label recorded in handoffs. Default: the hostname.
    #[arg(long, env = "AUTOBAHN_MACHINE")]
    machine: Option<String>,
}

fn main() -> Result<()> {
    // The supervisor's subcommands run before any runtime or thread starts:
    // `run-job` forks, and `exec-worker` execs the worker.
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("exec-worker") => std::process::exit(supervisor::exec_worker_main(&args[2..])),
        // Run by the supervisor under the sandbox profile (AB-87).
        // What a refusal shim runs in a sandboxed worker (AB-87).
        Some("sandbox-refuse") => {
            std::process::exit(autobahn_client::sandbox::refuse_main(&args[2..]))
        }
        Some("sandbox-probe") => {
            std::process::exit(autobahn_client::sandbox::probe_main(&args[2..]))
        }
        // The Linux sandbox wrapper (AB-2516).
        Some("sandbox-run") => {
            std::process::exit(autobahn_client::sandbox_linux::run_main(&args[2..]))
        }
        Some("run-job") => std::process::exit(supervisor::run_job_main(&args[2..])),
        // Needs no token or server: a hook runs it (docs/agents.md).
        Some("notices") => std::process::exit(autobahn_client::notices::main(&args[2..])),
        // Needs no token or server either.
        Some("gc") => std::process::exit(autobahn_client::gc::main(&args[2..])),
        // Run from a timer with its own token; see `maintain --help`.
        Some("maintain") => std::process::exit(autobahn_client::maintain::main(&args[2..])),
        // By hand or from a timer, with its own token; see `resume --help`.
        Some("resume") => std::process::exit(autobahn_client::experiment::main(&args[2..])),
        // The lead sessions the service runs in tmux; offline except
        // `check`, which asks the server when it has a token.
        Some("leads") => std::process::exit(autobahn_client::leads::cli::main(&args[2..])),
        // The start-up work on an interval, with no MCP session; see
        // `service --help`.
        Some("service") => std::process::exit(autobahn_client::service::main(&args[2..])),
        // Offline: classifies a diff without the tracker.
        Some("review-tier") => std::process::exit(autobahn_client::review_tier::main(&args[2..])),
        // By hand; see `journal-sync --help`.
        Some("journal-sync") => std::process::exit(autobahn_client::journal_sync::main(&args[2..])),
        // Owner memory approval commands, requiring a human actor's token.
        Some("memory-pending") => {
            std::process::exit(autobahn_client::memory_cli::pending_main(&args[2..]))
        }
        Some("memory-approve") => {
            std::process::exit(autobahn_client::memory_cli::approve_main(&args[2..]))
        }
        Some("memory-verify") => {
            std::process::exit(autobahn_client::memory_cli::verify_main(&args[2..]))
        }
        _ => {}
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("building the runtime")?
        .block_on(serve())
}

async fn serve() -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()),
        )
        .init();
    let cli = Cli::parse();
    let default_dir = match cli.repo {
        Some(d) => d,
        None => std::env::current_dir().context("no current directory")?,
    };
    let machine = match cli.machine {
        Some(m) => Some(m),
        None => hostname().await,
    };
    let in_worker =
        std::env::var(autobahn_client::dispatch::WORKER_ENV).is_ok_and(|v| !v.is_empty());
    let config_path = cli.config.or_else(Config::default_path);
    let config = match &config_path {
        Some(p) => match Config::load(p) {
            Ok(c) => c,
            // A sandboxed worker may not read client.toml (AB-87). Dispatch
            // points AUTOBAHN_CONFIG at a copy without tokens (AB-2361); a
            // worker MCP config that names the real file still gets a
            // server, with no workers listed.
            Err(e)
                if in_worker
                    && e.root_cause()
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied) =>
            {
                tracing::warn!("{e:#}; using an empty config");
                Config::default()
            }
            Err(e) => return Err(e),
        },
        None => Config::default(),
    };
    let server_pinned = cli.server.is_some();
    let server = cli
        .server
        .or_else(|| config.server.clone())
        .unwrap_or_else(|| "http://127.0.0.1:7400".to_string());
    let state_dir = match cli.state_dir {
        Some(d) => d,
        None => PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?)
            .join(".local/state/autobahn"),
    };
    // A tool call's git command finishes even if this process exits or its
    // group is killed mid-call (docs/design.md, "Interrupted tool calls").
    autobahn_client::git::outlive_caller();
    let dispatcher = Dispatcher::with_options(
        config,
        server.clone(),
        state_dir.clone(),
        std::env::vars().collect(),
        machine.clone(),
        autobahn_client::dispatch::Options {
            config_path,
            server_pinned,
            own_token: Some(cli.token.clone()),
            ..Default::default()
        },
    );
    // Upload every pending attempt under the state directory: ones an earlier
    // run could not upload, and ones another client on this directory is
    // uploading now (the idempotency key makes the second send return the
    // stored attempt). Runs in the background so a down server does not delay
    // the MCP handshake.
    // A dispatched worker's own client does neither: it would recover and
    // upload other jobs with its client.toml's tokens, from inside another
    // job's process group.
    let mut policy = autobahn_client::tracker::RetryPolicy::INTERACTIVE;
    // A test may shorten the 60 s a tool call is retried for.
    if cfg!(debug_assertions)
        && let Some(ms) = std::env::var("AUTOBAHN_TEST_RETRY_BUDGET_MS")
            .ok()
            .and_then(|v| v.parse().ok())
    {
        policy = policy.with_budget(std::time::Duration::from_millis(ms));
    }
    let mut release_every = autobahn_client::dispatch::PENDING_RELEASE_EVERY;
    // A test may shorten how often a running client looks for kept releases.
    if cfg!(debug_assertions)
        && let Some(ms) = std::env::var("AUTOBAHN_TEST_PENDING_RELEASE_EVERY_MS")
            .ok()
            .and_then(|v| v.parse().ok())
    {
        release_every = std::time::Duration::from_millis(ms);
    }
    // A test may shorten how often a running client resumes parked
    // experiment tasks.
    let mut experiment_every = None;
    if cfg!(debug_assertions)
        && let Some(ms) = std::env::var("AUTOBAHN_TEST_RESUME_EVERY_MS")
            .ok()
            .and_then(|v| v.parse().ok())
    {
        experiment_every = Some(std::time::Duration::from_millis(ms));
    }
    let experiments = (dispatcher.clone(), cli.token.clone(), state_dir.clone());
    let sweep_token = cli.token.clone();
    let resumed = dispatcher.clone();
    let checkpoints = (
        state_dir.clone(),
        server.clone(),
        Tracker::with_policy(&server, &cli.token, policy),
    );
    tokio::spawn(async move {
        if in_worker {
            return;
        }
        // Recover jobs whose supervisor died, complete checkpoint records,
        // then complete the releases and upload the attempts that are
        // pending (docs/design.md, "The client service": the service runs
        // the same pass on an interval).
        let (dir, server, tracker) = checkpoints;
        autobahn_client::service::pass(
            &resumed,
            &dir,
            &server,
            &tracker,
            autobahn_client::service::Mode::ClientStart,
        )
        .await;
        // A job that ends while this client runs can keep its release; send
        // it before the job's lease expires (AB-100).
        let kept = resumed.clone();
        tokio::spawn(async move { kept.resume_kept_releases_every(release_every).await });
        // Dispatch parked experiment tasks again once their experiments
        // finish, for the projects in [resume.projects] (AB-183).
        let (d, token, dir) = experiments;
        tokio::spawn(autobahn_client::experiment::resume_configured_every(
            d,
            token,
            dir,
            experiment_every,
        ));
        // Then bound the job directories' disk use, now and hourly
        // (docs/design.md, "Job directories").
        autobahn_client::service::sweep_every(resumed, sweep_token).await;
    });
    let tracker = Tracker::with_policy(&server, &cli.token, policy);
    let client = Client {
        tracker,
        agent: cli.agent,
        default_dir,
        machine,
        // A dispatched worker's own client refuses checkpoint, so it never
        // writes or reads a record.
        state_dir: (!in_worker).then_some(state_dir),
    };
    let service = Mcp::new(
        client,
        dispatcher,
        std::env::var(autobahn_client::dispatch::WORKER_ENV).ok(),
    )
    .serve(rmcp::transport::stdio())
    .await
    .context("MCP stdio setup failed")?;
    service.waiting().await?;
    Ok(())
}

async fn hostname() -> Option<String> {
    let out = tokio::process::Command::new("hostname")
        .output()
        .await
        .ok()?;
    let h = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!h.is_empty()).then_some(h)
}
