//! `autobahn-client maintain <PROJECT>`: sweep a project's GitHub
//! repositories and hand anything new to a triage worker
//! (docs/design.md, "Maintainer").
//!
//! One run:
//!
//! 1. Takes `<state_dir>/maintain/<PROJECT>/lock`; another run on the same
//!    project exits.
//! 2. Exits if the last sweep was less than `[maintain] interval_minutes`
//!    ago, unless `--force`.
//! 3. Looks for a sweep task of the project (label `maintain-sweep`).
//!    `in_progress`: the previous sweep's triage is still running or
//!    queued, so it exits. `ready`: its dispatch or job failed, or a run
//!    stopped after creating it; it dispatches that task again and exits.
//!    Neither reads GitHub.
//! 4. Reads the project's repos and tasks from the server and runs the
//!    collector ([`collect::collect`]), which only reads GitHub. If no
//!    repository could be read, it fails and stores no cursor.
//! 5. An empty diff: stores the cursor and exits. No task, no dispatch.
//! 6. Otherwise: writes the diff under `sweeps/`, creates a sweep task whose
//!    body holds the `maintain` skill and the diff, stores the cursor, and
//!    dispatches the `[maintain] worker` on the task through the same
//!    `Dispatcher` as the MCP `dispatch` tool, so the worker's billing
//!    policy, `headless` and `max_jobs` apply. The job is dispatched with
//!    `no_push`: nothing the worker leaves is committed or pushed.
//!
//! Before any of that, `main` refuses a triage worker that could write to
//! GitHub ([`triage_worker_problems`]).

pub mod collect;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use crate::config::{Config, WorkerConfig};
use crate::dispatch::Dispatcher;
use crate::tracker::Tracker;
pub use collect::{Cursor, Diff, GhError, GitHub, TaskInfo};

/// The label every sweep task carries.
pub const SWEEP_LABEL: &str = "maintain-sweep";

/// The `maintain` skill, copied into each sweep task's body so a worker
/// without the plugin (pi runs with `--no-skills`) gets the rules too.
pub const SKILL: &str =
    include_str!("../../../../plugins/autobahn-skills/skills/maintain/SKILL.md");

/// Tasks per `search_tasks` call when reading a project's tasks for linking;
/// 500 is the most the server returns.
const TASK_PAGE: i64 = 500;
/// The most pages one all-tasks read takes before it gives up.
const MAX_TASK_PAGES: usize = 10_000;

/// [`GitHub`] through `gh api`, with the token `gh` is logged in with.
/// Every request is a GET.
pub struct GhCli {
    /// The `gh` binary. Default: `gh` on PATH.
    pub program: PathBuf,
}

impl Default for GhCli {
    fn default() -> Self {
        GhCli {
            program: PathBuf::from("gh"),
        }
    }
}

impl GitHub for GhCli {
    fn get(&self, path: &str) -> Result<Value, GhError> {
        let out = std::process::Command::new(&self.program)
            .args([
                "api",
                "--method",
                "GET",
                "-H",
                "Accept: application/vnd.github+json",
                path,
            ])
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|e| GhError::Other(format!("running gh: {e}")))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(if err.contains("HTTP 404") || err.contains("HTTP 410") {
                GhError::NotFound
            } else if err.contains("HTTP 403") || err.contains("HTTP 401") {
                GhError::Forbidden
            } else {
                GhError::Other(format!("gh api {path}: {}", err.trim()))
            });
        }
        serde_json::from_slice(&out.stdout)
            .map_err(|e| GhError::Other(format!("gh api {path}: not JSON: {e}")))
    }
}

/// A project as the sweep needs it.
#[derive(Debug, Clone)]
pub struct ProjectInfo {
    pub key: String,
    /// GitHub `owner/name` to sweep.
    pub repos: Vec<String>,
}

/// `owner/name` from a GitHub repository URL
/// (`https://github.com/o/r[.git]`, `git@github.com:o/r[.git]`).
pub fn github_repo(url: &str) -> Option<String> {
    let rest = url
        .trim()
        .strip_prefix("https://github.com/")
        .or_else(|| url.trim().strip_prefix("git@github.com:"))
        .or_else(|| url.trim().strip_prefix("ssh://git@github.com/"))?;
    let rest = rest.trim_end_matches('/');
    let rest = rest.strip_suffix(".git").unwrap_or(rest);
    let (o, n) = rest.split_once('/')?;
    (!o.is_empty() && !n.is_empty() && !n.contains('/')).then(|| format!("{o}/{n}"))
}

/// The sweep's calls to the server and the dispatcher. A trait so the
/// sweep's decisions are tested without either.
#[allow(async_fn_in_trait)]
pub trait Backend {
    async fn project(&self, key: &str) -> Result<ProjectInfo>;
    /// A sweep task of the project in `ready` or `in_progress`, if any:
    /// its ref and state, an `in_progress` one first.
    async fn open_sweep(&self, key: &str) -> Result<Option<(String, String)>>;
    async fn tasks(&self, key: &str) -> Result<Vec<TaskInfo>>;
    /// Create the sweep task; returns its ref.
    async fn create_sweep(&self, key: &str, title: &str, body: &str) -> Result<String>;
    /// Dispatch the triage worker on `task`; returns the job id.
    async fn dispatch(&self, task: &str) -> Result<String>;
    /// Move a sweep task that kept failing to `blocked`, with `note` in its
    /// history.
    async fn give_up(&self, task: &str, note: &str) -> Result<()>;
}

pub struct SweepOptions {
    pub project: String,
    pub state_dir: PathBuf,
    pub interval: Duration,
    /// Sweep even if the interval has not passed.
    pub force: bool,
    /// Collect and print; store nothing, create no task, dispatch nothing.
    pub dry_run: bool,
    pub now: DateTime<Utc>,
}

#[derive(Debug)]
pub enum Outcome {
    /// Another run holds the project's lock.
    Locked,
    NotDue {
        last: DateTime<Utc>,
    },
    /// The previous sweep's task is still in progress.
    Running {
        task: String,
    },
    /// A sweep task was still `ready` (its dispatch or its job failed, or a
    /// run stopped between creating it and storing the cursor). It was
    /// dispatched again and nothing was read from GitHub.
    Retried {
        task: String,
        /// The job id, or why the dispatch failed.
        job: std::result::Result<String, String>,
    },
    Empty {
        skipped: Vec<String>,
    },
    DryRun {
        diff: Diff,
    },
    Dispatched {
        task: String,
        job: String,
        items: usize,
    },
    /// The task was created and the cursor stored, but dispatch failed; the
    /// task stays `ready` with the diff in its body.
    NotDispatched {
        task: String,
        items: usize,
        error: String,
    },
}

/// Why `w` may not triage a sweep: each way it could write to GitHub or to
/// a git remote. Empty when it may. `server` is the autobahn server URL the
/// client uses (`--server`, else client.toml `server`).
///
/// The owner's rule (2026-12-08) is that the triage worker must be unable
/// to write to GitHub; an instruction in the skill does not count. `gh`
/// reads its token from the keychain, so a worker with a shell can write
/// whatever its environment holds. Accepted is a Claude Code worker whose
/// command:
///
/// - runs `claude` itself (`command[0]`'s file name is `claude`), so no
///   wrapper script or `sh -c` adds flags this check cannot see;
/// - passes `--tools ""`, so no built-in tool exists: no Bash, Edit, Write
///   or WebFetch (`--allowedTools` does not do this: under
///   `--dangerously-skip-permissions` an allowlisted session still ran Bash,
///   docs/journal/2026-12-07-maintainer-sweep.md);
/// - passes `--permission-mode dontAsk`, so a tool runs only when an allow
///   rule names it;
/// - passes `--setting-sources ""`, so no user, project or local settings
///   file is loaded and the only allow rules are `--allowedTools`
///   (settings allow rules apply under dontAsk too);
/// - passes `--strict-mcp-config` and `--mcp-config` naming exactly one
///   server, of type `http`, at `<server>/mcp`: the autobahn server, which
///   has no tool that reaches GitHub. Any other server (the user's
///   autobahn-client, whose `checkpoint` pushes, or a GitHub MCP server)
///   is refused;
/// - names in `--allowedTools` only tools of that server
///   (`mcp__<name>__...`);
/// - does not pass `--dangerously-skip-permissions`, a `bypassPermissions`
///   mode, `--settings` (its allow rules and hooks would apply),
///   `--add-dir` or `--plugin-dir`.
pub fn triage_worker_problems(w: &WorkerConfig, server: &str) -> Vec<String> {
    let mut out = Vec::new();
    if w.agent != "claude-code" {
        out.push(format!(
            "agent is {:?}; only a claude-code worker can be checked for a tool allowlist",
            w.agent
        ));
        return out;
    }
    let args = &w.command;
    let program = args.first().map(|p| {
        Path::new(p)
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_default()
    });
    if program.as_deref() != Some("claude") {
        out.push(format!(
            "command runs {:?}, not claude; only claude's own arguments can be checked, \
             and a wrapper script or `sh -c` could add flags that are not",
            args.first().map(String::as_str).unwrap_or("")
        ));
        return out;
    }
    let args = &args[1..];
    // `--flag value` and `--flag=value`, every occurrence, for each name.
    let values = |names: &[&str]| -> Vec<Vec<String>> {
        let mut v = Vec::new();
        for flag in names {
            let eq = format!("{flag}=");
            for (i, a) in args.iter().enumerate() {
                if a == flag {
                    // Commander's variadic options take every argument up to
                    // the next one starting with `-`.
                    v.push(
                        args[i + 1..]
                            .iter()
                            .take_while(|x| !x.starts_with('-'))
                            .cloned()
                            .collect(),
                    );
                } else if let Some(rest) = a.strip_prefix(&eq) {
                    v.push(vec![rest.to_string()]);
                }
            }
        }
        v
    };
    let has = |flag: &str| {
        args.iter()
            .any(|a| a == flag || a.starts_with(&format!("{flag}=")))
    };
    let tools = values(&["--tools"]);
    if tools.is_empty() {
        out.push(
            "command has no --tools \"\" (built-in tools, Bash included, are available)".into(),
        );
    }
    for t in &tools {
        if t.len() != 1 || !t[0].trim().is_empty() {
            out.push(format!(
                "--tools {t:?} enables built-in tools; it must be \"\""
            ));
        }
    }
    let refused = [
        ("--dangerously-skip-permissions", "every tool would run"),
        (
            "--allow-dangerously-skip-permissions",
            "every tool could run",
        ),
        ("--plugin-dir", "a plugin can add MCP servers and hooks"),
        ("--plugin-url", "a plugin can add MCP servers and hooks"),
        ("--settings", "its allow rules and hooks would apply"),
        ("--add-dir", "it widens what the session can reach"),
    ];
    for (flag, why) in refused {
        if has(flag) {
            out.push(format!("command passes {flag} ({why})"));
        }
    }
    // Any other flag is refused unless it is one of these, so a claude flag
    // this check does not know about cannot widen what the worker can do.
    const KNOWN: &[&str] = &[
        "-p",
        "--print",
        "--permission-mode",
        "--tools",
        "--setting-sources",
        "--strict-mcp-config",
        "--mcp-config",
        "--allowedTools",
        "--allowed-tools",
        "--disallowedTools",
        "--disallowed-tools",
        "--output-format",
        "--input-format",
        "--verbose",
        "--model",
        "--max-budget-usd",
        "--effort",
    ];
    for a in args.iter().filter(|a| a.starts_with('-')) {
        let name = a.split_once('=').map_or(a.as_str(), |(n, _)| n);
        if !KNOWN.contains(&name) && !refused.iter().any(|(f, _)| *f == name) {
            out.push(format!(
                "command passes {name}, which this check does not know; only {} are accepted",
                KNOWN.join(", ")
            ));
        }
    }
    // Every other argument must be a value of the flag before it, or
    // `{prompt}` as the last argument. Anything else is a positional
    // argument claude could read as a subcommand (`claude plugin install`).
    // A command with no `{prompt}` passes: its prompt goes on stdin, which
    // the README's triage command does (AB-2359).
    const ONE_VALUE: &[&str] = &[
        "--permission-mode",
        "--setting-sources",
        "--output-format",
        "--input-format",
        "--model",
        "--max-budget-usd",
        "--effort",
    ];
    const MANY_VALUES: &[&str] = &[
        "--tools",
        "--mcp-config",
        "--allowedTools",
        "--allowed-tools",
        "--disallowedTools",
        "--disallowed-tools",
    ];
    let mut takes = 0usize; // 0: none, 1: one value, 2: values up to the next flag
    for (i, a) in args.iter().enumerate() {
        if a.starts_with('-') {
            takes = if a.contains('=') {
                0
            } else if ONE_VALUE.contains(&a.as_str()) {
                1
            } else if MANY_VALUES.contains(&a.as_str()) {
                2
            } else {
                0
            };
            continue;
        }
        match takes {
            1 => takes = 0,
            2 => {}
            _ if a == "{prompt}" && i + 1 == args.len() => {}
            _ => out.push(format!(
                "command passes {a:?} where no flag takes a value; claude could read it as \
                 a subcommand, and only {{prompt}} may stand alone, as the last argument"
            )),
        }
    }
    let modes = values(&["--permission-mode"]);
    if !modes
        .iter()
        .any(|m| m.first().map(String::as_str) == Some("dontAsk"))
        || modes
            .iter()
            .any(|m| m.first().map(String::as_str) != Some("dontAsk"))
    {
        out.push("command must pass --permission-mode dontAsk, and no other mode".into());
    }
    // `--setting-sources` takes one value; anything after it is positional.
    let sources = values(&["--setting-sources"]);
    if sources.is_empty()
        || sources
            .iter()
            .any(|s| !s.first().is_some_and(|v| v.trim().is_empty()))
    {
        out.push(
            "command must pass --setting-sources \"\" (allow rules in the user's settings \
             would apply under dontAsk)"
                .into(),
        );
    }
    if !has("--strict-mcp-config") {
        out.push("command has no --strict-mcp-config (the user's MCP servers would load)".into());
    }
    let configs: Vec<String> = values(&["--mcp-config"]).into_iter().flatten().collect();
    if configs.is_empty() {
        out.push("command has no --mcp-config naming the autobahn server".into());
    }
    let want_url = format!("{}/mcp", server.trim_end_matches('/'));
    let mut servers: Vec<(String, Value)> = Vec::new();
    for c in &configs {
        let text = if c.trim_start().starts_with('{') {
            Ok(c.clone())
        } else if !Path::new(c).is_absolute() {
            // The worker runs in the job's worktree, so a relative path would
            // name a different file there than the one read here.
            Err(format!(
                "--mcp-config {c}: the path must be absolute (the worker resolves it \
                 from the job's worktree)"
            ))
        } else {
            std::fs::read_to_string(c).map_err(|e| format!("--mcp-config {c}: {e}"))
        };
        let parsed = text.and_then(|t| {
            serde_json::from_str::<Value>(&t).map_err(|e| format!("--mcp-config {c}: {e}"))
        });
        match parsed {
            Err(e) => out.push(e),
            Ok(v) => match v["mcpServers"].as_object() {
                None => out.push(format!("--mcp-config {c}: no mcpServers object")),
                Some(m) => servers.extend(m.iter().map(|(n, s)| (n.clone(), s.clone()))),
            },
        }
    }
    let mut server_name = None;
    match servers.as_slice() {
        [] if !configs.is_empty() => out.push("--mcp-config names no server".into()),
        [] => {}
        [(name, s)] => {
            let url = s["url"].as_str().unwrap_or("");
            if s["type"].as_str() != Some("http")
                || s.get("command").is_some()
                || url.trim_end_matches('/') != want_url
            {
                out.push(format!(
                    "--mcp-config server {name:?} must be {{\"type\": \"http\", \"url\": \
                     \"{want_url}\"}}, the autobahn server; it is {s}"
                ));
            } else {
                server_name = Some(name.clone());
            }
        }
        many => out.push(format!(
            "--mcp-config names {} servers ({}); it must name only the autobahn server",
            many.len(),
            many.iter()
                .map(|(n, _)| n.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
    let prefix = server_name.map(|n| format!("mcp__{n}__"));
    for list in values(&["--allowedTools", "--allowed-tools"]) {
        for tool in list
            .iter()
            .flat_map(|l| l.split([',', ' ']))
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            if !prefix
                .as_ref()
                .is_some_and(|p| tool.starts_with(p.as_str()))
            {
                out.push(format!(
                    "--allowedTools {tool:?} is not a tool of the autobahn server{}",
                    prefix
                        .as_ref()
                        .map(|p| format!(" ({p}...)"))
                        .unwrap_or_default()
                ));
            }
        }
    }
    out
}

/// Refuse a triage worker that could write to GitHub
/// ([`triage_worker_problems`]).
pub fn check_triage_worker(config: &Config, name: &str, server: &str) -> Result<()> {
    let Some(w) = config.workers.get(name) else {
        bail!("[maintain] worker {name:?} is not a configured worker");
    };
    let problems = triage_worker_problems(w, server);
    if !problems.is_empty() {
        bail!(
            "refusing to dispatch worker {name:?} to triage: it could write to GitHub or a \
             git remote ({}). Use a worker like README's [workers.triage]",
            problems.join("; ")
        );
    }
    Ok(())
}

/// How many times a run dispatches a `ready` sweep task again before it
/// moves the task to `blocked` and sweeps as usual. The run that created
/// the task dispatched it once already.
pub const MAX_RETRIES: u32 = 3;

/// The cursor a run stores once its sweep task exists, in the project's
/// directory until then.
const PENDING_CURSOR: &str = "cursor.pending.json";

/// `<state_dir>/maintain/<PROJECT>`.
pub fn project_dir(state_dir: &Path, project: &str) -> PathBuf {
    state_dir
        .join("maintain")
        .join(project.to_ascii_uppercase())
}

pub fn read_cursor(dir: &Path) -> Result<Cursor> {
    let p = dir.join("cursor.json");
    match std::fs::read(&p) {
        Ok(b) => serde_json::from_slice(&b).with_context(|| format!("parsing {}", p.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Cursor::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", p.display())),
    }
}

pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("renaming to {}", path.display()))
}

pub fn write_cursor(dir: &Path, c: &Cursor) -> Result<()> {
    write_atomic(
        &dir.join("cursor.json"),
        &serde_json::to_vec_pretty(c).expect("a cursor serializes"),
    )
}

/// The sweep task's body: the skill, then the diff.
pub fn task_body(diff: &Diff, saved: Option<&Path>) -> String {
    let skill = SKILL
        .strip_prefix("---")
        .and_then(|s| s.split_once("\n---\n"))
        .map(|(_, rest)| rest)
        .unwrap_or(SKILL)
        .trim();
    let repos: Vec<&str> = diff.repos.iter().map(|r| r.repo.as_str()).collect();
    let mut out = format!(
        "Maintainer sweep of {} at {}: {} new or changed item(s) in {}.\n\n\
         You are the maintainer's triage worker. Follow the rules below (the \
         `maintain` skill). Do not change code, push, or write anything to GitHub.\n\n",
        diff.project,
        diff.swept_at.format("%Y-%m-%d %H:%M UTC"),
        diff.len(),
        repos.join(", "),
    );
    out.push_str(skill);
    out.push_str("\n\n## The diff\n\n");
    if let Some(p) = saved {
        out.push_str(&format!(
            "The same diff as JSON is at `{}` on the dispatching machine.\n\n",
            p.display()
        ));
    }
    out.push_str(&collect::render(diff));
    out
}

/// How long [`sweep`] retries the project's lock before reporting it held.
/// A child another thread forked holds an `O_CLOEXEC` flock until it execs
/// (docs/journal/2026-12-04-gc-lock-held-flake.md); a concurrent sweep holds
/// it for its whole run, which is longer. In the test binary, where other
/// tests fork children while a sweep runs, the retry makes that flake less
/// likely. It does not remove the cause: a child that has not exec'd within
/// 1 s still makes the sweep report `Locked`.
const LOCK_WAIT: Duration = Duration::from_secs(1);

pub(crate) async fn take_lock(path: &Path) -> Result<Option<std::fs::File>> {
    let start = std::time::Instant::now();
    loop {
        if let Some(f) =
            crate::procs::try_lock(path).with_context(|| format!("locking {}", path.display()))?
        {
            return Ok(Some(f));
        }
        if start.elapsed() >= LOCK_WAIT {
            return Ok(None);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// One sweep of `o.project`. See the module docs for the steps.
pub async fn sweep<B: Backend>(gh: &dyn GitHub, backend: &B, o: &SweepOptions) -> Result<Outcome> {
    let dir = project_dir(&o.state_dir, &o.project);
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let Some(_lock) = take_lock(&dir.join("lock")).await? else {
        return Ok(Outcome::Locked);
    };
    let mut cursor = read_cursor(&dir)?;
    if !o.force
        && !o.dry_run
        && let Some(last) = cursor.last_sweep.max(cursor.last_retry)
        && o.now
            .signed_duration_since(last)
            .to_std()
            .unwrap_or_default()
            < o.interval
    {
        return Ok(Outcome::NotDue { last });
    }
    let project = backend.project(&o.project).await?;
    if project.repos.is_empty() {
        bail!(
            "project {} has no GitHub repository: set repos with update_project, \
             or a github.com repo URL",
            project.key
        );
    }
    if !o.dry_run
        && let Some((task, state)) = backend.open_sweep(&project.key).await?
    {
        if state == "in_progress" {
            return Ok(Outcome::Running { task });
        }
        // The task holds the diff it was created with. If the run that
        // created it stopped before storing the cursor, the cursor it would
        // have stored is in `cursor.pending.json`.
        let pending = dir.join(PENDING_CURSOR);
        if pending.exists() {
            std::fs::rename(&pending, dir.join("cursor.json"))
                .with_context(|| format!("renaming {}", pending.display()))?;
        }
        cursor = read_cursor(&dir)?;
        let tries = cursor.retries.get(&task).copied().unwrap_or(0);
        if tries < MAX_RETRIES {
            // Recorded before dispatching, so a dispatch that fails or a run
            // that stops here still counts and waits out the interval.
            cursor.retries = [(task.clone(), tries + 1)].into();
            cursor.last_retry = Some(o.now);
            write_cursor(&dir, &cursor)?;
            let job = backend.dispatch(&task).await.map_err(|e| format!("{e:#}"));
            return Ok(Outcome::Retried { task, job });
        }
        // Retried MAX_RETRIES times: leave it for the lead and sweep as usual.
        let note = format!(
            "maintain: this sweep task was dispatched {} times and is still ready; \
             moved to blocked for the lead. Its diff is in the body; later sweeps \
             do not report these items again.",
            tries + 1
        );
        // The cursor the sweep below stores has no retry count; a blocked
        // task is not returned by `open_sweep` again.
        backend.give_up(&task, &note).await?;
        eprintln!(
            "maintain {}: sweep task {task} is still ready after {MAX_RETRIES} retries; \
             moved it to blocked for the lead",
            project.key
        );
    }
    // Left by a run that stopped before its sweep task was created.
    let _ = std::fs::remove_file(dir.join(PENDING_CURSOR));
    let tasks = backend.tasks(&project.key).await?;
    let input = collect::Input {
        project: &project.key,
        repos: &project.repos,
        tasks: &tasks,
        now: o.now,
    };
    let (mut diff, next) = collect::collect(gh, &input, &cursor);
    collect::redact_mixed(&mut diff);
    if o.dry_run {
        return Ok(Outcome::DryRun { diff });
    }
    if diff.repos.is_empty() {
        // No repository was read (gh missing or logged out, a token with
        // no access). Storing the cursor would record a sweep that did not
        // happen.
        bail!(
            "no repository could be read; the cursor is unchanged: {}",
            diff.skipped.join("; ")
        );
    }
    if diff.is_empty() {
        write_cursor(&dir, &next)?;
        return Ok(Outcome::Empty {
            skipped: diff.skipped,
        });
    }
    let sweeps = dir.join("sweeps");
    std::fs::create_dir_all(&sweeps)?;
    let saved = sweeps.join(format!("{}.json", o.now.format("%Y%m%dT%H%M%SZ")));
    write_atomic(
        &saved,
        &serde_json::to_vec_pretty(&diff).expect("a diff serializes"),
    )?;
    let title = format!(
        "Maintainer sweep {}: {} item(s)",
        o.now.format("%Y-%m-%d %H:%M UTC"),
        diff.len()
    );
    // The cursor to store once the task exists. A run that stops between
    // creating the task and storing the cursor leaves it here, and the next
    // run, finding the task `ready`, stores it then.
    write_atomic(
        &dir.join(PENDING_CURSOR),
        &serde_json::to_vec_pretty(&next).expect("a cursor serializes"),
    )?;
    let task = backend
        .create_sweep(&project.key, &title, &task_body(&diff, Some(&saved)))
        .await?;
    // The diff is in the task now; a failed dispatch does not lose it.
    std::fs::rename(dir.join(PENDING_CURSOR), dir.join("cursor.json"))
        .context("storing the cursor")?;
    match backend.dispatch(&task).await {
        Ok(job) => Ok(Outcome::Dispatched {
            task,
            job,
            items: diff.len(),
        }),
        Err(e) => Ok(Outcome::NotDispatched {
            task,
            items: diff.len(),
            error: format!("{e:#}"),
        }),
    }
}

/// [`Backend`] on the autobahn server and this machine's dispatcher.
pub struct Live {
    pub tracker: Tracker,
    pub dispatcher: Arc<Dispatcher>,
    pub worker: String,
    pub repo_dir: PathBuf,
}

impl Live {
    /// Every task of project `key`, read a page at a time. Fails if there is
    /// still a next page after `max_pages`.
    pub async fn read_tasks(&self, key: &str, max_pages: usize) -> Result<Vec<TaskInfo>> {
        let mut tasks = Vec::new();
        let mut cursor = String::new();
        for _ in 0..max_pages {
            let r: Value = self
                .tracker
                .call(
                    "search_tasks",
                    // `body` is needed for linking (`Item:` lines). AB-150
                    // makes brief results, which have none, the default.
                    json!({
                        "project": key,
                        "open_only": false,
                        "limit": TASK_PAGE,
                        "detail": "full",
                        "cursor": cursor,
                    }),
                )
                .await?;
            let page: Vec<TaskInfo> = serde_json::from_value(r["items"].clone())
                .context("unexpected search_tasks result")?;
            tasks.extend(page);
            // A server without paging ignores `cursor` and sends no
            // `next_cursor`; its one response is all there is to read.
            match r["next_cursor"].as_str() {
                Some(next) if !next.is_empty() => {
                    // Cursors are lowercase hyphenated UUIDv7, so they sort
                    // as strings. One that does not advance is a server bug
                    // that would repeat pages without end.
                    if next <= cursor.as_str() {
                        bail!("search_tasks cursor did not advance: {next:?} after {cursor:?}");
                    }
                    cursor = next.to_string();
                }
                _ => return Ok(tasks),
            }
        }
        bail!("search_tasks still has a next page after {max_pages} pages, at cursor {cursor:?}")
    }
}

impl Backend for Live {
    async fn project(&self, key: &str) -> Result<ProjectInfo> {
        let b: Value = self
            .tracker
            .call("project_brief", json!({ "project": key }))
            .await?;
        let p = &b["project"];
        let mut repos: Vec<String> = p["repos"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|r| r.as_str().map(String::from))
            .collect();
        if repos.is_empty()
            && let Some(r) = p["repo"].as_str().and_then(github_repo)
        {
            repos.push(r);
        }
        Ok(ProjectInfo {
            key: p["key"].as_str().unwrap_or(key).to_string(),
            repos,
        })
    }

    async fn open_sweep(&self, key: &str) -> Result<Option<(String, String)>> {
        let r: Value = self
            .tracker
            .call(
                "search_tasks",
                json!({
                    "project": key,
                    "label": SWEEP_LABEL,
                    "states": ["ready", "in_progress"],
                    "limit": 50,
                }),
            )
            .await?;
        let items: Vec<(String, String)> = r["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| {
                Some((
                    t["ref"].as_str()?.to_string(),
                    t["state"].as_str()?.to_string(),
                ))
            })
            .collect();
        Ok(items
            .iter()
            .find(|(_, s)| s == "in_progress")
            .or_else(|| items.iter().find(|(_, s)| s == "ready"))
            .cloned())
    }

    async fn tasks(&self, key: &str) -> Result<Vec<TaskInfo>> {
        self.read_tasks(key, MAX_TASK_PAGES).await
    }

    async fn create_sweep(&self, key: &str, title: &str, body: &str) -> Result<String> {
        let t: Value = self
            .tracker
            .call(
                "create_task",
                json!({
                    "project": key,
                    "title": title,
                    "body": body,
                    "acceptance": "Every item in the diff is filed as a task, noted on its linked task, or listed in the summary doc as needing no action; the summary doc for this sweep exists; nothing was written to GitHub.",
                    "state": "ready",
                    "labels": [SWEEP_LABEL],
                }),
            )
            .await?;
        t["ref"]
            .as_str()
            .or(t["task"]["ref"].as_str())
            .map(String::from)
            .ok_or_else(|| anyhow!("create_task returned no ref: {t}"))
    }

    async fn dispatch(&self, task: &str) -> Result<String> {
        let job = self
            .dispatcher
            .dispatch_opts(
                task,
                &self.worker,
                &self.repo_dir,
                crate::dispatch::JobOptions {
                    no_push: true,
                    require_env: true,
                    role: None,
                    no_session: false,
                    repo_url: None,
                    group: None,
                    memory_enabled: None,
                },
            )
            .await?;
        for w in &job.warnings {
            eprintln!("maintain: dispatch warning: {w}");
        }
        Ok(job.id)
    }

    async fn give_up(&self, task: &str, note: &str) -> Result<()> {
        let _: Value = self
            .tracker
            .call("log_progress", json!({ "task": task, "note": note }))
            .await?;
        let _: Value = self
            .tracker
            .call("update_task", json!({ "task": task, "state": "blocked" }))
            .await?;
        Ok(())
    }
}

/// `autobahn-client maintain`. Exit status 0 when the sweep ran, was not
/// due, or was skipped; 1 when it failed or its dispatch failed.
pub fn main(args: &[String]) -> i32 {
    use clap::Parser;
    /// Sweep a project's GitHub repositories (new and changed issues and
    /// PRs, default-branch CI, alerts, stale task branches) and, when
    /// anything is new, create a sweep task and dispatch the `[maintain]
    /// worker` to triage it. Reads GitHub with `gh api` (GET only). Meant to
    /// run from a timer; a run within `[maintain] interval_minutes` of the
    /// last sweep exits at once (docs/design.md, "Maintainer").
    #[derive(Parser)]
    #[command(name = "autobahn-client maintain")]
    struct Args {
        /// Project key, e.g. AB.
        project: String,
        /// Sweep even if the interval since the last sweep has not passed.
        #[arg(long)]
        force: bool,
        /// Print the diff as JSON; store no cursor, create no task, dispatch
        /// nothing.
        #[arg(long)]
        dry_run: bool,
        /// Print the sweep task body for a diff saved under
        /// `<state_dir>/maintain/<PROJECT>/sweeps/`, and exit. Needs no
        /// server or token.
        #[arg(long, value_name = "DIFF_JSON")]
        render: Option<PathBuf>,
        /// Repository checkout the triage job's worktree is made from.
        /// Default: the current directory.
        #[arg(long)]
        repo: Option<PathBuf>,
        /// Worker to dispatch. Default: `[maintain] worker`, else "triage".
        /// Refused unless its command leaves it no way to write to GitHub
        /// (no built-in tools, only allowlisted MCP tools; README,
        /// "Maintainer").
        #[arg(long)]
        worker: Option<String>,
        /// autobahn-server base URL. Default: the config file's `server`,
        /// else http://127.0.0.1:7400.
        #[arg(long, env = "AUTOBAHN_URL")]
        server: Option<String>,
        /// Bearer token for the actor that creates sweep tasks.
        #[arg(long, env = "AUTOBAHN_TOKEN", hide_env_values = true)]
        token: Option<String>,
        /// Client config. Default: $AUTOBAHN_CONFIG, else
        /// ~/.config/autobahn/client.toml.
        #[arg(long)]
        config: Option<PathBuf>,
        /// The state directory. Default: $AUTOBAHN_STATE_DIR, else
        /// ~/.local/state/autobahn.
        #[arg(long, env = "AUTOBAHN_STATE_DIR")]
        state_dir: Option<PathBuf>,
    }
    let argv = std::iter::once("maintain".to_string()).chain(args.iter().cloned());
    let a = match Args::try_parse_from(argv) {
        Ok(a) => a,
        Err(e) => {
            let _ = e.print();
            return if e.use_stderr() { 2 } else { 0 };
        }
    };
    if let Some(path) = &a.render {
        let diff: Result<Diff> = std::fs::read(path)
            .with_context(|| format!("reading {}", path.display()))
            .and_then(|b| serde_json::from_slice(&b).context("parsing the diff"));
        return match diff {
            Ok(d) => {
                print!("{}", task_body(&d, Some(path)));
                0
            }
            Err(e) => {
                eprintln!("maintain: {e:#}");
                1
            }
        };
    }
    let Some(token) = a.token.clone() else {
        eprintln!("maintain: --token or AUTOBAHN_TOKEN is required");
        return 2;
    };
    let p = a.project.to_ascii_uppercase();
    let run = async move {
        let config_path = a.config.or_else(Config::default_path);
        let config = match &config_path {
            Some(p) => Config::load(p)?,
            None => Config::default(),
        };
        let server_pinned = a.server.is_some();
        let server = a
            .server
            .or_else(|| config.server.clone())
            .unwrap_or_else(|| "http://127.0.0.1:7400".to_string());
        let state_dir = match a.state_dir {
            Some(d) => d,
            None => PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?)
                .join(".local/state/autobahn"),
        };
        let repo_dir = match a.repo {
            Some(d) => d,
            None => std::env::current_dir().context("no current directory")?,
        };
        let worker = a
            .worker
            .unwrap_or_else(|| config.maintain.worker().to_string());
        let interval = config.maintain.interval();
        if !a.dry_run {
            check_triage_worker(&config, &worker, &server)?;
        }
        let dispatcher = Dispatcher::with_options(
            config,
            server.clone(),
            state_dir.clone(),
            std::env::vars().collect(),
            None,
            crate::dispatch::Options {
                config_path,
                server_pinned,
                own_token: Some(token.clone()),
                ..Default::default()
            },
        );
        // A refusal here, before the lock, files no sweep task and stores
        // no cursor; dispatch's own check would leave a filed task to be
        // retried and blocked (AB-154).
        if !a.dry_run {
            dispatcher.require_env(&worker)?;
        }
        let live = Live {
            tracker: Tracker::new(&server, &token),
            dispatcher,
            worker,
            repo_dir,
        };
        let o = SweepOptions {
            project: a.project.clone(),
            state_dir,
            interval,
            force: a.force,
            dry_run: a.dry_run,
            now: Utc::now(),
        };
        sweep(&GhCli::default(), &live, &o).await
    };
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("maintain: building the runtime: {e}");
            return 1;
        }
    };
    match rt.block_on(run) {
        Ok(Outcome::Locked) => {
            eprintln!("maintain {p}: another sweep of this project is running; skipped");
            0
        }
        Ok(Outcome::NotDue { last }) => {
            eprintln!("maintain {p}: last sweep at {last}, within the interval; skipped");
            0
        }
        Ok(Outcome::Running { task }) => {
            eprintln!(
                "maintain {p}: the previous sweep's task {task} is still in progress; skipped"
            );
            0
        }
        Ok(Outcome::Retried { task, job: Ok(job) }) => {
            eprintln!(
                "maintain {p}: the earlier sweep task {task} was still ready; dispatched it again as job {job}; GitHub not read"
            );
            0
        }
        Ok(Outcome::Retried { task, job: Err(e) }) => {
            eprintln!(
                "maintain {p}: the earlier sweep task {task} is still ready; dispatching it again failed: {e}"
            );
            1
        }
        Ok(Outcome::Empty { skipped }) => {
            for s in &skipped {
                eprintln!("maintain {p}: not read: {s}");
            }
            eprintln!("maintain {p}: nothing new");
            0
        }
        Ok(Outcome::DryRun { diff }) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&diff).expect("a diff serializes")
            );
            0
        }
        Ok(Outcome::Dispatched { task, job, items }) => {
            eprintln!("maintain {p}: {items} item(s) filed as {task}, job {job}");
            0
        }
        Ok(Outcome::NotDispatched { task, items, error }) => {
            eprintln!(
                "maintain {p}: {items} item(s) filed as {task}, which stays ready: dispatch failed: {error}"
            );
            1
        }
        Err(e) => {
            eprintln!("maintain {p}: {e:#}");
            1
        }
    }
}

#[cfg(test)]
mod tests;
