//! Owner approval commands for shared memories (docs/memory.md Sections 3 and
//! 5):
//!
//! - `autobahn-client memory-pending [--include-stale]`
//! - `autobahn-client memory-approve <id> [<id> ...] [--scope ...] [--retract --reason ...]`
//! - `autobahn-client memory-approve --batch <batch-id>`
//! - `autobahn-client memory-verify <id> [<id> ...]`
//!
//! Every command requires a `kind = 'human'` bearer token, verified via
//! `whoami` before any operation. A token is never accepted on a command line,
//! never read from `AUTOBAHN_TOKEN`, and never printed or logged.

use std::fmt;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result, bail};
use autobahn_types::memory::{MemoryAuthority, MemoryScope, MemoryType, import_batch_id};
use clap::{Parser, ValueEnum};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::config::Config;
use crate::tracker::Tracker;

/// Maximum memories fetched in one `search_knowledge` listing (matches the
/// server's clamp in `Service::search`).
const LIST_LIMIT: i64 = 100;

/// Wrapper for a bearer token whose `Debug` output is redacted and which has
/// no `Display` impl, preventing accidental printing or logging.
pub struct SecretToken(String);

impl SecretToken {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretToken(<redacted>)")
    }
}

/// Verified `kind = 'human'` session from `whoami`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HumanSession {
    pub display: String,
    /// Sorted customer slugs the user belongs to, for cross-customer warnings
    /// on `user`-scoped memories.
    pub customers: Vec<String>,
}

/// Source provenance returned by `get_memory`.
#[derive(Debug, Clone, Deserialize)]
pub struct MemorySourceInfo {
    pub kind: String,
    #[serde(rename = "ref")]
    pub reference: String,
    #[serde(default)]
    pub expires_with_source_task: bool,
}

/// Full memory record returned by `get_memory`.
#[derive(Debug, Clone, Deserialize)]
pub struct MemoryRecord {
    pub id: String,
    pub scope: String,
    pub customer: Option<String>,
    pub project: Option<String>,
    pub repo: Option<String>,
    pub mem_type: String,
    pub authority: String,
    pub status: String,
    pub description: String,
    pub body: String,
    pub source: MemorySourceInfo,
    pub tainted: bool,
    pub author: String,
    pub created_at: String,
    pub updated_at: String,
    pub last_verified_at: String,
    pub stale: bool,
    pub stale_reason: Option<String>,
    pub supersedes_id: Option<String>,
}

/// Review acknowledgement returned by `review_memory`.
#[derive(Debug, Clone, Deserialize)]
pub struct ReviewAck {
    pub id: String,
    pub status: String,
    pub scope: String,
    pub customer: Option<String>,
    pub project: Option<String>,
    pub repo: Option<String>,
    pub authority: String,
    pub last_verified_at: String,
    pub needs_verification: bool,
    pub superseded_id: Option<String>,
    pub previously_superseded_id: Option<String>,
    pub updated_at: String,
}

/// Filters for `memory-pending`.
#[derive(Debug, Clone, Default)]
pub struct PendingOptions {
    pub include_stale: bool,
    pub project: Option<String>,
    pub customer: Option<String>,
    pub scope: Option<MemoryScope>,
}

/// Output of [`fetch_pending`].
#[derive(Debug, Clone)]
pub struct PendingList {
    pub session: HumanSession,
    pub proposed: Vec<MemoryRecord>,
    pub proposed_truncated: bool,
    pub stale_owner: Vec<MemoryRecord>,
    pub stale_truncated: bool,
}

/// Overrides for accepting a single memory via `memory-approve <id>`.
#[derive(Debug, Clone, Default)]
pub struct AcceptOptions {
    pub scope: Option<MemoryScope>,
    pub customer: Option<String>,
    pub project: Option<String>,
    pub repo: Option<String>,
    pub mem_type: Option<MemoryType>,
    pub authority: Option<MemoryAuthority>,
    pub description: Option<String>,
    pub body: Option<String>,
    pub reverify_after_days: Option<i64>,
    pub expires_with_source_task: Option<bool>,
    pub confirm_supersede_owner: bool,
    pub allow_similar: bool,
    pub distinct_reason: Option<String>,
}

/// Overrides allowed on `memory-approve --batch <batch-id>`.
#[derive(Debug, Clone, Default)]
pub struct BatchApproveOptions {
    pub confirm_supersede_owner: bool,
    pub allow_similar: bool,
    pub distinct_reason: Option<String>,
}

/// Outcome of [`approve_batch_with`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchResult {
    pub batch_id: String,
    pub displayed_ids: Vec<String>,
    pub aborted: bool,
    pub approved: Vec<String>,
    pub refused: Vec<(String, String)>,
}

/// Default path for the owner's human token file:
/// `$XDG_CONFIG_HOME/autobahn/human-token`, else `~/.config/autobahn/human-token`.
pub fn default_human_token_path() -> Option<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME") {
        Some(x) => PathBuf::from(x),
        None => PathBuf::from(std::env::var_os("HOME")?).join(".config"),
    };
    Some(base.join("autobahn").join("human-token"))
}

/// Read a mode-0600 token file (refusing group/world-readable permissions on
/// Unix) and return the trimmed token without ever including its value in an
/// error message.
pub fn read_token_file(path: &Path) -> Result<SecretToken> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::metadata(path)
            .with_context(|| format!("reading human token file {}", path.display()))?;
        let mode = meta.permissions().mode();
        if mode & 0o077 != 0 {
            bail!(
                "{} holds a human token but is readable by others (mode {:o}); chmod 600 it",
                path.display(),
                mode & 0o777
            );
        }
    }
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("reading human token file {}", path.display()))?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("human token file {} is empty", path.display());
    }
    Ok(SecretToken(trimmed.to_string()))
}

/// Run `[memory] human_token_cmd` (program + args, no shell) and read the
/// token from stdout. Never includes stdout in any error message.
pub fn read_token_cmd(cmd: &[String]) -> Result<SecretToken> {
    let Some((prog, args)) = cmd.split_first() else {
        bail!("[memory] human_token_cmd is empty");
    };
    let out = std::process::Command::new(prog)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .with_context(|| format!("running [memory] human_token_cmd ({prog})"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let detail = stderr.trim();
        if detail.is_empty() {
            bail!(
                "[memory] human_token_cmd ({prog}) exited with {}",
                out.status
            );
        }
        bail!(
            "[memory] human_token_cmd ({prog}) exited with {}: {detail}",
            out.status
        );
    }
    let raw = String::from_utf8(out.stdout)
        .map_err(|_| anyhow::anyhow!("[memory] human_token_cmd ({prog}) output is not UTF-8"))?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("[memory] human_token_cmd ({prog}) returned an empty token");
    }
    Ok(SecretToken(trimmed.to_string()))
}

/// Resolve the human bearer token without ever reading `AUTOBAHN_TOKEN` or
/// taking a token on the command line:
/// 1. `--token-stdin` (first line of `stdin`),
/// 2. `--human-token-file <path>` (mode 0600),
/// 3. `[memory] human_token_cmd` in `client.toml`,
/// 4. `~/.config/autobahn/human-token` (mode 0600).
pub fn resolve_human_token(
    token_stdin: bool,
    token_file: Option<&Path>,
    config: &Config,
    stdin: &mut dyn BufRead,
) -> Result<SecretToken> {
    if token_stdin {
        let mut line = String::new();
        stdin
            .read_line(&mut line)
            .context("reading human token from stdin")?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            bail!("no token read from stdin");
        }
        return Ok(SecretToken(trimmed.to_string()));
    }
    if let Some(path) = token_file {
        return read_token_file(path);
    }
    if let Some(cmd) = config.memory.human_token_cmd.as_deref() {
        return read_token_cmd(cmd);
    }
    let path = default_human_token_path().context(
        "no human token source configured; set --token-stdin, --human-token-file, \
         [memory] human_token_cmd in client.toml, or HOME for ~/.config/autobahn/human-token",
    )?;
    if !path.exists() {
        bail!(
            "human token file {} does not exist; supply --token-stdin, --human-token-file, \
             [memory] human_token_cmd in client.toml, or save your human token (mode 0600) there",
            path.display()
        );
    }
    read_token_file(&path)
}

/// Verify that `tracker`'s token belongs to a `kind = 'human'` actor, refusing
/// any `kind = 'agent'` token before any memory read or write runs.
pub async fn require_human_actor(tracker: &Tracker) -> Result<HumanSession> {
    let who: Value = tracker.call("whoami", json!({})).await?;
    let kind = who["actor"]["kind"].as_str().unwrap_or_default();
    let display = who["actor"]["display"]
        .as_str()
        .unwrap_or("<unknown>")
        .to_string();
    if kind != "human" {
        bail!(
            "actor {display} has kind {kind:?}; memory approval commands accept only a human \
             actor's token (create one with `sudo autobahn-admin token-create <handle>` without \
             --agent)"
        );
    }
    let mut customers: Vec<String> = who["customers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["slug"].as_str().map(String::from))
        .collect();
    customers.sort();
    Ok(HumanSession { display, customers })
}

async fn get_memory(tracker: &Tracker, id: &str) -> Result<MemoryRecord> {
    tracker
        .call(
            "get_memory",
            json!({ "id": id, "detail": "brief", "include_chain": false }),
        )
        .await
}

async fn list_memory_ids(
    tracker: &Tracker,
    status: &str,
    stale_only: bool,
    project: Option<&str>,
    customer: Option<&str>,
    scope: Option<MemoryScope>,
) -> Result<(Vec<String>, bool)> {
    let mut args = Map::new();
    args.insert("sources".into(), json!(["memory"]));
    args.insert("status".into(), json!([status]));
    args.insert("limit".into(), json!(LIST_LIMIT));
    if stale_only {
        args.insert("stale_only".into(), json!(true));
    }
    if let Some(p) = project {
        args.insert("project".into(), json!(p));
    }
    if let Some(c) = customer {
        args.insert("customer".into(), json!(c));
    }
    if let Some(s) = scope {
        args.insert("scope".into(), json!(s.as_str()));
    }
    let resp: Value = tracker
        .call("search_knowledge", Value::Object(args))
        .await?;
    let items = resp["items"].as_array().cloned().unwrap_or_default();
    let truncated = items.len() as i64 >= LIST_LIMIT;
    let ids = items
        .into_iter()
        .filter_map(|item| item["memory"]["id"].as_str().map(String::from))
        .collect();
    Ok((ids, truncated))
}

/// Fetch pending (proposed) memories and, when requested, stale active `owner`
/// memories. Refuses non-human tokens.
pub async fn fetch_pending(tracker: &Tracker, opts: &PendingOptions) -> Result<PendingList> {
    let session = require_human_actor(tracker).await?;
    let (proposed_ids, proposed_truncated) = list_memory_ids(
        tracker,
        "proposed",
        false,
        opts.project.as_deref(),
        opts.customer.as_deref(),
        opts.scope,
    )
    .await?;
    let mut proposed = Vec::with_capacity(proposed_ids.len());
    for id in proposed_ids {
        proposed.push(get_memory(tracker, &id).await?);
    }
    proposed.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });

    let mut stale_owner = Vec::new();
    let mut stale_truncated = false;
    if opts.include_stale {
        let (stale_ids, trunc) = list_memory_ids(
            tracker,
            "active",
            true,
            opts.project.as_deref(),
            opts.customer.as_deref(),
            opts.scope,
        )
        .await?;
        stale_truncated = trunc;
        for id in stale_ids {
            let m = get_memory(tracker, &id).await?;
            if m.authority == MemoryAuthority::Owner.as_str() {
                stale_owner.push(m);
            }
        }
        stale_owner.sort_by(|a, b| {
            a.last_verified_at
                .cmp(&b.last_verified_at)
                .then_with(|| a.id.cmp(&b.id))
        });
    }

    Ok(PendingList {
        session,
        proposed,
        proposed_truncated,
        stale_owner,
        stale_truncated,
    })
}

/// Format a human-readable scope target.
fn format_scope_target(m: &MemoryRecord) -> String {
    match (m.scope.as_str(), &m.project, &m.repo, &m.customer) {
        ("project", Some(p), _, Some(c)) => format!("project {p} (customer {c})"),
        ("project", Some(p), _, None) => format!("project {p}"),
        ("repository", _, Some(r), Some(c)) => format!("repository {r} (customer {c})"),
        ("customer", _, _, Some(c)) => format!("customer {c}"),
        ("user", _, _, _) => "user (all your customers)".to_string(),
        _ => m.scope.clone(),
    }
}

/// Format the cross-customer warning for a `user`-scoped memory (docs/memory.md
/// Section 2).
pub fn user_scope_warning(customers: &[String]) -> Option<String> {
    if customers.is_empty() {
        return None;
    }
    Some(format!(
        "Warning: Scope is user-wide: approving delivers this memory to every customer you belong to: {}",
        customers.join(", ")
    ))
}

/// Format one proposed memory for display in `memory-pending` and
/// `memory-approve --batch`.
pub fn format_memory_entry(m: &MemoryRecord, customers: &[String]) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(out, "id:          {}", m.id);
    let _ = writeln!(out, "scope:       {} ({})", m.scope, format_scope_target(m));
    let _ = writeln!(out, "type/auth:   {} / {}", m.mem_type, m.authority);
    let _ = writeln!(out, "author:      {}", m.author);
    let _ = writeln!(out, "source:      {}:{}", m.source.kind, m.source.reference);
    let _ = writeln!(out, "updated_at:  {}", m.updated_at);
    if m.tainted {
        let _ = writeln!(out, "tainted:     true (review carefully before approving)");
    }
    if let Some(sup) = &m.supersedes_id {
        let _ = writeln!(out, "supersedes:  {sup}");
    }
    if m.scope == MemoryScope::User.as_str()
        && let Some(warn) = user_scope_warning(customers)
    {
        let _ = writeln!(out, "{warn}");
    }
    let _ = writeln!(out, "description: {}", m.description);
    let _ = writeln!(out, "body:");
    for line in m.body.lines() {
        let _ = writeln!(out, "  {line}");
    }
    out
}

/// Render the output of `memory-pending`.
pub fn render_pending(list: &PendingList, include_stale: bool) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    if list.proposed.is_empty() && (!include_stale || list.stale_owner.is_empty()) {
        if include_stale {
            let _ = writeln!(out, "No pending or stale owner memories.");
        } else {
            let _ = writeln!(out, "No pending memories.");
        }
        return out;
    }
    if !list.proposed.is_empty() {
        let _ = writeln!(out, "Proposed memories ({}):", list.proposed.len());
        if list.proposed_truncated {
            let _ = writeln!(
                out,
                "(showing at most {LIST_LIMIT} proposed memories; filter with --project/--customer/--scope)"
            );
        }
        for m in &list.proposed {
            let _ = writeln!(out, "---");
            out.push_str(&format_memory_entry(m, &list.session.customers));
        }
    }
    if include_stale && !list.stale_owner.is_empty() {
        if !list.proposed.is_empty() {
            let _ = writeln!(out);
        }
        let _ = writeln!(out, "Stale owner memories ({}):", list.stale_owner.len());
        if list.stale_truncated {
            let _ = writeln!(
                out,
                "(showing at most {LIST_LIMIT} stale memories; filter with --project/--customer/--scope)"
            );
        }
        for m in &list.stale_owner {
            let _ = writeln!(out, "---");
            let _ = writeln!(out, "id:               {}", m.id);
            let _ = writeln!(
                out,
                "scope:            {} ({})",
                m.scope,
                format_scope_target(m)
            );
            let _ = writeln!(out, "mem_type:         {}", m.mem_type);
            let _ = writeln!(out, "last_verified_at: {}", m.last_verified_at);
            if let Some(reason) = &m.stale_reason {
                let _ = writeln!(out, "stale_reason:     {reason}");
            }
            let _ = writeln!(out, "description:      {}", m.description);
            let _ = writeln!(out, "body:");
            for line in m.body.lines() {
                let _ = writeln!(out, "  {line}");
            }
        }
    }
    out
}

/// Approve (accept) one proposed memory by id under a verified human token.
pub async fn approve_one(
    tracker: &Tracker,
    id: &str,
    opts: &AcceptOptions,
) -> Result<(ReviewAck, Option<String>)> {
    let session = require_human_actor(tracker).await?;
    let current = get_memory(tracker, id).await?;
    let effective_scope = opts
        .scope
        .map(|s| s.as_str())
        .unwrap_or(current.scope.as_str());
    let warning = if effective_scope == MemoryScope::User.as_str() {
        user_scope_warning(&session.customers)
    } else {
        None
    };
    let mut args = Map::new();
    args.insert("id".into(), json!(id));
    args.insert("action".into(), json!("accept"));
    args.insert("updated_at".into(), json!(current.updated_at));
    if let Some(s) = opts.scope {
        args.insert("scope".into(), json!(s.as_str()));
    }
    if let Some(c) = &opts.customer {
        args.insert("customer".into(), json!(c));
    }
    if let Some(p) = &opts.project {
        args.insert("project".into(), json!(p));
    }
    if let Some(r) = &opts.repo {
        args.insert("repo".into(), json!(r));
    }
    if let Some(t) = opts.mem_type {
        args.insert("mem_type".into(), json!(t.as_str()));
    }
    if let Some(a) = opts.authority {
        args.insert("authority".into(), json!(a.as_str()));
    }
    if let Some(d) = &opts.description {
        args.insert("description".into(), json!(d));
    }
    if let Some(b) = &opts.body {
        args.insert("body".into(), json!(b));
    }
    if let Some(days) = opts.reverify_after_days {
        args.insert("reverify_after_days".into(), json!(days));
    }
    if let Some(exp) = opts.expires_with_source_task {
        args.insert("expires_with_source_task".into(), json!(exp));
    }
    if opts.confirm_supersede_owner {
        args.insert("confirm_supersede_owner".into(), json!(true));
    }
    if opts.allow_similar {
        args.insert("allow_similar".into(), json!(true));
    }
    if let Some(why) = &opts.distinct_reason {
        args.insert("distinct_reason".into(), json!(why));
    }
    let ack: ReviewAck = tracker.call("review_memory", Value::Object(args)).await?;
    Ok((ack, warning))
}

/// Retract (or decline) one memory by id under a verified human token.
pub async fn retract_one(tracker: &Tracker, id: &str, reason: &str) -> Result<ReviewAck> {
    let _session = require_human_actor(tracker).await?;
    tracker
        .call(
            "review_memory",
            json!({
                "id": id,
                "action": "retract",
                "reason": reason,
            }),
        )
        .await
}

/// Verify one active memory by id under a verified human token.
pub async fn verify_one(tracker: &Tracker, id: &str) -> Result<ReviewAck> {
    let _session = require_human_actor(tracker).await?;
    tracker
        .call(
            "review_memory",
            json!({
                "id": id,
                "action": "verify",
            }),
        )
        .await
}

/// Approve a staged import batch under a verified human token:
/// 1. Fetches all proposed memories whose `source_kind == "import"` and
///    `source_ref` carries `batch_id`.
/// 2. Prints every matching item (`id`, `scope`, `mem_type`, `authority`,
///    `description`, `body`, `source_ref`, `updated_at`) to `out`.
/// 3. Snapshots ONLY the exact displayed `(id, updated_at)` pairs.
/// 4. Calls `confirm` to get interactive confirmation.
/// 5. Sends `review_memory(action: "accept")` ONLY for those exact displayed
///    `(id, updated_at)` pairs without re-fetching — reporting any refused
///    item and continuing with the rest.
pub async fn approve_batch_with<F, Fut>(
    tracker: &Tracker,
    batch_id: &str,
    opts: &BatchApproveOptions,
    out: &mut dyn Write,
    confirm: F,
) -> Result<BatchResult>
where
    F: FnOnce(usize, &mut dyn Write) -> Fut,
    Fut: std::future::Future<Output = Result<bool>>,
{
    let batch_id = batch_id.trim();
    if batch_id.is_empty() || batch_id.contains(':') {
        bail!("invalid batch id {batch_id:?}: must be non-empty and contain no ':'");
    }
    let session = require_human_actor(tracker).await?;
    let (proposed_ids, truncated) =
        list_memory_ids(tracker, "proposed", false, None, None, None).await?;
    let mut matching = Vec::new();
    for id in proposed_ids {
        let m = get_memory(tracker, &id).await?;
        if m.status == "proposed"
            && import_batch_id(&m.source.kind, &m.source.reference) == Some(batch_id)
        {
            matching.push(m);
        }
    }
    matching.sort_by(|a, b| {
        a.source
            .reference
            .cmp(&b.source.reference)
            .then_with(|| a.id.cmp(&b.id))
    });
    if matching.is_empty() {
        bail!("no proposed memories found for batch {batch_id:?}");
    }
    if truncated {
        writeln!(
            out,
            "Warning: server returned {LIST_LIMIT} proposed memories; some items in batch {batch_id} may not be shown yet."
        )?;
    }
    writeln!(
        out,
        "Batch {batch_id} ({} proposed {}):",
        matching.len(),
        if matching.len() == 1 {
            "memory"
        } else {
            "memories"
        }
    )?;
    // Snapshot the exact (id, updated_at) pairs displayed to the owner.
    let mut displayed: Vec<(String, String)> = Vec::with_capacity(matching.len());
    for m in &matching {
        writeln!(out, "---")?;
        write!(out, "{}", format_memory_entry(m, &session.customers))?;
        displayed.push((m.id.clone(), m.updated_at.clone()));
    }
    out.flush()?;

    let displayed_ids: Vec<String> = displayed.iter().map(|(id, _)| id.clone()).collect();
    if !confirm(displayed.len(), out).await? {
        return Ok(BatchResult {
            batch_id: batch_id.to_string(),
            displayed_ids,
            aborted: true,
            approved: Vec::new(),
            refused: Vec::new(),
        });
    }

    let mut approved = Vec::new();
    let mut refused = Vec::new();
    for (id, updated_at) in displayed {
        let mut args = Map::new();
        args.insert("id".into(), json!(id));
        args.insert("action".into(), json!("accept"));
        args.insert("updated_at".into(), json!(updated_at));
        if opts.confirm_supersede_owner {
            args.insert("confirm_supersede_owner".into(), json!(true));
        }
        if opts.allow_similar {
            args.insert("allow_similar".into(), json!(true));
        }
        if let Some(why) = &opts.distinct_reason {
            args.insert("distinct_reason".into(), json!(why));
        }
        match tracker
            .call::<ReviewAck>("review_memory", Value::Object(args))
            .await
        {
            Ok(ack) => approved.push(ack.id),
            Err(e) => refused.push((id, format!("{e:#}"))),
        }
    }

    Ok(BatchResult {
        batch_id: batch_id.to_string(),
        displayed_ids,
        aborted: false,
        approved,
        refused,
    })
}

fn read_confirmation(count: usize, out: &mut dyn Write, stdin: &mut dyn BufRead) -> Result<bool> {
    let noun = if count == 1 { "memory" } else { "memories" };
    write!(out, "Approve these {count} {noun}? [y/N] ")?;
    out.flush()?;
    let mut line = String::new();
    stdin
        .read_line(&mut line)
        .context("reading confirmation from stdin")?;
    let ans = line.trim();
    Ok(ans.eq_ignore_ascii_case("y") || ans.eq_ignore_ascii_case("yes"))
}

// ---- CLI entry points -----------------------------------------------------

#[derive(Clone, Copy, ValueEnum)]
enum ScopeArg {
    User,
    Customer,
    Project,
    Repository,
}

impl From<ScopeArg> for MemoryScope {
    fn from(v: ScopeArg) -> Self {
        match v {
            ScopeArg::User => MemoryScope::User,
            ScopeArg::Customer => MemoryScope::Customer,
            ScopeArg::Project => MemoryScope::Project,
            ScopeArg::Repository => MemoryScope::Repository,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum MemTypeArg {
    User,
    Feedback,
    Project,
    Reference,
}

impl From<MemTypeArg> for MemoryType {
    fn from(v: MemTypeArg) -> Self {
        match v {
            MemTypeArg::User => MemoryType::User,
            MemTypeArg::Feedback => MemoryType::Feedback,
            MemTypeArg::Project => MemoryType::Project,
            MemTypeArg::Reference => MemoryType::Reference,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum AuthorityArg {
    Owner,
    Agent,
}

impl From<AuthorityArg> for MemoryAuthority {
    fn from(v: AuthorityArg) -> Self {
        match v {
            AuthorityArg::Owner => MemoryAuthority::Owner,
            AuthorityArg::Agent => MemoryAuthority::Agent,
        }
    }
}

fn load_server_and_config(
    server_arg: Option<String>,
    config_arg: Option<PathBuf>,
) -> Result<(String, Config)> {
    let config = match config_arg.or_else(Config::default_path) {
        Some(p) => Config::load(&p)?,
        None => Config::default(),
    };
    let server = server_arg
        .or_else(|| config.server.clone())
        .unwrap_or_else(|| "http://127.0.0.1:7400".to_string());
    Ok((server, config))
}

fn build_rt() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("building the runtime")
}

/// `autobahn-client memory-pending`.
pub fn pending_main(args: &[String]) -> i32 {
    /// List proposed memories waiting for review (and with --include-stale,
    /// overdue active owner memories). Requires a human actor's bearer token
    /// via --token-stdin, --human-token-file, [memory] human_token_cmd in
    /// client.toml, or ~/.config/autobahn/human-token (mode 0600).
    #[derive(Parser)]
    #[command(name = "autobahn-client memory-pending", verbatim_doc_comment)]
    struct Args {
        /// Also list stale active owner memories with their last_verified_at
        /// and any stale_reason.
        #[arg(long)]
        include_stale: bool,
        /// Narrow to memories that apply in one project key.
        #[arg(long)]
        project: Option<String>,
        /// Narrow to memories of one customer slug.
        #[arg(long)]
        customer: Option<String>,
        /// Narrow to one scope (user, customer, project, repository).
        #[arg(long, value_enum)]
        scope: Option<ScopeArg>,
        /// autobahn-server base URL. Default: client.toml's `server`, else
        /// http://127.0.0.1:7400.
        #[arg(long, env = "AUTOBAHN_URL")]
        server: Option<String>,
        /// Client config. Default: $AUTOBAHN_CONFIG, else
        /// ~/.config/autobahn/client.toml.
        #[arg(long)]
        config: Option<PathBuf>,
        /// Read the human actor's token from the first line of stdin.
        #[arg(long, conflicts_with = "human_token_file")]
        token_stdin: bool,
        /// Mode-0600 file holding the human actor's token.
        #[arg(long, value_name = "PATH")]
        human_token_file: Option<PathBuf>,
    }
    let argv = std::iter::once("memory-pending".to_string()).chain(args.iter().cloned());
    let a = match Args::try_parse_from(argv) {
        Ok(a) => a,
        Err(e) => {
            let _ = e.print();
            return if e.use_stderr() { 2 } else { 0 };
        }
    };
    let rt = match build_rt() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("memory-pending: {e:#}");
            return 1;
        }
    };
    let run = async {
        let (server, config) = load_server_and_config(a.server, a.config)?;
        let stdin = std::io::stdin();
        let mut reader = stdin.lock();
        let token = resolve_human_token(
            a.token_stdin,
            a.human_token_file.as_deref(),
            &config,
            &mut reader,
        )?;
        let tracker = Tracker::new(&server, token.as_str());
        let opts = PendingOptions {
            include_stale: a.include_stale,
            project: a.project,
            customer: a.customer,
            scope: a.scope.map(Into::into),
        };
        let list = fetch_pending(&tracker, &opts).await?;
        print!("{}", render_pending(&list, a.include_stale));
        Ok::<(), anyhow::Error>(())
    };
    match rt.block_on(run) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("memory-pending: {e:#}");
            1
        }
    }
}

/// `autobahn-client memory-approve`.
pub fn approve_main(args: &[String]) -> i32 {
    /// Approve (or retract with --retract --reason) proposed memories, or
    /// approve a staged import batch with --batch <batch-id>.
    ///
    /// `--batch` prints every matching proposed memory, asks for confirmation,
    /// and approves only the exact (id, updated_at) pairs it printed.
    ///
    /// Requires a human actor's bearer token via --token-stdin,
    /// --human-token-file, [memory] human_token_cmd in client.toml, or
    /// ~/.config/autobahn/human-token (mode 0600).
    #[derive(Parser)]
    #[command(name = "autobahn-client memory-approve", verbatim_doc_comment)]
    #[command(group(clap::ArgGroup::new("target").required(true).args(["ids", "batch"])))]
    struct Args {
        /// Memory UUIDs to approve (or retract with --retract).
        #[arg(conflicts_with = "batch")]
        ids: Vec<String>,
        /// Approve all proposed memories from import batch <BATCH_ID> after
        /// printing every item and asking for confirmation.
        #[arg(long, value_name = "BATCH_ID", conflicts_with_all = ["retract", "scope", "customer", "project", "repo", "mem_type", "authority", "description", "body", "reverify_after_days", "expires_with_source_task"])]
        batch: Option<String>,
        /// Retract (or decline) the named memory IDs instead of accepting them.
        #[arg(long, requires = "reason", conflicts_with_all = ["scope", "customer", "project", "repo", "mem_type", "authority", "description", "body", "reverify_after_days", "expires_with_source_task", "confirm_supersede_owner", "allow_similar", "distinct_reason"])]
        retract: bool,
        /// Reason for retracting; required with --retract.
        #[arg(long, requires = "retract")]
        reason: Option<String>,
        /// Override scope on accept.
        #[arg(long, value_enum)]
        scope: Option<ScopeArg>,
        /// Override customer slug on accept.
        #[arg(long)]
        customer: Option<String>,
        /// Override project key on accept.
        #[arg(long)]
        project: Option<String>,
        /// Override repository URL or owner/name on accept.
        #[arg(long)]
        repo: Option<String>,
        /// Override memory type on accept.
        #[arg(long = "mem-type", value_enum)]
        mem_type: Option<MemTypeArg>,
        /// Override authority on accept.
        #[arg(long, value_enum)]
        authority: Option<AuthorityArg>,
        /// Override description on accept.
        #[arg(long)]
        description: Option<String>,
        /// Override body on accept.
        #[arg(long)]
        body: Option<String>,
        /// Override reverify_after_days on accept.
        #[arg(long)]
        reverify_after_days: Option<i64>,
        /// Override expires_with_source_task on accept.
        #[arg(long)]
        expires_with_source_task: Option<bool>,
        /// Confirm replacing an active owner memory.
        #[arg(long)]
        confirm_supersede_owner: bool,
        /// Override a near-duplicate or (with --distinct-reason) contradiction
        /// or retracted re-introduction conflict.
        #[arg(long)]
        allow_similar: bool,
        /// Why both memories hold; requires --allow-similar.
        #[arg(long, requires = "allow_similar")]
        distinct_reason: Option<String>,
        /// autobahn-server base URL. Default: client.toml's `server`, else
        /// http://127.0.0.1:7400.
        #[arg(long, env = "AUTOBAHN_URL")]
        server: Option<String>,
        /// Client config. Default: $AUTOBAHN_CONFIG, else
        /// ~/.config/autobahn/client.toml.
        #[arg(long)]
        config: Option<PathBuf>,
        /// Read the human actor's token from the first line of stdin (with
        /// --batch, confirmation is read from the next line of stdin).
        #[arg(long, conflicts_with = "human_token_file")]
        token_stdin: bool,
        /// Mode-0600 file holding the human actor's token.
        #[arg(long, value_name = "PATH")]
        human_token_file: Option<PathBuf>,
    }
    let argv = std::iter::once("memory-approve".to_string()).chain(args.iter().cloned());
    let a = match Args::try_parse_from(argv) {
        Ok(a) => a,
        Err(e) => {
            let _ = e.print();
            return if e.use_stderr() { 2 } else { 0 };
        }
    };
    let rt = match build_rt() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("memory-approve: {e:#}");
            return 1;
        }
    };
    let run = async {
        let (server, config) = load_server_and_config(a.server, a.config)?;
        let stdin = std::io::stdin();
        let mut reader = stdin.lock();
        let token = resolve_human_token(
            a.token_stdin,
            a.human_token_file.as_deref(),
            &config,
            &mut reader,
        )?;
        let tracker = Tracker::new(&server, token.as_str());

        if let Some(batch_id) = a.batch {
            let opts = BatchApproveOptions {
                confirm_supersede_owner: a.confirm_supersede_owner,
                allow_similar: a.allow_similar,
                distinct_reason: a.distinct_reason,
            };
            let mut stdout = std::io::stdout();
            let res = approve_batch_with(&tracker, &batch_id, &opts, &mut stdout, |count, out| {
                let confirmed = read_confirmation(count, out, &mut reader);
                async move { confirmed }
            })
            .await?;
            if res.aborted {
                println!("aborted; nothing approved");
                return Ok(0);
            }
            for id in &res.approved {
                println!("approved {id}");
            }
            for (id, err) in &res.refused {
                eprintln!("refused {id}: {err}");
            }
            println!(
                "batch {}: {} approved, {} refused",
                res.batch_id,
                res.approved.len(),
                res.refused.len()
            );
            return Ok(if res.refused.is_empty() { 0 } else { 1 });
        }

        if a.retract {
            let reason = a.reason.as_deref().unwrap_or_default();
            let mut failed = 0usize;
            for id in &a.ids {
                match retract_one(&tracker, id, reason).await {
                    Ok(ack) => {
                        if let Some(prev) = ack.previously_superseded_id {
                            println!(
                                "retracted {} (previously superseded {prev}, which remains superseded)",
                                ack.id
                            );
                        } else {
                            println!("retracted {}", ack.id);
                        }
                    }
                    Err(e) => {
                        eprintln!("memory-approve --retract {id}: {e:#}");
                        failed += 1;
                    }
                }
            }
            return Ok(if failed == 0 { 0 } else { 1 });
        }

        let opts = AcceptOptions {
            scope: a.scope.map(Into::into),
            customer: a.customer,
            project: a.project,
            repo: a.repo,
            mem_type: a.mem_type.map(Into::into),
            authority: a.authority.map(Into::into),
            description: a.description,
            body: a.body,
            reverify_after_days: a.reverify_after_days,
            expires_with_source_task: a.expires_with_source_task,
            confirm_supersede_owner: a.confirm_supersede_owner,
            allow_similar: a.allow_similar,
            distinct_reason: a.distinct_reason,
        };
        let mut failed = 0usize;
        for id in &a.ids {
            match approve_one(&tracker, id, &opts).await {
                Ok((ack, warning)) => {
                    if let Some(w) = warning {
                        eprintln!("{w}");
                    }
                    println!(
                        "approved {} (status={}, scope={}, authority={})",
                        ack.id, ack.status, ack.scope, ack.authority
                    );
                }
                Err(e) => {
                    eprintln!("memory-approve {id}: {e:#}");
                    failed += 1;
                }
            }
        }
        Ok::<i32, anyhow::Error>(if failed == 0 { 0 } else { 1 })
    };
    match rt.block_on(run) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("memory-approve: {e:#}");
            1
        }
    }
}

/// `autobahn-client memory-verify`.
pub fn verify_main(args: &[String]) -> i32 {
    /// Confirm that one or more active memories still hold, resetting
    /// `last_verified_at` and clearing `needs_verification`. Requires a human
    /// actor's bearer token via --token-stdin, --human-token-file, [memory]
    /// human_token_cmd in client.toml, or ~/.config/autobahn/human-token
    /// (mode 0600).
    #[derive(Parser)]
    #[command(name = "autobahn-client memory-verify", verbatim_doc_comment)]
    struct Args {
        /// Memory UUIDs to verify.
        #[arg(required = true)]
        ids: Vec<String>,
        /// autobahn-server base URL. Default: client.toml's `server`, else
        /// http://127.0.0.1:7400.
        #[arg(long, env = "AUTOBAHN_URL")]
        server: Option<String>,
        /// Client config. Default: $AUTOBAHN_CONFIG, else
        /// ~/.config/autobahn/client.toml.
        #[arg(long)]
        config: Option<PathBuf>,
        /// Read the human actor's token from the first line of stdin.
        #[arg(long, conflicts_with = "human_token_file")]
        token_stdin: bool,
        /// Mode-0600 file holding the human actor's token.
        #[arg(long, value_name = "PATH")]
        human_token_file: Option<PathBuf>,
    }
    let argv = std::iter::once("memory-verify".to_string()).chain(args.iter().cloned());
    let a = match Args::try_parse_from(argv) {
        Ok(a) => a,
        Err(e) => {
            let _ = e.print();
            return if e.use_stderr() { 2 } else { 0 };
        }
    };
    let rt = match build_rt() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("memory-verify: {e:#}");
            return 1;
        }
    };
    let run = async {
        let (server, config) = load_server_and_config(a.server, a.config)?;
        let stdin = std::io::stdin();
        let mut reader = stdin.lock();
        let token = resolve_human_token(
            a.token_stdin,
            a.human_token_file.as_deref(),
            &config,
            &mut reader,
        )?;
        let tracker = Tracker::new(&server, token.as_str());
        let mut failed = 0usize;
        for id in &a.ids {
            match verify_one(&tracker, id).await {
                Ok(ack) => {
                    println!(
                        "verified {} (last_verified_at={})",
                        ack.id, ack.last_verified_at
                    );
                }
                Err(e) => {
                    eprintln!("memory-verify {id}: {e:#}");
                    failed += 1;
                }
            }
        }
        Ok::<i32, anyhow::Error>(if failed == 0 { 0 } else { 1 })
    };
    match rt.block_on(run) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("memory-verify: {e:#}");
            1
        }
    }
}
