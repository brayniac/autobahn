//! Dispatching a job with a factory role (docs/design.md, "Tokens and
//! authorization by role"): the job's two short-lived tokens, the copy of the
//! worker's MCP configuration that carries the worker's one, and the checks
//! that refuse a role to a worker that could reach another tracker token.
//!
//! `dispatch` mints the tokens with the role's token before the claim. They
//! are kept with the copy in the job's control directory, mode 0600, outside
//! the worktree. Whoever acts for the job later (its supervisor, a recovery,
//! a client completing a kept release or attempt) uses the stored supervisor
//! token, and mints another when the server no longer accepts it
//! ([`Tracker::with_remint`]). Once the job is done with nothing pending, both
//! are revoked and the files removed ([`revoke_finished`]).

use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use autobahn_types::JobTokens;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::config::{Config, WorkerConfig};
use crate::jobfiles::{Phase, State};
use crate::tracker::{RetryPolicy, Tracker, is_answered, is_unauthorized};

/// The job's tokens, in its control directory.
pub const TOKENS_FILE: &str = "tokens.json";
/// The worker's MCP configuration, in the job's control directory.
pub const MCP_FILE: &str = "mcp.json";
/// The server tool that issues a job's tokens.
pub const MINT_TOOL: &str = "mint_job_token";
/// The shortest tracker token a search for its value means anything for.
const MIN_TOKEN_LEN: usize = 16;
/// The retry budget of a revocation. One that fails is tried again by a
/// later client pass, and the tokens expire with the job's lease.
const REVOKE_BUDGET: Duration = Duration::from_secs(10);

/// [`TOKENS_FILE`]. No `Debug`, so a log line cannot print a token.
#[derive(Clone, Serialize, Deserialize)]
pub struct StoredTokens {
    pub supervisor_token: String,
    #[serde(default)]
    pub worker_token: Option<String>,
}

/// Write `bytes` to `dir/name`, readable by the owner only from the moment it
/// exists, through a temporary file.
fn write_private(dir: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let p = dir.join(name);
    let tmp = dir.join(format!("{name}.{}.tmp", crate::procs::random_hex()));
    let r = (|| -> Result<()> {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, &p)?;
        Ok(())
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r.with_context(|| format!("writing {}", p.display()))
}

pub fn write_tokens(ctl: &Path, t: &StoredTokens) -> Result<()> {
    write_private(ctl, TOKENS_FILE, &serde_json::to_vec(t)?)
}

/// The tokens stored in `ctl`; `None` when there are none to read.
pub fn read_tokens(ctl: &Path) -> Option<StoredTokens> {
    serde_json::from_slice(&std::fs::read(ctl.join(TOKENS_FILE)).ok()?).ok()
}

fn remove_files(ctl: &Path) {
    for f in [TOKENS_FILE, MCP_FILE] {
        let _ = std::fs::remove_file(ctl.join(f));
    }
}

/// The value of `[roles.<role>].token_env` in `env`, when it is set and not
/// empty.
pub fn role_token(cfg: &Config, role: &str, env: &[(String, String)]) -> Option<String> {
    let var = cfg.roles.get(role)?.token_env.as_ref()?;
    env.iter()
        .find(|(k, v)| k == var && !v.is_empty())
        .map(|(_, v)| v.clone())
}

/// The token of every configured role that resolves in `env`.
pub fn role_tokens(cfg: &Config, env: &[(String, String)]) -> BTreeMap<String, String> {
    cfg.roles
        .keys()
        .filter_map(|r| Some((r.clone(), role_token(cfg, r, env)?)))
        .collect()
}

/// What a process acts for a job with.
#[derive(Clone, Default)]
pub struct JobAuth {
    /// The worker's own token, or a role job's supervisor token.
    pub token: Option<String>,
    /// The token of the job's role, to mint another supervisor token.
    pub role_token: Option<String>,
}

impl JobAuth {
    /// The tokens for the job `st`, whose control directory is `ctl`. A job
    /// with no role uses its worker's own token; a role job never does.
    pub fn of(
        ctl: &Path,
        st: &State,
        own: impl FnOnce() -> Option<String>,
        role_token: impl FnOnce(&str) -> Option<String>,
    ) -> Self {
        match &st.role {
            None => Self {
                token: own(),
                role_token: None,
            },
            Some(role) => Self {
                token: read_tokens(ctl).map(|t| t.supervisor_token),
                role_token: role_token(role),
            },
        }
    }

    pub fn resolves(&self) -> bool {
        self.token.is_some() || self.role_token.is_some()
    }

    /// A tracker that acts for `job` on `task`.
    pub fn tracker(
        &self,
        server: &str,
        policy: RetryPolicy,
        ctl: &Path,
        task: &str,
        job: &str,
        unreachable_while: Option<PathBuf>,
    ) -> Option<Tracker> {
        if !self.resolves() {
            return None;
        }
        // Empty for a role job whose stored token is gone: replaced before
        // the first call.
        let token = self.token.as_deref().unwrap_or_default();
        let t =
            Tracker::with_policy(server, token, policy).with_unreachable_while(unreachable_while);
        Some(match &self.role_token {
            Some(r) => t.with_remint(r, task, job, ctl),
            None => t,
        })
    }
}

/// Mint `job`'s two tokens on `task` with the role's tracker.
pub async fn mint(role: &Tracker, task: &str, job: &str) -> Result<StoredTokens> {
    for _ in 0..2 {
        let t: JobTokens = role
            .call(MINT_TOOL, json!({ "task": task, "job": job }))
            .await?;
        if t.worker_token.is_some() {
            return Ok(StoredTokens {
                supervisor_token: t.supervisor_token,
                worker_token: t.worker_token,
            });
        }
        // An earlier try was applied and its response lost, so the server
        // returns no worker token. Start again without that try's tokens.
        let _: Value = role.call("revoke_job_token", json!({ "job": job })).await?;
    }
    bail!("the server returned no worker token for job {job}")
}

/// Whether anything a job's tokens are needed for is left in `ctl`.
fn pending(ctl: &Path) -> bool {
    crate::supervisor::pending_release_in(ctl).exists()
        || crate::dispatch::pending_attempt_in(ctl).exists()
}

/// Revoke `job`'s tokens and remove its token files, with the role's token
/// when there is one, else with the supervisor token itself. A server that
/// does not answer leaves the files for a later try; one that refuses does
/// not, because the tokens expire. Returns whether the files are gone.
pub async fn revoke(
    server: &str,
    auth: &JobAuth,
    policy: RetryPolicy,
    job: &str,
    ctl: &Path,
    unreachable_while: Option<PathBuf>,
) -> bool {
    let policy = policy.with_budget(policy.budget.min(REVOKE_BUDGET));
    for t in [&auth.role_token, &auth.token].into_iter().flatten() {
        let r: Result<Value> = Tracker::with_policy(server, t, policy)
            .with_unreachable_while(unreachable_while.clone())
            .call("revoke_job_token", json!({ "job": job }))
            .await;
        match r {
            Ok(_) => break,
            Err(e) if is_answered(&e) || is_unauthorized(&e) => {
                tracing::warn!("job {job}: its tokens were not revoked: {e:#}");
            }
            Err(e) => {
                tracing::warn!("job {job}: its tokens are not revoked yet: {e:#}");
                return false;
            }
        }
    }
    remove_files(ctl);
    true
}

/// [`revoke`] for a job that is done and has no release or attempt pending.
/// Any other job, and one with no token files, is left alone.
pub async fn revoke_finished(
    server: &str,
    auth: &JobAuth,
    policy: RetryPolicy,
    st: &State,
    ctl: &Path,
    unreachable_while: Option<PathBuf>,
) {
    if st.role.is_some()
        && st.phase == Phase::Done
        && !pending(ctl)
        && (ctl.join(TOKENS_FILE).exists() || ctl.join(MCP_FILE).exists())
    {
        revoke(server, auth, policy, &st.job.id, ctl, unreachable_while).await;
    }
}

/// The values of the tracker tokens this client holds, with where each comes
/// from.
pub struct Held(Vec<(String, String)>);

impl Held {
    /// Every `[workers.*].token`, the value of every worker's and role's
    /// `token_env`, and the client's own token. An unset variable is skipped.
    /// A value too short to search for is an error.
    pub fn collect(cfg: &Config, env: &[(String, String)], own: Option<&str>) -> Result<Self> {
        let mut v: Vec<(String, String)> = Vec::new();
        let mut from_env = |what: String, var: &String| {
            if let Some((_, t)) = env.iter().find(|(k, _)| k == var) {
                v.push((format!("{what} ({var})"), t.clone()));
            }
        };
        for (n, w) in &cfg.workers {
            if let Some(var) = &w.token_env {
                from_env(format!("[workers.{n}].token_env"), var);
            }
        }
        for (n, r) in &cfg.roles {
            if let Some(var) = &r.token_env {
                from_env(format!("[roles.{n}].token_env"), var);
            }
        }
        from_env("this client's token".into(), &"AUTOBAHN_TOKEN".to_string());
        for (n, w) in &cfg.workers {
            if let Some(t) = &w.token {
                v.push((format!("[workers.{n}].token"), t.clone()));
            }
        }
        if let Some(t) = own {
            v.push(("this client's token".into(), t.to_string()));
        }
        if let Some((what, _)) = v.iter().find(|(_, t)| t.len() < MIN_TOKEN_LEN) {
            bail!(
                "{what} is shorter than {MIN_TOKEN_LEN} bytes, so whether a role's worker could \
                 read it cannot be checked"
            );
        }
        Ok(Self(v))
    }

    /// Where the held token that `s` contains comes from, if it has one.
    fn within(&self, s: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(_, t)| s.contains(t.as_str()))
            .map(|(what, _)| what.as_str())
    }
}

/// Every string in `v`, object keys included.
fn strings<'a>(v: &'a Value, out: &mut Vec<&'a str>) {
    match v {
        Value::String(s) => out.push(s),
        Value::Array(a) => a.iter().for_each(|x| strings(x, out)),
        Value::Object(o) => o.iter().for_each(|(k, x)| {
            out.push(k);
            strings(x, out);
        }),
        _ => {}
    }
}

/// The member `key` of `entry` as `[String]`, `{String: String}` or a string:
/// its strings, or an error naming the member when it has another shape.
fn member<'a>(entry: &'a Map<String, Value>, key: &str) -> Result<Vec<&'a str>> {
    let v = match entry.get(key) {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(v) => v,
    };
    let ok = match key {
        "args" => v.as_array().is_some_and(|a| a.iter().all(Value::is_string)),
        "env" | "headers" => v
            .as_object()
            .is_some_and(|o| o.values().all(Value::is_string)),
        _ => v.is_string(),
    };
    if !ok {
        bail!("its {key} does not have the form Claude Code reads");
    }
    let mut out = Vec::new();
    strings(v, &mut out);
    Ok(out)
}

/// `url`'s scheme, host and port, with every name of this machine's loopback
/// as one host.
fn origin(url: &str) -> Option<(String, String, Option<u16>)> {
    let u = reqwest::Url::parse(url.trim()).ok()?;
    let host = u.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    let host = match host.as_str() {
        "localhost" | "[::1]" => "loopback".to_string(),
        h if h.starts_with("127.") && h.parse::<std::net::Ipv4Addr>().is_ok() => "loopback".into(),
        _ => host,
    };
    Some((u.scheme().to_string(), host, u.port_or_known_default()))
}

/// A Claude Code worker's `--mcp-config` file, checked for a role, without
/// the credentials of its autobahn entries.
#[derive(Debug)]
pub struct McpConfig {
    servers: Map<String, Value>,
    /// The entries for the autobahn server, which get the worker token in
    /// their `Authorization` header.
    http: Vec<String>,
    /// The entries that run autobahn-client, which get it in
    /// `AUTOBAHN_TOKEN`.
    stdio: Vec<String>,
    /// The index in the worker's command of the file's path.
    arg: usize,
}

impl McpConfig {
    /// Read the file that `w`'s command names and check command and file
    /// against the rules of docs/design.md, "How the worker gets its token".
    /// `extra` is the role's `extra_mcp_servers`. A held token in the file is
    /// looked for first, so no later message can quote one.
    pub fn read(w: &WorkerConfig, server: &str, extra: &[String], held: &Held) -> Result<Self> {
        let (arg, path) = config_path(&w.command)?;
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading the --mcp-config file {path}"))?;
        // No serde error in the message: it can quote the file.
        let v: Value = serde_json::from_str(&text)
            .map_err(|e| anyhow::anyhow!("{path} is not JSON (line {})", e.line()))?;
        let servers = v["mcpServers"]
            .as_object()
            .with_context(|| format!("{path} has no mcpServers object"))?
            .clone();
        check_held(&servers, held)?;
        let mut out = Self {
            servers,
            http: Vec::new(),
            stdio: Vec::new(),
            arg,
        };
        let names: Vec<String> = out.servers.keys().cloned().collect();
        for name in names {
            let listed = extra.contains(&name);
            let entry = out.servers[&name]
                .as_object()
                .with_context(|| format!("MCP server {name:?} in {path} is not an object"))?
                .clone();
            let kind = check_entry(&entry, server, listed)
                .with_context(|| format!("MCP server {name:?} in {path}"))?;
            let e = out.servers[&name].as_object_mut().expect("checked above");
            match kind {
                Entry::Http => {
                    if let Some(h) = e.get_mut("headers").and_then(Value::as_object_mut) {
                        h.retain(|k, _| !k.eq_ignore_ascii_case("authorization"));
                    }
                    out.http.push(name);
                }
                Entry::Stdio => {
                    if let Some(env) = e.get_mut("env").and_then(Value::as_object_mut) {
                        env.remove("AUTOBAHN_TOKEN");
                    }
                    out.stdio.push(name);
                }
                Entry::Extra => {}
            }
        }
        Ok(out)
    }

    /// Write the copy with `worker_token` into `ctl` and return `command`
    /// with the copy's path in place of the file's.
    pub fn write(&self, ctl: &Path, worker_token: &str, command: &[String]) -> Result<Vec<String>> {
        let mut servers = self.servers.clone();
        let mut set = |name: &String, member: &str, key: &str, value: String| {
            let e = servers[name].as_object_mut().expect("checked in read");
            let m = e.entry(member).or_insert(Value::Null);
            if m.is_null() {
                *m = json!({});
            }
            m[key] = json!(value);
        };
        for n in &self.http {
            set(
                n,
                "headers",
                "Authorization",
                format!("Bearer {worker_token}"),
            );
        }
        for n in &self.stdio {
            set(n, "env", "AUTOBAHN_TOKEN", worker_token.to_string());
        }
        let bytes = serde_json::to_vec_pretty(&json!({ "mcpServers": servers }))?;
        write_private(ctl, MCP_FILE, &bytes)?;
        let path = std::path::absolute(ctl.join(MCP_FILE))?;
        let path = path.to_str().context("the state directory is not UTF-8")?;
        let mut command = command.to_vec();
        command[self.arg] = match command[self.arg].starts_with("--mcp-config=") {
            true => format!("--mcp-config={path}"),
            false => path.to_string(),
        };
        Ok(command)
    }
}

/// Options of claude that load MCP servers, or environment variables for
/// them, from somewhere other than the `--mcp-config` file: a plugin, an
/// agent's `mcpServers`, or a settings object's `env`.
pub const REFUSED_FLAGS: [&str; 4] = ["--plugin-dir", "--plugin-url", "--agents", "--settings"];

/// The option name of `arg`, without an `=value`.
fn flag(arg: &str) -> &str {
    arg.split_once('=').map_or(arg, |(f, _)| f)
}

/// Fail when a string of `servers`, names included, contains a held token.
/// The message names neither.
fn check_held(servers: &Map<String, Value>, held: &Held) -> Result<()> {
    for (n, (name, e)) in servers.iter().enumerate() {
        // The values the worker token replaces are left out: an autobahn
        // entry's are replaced, and an entry of another kind that has one is
        // refused.
        let mut e = e.clone();
        if let Some(h) = e.get_mut("headers").and_then(Value::as_object_mut) {
            for (k, v) in h.iter_mut() {
                if k.eq_ignore_ascii_case("authorization") {
                    *v = Value::Null;
                }
            }
        }
        if let Some(v) = e.get_mut("env").and_then(|x| x.get_mut("AUTOBAHN_TOKEN")) {
            *v = Value::Null;
        }
        let mut all = vec![name.as_str()];
        strings(&e, &mut all);
        if let Some(what) = all.iter().find_map(|s| held.within(s)) {
            bail!(
                "MCP server number {} in the worker's --mcp-config file contains {what}",
                n + 1
            );
        }
    }
    Ok(())
}

/// The index and the path of the one `--mcp-config` value of a Claude Code
/// worker's command, whose other arguments must load no further MCP server.
/// The command must start `claude --strict-mcp-config --mcp-config <file>`:
/// claude reads the argument after an option that takes a value as that
/// value, even when it starts with `-`, so a `--strict-mcp-config` anywhere
/// else could be another option's value.
fn config_path(command: &[String]) -> Result<(usize, String)> {
    let program = command.first().map(String::as_str).unwrap_or_default();
    if Path::new(program).file_name().and_then(|f| f.to_str()) != Some("claude") {
        bail!(
            "its command does not run claude, so its MCP servers cannot be checked; a wrapper \
             script's variables go in set_env and set_env_from_file"
        );
    }
    // Only flags before `--` are options to claude.
    let end = command
        .iter()
        .position(|a| a == "--")
        .unwrap_or(command.len());
    let args = &command[..end];
    if let Some(f) = args[1..]
        .iter()
        .map(|a| flag(a))
        .find(|f| REFUSED_FLAGS.contains(f))
    {
        bail!("its command passes {f}, which can load further MCP servers or their environment");
    }
    let starts = args.get(1).is_some_and(|a| a == "--strict-mcp-config")
        && args.get(2).is_some_and(|a| flag(a) == "--mcp-config");
    if !starts {
        bail!(
            "its command does not start with claude --strict-mcp-config --mcp-config <file>; \
             without --strict-mcp-config as an option of its own the profile's MCP servers load"
        );
    }
    if args.iter().filter(|a| *a == "--strict-mcp-config").count() != 1 {
        bail!("its command passes --strict-mcp-config more than once");
    }
    let mut values = Vec::new();
    for (i, a) in args.iter().enumerate() {
        if let Some(v) = a.strip_prefix("--mcp-config=") {
            values.push((i, v));
        } else if a == "--mcp-config" {
            // Every argument up to the next option is a value.
            values.extend(
                args.iter()
                    .enumerate()
                    .skip(i + 1)
                    .take_while(|(_, x)| !x.starts_with('-'))
                    .map(|(j, x)| (j, x.as_str())),
            );
        }
    }
    let [(i, v)] = values.as_slice() else {
        bail!(
            "its command passes {} --mcp-config values; a role needs exactly one, the path of a \
             file",
            values.len()
        );
    };
    if v.trim_start().starts_with('{') {
        bail!("its --mcp-config is inline JSON; a role needs the path of a file");
    }
    if !Path::new(v).is_absolute() {
        bail!("its --mcp-config {v:?} is not an absolute path");
    }
    Ok((*i, v.to_string()))
}

enum Entry {
    /// The autobahn server.
    Http,
    /// autobahn-client.
    Stdio,
    /// Another server, listed for the role.
    Extra,
}

/// Which kind of entry `e` is, or why a role's worker may not have it.
fn check_entry(e: &Map<String, Value>, server: &str, listed: bool) -> Result<Entry> {
    if e.contains_key("headersHelper") {
        bail!("it has a headersHelper, which makes headers at run time");
    }
    let command = member(e, "command")?;
    let args = member(e, "args")?;
    let env = member(e, "env")?;
    let headers = member(e, "headers")?;
    let url = member(e, "url")?;
    let kind = member(e, "type")?;
    if [&command, &args, &env, &headers, &url]
        .into_iter()
        .flatten()
        .any(|s| s.contains("${"))
    {
        bail!("it uses ${{...}}, which Claude Code expands from the environment");
    }
    let server = server.trim_end_matches('/');
    let command = command.first().copied();
    let url = url.first().copied();
    let kind = kind.first().copied();
    if kind == Some("http")
        && command.is_none()
        && args.is_empty()
        && url.is_some_and(|u| u.trim_end_matches('/') == format!("{server}/mcp"))
    {
        return Ok(Entry::Http);
    }
    let runs_client = command.is_some_and(|c| {
        Path::new(c).file_name().and_then(|f| f.to_str()) == Some("autobahn-client")
    });
    if runs_client && matches!(kind, None | Some("stdio")) && url.is_none() && headers.is_empty() {
        match args.as_slice() {
            [] => {}
            ["--agent", v] if !v.starts_with('-') => {}
            _ => bail!("autobahn-client's args may hold only --agent and its value"),
        }
        for (k, v) in e
            .get("env")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            match k.as_str() {
                "AUTOBAHN_TOKEN" => {}
                "AUTOBAHN_URL" => {
                    if v.as_str().map(|u| u.trim_end_matches('/')) != Some(server) {
                        bail!("autobahn-client's AUTOBAHN_URL is not {server}");
                    }
                }
                _ => bail!(
                    "autobahn-client's env has {k}; it may hold only AUTOBAHN_TOKEN and \
                     AUTOBAHN_URL"
                ),
            }
        }
        return Ok(Entry::Stdio);
    }
    if !listed {
        bail!(
            "it is not the autobahn server or autobahn-client, and the role's extra_mcp_servers \
             does not list it"
        );
    }
    for s in command.iter().chain(&args).chain(&env) {
        for bad in ["autobahn-client", "AUTOBAHN_TOKEN", "--token"] {
            if s.contains(bad) {
                bail!("it is in extra_mcp_servers but has {bad} in its command, args or env");
            }
        }
    }
    let auth = e.get("headers").and_then(Value::as_object);
    if auth.is_some_and(|h| h.keys().any(|k| k.eq_ignore_ascii_case("authorization"))) {
        bail!("it is in extra_mcp_servers but has an Authorization header");
    }
    if let Some(u) = url {
        let Some(o) = origin(u) else {
            bail!("its url cannot be read");
        };
        if origin(server) == Some(o) {
            bail!("it is in extra_mcp_servers but its url is on the autobahn server");
        }
    }
    Ok(Entry::Extra)
}

/// A dispatch with a role, checked before anything is minted.
pub struct RoleDispatch {
    pub role: String,
    pub role_token: String,
    pub mcp: McpConfig,
}

impl RoleDispatch {
    /// The checks that need only the configuration, the worker's MCP file and
    /// the client's environment. `worker_env` is what the client passes the
    /// worker: the allowlist, `env` and the fixed values.
    pub fn check(
        cfg: &Config,
        worker: &str,
        role: &str,
        server: &str,
        env: &[(String, String)],
        worker_env: &[(String, String)],
        own: Option<&str>,
    ) -> Result<Self> {
        let w = cfg
            .workers
            .get(worker)
            .with_context(|| format!("no worker named {worker:?}"))?;
        let Some(table) = cfg.roles.get(role) else {
            bail!("role {role:?} has no token configured: client.toml has no [roles.{role}]");
        };
        let Some(var) = &table.token_env else {
            bail!("role {role:?} has no token configured: [roles.{role}] sets no token_env");
        };
        let role_token = role_token(cfg, role, env).with_context(|| {
            format!("role {role:?} has no token: {var} is not set in this client's environment")
        })?;
        let refuse = || format!("worker {worker} cannot run role {role}");
        if w.agent != "claude-code" {
            return Err(anyhow::anyhow!(
                "its agent is {:?}, and only a claude-code worker can be given a job's token",
                w.agent
            )
            .context(refuse()));
        }
        let mut token_vars = cfg
            .workers
            .values()
            .filter_map(|w| w.token_env.as_ref())
            .chain(cfg.roles.values().filter_map(|r| r.token_env.as_ref()));
        if let Some(v) = token_vars.find(|v| w.env.contains(v)) {
            return Err(
                anyhow::anyhow!("its env passes {v}, which holds a tracker token")
                    .context(refuse()),
            );
        }
        // Before anything that can quote the command or the file.
        let held = Held::collect(cfg, env, own).with_context(refuse)?;
        if let Some((i, what)) = w
            .command
            .iter()
            .enumerate()
            .find_map(|(i, a)| Some((i, held.within(a)?)))
        {
            return Err(
                anyhow::anyhow!("argument {i} of its command contains {what}").context(refuse()),
            );
        }
        for (k, v) in worker_env {
            if let Some(what) = held.within(v) {
                return Err(
                    anyhow::anyhow!("the value it gets for {k} contains {what}").context(refuse())
                );
            }
        }
        let mcp =
            McpConfig::read(w, server, &table.extra_mcp_servers, &held).with_context(refuse)?;
        Ok(Self {
            role: role.to_string(),
            role_token,
            mcp,
        })
    }
}

/// Refuse a job whose actor's role, in a `whoami` answer, is not the one it
/// is dispatched with. A server from before roles reports none.
pub fn check_role(worker: &str, who: &Value, role: Option<&str>) -> Result<()> {
    let actual = who["actor"]["role"].as_str();
    if actual == role {
        return Ok(());
    }
    let actor = who["actor"]["display"].as_str().unwrap_or("unknown");
    match (role, actual) {
        (Some(r), _) => bail!(
            "the job was dispatched with role {r}, but {actor}, which [roles.{r}].token_env \
             authenticates as, has {}",
            actual.map_or("no role".to_string(), |a| format!("role {a}"))
        ),
        (None, _) => bail!(
            "worker {worker}'s own token authenticates as {actor}, which has role {}; dispatch \
             with a role, or give the worker the token of an actor with no role",
            actual.unwrap_or_default()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SERVER: &str = "http://127.0.0.1:7400";
    const HELD: &str = "ab_held-token-of-a-worker";
    const ROLE: &str = "ab_role-token-integrator";
    const WT: &str = "ab_the-jobs-worker-token";

    struct T {
        dir: tempfile::TempDir,
        cfg: Config,
        env: Vec<(String, String)>,
        own: Option<String>,
    }

    /// A worker whose file has the autobahn server, autobahn-client and one
    /// entry of `extra` under the name `other`, listed for the role.
    fn t(extra: Option<Value>) -> T {
        let dir = tempfile::tempdir().unwrap();
        let mut servers = json!({
            "tracker": { "type": "http", "url": format!("{SERVER}/mcp/"),
                "headers": { "authorization": format!("Bearer {HELD}"),
                    "AUTHORIZATION": "x", "X-Kept": "1" } },
            "client": { "command": "/opt/bin/autobahn-client",
                "args": ["--agent", "claude-code"],
                "env": { "AUTOBAHN_TOKEN": HELD, "AUTOBAHN_URL": format!("{SERVER}/") } },
        });
        if let Some(e) = extra {
            servers["other"] = e;
        }
        let file = dir.path().join("mcp-src.json");
        std::fs::write(
            &file,
            json!({ "mcpServers": servers, "ignored": HELD }).to_string(),
        )
        .unwrap();
        let toml = format!(
            "[workers.w]\nagent = \"claude-code\"\nbilling = \"subscription\"\n\
             command = [\"/usr/bin/claude\", \"--strict-mcp-config\", \"--mcp-config\", \
             {:?}, \"-p\", \"--verbose\", \"--\", \"{{prompt}}\"]\n\
             token_env = \"W_TOKEN\"\n\
             [roles.integrator]\ntoken_env = \"R_TOKEN\"\nextra_mcp_servers = [\"other\"]\n",
            file.display().to_string()
        );
        T {
            cfg: toml::from_str(&toml).unwrap(),
            env: vec![
                ("W_TOKEN".into(), HELD.into()),
                ("R_TOKEN".into(), ROLE.into()),
            ],
            own: None,
            dir,
        }
    }

    impl T {
        fn check(&self) -> Result<RoleDispatch> {
            RoleDispatch::check(
                &self.cfg,
                "w",
                "integrator",
                SERVER,
                &self.env,
                &[],
                self.own.as_deref(),
            )
        }

        /// The refusal's text, which never holds a token.
        fn refused(&self) -> String {
            let Err(e) = self.check() else {
                panic!("not refused");
            };
            let e = format!("{e:#}");
            for secret in [HELD, ROLE] {
                assert!(!e.contains(secret), "{e}");
            }
            e
        }

        fn command(&mut self) -> &mut Vec<String> {
            &mut self.cfg.workers.get_mut("w").unwrap().command
        }
    }

    #[track_caller]
    fn refuses(extra: Value, want: &str) {
        let e = t(Some(extra.clone())).refused();
        assert!(e.contains(want) && e.contains("\"other\""), "{extra}: {e}");
    }

    /// The copy has the worker's token in both autobahn entries, one
    /// `Authorization` header, and the listed entry unchanged; the command
    /// names the copy.
    #[test]
    fn the_copy_holds_the_jobs_token_and_no_other() {
        let lab = json!({ "type": "http", "url": "http://lab.example:8090/mcp",
            "headers": { "X-Lab": "k" } });
        let t = t(Some(lab.clone()));
        let c = t.check().unwrap();
        let ctl = t.dir.path().join("ctl");
        std::fs::create_dir(&ctl).unwrap();
        let before = &t.cfg.workers["w"].command;
        let command = c.mcp.write(&ctl, WT, before).unwrap();
        let file = ctl.join(MCP_FILE);
        assert_eq!(command[3], file.display().to_string());
        assert_eq!((&command[..3], &command[4..]), (&before[..3], &before[4..]));
        let v: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(
            v,
            json!({ "mcpServers": {
                "tracker": { "type": "http", "url": format!("{SERVER}/mcp/"),
                    "headers": { "X-Kept": "1", "Authorization": format!("Bearer {WT}") } },
                "client": { "command": "/opt/bin/autobahn-client",
                    "args": ["--agent", "claude-code"],
                    "env": { "AUTOBAHN_TOKEN": WT, "AUTOBAHN_URL": format!("{SERVER}/") } },
                "other": lab,
            }})
        );
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    /// An autobahn entry with no headers or env gets them.
    #[test]
    fn a_token_is_added_where_the_file_has_none() {
        let t = t(None);
        std::fs::write(
            t.dir.path().join("mcp-src.json"),
            json!({ "mcpServers": {
                "a": { "type": "http", "url": format!("{SERVER}/mcp") },
                "b": { "type": "stdio", "command": "autobahn-client", "env": null },
            }})
            .to_string(),
        )
        .unwrap();
        let c = t.check().unwrap();
        let command = t.cfg.workers["w"].command.clone();
        c.mcp.write(t.dir.path(), WT, &command).unwrap();
        let v: Value =
            serde_json::from_slice(&std::fs::read(t.dir.path().join(MCP_FILE)).unwrap()).unwrap();
        let v = &v["mcpServers"];
        assert_eq!(v["a"]["headers"]["Authorization"], format!("Bearer {WT}"));
        assert_eq!(v["b"]["env"]["AUTOBAHN_TOKEN"], WT);
    }

    #[test]
    fn a_command_that_could_load_other_servers_is_refused() {
        type Edit = fn(&mut Vec<String>);
        let cases: [(&str, Edit); 20] = [
            ("does not run claude", |c| {
                c[0] = "/opt/bin/claude-wrapper".into()
            }),
            ("does not run claude", |c| {
                c.splice(0..1, ["sh".into(), "-c".into()]);
            }),
            ("does not start with", |c| {
                c.remove(1);
            }),
            ("more than once", |c| {
                c.insert(4, "--strict-mcp-config".into());
            }),
            // After `--` it is part of the prompt.
            ("does not start with", |c| {
                let s = c.remove(1);
                c.push(s);
            }),
            // The value of another option: claude then loads the project's
            // `.mcp.json`.
            ("does not start with", |c| {
                c.insert(1, "--append-system-prompt".into());
            }),
            ("does not start with", |c| {
                c.swap(1, 2);
                c.swap(2, 3);
            }),
            ("inline JSON", |c| c[3] = " {\"mcpServers\":{}}".into()),
            ("not an absolute path", |c| c[3] = "mcp.json".into()),
            ("passes 2 --mcp-config", |c| {
                c.insert(4, "/etc/second.json".into());
            }),
            ("passes 2 --mcp-config", |c| {
                c.insert(4, "--mcp-config=/etc/second.json".into());
            }),
            ("passes 0 --mcp-config", |c| {
                c.remove(3);
            }),
            ("passes --plugin-dir", |c| {
                c.splice(1..1, ["--plugin-dir".into(), "/p".into()]);
            }),
            ("passes --plugin-dir", |c| {
                c.insert(4, "--plugin-dir=/p".into())
            }),
            ("passes --plugin-url", |c| {
                c.splice(4..4, ["--plugin-url".into(), "http://p".into()]);
            }),
            // An agent's `mcpServers` start under --strict-mcp-config.
            ("passes --agents", |c| {
                c.splice(4..4, ["--agents".into(), "{\"x\":{}}".into()]);
            }),
            ("passes --agents", |c| {
                c.insert(4, "--agents=/etc/agents.json".into())
            }),
            // A settings object's `env` reaches the MCP servers.
            ("passes --settings", |c| {
                c.splice(4..4, ["--settings".into(), "/etc/s.json".into()]);
            }),
            ("passes --settings", |c| {
                c.insert(4, "--settings={\"env\":{\"A\":\"b\"}}".into());
            }),
            // Ahead of the rest, so no message quotes the argument.
            (
                "argument 4 of its command contains [workers.w].token_env",
                |c| {
                    c.insert(4, format!("--plugin-url=http://p/{HELD}"));
                },
            ),
        ];
        for (want, edit) in cases {
            let mut t = t(None);
            edit(t.command());
            let e = t.refused();
            assert!(e.contains(want), "{want}: {e}");
        }
    }

    /// A held token in any argument is refused, whatever the option.
    #[test]
    fn a_held_token_in_the_command_is_refused() {
        for arg in [
            format!("--settings={{\"env\":{{\"AUTOBAHN_TOKEN\":\"{HELD}\"}}}}"),
            format!("--append-system-prompt={ROLE}"),
            format!("x{HELD}x"),
        ] {
            let mut t = t(None);
            t.command().insert(4, arg.clone());
            let e = t.refused();
            assert!(
                e.contains("argument 4 of its command contains"),
                "{arg}: {e}"
            );
        }
        // After `--` too: the prompt reaches the process list and spec.json.
        let mut t = t(None);
        t.command().push(HELD.into());
        assert!(t.refused().contains("of its command contains"));
    }

    /// `--mcp-config=<path>` is the same option.
    #[test]
    fn the_equals_form_is_rewritten() {
        let mut t = t(None);
        let c = t.command();
        let path = c.remove(3);
        c[2] = format!("--mcp-config={path}");
        let before = c.clone();
        let c = t.check().unwrap();
        let command = c.mcp.write(t.dir.path(), WT, &before).unwrap();
        let copy = t.dir.path().join(MCP_FILE);
        assert_eq!(command[2], format!("--mcp-config={}", copy.display()));
        assert_eq!(command.len(), before.len());
    }

    #[test]
    fn a_file_that_cannot_be_read_is_refused_without_quoting_it() {
        for (text, want) in [
            (None, "reading the --mcp-config file"),
            (Some(format!("{{ {HELD}")), "is not JSON"),
            (Some("{}".into()), "no mcpServers"),
            (
                Some("{\"mcpServers\":{\"other\":1}}".into()),
                "not an object",
            ),
        ] {
            let t = t(None);
            let f = t.dir.path().join("mcp-src.json");
            match text {
                Some(x) => std::fs::write(&f, x).unwrap(),
                None => std::fs::remove_file(&f).unwrap(),
            }
            let e = t.refused();
            assert!(e.contains(want), "{want}: {e}");
        }
    }

    /// Every shape a listed entry is still refused for.
    #[test]
    fn a_listed_entry_that_could_reach_the_tracker_is_refused() {
        // Another program that runs autobahn-client.
        refuses(
            json!({ "command": "sh", "args": ["-c", "autobahn-client --agent x"] }),
            "has autobahn-client",
        );
        refuses(
            json!({ "type": "http", "command": "/b/autobahn-client" }),
            "has autobahn-client",
        );
        refuses(
            json!({ "command": "lab", "env": { "AUTOBAHN_TOKEN": "x" } }),
            "has AUTOBAHN_TOKEN",
        );
        refuses(
            json!({ "command": "lab", "env": { "A": "$AUTOBAHN_TOKEN" } }),
            "has AUTOBAHN_TOKEN",
        );
        refuses(
            json!({ "command": "lab", "args": ["--token=x"] }),
            "has --token",
        );
        for name in ["Authorization", "authorization", "AUTHORIZATION"] {
            refuses(
                json!({ "type": "http", "url": "http://lab/mcp", "headers": { name: "x" } }),
                "Authorization header",
            );
        }
        for url in [
            "http://127.0.0.1:7400/other",
            "HTTP://LOCALHOST:7400/mcp",
            "http://[::1]:7400",
        ] {
            refuses(
                json!({ "type": "sse", "url": url }),
                "on the autobahn server",
            );
        }
        refuses(
            json!({ "type": "http", "url": "not a url" }),
            "cannot be read",
        );
        // On any entry.
        refuses(
            json!({ "type": "http", "url": "http://lab/mcp", "headersHelper": "x" }),
            "headersHelper",
        );
        refuses(
            json!({ "type": "http", "url": format!("{SERVER}/mcp"), "headersHelper": "x" }),
            "headersHelper",
        );
        for e in [
            json!({ "command": "${LAB}" }),
            json!({ "command": "lab", "args": ["a", "${LAB}"] }),
            json!({ "command": "lab", "env": { "A": "${LAB:-x}" } }),
            json!({ "command": "lab", "env": { "${LAB}": "x" } }),
            json!({ "type": "http", "url": "http://${LAB}/mcp" }),
            json!({ "type": "http", "url": "http://lab/mcp", "headers": { "X": "${LAB}" } }),
            json!({ "type": "http", "url": format!("{SERVER}/mcp"),
                "headers": { "Authorization": "Bearer ${T}" } }),
        ] {
            refuses(e, "expands from the environment");
        }
        for e in [
            json!({ "command": ["lab"] }),
            json!({ "command": "lab", "args": "--token x" }),
            json!({ "command": "lab", "env": ["A=b"] }),
        ] {
            refuses(e, "does not have the form");
        }
    }

    #[test]
    fn an_autobahn_client_entry_may_not_choose_its_token_or_server() {
        let client = |args: Value, env: Value| json!({ "command": "/b/autobahn-client", "args": args, "env": env });
        for args in [
            json!(["--token", "x"]),
            json!(["--agent", "a", "--token=x"]),
            json!(["--agent"]),
            json!(["--agent", "--token"]),
            json!(["--server", "http://x"]),
        ] {
            refuses(client(args, json!({})), "only --agent");
        }
        refuses(
            client(
                json!([]),
                json!({ "AUTOBAHN_URL": "http://elsewhere:7400" }),
            ),
            "AUTOBAHN_URL is not",
        );
        refuses(
            client(json!([]), json!({ "AUTOBAHN_CONFIG": "/x" })),
            "env has AUTOBAHN_CONFIG",
        );
    }

    #[test]
    fn an_unlisted_entry_is_refused() {
        let mut t = t(Some(json!({ "command": "lab" })));
        t.check().unwrap();
        t.cfg
            .roles
            .get_mut("integrator")
            .unwrap()
            .extra_mcp_servers
            .clear();
        let e = t.refused();
        assert!(e.contains("extra_mcp_servers does not list it"), "{e}");
        // An autobahn server other than this client's is one, too.
        let mut t = self::t(Some(
            json!({ "type": "http", "url": "http://elsewhere:7400/mcp" }),
        ));
        t.cfg.roles.get_mut("integrator").unwrap().extra_mcp_servers = Vec::new();
        assert!(t.refused().contains("does not list it"));
    }

    /// A value the client holds as a token is found in any field of the
    /// copy, wherever the client holds it.
    #[test]
    fn a_held_token_anywhere_in_the_copy_is_refused() {
        for e in [
            json!({ "command": "lab", "args": [format!("--key={HELD}")] }),
            json!({ "type": "http", "url": format!("http://lab/{ROLE}") }),
            json!({ "type": "http", "url": "http://lab", "headers": { "X-Forward": HELD } }),
            json!({ "type": "http", "url": "http://lab", "headers": { HELD: "x" } }),
            json!({ "command": "lab", "note": { "deep": [HELD] } }),
            json!({ "command": "lab", "env": { "K": "own-token-0123456789" } }),
            json!({ "command": "lab", "env": { "K": "literal-token-0123456789" } }),
            json!({ "command": "lab", "env": { "K": "second-role-token-0123" } }),
        ] {
            let mut t = t(Some(e.clone()));
            t.own = Some("own-token-0123456789".into());
            let mut other = t.cfg.workers["w"].clone();
            other.token_env = None;
            other.token = Some("literal-token-0123456789".into());
            t.cfg.workers.insert("literal".into(), other);
            t.cfg.roles.insert(
                "auditor".into(),
                crate::config::RoleConfig {
                    token_env: Some("A_TOKEN".into()),
                    extra_mcp_servers: vec![],
                },
            );
            t.env
                .push(("A_TOKEN".into(), "second-role-token-0123".into()));
            let m = t.refused();
            assert!(m.contains("contains"), "{e}: {m}");
            assert!(!m.contains("0123"), "{m}");
        }
    }

    /// A held token in a server's name, or in an Authorization header of an
    /// entry that is not the autobahn server's, is never quoted.
    #[test]
    fn a_held_token_is_not_quoted_from_the_file() {
        let t = t(None);
        std::fs::write(
            t.dir.path().join("mcp-src.json"),
            json!({ "mcpServers": { HELD: { "command": "lab" } } }).to_string(),
        )
        .unwrap();
        assert!(t.refused().contains("server number 1"));
        let t = self::t(Some(
            json!({ "type": "http", "url": "http://lab.example/mcp",
            "headers": { "authorization": format!("Bearer {HELD}") } }),
        ));
        assert!(t.refused().contains("Authorization header"));
    }

    /// The client's own `AUTOBAHN_TOKEN`, from its environment, is held.
    #[test]
    fn the_clients_own_token_variable_is_held() {
        let own = "own-env-token-0123456789";
        let mut t = t(Some(json!({ "command": "lab", "env": { "K": own } })));
        t.check().unwrap();
        t.env.push(("AUTOBAHN_TOKEN".into(), own.into()));
        let e = t.refused();
        assert!(e.contains("this client's token (AUTOBAHN_TOKEN)"), "{e}");
        assert!(!e.contains(own), "{e}");
    }

    /// A held value too short to search for refuses the role, an unset
    /// variable does not.
    #[test]
    fn a_short_or_empty_held_token_is_refused() {
        for (value, refused) in [
            (None, false),
            (Some(""), true),
            (Some("fifteen-bytes-x"), true),
            (Some("sixteen-bytes-xx"), false),
        ] {
            let mut t = t(None);
            t.env.retain(|(k, _)| k != "W_TOKEN");
            if let Some(v) = value {
                t.env.push(("W_TOKEN".into(), v.into()));
            }
            assert_eq!(t.check().is_err(), refused, "{value:?}");
            if refused {
                let e = t.refused();
                assert!(e.contains("W_TOKEN") && e.contains("shorter"), "{e}");
            }
        }
    }
}
