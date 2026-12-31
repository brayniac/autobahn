//! The launch preflight (AB-3647): what an unattended lead needs before
//! tmux starts its CLI, since each of these otherwise stops the session at
//! an interactive prompt until the convert timeout kills it as a death.
//!
//! - Repo trust: the CLI asks whether to trust a folder it has no trust
//!   record for. The preflight seeds the record.
//! - Credentials: a lead whose login has expired sits at a login prompt.
//!   The preflight reads only the expiry fields of the login's credentials
//!   file, and blocks the launch when the login has expired.
//! - Update prompts: the launch environment pins the auto-updater off
//!   ([`launch_env`]).
//! - First-run prompts (AB-3709): a profile no one has started the CLI in
//!   interactively asks for a theme, and one on a machine with the Claude
//!   in Chrome extension asks whether to use the browser. The preflight
//!   seeds the answers ([`FIRST_RUN_KEYS`]) in the global config.
//! - Lead tools (AB-4113): a lead whose profile lacks the MCP servers
//!   `autobahn` and `autobahn-client` starts without the tools it claims its
//!   lease with, and dies at the claim timeout. The preflight checks their
//!   names ([`LEAD_MCP_SERVERS`]) and the skills plugin's
//!   ([`LEAD_PLUGINS`]), never a definition, and blocks the launch when one
//!   is missing.
//! - A prompt none of these knows: [`stopped_at_prompt`] reads the screen of
//!   a lead that did not claim its lease in time, and the loop then asks the
//!   owner at once instead of after 3 deaths.
//!
//! Only Claude Code is known. Another lead CLI (agy, pi) gets every check
//! as "not checked", which blocks nothing.
//!
//! Checked against Claude Code [`CHECKED_CLI_VERSION`]: it has no `claude
//! config` command, and its own refusal text for an untrusted folder says to
//! "set projects[<path>].hasTrustDialogAccepted: true" in the global config,
//! `$CLAUDE_CONFIG_DIR/.claude.json`, else `~/.claude.json`. A folder below a
//! trusted one is trusted; the home folder's trust is never recorded.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::{Map, Value};

use crate::config::LeadProject;

/// The Claude Code version whose trust record, credentials file and updater
/// switch this module was checked against.
pub const CHECKED_CLI_VERSION: &str = "2.1.358";

/// The variable that turns Claude Code's auto-updater off, and its value.
pub const UPDATER_PIN: (&str, &str) = ("DISABLE_AUTOUPDATER", "1");

/// The default warning before a login expires.
pub const DEFAULT_WARN_HOURS: u64 = 48;

/// The MCP servers a lead claims its lease and works with (AB-4113), as
/// the README registers them.
pub const LEAD_MCP_SERVERS: &[&str] = &["autobahn", "autobahn-client"];

/// The names the skills plugin is enabled under in `enabledPlugins`
/// (`<name>@<marketplace>`): `autobahn-skills`, the marketplace entry's
/// name, which Claude Code [`CHECKED_CLI_VERSION`] writes on `claude plugin
/// install autobahn-skills@autobahn`, and `au`, the plugin's own name, whose
/// prefix its skills carry.
pub const LEAD_PLUGINS: &[&str] = &["autobahn-skills", "au"];

/// Whether `dir`, a claude subscription's `profile` with `~/` expanded, is
/// Claude Code's default directory `$HOME/.claude` (AB-4113), compared after
/// canonicalization where both exist. Claude Code reads the default
/// directory's global config from `~/.claude.json` only while
/// `CLAUDE_CONFIG_DIR` is unset; set to `~/.claude` it reads
/// `~/.claude/.claude.json`, another file. So a launch in the default
/// profile unsets the variable rather than set it to this.
pub fn is_default_profile(dir: &Path, home: Option<&Path>) -> bool {
    let Some(home) = home else {
        return false;
    };
    let default = home.join(".claude");
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| normalize(p));
    canon(dir) == canon(&default)
}

/// `p` without `.` components and trailing separators, for comparing paths
/// that do not exist.
fn normalize(p: &Path) -> PathBuf {
    p.components()
        .filter(|c| !matches!(c, std::path::Component::CurDir))
        .collect()
}

/// The lead CLI, from the command's program name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cli {
    Claude,
    Other(String),
}

impl Cli {
    pub fn of(command: &[String]) -> Cli {
        let name = command
            .first()
            .and_then(|p| Path::new(p).file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("");
        if name == "claude" {
            Cli::Claude
        } else {
            Cli::Other(name.to_string())
        }
    }
}

/// Where the lead's CLI keeps its login: what the service's environment
/// says. A field per variable, so a test passes a fake config dir.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LeadEnv {
    /// `CLAUDE_CONFIG_DIR`, when set and not empty.
    pub config_dir: Option<PathBuf>,
    /// `HOME`.
    pub home: Option<PathBuf>,
    /// `CLAUDE_CODE_OAUTH_TOKEN` is set: the login is a token in the
    /// environment, with no expiry on file.
    pub oauth_token: bool,
    /// The CLI may keep its login in the system keychain (macOS), so a
    /// missing credentials file is not a missing login.
    pub keychain: bool,
}

impl LeadEnv {
    pub fn from_process() -> Self {
        let set = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
        LeadEnv {
            config_dir: set("CLAUDE_CONFIG_DIR").map(PathBuf::from),
            home: set("HOME").map(PathBuf::from),
            oauth_token: set("CLAUDE_CODE_OAUTH_TOKEN").is_some(),
            keychain: cfg!(target_os = "macos"),
        }
    }

    /// The CLI's global config file, which holds the trust records and the
    /// user-scope MCP servers.
    pub fn global_config(&self) -> Option<PathBuf> {
        match &self.config_dir {
            Some(d) => Some(d.join(".claude.json")),
            None => self.home.as_ref().map(|h| h.join(".claude.json")),
        }
    }

    /// The CLI's user settings file, which lists the enabled plugins:
    /// `settings.json` in the config dir, else in `~/.claude`.
    pub fn user_settings(&self) -> Option<PathBuf> {
        match &self.config_dir {
            Some(d) => Some(d.join("settings.json")),
            None => self.home.as_ref().map(|h| h.join(".claude/settings.json")),
        }
    }

    /// The login, as the owner task names it: the config dir.
    pub fn login(&self) -> String {
        match &self.config_dir {
            Some(d) => format!("CLAUDE_CONFIG_DIR={}", d.display()),
            None => "the default login (~/.claude)".into(),
        }
    }

    /// The credentials file: `configured` (the lead subscription's
    /// `credentials`), else the config dir's, else `~/.claude`'s.
    pub fn credentials(&self, configured: Option<&Path>) -> Option<PathBuf> {
        crate::budget::resolve_credentials_path(
            configured,
            self.config_dir.clone().map(Into::into),
            self.home.clone().map(Into::into),
        )
        .ok()
    }

    /// What to run to sign the lead's login in again.
    fn relogin(&self) -> String {
        let prefix = self
            .config_dir
            .as_ref()
            .map(|d| format!("CLAUDE_CONFIG_DIR={} ", d.display()))
            .unwrap_or_default();
        format!(
            "run `{prefix}claude auth login` (or start `{prefix}claude` and use /login) as the \
             user the service runs as"
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Ok,
    /// The preflight wrote what was missing.
    Seeded,
    /// Launches go on; the owner is told.
    Warn,
    /// No launch.
    Fail,
    /// Not something this client knows how to check.
    Unchecked,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub state: State,
    pub detail: String,
}

impl Check {
    fn new(state: State, detail: impl Into<String>) -> Self {
        Check {
            state,
            detail: detail.into(),
        }
    }

    fn word(&self) -> &'static str {
        match self.state {
            State::Ok => "ok",
            State::Seeded => "seeded",
            State::Warn => "warning",
            State::Fail => "FAILED",
            State::Unchecked => "not checked",
        }
    }
}

/// A first-run prompt of the CLI and the global config key that settles
/// it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FirstRunKey {
    /// The top-level key in the global config.
    pub key: &'static str,
    /// What the preflight writes when the key is absent.
    pub seed: bool,
    /// Whether the other boolean also settles the prompt (the owner's own
    /// answer), or is rewritten.
    pub either_settles: bool,
    /// The prompt, as the CLI shows it.
    pub prompt: &'static str,
}

/// The first-run prompts of Claude Code [`CHECKED_CLI_VERSION`] that a
/// global config key settles, each found by answering the prompt by hand
/// in a fresh profile and diffing its config, then checked by seeding the
/// key in another fresh profile and seeing no prompt. The trust dialog is
/// per folder and seeded by [`trust`]; the login screen is the credentials
/// check's. The full inventory, with the prompts not seeded and why, is in
/// docs/design.md, "First-run prompts".
pub const FIRST_RUN_KEYS: &[FirstRunKey] = &[
    FirstRunKey {
        key: "hasCompletedOnboarding",
        seed: true,
        // False shows the theme picker again.
        either_settles: false,
        prompt: "the onboarding theme picker (\"Choose the text style that looks best with \
                 your terminal\")",
    },
    FirstRunKey {
        key: "claudeInChromeDefaultEnabled",
        seed: false,
        // True is the "Yes, use my browser" answer, which the owner may
        // have given on purpose.
        either_settles: true,
        prompt: "\"Claude in Chrome extension detected\" (seeded as \"No, keep browser tools \
                 off\")",
    },
];

/// One project's preflight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub cli: Cli,
    pub trust: Check,
    /// The [`FIRST_RUN_KEYS`].
    pub first_run: Check,
    pub credentials: Check,
    pub updater: Check,
    /// The [`LEAD_MCP_SERVERS`] and the skills plugin (AB-4113).
    pub tools: Check,
}

impl Outcome {
    /// Why the launch must not go ahead, if it must not.
    pub fn blocking(&self) -> Option<String> {
        let fails: Vec<String> = self
            .checks()
            .into_iter()
            .filter(|(_, c)| c.state == State::Fail)
            .map(|(n, c)| format!("{n}: {}", c.detail))
            .collect();
        (!fails.is_empty()).then(|| fails.join("; "))
    }

    fn checks(&self) -> [(&'static str, &Check); 5] {
        [
            ("repo trust", &self.trust),
            ("first-run prompts", &self.first_run),
            ("credentials", &self.credentials),
            ("lead tools", &self.tools),
            ("updater", &self.updater),
        ]
    }

    /// One line a check, for `leads check`.
    pub fn lines(&self) -> Vec<String> {
        self.checks()
            .into_iter()
            .map(|(n, c)| format!("{n}: {} ({})", c.word(), c.detail))
            .collect()
    }
}

/// The preflight of `p`, given the client-wide credentials check `creds`
/// (one login for every lead). `seed` writes a missing trust record and
/// missing first-run keys; `leads check` passes false and only reports.
pub fn evaluate(p: &LeadProject, env: &LeadEnv, creds: &Check, seed: bool) -> Outcome {
    let cli = Cli::of(&p.command);
    match &cli {
        Cli::Claude => {
            let no_config = || {
                Check::new(
                    State::Fail,
                    "neither CLAUDE_CONFIG_DIR nor HOME is set, so the CLI's config is not found",
                )
            };
            let file = env.global_config();
            Outcome {
                trust: match &file {
                    Some(file) => trust(file, &p.repo, env.home.as_deref(), seed),
                    None => no_config(),
                },
                first_run: match &file {
                    Some(file) => first_run(file, seed),
                    None => no_config(),
                },
                credentials: creds.clone(),
                tools: tools(p, env),
                updater: updater(&cli),
                cli,
            }
        }
        Cli::Other(name) => {
            let unknown = format!("{name:?} is not a lead CLI this client knows");
            Outcome {
                trust: Check::new(State::Unchecked, unknown.clone()),
                first_run: Check::new(State::Unchecked, unknown.clone()),
                credentials: Check::new(State::Unchecked, unknown.clone()),
                tools: Check::new(State::Unchecked, unknown.clone()),
                updater: updater(&cli),
                cli,
            }
        }
    }
}

/// The MCP server names of a config file: its top-level `mcpServers`.
/// Each definition is matched as [`IgnoredAny`], so its URL, headers and
/// environment (which hold tokens) are never held.
#[derive(Deserialize, Default)]
struct ServerNames {
    #[serde(rename = "mcpServers")]
    servers: Option<BTreeMap<String, IgnoredAny>>,
}

/// A project's entry in the global config's `projects`: its local-scope
/// MCP servers and the servers disabled for it. Every other key is skipped.
#[derive(Deserialize, Default)]
struct ProjectEntry {
    #[serde(rename = "mcpServers")]
    servers: Option<BTreeMap<String, IgnoredAny>>,
    #[serde(rename = "disabledMcpServers")]
    disabled: Option<Vec<String>>,
}

/// The global config's MCP server names: user scope, and local scope per
/// project folder. Every other key is skipped unread. A `null` project
/// entry is ignored.
#[derive(Deserialize)]
struct GlobalNames {
    #[serde(rename = "mcpServers")]
    servers: Option<BTreeMap<String, IgnoredAny>>,
    projects: Option<BTreeMap<String, Option<ProjectEntry>>>,
}

/// The main checkout folder of a git worktree `repo`, if `repo/.git` is a
/// gitfile pointing at a worktree gitdir with a `commondir`.
fn main_checkout(repo: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(repo.join(".git")).ok()?;
    let raw = text.lines().find_map(|l| l.strip_prefix("gitdir:"))?.trim();
    let gitdir = Path::new(raw);
    let gitdir = if gitdir.is_relative() {
        repo.join(gitdir)
    } else {
        gitdir.to_path_buf()
    };
    let gitdir = std::fs::canonicalize(&gitdir).unwrap_or(gitdir);
    let common_text = std::fs::read_to_string(gitdir.join("commondir")).ok()?;
    let common_raw = common_text.trim();
    if common_raw.is_empty() {
        return None;
    }
    let common = Path::new(common_raw);
    let common = if common.is_relative() {
        gitdir.join(common)
    } else {
        common.to_path_buf()
    };
    let common = std::fs::canonicalize(&common).unwrap_or(common);
    common.parent().map(Path::to_path_buf)
}

/// A settings file's `enabledPlugins`, `<name>@<marketplace>` to whether it
/// is on. Every other key (`env`, `apiKeyHelper`, ...) is skipped unread.
#[derive(Deserialize)]
struct PluginSettings {
    #[serde(rename = "enabledPlugins")]
    enabled: Option<BTreeMap<String, PluginFlag>>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum PluginFlag {
    On(bool),
    Other(IgnoredAny),
}

/// A JSON file parsed as `T`: `Ok(None)` when it does not exist, `Err` with
/// a message naming the file when it cannot be read or is not in the form
/// expected. No parse error text: it can quote the file.
fn read_names<T: serde::de::DeserializeOwned>(file: &Path) -> Result<Option<T>, String> {
    match std::fs::read_to_string(file) {
        Ok(t) => serde_json::from_str(&t)
            .map(Some)
            .map_err(|_| format!("{} is not in the format expected", file.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{} cannot be read ({})", file.display(), e.kind())),
    }
}

/// Whether the lead `p` will have its tools in the profile of `env`
/// (AB-4113): each of [`LEAD_MCP_SERVERS`] at user scope in the global
/// config, for the repo (its entry under `projects`, local scope, or the
/// main checkout's entry for a git worktree) or in `.mcp.json` on `repo`
/// or a folder above it (project scope), and not listed in
/// `disabledMcpServers`; and the skills plugin enabled in the user
/// settings, the repo's `.claude/settings.json` or
/// `.claude/settings.local.json` (later files override earlier ones by
/// key). Only names are read. A read or parse error is reported only if a
/// server or the plugin is still missing after every file was read
/// (AB-4148). Managed settings, servers a plugin brings, and plugins
/// enabled via `--settings` are not seen by this check; a lead command
/// that brings its own servers (`--mcp-config`) or plugins
/// (`--plugin-dir`) is not checked for them. A failure names the login,
/// the file and what is missing, and blocks the launch: such a lead would
/// start without the tools it claims its lease with.
pub fn tools(p: &LeadProject, env: &LeadEnv) -> Check {
    let has_flag = |f: &str| {
        p.command
            .iter()
            .any(|a| a == f || a.starts_with(&format!("{f}=")))
    };
    let (Some(global), Some(settings)) = (env.global_config(), env.user_settings()) else {
        return Check::new(
            State::Fail,
            "neither CLAUDE_CONFIG_DIR nor HOME is set, so the CLI's config is not found",
        );
    };
    let repo = std::fs::canonicalize(&p.repo).unwrap_or_else(|_| p.repo.clone());
    let mut problems = Vec::new();
    let mut found = Vec::new();
    if has_flag("--mcp-config") {
        found.push("the MCP servers come from the command's --mcp-config".to_string());
    } else {
        let mut names = std::collections::BTreeSet::new();
        let mut disabled = std::collections::BTreeSet::new();
        let mut server_errors = Vec::new();
        match read_names::<GlobalNames>(&global) {
            Ok(None) => {}
            Ok(Some(g)) => {
                names.extend(g.servers.unwrap_or_default().into_keys());
                let projects = g.projects.unwrap_or_default();
                let mut project_paths = vec![repo.clone()];
                if p.repo != repo {
                    project_paths.push(p.repo.clone());
                }
                if let Some(main) = main_checkout(&repo)
                    && !project_paths.contains(&main)
                {
                    project_paths.push(main);
                }
                for path in &project_paths {
                    let Some(key) = path.to_str() else {
                        continue;
                    };
                    if let Some(Some(e)) = projects.get(key) {
                        names.extend(e.servers.clone().unwrap_or_default().into_keys());
                        disabled.extend(e.disabled.clone().unwrap_or_default());
                    }
                }
            }
            Err(e) => server_errors.push(e),
        }
        let mcp_json = repo.join(".mcp.json");
        for dir in repo.ancestors() {
            let candidate = dir.join(".mcp.json");
            match read_names::<ServerNames>(&candidate) {
                Ok(n) => names.extend(n.and_then(|n| n.servers).unwrap_or_default().into_keys()),
                Err(e) => server_errors.push(e),
            }
        }
        let missing: Vec<&str> = LEAD_MCP_SERVERS
            .iter()
            .copied()
            .filter(|s| !names.contains(*s) || disabled.contains(*s))
            .collect();
        if missing.is_empty() {
            found.push(format!("MCP servers {}", LEAD_MCP_SERVERS.join(", ")));
        } else {
            problems.extend(server_errors);
            problems.push(format!(
                "{} has no MCP server {} at user scope or for {}, and {} has none either; add \
                 {} in this profile (`{}claude mcp add --scope user ...`, as the README's \
                 \"Connect Claude Code\" does)",
                global.display(),
                missing.join(" or "),
                repo.display(),
                mcp_json.display(),
                if missing.len() == 1 { "it" } else { "them" },
                env.config_dir
                    .as_ref()
                    .map(|d| format!("CLAUDE_CONFIG_DIR={} ", d.display()))
                    .unwrap_or_default(),
            ));
        }
    }
    if has_flag("--plugin-dir") {
        found.push("the plugins come from the command's --plugin-dir".to_string());
    } else {
        let files = [
            settings.clone(),
            repo.join(".claude/settings.json"),
            repo.join(".claude/settings.local.json"),
        ];
        let mut enabled: BTreeMap<String, bool> = BTreeMap::new();
        let mut plugin_errors = Vec::new();
        for f in &files {
            match read_names::<PluginSettings>(f) {
                Ok(Some(s)) => {
                    for (k, v) in s.enabled.unwrap_or_default() {
                        let name = k.split('@').next().unwrap_or(&k);
                        if LEAD_PLUGINS.contains(&name)
                            && let PluginFlag::On(val) = v
                        {
                            enabled.insert(k, val);
                        }
                    }
                }
                Ok(None) => {}
                Err(e) => plugin_errors.push(e),
            }
        }
        let on = enabled.values().any(|&v| v);
        if on {
            found.push(format!("plugin {}", LEAD_PLUGINS[0]));
        } else {
            problems.extend(plugin_errors);
            problems.push(format!(
                "{} enables no plugin {} (the au skills), and the repo's .claude settings do not \
                 either; install it in this profile (`{}claude plugin install \
                 autobahn-skills@autobahn`)",
                settings.display(),
                LEAD_PLUGINS[0],
                env.config_dir
                    .as_ref()
                    .map(|d| format!("CLAUDE_CONFIG_DIR={} ", d.display()))
                    .unwrap_or_default(),
            ));
        }
    }
    if problems.is_empty() {
        Check::new(
            State::Ok,
            format!("{} in {}", found.join("; "), env.login()),
        )
    } else {
        Check::new(
            State::Fail,
            format!("{}: {}", env.login(), problems.join("; ")),
        )
    }
}

/// The variables a launch of `cli` sets so it does not stop at an update
/// prompt.
pub fn launch_env(cli: &Cli) -> Vec<(String, String)> {
    match cli {
        Cli::Claude => vec![(UPDATER_PIN.0.into(), UPDATER_PIN.1.into())],
        Cli::Other(_) => Vec::new(),
    }
}

fn updater(cli: &Cli) -> Check {
    match cli {
        Cli::Claude => Check::new(
            State::Ok,
            format!(
                "the launch sets {}={}; the owner updates the CLI",
                UPDATER_PIN.0, UPDATER_PIN.1
            ),
        ),
        Cli::Other(name) => Check::new(
            State::Unchecked,
            format!("no updater switch known for {name:?}"),
        ),
    }
}

/// The trust record of `repo` in the CLI's global config `file`: present
/// (on `repo` or a folder above it, the home folder aside), seeded when
/// `seed`, or a failure naming what was not recognized.
pub fn trust(file: &Path, repo: &Path, home: Option<&Path>, seed: bool) -> Check {
    let repo = match std::fs::canonicalize(repo) {
        Ok(r) => r,
        Err(e) => {
            return Check::new(
                State::Fail,
                format!("the repo {} cannot be read: {e}", repo.display()),
            );
        }
    };
    let home = home.map(|h| std::fs::canonicalize(h).unwrap_or_else(|_| h.to_path_buf()));
    if home.as_deref() == Some(repo.as_path()) {
        return Check::new(
            State::Fail,
            format!(
                "the repo {} is the home folder, whose trust the CLI never records",
                repo.display()
            ),
        );
    }
    let text = match read_config(file) {
        Ok(t) => t,
        Err(c) => return c,
    };
    let unrecognized = |what: &str| {
        Check::new(
            State::Fail,
            format!(
                "{} {what}, which is not the trust record format of Claude Code \
                 {CHECKED_CLI_VERSION}; trust {} once by hand",
                file.display(),
                repo.display()
            ),
        )
    };
    let mut root: Map<String, Value> = match text.as_deref().map(serde_json::from_str::<Value>) {
        None => Map::new(),
        Some(Ok(Value::Object(m))) => m,
        // The error text is left out: the file can hold secrets (MCP server
        // headers), and a parse error can quote it.
        Some(_) => return unrecognized("is not a JSON object"),
    };
    let projects = match root.get("projects") {
        None => None,
        Some(Value::Object(m)) => Some(m),
        Some(_) => return unrecognized("has a `projects` that is not an object"),
    };
    // `repo`, then each folder above it but the home folder.
    if let Some(projects) = projects {
        for dir in repo.ancestors() {
            if home.as_deref() == Some(dir) {
                continue;
            }
            let Some(key) = dir.to_str() else {
                continue;
            };
            match projects.get(key) {
                None => {}
                Some(Value::Object(e)) => match e.get("hasTrustDialogAccepted") {
                    None | Some(Value::Bool(false)) => {}
                    Some(Value::Bool(true)) => {
                        let how = if dir == repo {
                            "trusted".to_string()
                        } else {
                            format!("trusted through {}", dir.display())
                        };
                        return Check::new(State::Ok, format!("{how} in {}", file.display()));
                    }
                    Some(_) => {
                        return unrecognized(&format!(
                            "has a hasTrustDialogAccepted for {key} that is not a boolean"
                        ));
                    }
                },
                Some(_) => {
                    return unrecognized(&format!("has an entry for {key} that is not an object"));
                }
            }
        }
    }
    let Some(key) = repo.to_str().map(String::from) else {
        return Check::new(
            State::Fail,
            format!("the repo path {} is not UTF-8", repo.display()),
        );
    };
    if !seed {
        return Check::new(
            State::Warn,
            format!(
                "{key} has no trust record in {}; the service seeds it before the next launch",
                file.display()
            ),
        );
    }
    let projects = root
        .entry("projects")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .expect("checked above");
    let entry = projects
        .entry(key.clone())
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .expect("checked above");
    entry.insert("hasTrustDialogAccepted".into(), Value::Bool(true));
    match write_config(file, &Value::Object(root)) {
        Ok(()) => Check::new(
            State::Seeded,
            format!("seeded the trust record of {key} in {}", file.display()),
        ),
        Err(e) => Check::new(
            State::Fail,
            format!("seeding the trust record in {}: {e:#}", file.display()),
        ),
    }
}

/// The global config's text; `None` when there is no file yet.
fn read_config(file: &Path) -> Result<Option<String>, Check> {
    match std::fs::read_to_string(file) {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Check::new(
            State::Fail,
            format!("{} cannot be read: {e}", file.display()),
        )),
    }
}

/// The [`FIRST_RUN_KEYS`] in the CLI's global config `file`: all settled,
/// the missing ones seeded when `seed`, or a failure naming a key whose
/// value is not a boolean. Nothing is written unless a key is missing.
pub fn first_run(file: &Path, seed: bool) -> Check {
    let text = match read_config(file) {
        Ok(t) => t,
        Err(c) => return c,
    };
    let unrecognized = |what: &str| {
        Check::new(
            State::Fail,
            format!(
                "{} {what}, which is not the format of Claude Code {CHECKED_CLI_VERSION}; start \
                 the lead's CLI once by hand and answer its prompts",
                file.display()
            ),
        )
    };
    let mut root: Map<String, Value> = match text.as_deref().map(serde_json::from_str::<Value>) {
        None => Map::new(),
        Some(Ok(Value::Object(m))) => m,
        // No parse error text: it can quote the file.
        Some(_) => return unrecognized("is not a JSON object"),
    };
    let mut missing = Vec::new();
    for k in FIRST_RUN_KEYS {
        match root.get(k.key) {
            None => missing.push(k),
            Some(Value::Bool(b)) if *b == k.seed || k.either_settles => {}
            Some(Value::Bool(_)) => missing.push(k),
            Some(_) => return unrecognized(&format!("has a {} that is not a boolean", k.key)),
        }
    }
    if missing.is_empty() {
        let keys: Vec<&str> = FIRST_RUN_KEYS.iter().map(|k| k.key).collect();
        return Check::new(
            State::Ok,
            format!("{} settled in {}", keys.join(", "), file.display()),
        );
    }
    let named: Vec<String> = missing
        .iter()
        .map(|k| format!("{} = {}", k.key, k.seed))
        .collect();
    if !seed {
        let prompts: Vec<&str> = missing.iter().map(|k| k.prompt).collect();
        return Check::new(
            State::Warn,
            format!(
                "{} lacks {}, so a lead would stop at {}; the service seeds them before the next \
                 launch",
                file.display(),
                named.join(", "),
                prompts.join(" and ")
            ),
        );
    }
    for k in &missing {
        root.insert(k.key.into(), Value::Bool(k.seed));
    }
    match write_config(file, &Value::Object(root)) {
        Ok(()) => Check::new(
            State::Seeded,
            format!("seeded {} in {}", named.join(", "), file.display()),
        ),
        Err(e) => Check::new(
            State::Fail,
            format!("seeding {} in {}: {e:#}", named.join(", "), file.display()),
        ),
    }
}

/// The footers of Claude Code's selection dialogs ([`CHECKED_CLI_VERSION`]):
/// the theme picker's "↑/↓ to navigate · enter to continue", the trust and
/// Chrome dialogs' "enter to confirm · esc to ...", and the login method
/// screen's heading. A lead's own prompt line has none of them.
const PROMPT_MARKS: &[&str] = &[
    "enter to confirm",
    "enter to continue",
    "enter to select",
    "↑/↓ to navigate",
    "select login method",
];

/// Whether `screen`, the visible pane of a `cli` lead that has not claimed
/// its lease, shows the CLI waiting at an interactive dialog: a prompt the
/// preflight did not settle, which a relaunch would meet again. Only the
/// last lines are read, where the CLI draws its dialogs. Always false for a
/// CLI other than Claude Code.
pub fn stopped_at_prompt(cli: &Cli, screen: &str) -> bool {
    if *cli != Cli::Claude {
        return false;
    }
    let lines: Vec<String> = screen
        .lines()
        .map(|l| l.trim().to_lowercase())
        .filter(|l| !l.is_empty())
        .collect();
    let tail = &lines[lines.len().saturating_sub(12)..];
    tail.iter()
        .any(|l| PROMPT_MARKS.iter().any(|m| l.contains(m)))
}

/// Write `v` to `file` through a temporary file and a rename, keeping the
/// file's mode (it can hold secrets). The keys come out sorted, which the
/// CLI does not mind. The CLI writes this file too: a write of its between
/// the read and the rename is lost, which is why the trust record and the
/// first-run keys are only written when missing.
fn write_config(file: &Path, v: &Value) -> anyhow::Result<()> {
    use anyhow::Context;
    let dir = file.parent().context("the config file has a parent")?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let tmp = dir.join(format!(
        ".{}.autobahn-tmp",
        file.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("config")
    ));
    let text = serde_json::to_string_pretty(v)? + "\n";
    std::fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(file)
            .map(|m| m.permissions().mode() & 0o777)
            .unwrap_or(0o600);
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))?;
    }
    std::fs::rename(&tmp, file).with_context(|| format!("writing {}", file.display()))
}

/// The expiry fields of the credentials file. The tokens are matched as
/// [`IgnoredAny`], so their values are never held as strings.
#[derive(Deserialize)]
struct CredentialsFile {
    #[serde(rename = "claudeAiOauth")]
    oauth: Option<OauthExpiry>,
}

#[derive(Deserialize)]
struct OauthExpiry {
    #[serde(rename = "accessToken")]
    access_token: Option<IgnoredAny>,
    /// The access token's expiry, ms. Hours away; the CLI refreshes it.
    #[serde(rename = "expiresAt")]
    expires_at: Option<i64>,
    #[serde(rename = "refreshToken")]
    refresh_token: Option<IgnoredAny>,
    /// The refresh token's expiry, ms: when the login itself ends.
    #[serde(rename = "refreshTokenExpiresAt")]
    refresh_expires_at: Option<i64>,
}

/// The lead login's credentials at `now_ms`: failed when missing or
/// expired, a warning within `warn_ms` of the expiry. With a refresh token
/// the login lasts until the refresh token's expiry, since the CLI renews
/// the access token itself; without one, until the access token's. Only
/// the path and the expiry time are ever reported.
pub fn credentials(env: &LeadEnv, path: Option<&Path>, now_ms: i64, warn_ms: i64) -> Check {
    if env.oauth_token {
        return Check::new(
            State::Unchecked,
            "CLAUDE_CODE_OAUTH_TOKEN is set; a token in the environment has no expiry on file",
        );
    }
    let Some(path) = path else {
        return Check::new(
            State::Fail,
            format!(
                "neither CLAUDE_CONFIG_DIR nor HOME is set, so the credentials of {} are not \
                 found",
                env.login()
            ),
        );
    };
    let missing = |why: &str| {
        Check::new(
            State::Fail,
            format!(
                "{} {why} for {}; {}",
                path.display(),
                env.login(),
                env.relogin()
            ),
        )
    };
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && env.keychain => {
            return Check::new(
                State::Unchecked,
                format!(
                    "no {}; on macOS the CLI keeps its login in the keychain, which is not read",
                    path.display()
                ),
            );
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return missing("does not exist"),
        Err(e) => return missing(&format!("cannot be read ({})", e.kind())),
    };
    // No parse error text: it could quote the file.
    let Ok(f) = serde_json::from_str::<CredentialsFile>(&text) else {
        return missing("is not in the format expected");
    };
    let Some(o) = f.oauth else {
        return missing("has no claudeAiOauth login");
    };
    let expiry = if o.refresh_token.is_some() {
        match o.refresh_expires_at {
            Some(t) => t,
            None => {
                return Check::new(
                    State::Ok,
                    format!(
                        "{} has a refresh token with no expiry on file",
                        path.display()
                    ),
                );
            }
        }
    } else if o.access_token.is_some() {
        match o.expires_at {
            Some(t) => t,
            None => {
                return Check::new(
                    State::Ok,
                    format!("{} has a token with no expiry on file", path.display()),
                );
            }
        }
    } else {
        return missing("has no token");
    };
    let at = super::rfc3339(expiry);
    if expiry <= now_ms {
        return Check::new(
            State::Fail,
            format!(
                "the login in {} ({}) expired at {at}; {}",
                path.display(),
                env.login(),
                env.relogin()
            ),
        );
    }
    if expiry - now_ms <= warn_ms {
        return Check::new(
            State::Warn,
            format!(
                "the login in {} ({}) expires at {at}; {} before then",
                path.display(),
                env.login(),
                env.relogin()
            ),
        );
    }
    Check::new(
        State::Ok,
        format!("the login in {} is valid until {at}", path.display()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: i64 = 3_600_000;
    const NOW: i64 = 1_800_000_000_000;

    fn project(repo: &Path, cmd: &str) -> LeadProject {
        LeadProject {
            repo: repo.to_path_buf(),
            command: vec![cmd.into()],
            ..toml::from_str("repo = \"/r\"").unwrap()
        }
    }

    /// A fresh config dir, a home and a repo under a temp dir.
    fn world() -> (tempfile::TempDir, LeadEnv, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let cfg = tmp.path().join("profile");
        let repo = tmp.path().join("src").join("repo");
        for d in [&home, &cfg, &repo] {
            std::fs::create_dir_all(d).unwrap();
        }
        // The lead's tools (AB-4113) at project scope, so the global
        // config stays fresh: `claude mcp add --scope project` writes the
        // repo's `.mcp.json`, `claude plugin install --scope project` its
        // `.claude/settings.json`.
        tools_for_repo(&repo, LEAD_MCP_SERVERS);
        let env = LeadEnv {
            config_dir: Some(cfg),
            home: Some(home),
            oauth_token: false,
            keychain: false,
        };
        let repo = std::fs::canonicalize(repo).unwrap();
        (tmp, env, repo)
    }

    /// `servers` in `repo/.mcp.json` and the plugin in the repo's settings.
    fn tools_for_repo(repo: &Path, servers: &[&str]) {
        let defs: Map<String, Value> = servers
            .iter()
            .map(|s| (s.to_string(), serde_json::json!({"command": "c"})))
            .collect();
        std::fs::write(
            repo.join(".mcp.json"),
            serde_json::json!({ "mcpServers": defs }).to_string(),
        )
        .unwrap();
        std::fs::create_dir_all(repo.join(".claude")).unwrap();
        std::fs::write(
            repo.join(".claude/settings.json"),
            r#"{"enabledPlugins":{"autobahn-skills@autobahn":true}}"#,
        )
        .unwrap();
    }

    fn ok() -> Check {
        Check::new(State::Ok, "fine")
    }

    /// What Claude Code 2.1.358 records for a folder trusted by hand at its
    /// trust dialog, cut to the fields the trust check reads; the other
    /// fields of the entry (allowedTools, lastSessionId and the like) are
    /// the CLI's own and not needed for the dialog to stay away.
    fn interactively_trusted(repo: &Path) -> Value {
        serde_json::json!({
            "projects": { repo.to_str().unwrap(): { "hasTrustDialogAccepted": true } }
        })
    }

    #[test]
    fn trust_absent_is_seeded_as_an_interactively_trusted_repo_has_it() {
        let (_tmp, env, repo) = world();
        let file = env.global_config().unwrap();
        assert_eq!(file, env.config_dir.as_ref().unwrap().join(".claude.json"));
        assert!(!file.exists());
        let p = project(&repo, "claude");

        // Report only: absent, not written.
        let o = evaluate(&p, &env, &ok(), false);
        assert_eq!(o.trust.state, State::Warn, "{:?}", o.trust);
        assert!(!file.exists());

        let o = evaluate(&p, &env, &ok(), true);
        assert_eq!(o.trust.state, State::Seeded, "{:?}", o.trust);
        assert_eq!(o.blocking(), None);
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(v["projects"], interactively_trusted(&repo)["projects"]);

        // Seeded once: the next preflight finds it.
        let o = evaluate(&p, &env, &ok(), true);
        assert_eq!(o.trust.state, State::Ok, "{:?}", o.trust);
    }

    #[test]
    fn seeding_keeps_the_rest_of_the_config_and_its_mode() {
        let (_tmp, env, repo) = world();
        let file = env.global_config().unwrap();
        std::fs::write(
            &file,
            r#"{"numStartups": 3, "projects": {"/elsewhere": {"hasTrustDialogAccepted": false, "allowedTools": []}}}"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let c = trust(&file, &repo, env.home.as_deref(), true);
        assert_eq!(c.state, State::Seeded, "{c:?}");
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(v["numStartups"], 3);
        assert_eq!(v["projects"]["/elsewhere"]["hasTrustDialogAccepted"], false);
        assert_eq!(
            v["projects"][repo.to_str().unwrap()]["hasTrustDialogAccepted"],
            true
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn a_trusted_parent_counts_and_home_does_not() {
        let (_tmp, env, repo) = world();
        let file = env.global_config().unwrap();
        let parent = repo.parent().unwrap().to_str().unwrap().to_string();
        std::fs::write(
            &file,
            serde_json::json!({"projects": {parent: {"hasTrustDialogAccepted": true}}}).to_string(),
        )
        .unwrap();
        let c = trust(&file, &repo, env.home.as_deref(), true);
        assert_eq!(c.state, State::Ok, "{c:?}");

        let home = env.home.clone().unwrap();
        let c = trust(&file, &home, Some(&home), true);
        assert_eq!(c.state, State::Fail, "{c:?}");
    }

    #[test]
    fn an_unrecognized_trust_record_fails_without_writing() {
        let (_tmp, env, repo) = world();
        let file = env.global_config().unwrap();
        for text in [
            "not json at all",
            r#"["a list"]"#,
            r#"{"projects": []}"#,
            &format!(
                r#"{{"projects": {{"{}": {{"hasTrustDialogAccepted": "yes"}}}}}}"#,
                repo.display()
            ),
        ] {
            std::fs::write(&file, text).unwrap();
            let c = trust(&file, &repo, env.home.as_deref(), true);
            assert_eq!(c.state, State::Fail, "{text}: {c:?}");
            assert!(c.detail.contains(CHECKED_CLI_VERSION), "{c:?}");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
        }
    }

    /// What Claude Code 2.1.358 wrote to the global config of a fresh
    /// profile when its first-run prompts were answered by hand, cut to the
    /// keys that settle them: the diff of the config before and after "No,
    /// keep browser tools off" at "Claude in Chrome extension detected" is
    /// `claudeInChromeDefaultEnabled: false` (with `numStartups` and the
    /// project's session stats), and the theme picker shows until
    /// `hasCompletedOnboarding` is true.
    fn answered_by_hand() -> Value {
        serde_json::json!({
            "hasCompletedOnboarding": true,
            "claudeInChromeDefaultEnabled": false,
        })
    }

    #[test]
    fn a_fresh_profile_gets_the_first_run_answers_and_the_trust_record() {
        let (_tmp, env, repo) = world();
        let file = env.global_config().unwrap();
        assert!(!file.exists(), "a fresh profile has no config");
        let p = project(&repo, "claude");

        // Report only: named, not written.
        let o = evaluate(&p, &env, &ok(), false);
        assert_eq!(o.first_run.state, State::Warn, "{:?}", o.first_run);
        assert!(
            o.first_run
                .detail
                .contains("claudeInChromeDefaultEnabled = false")
        );
        assert!(
            o.first_run
                .detail
                .contains("Claude in Chrome extension detected")
        );
        assert!(!file.exists());

        let o = evaluate(&p, &env, &ok(), true);
        assert_eq!(o.first_run.state, State::Seeded, "{:?}", o.first_run);
        assert_eq!(o.trust.state, State::Seeded, "{:?}", o.trust);
        assert_eq!(o.blocking(), None);
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        let mut want = answered_by_hand();
        want["projects"] = interactively_trusted(&repo)["projects"].clone();
        assert_eq!(v, want);

        // Every documented key is seeded, and the next preflight finds them.
        for k in FIRST_RUN_KEYS {
            assert_eq!(v[k.key], Value::Bool(k.seed), "{}", k.key);
        }
        let o = evaluate(&p, &env, &ok(), true);
        assert_eq!(o.first_run.state, State::Ok, "{:?}", o.first_run);
        assert_eq!(o.trust.state, State::Ok, "{:?}", o.trust);
    }

    #[test]
    fn the_owners_own_answers_are_kept_and_the_rest_of_the_config_too() {
        let (_tmp, env, _repo) = world();
        let file = env.global_config().unwrap();
        // Browser tools turned on by the owner: kept. Onboarding not done:
        // the theme picker would show, so it is seeded.
        std::fs::write(
            &file,
            r#"{"numStartups": 7, "claudeInChromeDefaultEnabled": true, "hasCompletedOnboarding": false}"#,
        )
        .unwrap();
        let c = first_run(&file, true);
        assert_eq!(c.state, State::Seeded, "{c:?}");
        assert!(!c.detail.contains("claudeInChrome"), "{c:?}");
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(v["numStartups"], 7);
        assert_eq!(v["claudeInChromeDefaultEnabled"], true);
        assert_eq!(v["hasCompletedOnboarding"], true);

        // Settled: nothing is written.
        let before = std::fs::read_to_string(&file).unwrap();
        assert_eq!(first_run(&file, true).state, State::Ok);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
    }

    #[test]
    fn an_unrecognized_first_run_key_fails_without_writing() {
        let (_tmp, env, _repo) = world();
        let file = env.global_config().unwrap();
        for text in [
            "not json",
            r#"["a list"]"#,
            r#"{"hasCompletedOnboarding": "yes"}"#,
            r#"{"claudeInChromeDefaultEnabled": 0}"#,
        ] {
            std::fs::write(&file, text).unwrap();
            let c = first_run(&file, true);
            assert_eq!(c.state, State::Fail, "{text}: {c:?}");
            assert!(c.detail.contains(CHECKED_CLI_VERSION), "{c:?}");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
        }
    }

    /// The bottom of the screen at each first-run dialog of Claude Code
    /// 2.1.358, captured from `tmux capture-pane` of a session started in a
    /// fresh profile.
    const THEME_PICKER: &str = "\
 Let's get started.
 Choose the text style that looks best with your terminal
 To change this later, run /theme
 ❯ ✔ Auto (match terminal)
     Dark mode
     Light mode
  1  function greet() {
  2 -  console.log(\"Hello, World!\");
  2 +  console.log(\"Hello, Claude!\");
  3  }
 ↑/↓ to navigate · enter to continue · ctrl+t to disable highlighting
";
    const TRUST_DIALOG: &str = "\
 Trust this folder?
 /tmp/repo
 Files here can run code without asking. Learn more
 ❯ No, exit
   Yes, I trust this folder
 enter to confirm · esc to cancel
";
    const CHROME_DIALOG: &str = "\
  Claude in Chrome extension detected
  Claude will use your Chrome browser by default — navigating sites, filling forms, and capturing screenshots in your
  existing session.
  This session is in Auto mode, which checks routine browser actions — you are only prompted when it is unsure. Turn
  browser tools off for future sessions with /chrome.
  ❯ No, keep browser tools off
    Yes, use my browser
  enter to confirm · esc to keep browser tools off
";
    const LOGIN_METHOD: &str = "\
 Claude Code can be used with your Claude subscription or billed based on API usage through your Console account.
 Select login method:
 ❯ 1. Claude account with subscription · Individual, Team, or Enterprise
   2. Anthropic Console account · API usage billing
   3. 3rd-party platform · Bedrock, Microsoft Foundry, Google Vertex AI
";
    /// A session past its dialogs, at its own prompt.
    const AT_ITS_PROMPT: &str = "\
 ▐▛███▛█   Claude Code v2.1.358
▝▜██████▀  Opus 5.6 · Claude Max
 ▝▝   ▝▝   /tmp/repo
────────────────────────────────────────
❯ 
────────────────────────────────────────
  ⏵⏵ auto mode on (shift+tab to cycle) · ← for agents      ◐ medium · /effort
";

    #[test]
    fn a_first_run_dialog_is_told_from_the_leads_own_prompt() {
        for s in [THEME_PICKER, TRUST_DIALOG, CHROME_DIALOG, LOGIN_METHOD] {
            assert!(stopped_at_prompt(&Cli::Claude, s), "{s}");
            assert!(!stopped_at_prompt(&Cli::Other("pi".into()), s));
        }
        assert!(!stopped_at_prompt(&Cli::Claude, AT_ITS_PROMPT));
        assert!(!stopped_at_prompt(&Cli::Claude, ""));
        // A dialog's footer scrolled far up is not the screen now.
        let old = format!("{TRUST_DIALOG}{}", "output line\n".repeat(20));
        assert!(!stopped_at_prompt(&Cli::Claude, &old));
    }

    fn write_creds(env: &LeadEnv, access_exp: i64, refresh_exp: Option<i64>) -> PathBuf {
        let p = env.config_dir.as_ref().unwrap().join(".credentials.json");
        let mut o = serde_json::json!({
            "accessToken": "secret-access-value",
            "expiresAt": access_exp,
        });
        if let Some(r) = refresh_exp {
            o["refreshToken"] = "secret-refresh-value".into();
            o["refreshTokenExpiresAt"] = r.into();
        }
        std::fs::write(&p, serde_json::json!({ "claudeAiOauth": o }).to_string()).unwrap();
        p
    }

    fn creds(env: &LeadEnv, now: i64) -> Check {
        let path = env.credentials(None);
        credentials(env, path.as_deref(), now, 48 * HOUR)
    }

    #[test]
    fn credentials_missing_expired_near_and_valid() {
        let (_tmp, env, _repo) = world();
        let c = creds(&env, NOW);
        assert_eq!(c.state, State::Fail, "{c:?}");
        assert!(c.detail.contains("does not exist") && c.detail.contains("claude auth login"));

        // A refresh token expired: the login is gone.
        write_creds(&env, NOW + HOUR, Some(NOW - 1));
        let c = creds(&env, NOW);
        assert_eq!(c.state, State::Fail, "{c:?}");
        assert!(c.detail.contains("expired"), "{c:?}");

        // Within the warning.
        write_creds(&env, NOW + HOUR, Some(NOW + 24 * HOUR));
        assert_eq!(creds(&env, NOW).state, State::Warn);

        // Valid; an expired access token with a live refresh token is fine,
        // since the CLI refreshes it.
        write_creds(&env, NOW - HOUR, Some(NOW + 30 * 24 * HOUR));
        let c = creds(&env, NOW);
        assert_eq!(c.state, State::Ok, "{c:?}");

        // No refresh token: the access token's expiry is the login's.
        write_creds(&env, NOW - 1, None);
        assert_eq!(creds(&env, NOW).state, State::Fail);
    }

    #[test]
    fn credentials_never_report_a_token() {
        let (_tmp, env, _repo) = world();
        for (a, r) in [
            (NOW - 1, None),
            (NOW + HOUR, Some(NOW + HOUR)),
            (NOW, Some(NOW)),
        ] {
            write_creds(&env, a, r);
            let c = creds(&env, NOW);
            assert!(!c.detail.contains("secret"), "{c:?}");
        }
        // A token where the expiry should be: the parse error would quote
        // it; the report does not.
        let p = env.config_dir.as_ref().unwrap().join(".credentials.json");
        std::fs::write(
            &p,
            r#"{"claudeAiOauth": {"accessToken": "x", "expiresAt": "secret-in-the-wrong-place"}}"#,
        )
        .unwrap();
        let c = creds(&env, NOW);
        assert_eq!(c.state, State::Fail);
        assert!(!c.detail.contains("secret"), "{c:?}");
    }

    #[test]
    fn an_env_token_or_the_keychain_is_not_checked() {
        let (_tmp, mut env, _repo) = world();
        env.keychain = true;
        assert_eq!(creds(&env, NOW).state, State::Unchecked);
        env.keychain = false;
        env.oauth_token = true;
        assert_eq!(creds(&env, NOW).state, State::Unchecked);
    }

    #[test]
    fn another_cli_is_not_checked_and_blocks_nothing() {
        let (_tmp, env, repo) = world();
        let fail = Check::new(State::Fail, "expired");
        let o = evaluate(&project(&repo, "pi"), &env, &fail, true);
        assert_eq!(o.cli, Cli::Other("pi".into()));
        assert_eq!(o.blocking(), None);
        assert!(o.lines().iter().all(|l| l.contains("not checked")), "{o:?}");
        assert!(!env.global_config().unwrap().exists());
        assert!(launch_env(&o.cli).is_empty());

        let o = evaluate(&project(&repo, "/usr/local/bin/claude"), &env, &fail, true);
        assert_eq!(o.cli, Cli::Claude);
        assert!(o.blocking().unwrap().contains("credentials: expired"));
    }

    #[test]
    fn the_claude_launch_env_pins_the_updater_off() {
        assert_eq!(
            launch_env(&Cli::Claude),
            [("DISABLE_AUTOUPDATER".to_string(), "1".to_string())]
        );
    }
}

#[cfg(test)]
mod tools_tests {
    //! AB-4113: the lead-tools check and the default profile. The shapes
    //! are those Claude Code 2.1.358 wrote under a scratch HOME on
    //! 2026-12-29 for `claude mcp add --scope user|local|project` and
    //! `claude plugin install autobahn-skills@autobahn`.
    use super::*;

    const SECRET: &str = "fake-secret-in-a-definition";

    struct W {
        _tmp: tempfile::TempDir,
        home: PathBuf,
        repo: PathBuf,
    }

    fn w() -> W {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        let repo = std::fs::canonicalize(repo).unwrap();
        W {
            _tmp: tmp,
            home,
            repo,
        }
    }

    fn env(home: &Path, config_dir: Option<PathBuf>) -> LeadEnv {
        LeadEnv {
            config_dir,
            home: Some(home.to_path_buf()),
            oauth_token: false,
            keychain: false,
        }
    }

    fn project(repo: &Path, command: &[&str]) -> LeadProject {
        LeadProject {
            repo: repo.to_path_buf(),
            command: command.iter().map(|s| s.to_string()).collect(),
            ..toml::from_str("repo = \"/r\"").unwrap()
        }
    }

    fn def() -> Value {
        serde_json::json!({"type": "http", "url": "http://127.0.0.1:1/mcp",
            "headers": {"Authorization": format!("Bearer {SECRET}")}})
    }

    fn plugin(file: &Path, key: &str, on: bool) {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(
            file,
            serde_json::json!({"enabledPlugins": {key: on}, "env": {"T": SECRET}}).to_string(),
        )
        .unwrap();
    }

    #[test]
    fn user_scope_servers_of_the_default_login_are_in_home_dot_claude_json() {
        let w = w();
        let e = env(&w.home, None);
        assert_eq!(e.global_config(), Some(w.home.join(".claude.json")));
        std::fs::write(
            w.home.join(".claude.json"),
            serde_json::json!({"mcpServers": {"autobahn": def(), "autobahn-client": def()},
                "oauthAccount": {"emailAddress": SECRET}})
            .to_string(),
        )
        .unwrap();
        plugin(
            &w.home.join(".claude/settings.json"),
            "autobahn-skills@autobahn",
            true,
        );
        let c = tools(&project(&w.repo, &["claude"]), &e);
        assert_eq!(c.state, State::Ok, "{c:?}");
        assert!(c.detail.contains("the default login"), "{c:?}");
        assert!(!c.detail.contains(SECRET));

        // The same servers seen from CLAUDE_CONFIG_DIR=~/.claude are not
        // there: that profile's global config is ~/.claude/.claude.json.
        let set = env(&w.home, Some(w.home.join(".claude")));
        let c = tools(&project(&w.repo, &["claude"]), &set);
        assert_eq!(c.state, State::Fail, "{c:?}");
        let file = w.home.join(".claude/.claude.json").display().to_string();
        assert!(c.detail.contains(&file), "{c:?}");
        assert!(
            c.detail
                .contains("no MCP server autobahn or autobahn-client"),
            "{c:?}"
        );
        assert!(c.detail.contains("CLAUDE_CONFIG_DIR="), "{c:?}");
        assert!(!c.detail.contains(SECRET), "{c:?}");
    }

    #[test]
    fn local_scope_and_project_scope_servers_count() {
        let w = w();
        let e = env(&w.home, None);
        plugin(
            &w.home.join(".claude/settings.json"),
            "autobahn-skills@autobahn",
            true,
        );
        // autobahn at local scope, autobahn-client in .mcp.json.
        let mut projects = Map::new();
        projects.insert(
            w.repo.to_str().unwrap().into(),
            serde_json::json!({"mcpServers": {"autobahn": def()}, "hasTrustDialogAccepted": true}),
        );
        std::fs::write(
            w.home.join(".claude.json"),
            serde_json::json!({ "projects": projects }).to_string(),
        )
        .unwrap();
        let p = project(&w.repo, &["claude"]);
        let c = tools(&p, &e);
        assert_eq!(c.state, State::Fail, "{c:?}");
        assert!(c.detail.contains("no MCP server autobahn-client "), "{c:?}");
        std::fs::write(
            w.repo.join(".mcp.json"),
            serde_json::json!({"mcpServers": {"autobahn-client": def()}}).to_string(),
        )
        .unwrap();
        let c = tools(&p, &e);
        assert_eq!(c.state, State::Ok, "{c:?}");
    }

    #[test]
    fn the_plugin_must_be_enabled_and_a_command_may_bring_its_own() {
        let w = w();
        let e = env(&w.home, None);
        std::fs::write(
            w.home.join(".claude.json"),
            serde_json::json!({"mcpServers": {"autobahn": def(), "autobahn-client": def()}})
                .to_string(),
        )
        .unwrap();
        let settings = w.home.join(".claude/settings.json");
        let p = project(&w.repo, &["claude"]);
        let c = tools(&p, &e);
        assert_eq!(c.state, State::Fail, "{c:?}");
        assert!(
            c.detail.contains(&settings.display().to_string())
                && c.detail.contains("enables no plugin autobahn-skills"),
            "{c:?}"
        );
        plugin(&settings, "autobahn-skills@autobahn", false);
        assert_eq!(tools(&p, &e).state, State::Fail);
        // The plugin's own name counts too.
        plugin(&settings, "au@elsewhere", true);
        assert_eq!(tools(&p, &e).state, State::Ok);
        plugin(&settings, "other@autobahn", true);
        assert_eq!(tools(&p, &e).state, State::Fail);
        // Enabled for the repo only.
        plugin(
            &w.repo.join(".claude/settings.local.json"),
            "autobahn-skills@autobahn",
            true,
        );
        assert_eq!(tools(&p, &e).state, State::Ok);
        std::fs::remove_file(w.repo.join(".claude/settings.local.json")).unwrap();
        // A command bringing its own plugins and servers is not checked for
        // them.
        std::fs::remove_file(w.home.join(".claude.json")).unwrap();
        let own = project(
            &w.repo,
            &["claude", "--plugin-dir", "/p", "--mcp-config=/m.json"],
        );
        assert_eq!(tools(&own, &e).state, State::Ok, "{:?}", tools(&own, &e));
    }

    #[test]
    fn a_config_not_in_the_form_expected_fails_without_quoting_it() {
        let w = w();
        let e = env(&w.home, None);
        std::fs::write(
            w.home.join(".claude.json"),
            format!(r#"{{"mcpServers": ["{SECRET}"]}}"#),
        )
        .unwrap();
        plugin(
            &w.home.join(".claude/settings.json"),
            "autobahn-skills@autobahn",
            true,
        );
        let c = tools(&project(&w.repo, &["claude"]), &e);
        assert_eq!(c.state, State::Fail, "{c:?}");
        assert!(c.detail.contains("is not in the format expected"), "{c:?}");
        assert!(!c.detail.contains(SECRET), "{c:?}");
    }

    #[test]
    fn the_default_profile_is_told_apart_from_another() {
        let w = w();
        let h = Some(w.home.as_path());
        for d in [
            w.home.join(".claude"),
            w.home.join(".claude/"),
            w.home.join(".claude/."),
        ] {
            assert!(is_default_profile(&d, h), "{}", d.display());
        }
        assert!(!is_default_profile(&w.home.join(".claude-work"), h));
        assert!(!is_default_profile(&w.home.join(".claude"), None));
        // A symlink to it is it.
        let link = w.home.join("link");
        std::os::unix::fs::symlink(w.home.join(".claude"), &link).unwrap();
        assert!(is_default_profile(&link, h));
        // A home that does not exist compares by its path.
        let ghost = Path::new("/no/such/home");
        assert!(is_default_profile(&ghost.join(".claude"), Some(ghost)));
    }

    #[test]
    fn truncated_repo_files_do_not_block_when_tools_are_elsewhere() {
        let w = w();
        let e = env(&w.home, None);
        let global = w.home.join(".claude.json");
        let settings = w.home.join(".claude/settings.json");
        std::fs::write(
            &global,
            serde_json::json!({"mcpServers": {"autobahn": def(), "autobahn-client": def()}})
                .to_string(),
        )
        .unwrap();
        plugin(&settings, "autobahn-skills@autobahn", true);
        let mcp_json = w.repo.join(".mcp.json");
        let local_settings = w.repo.join(".claude/settings.local.json");
        std::fs::create_dir_all(local_settings.parent().unwrap()).unwrap();
        std::fs::write(&mcp_json, format!(r#"{{"{SECRET}""#)).unwrap();
        std::fs::write(&local_settings, "").unwrap();
        let p = project(&w.repo, &["claude"]);
        let c = tools(&p, &e);
        assert_eq!(c.state, State::Ok, "{c:?}");
        assert!(!c.detail.contains(SECRET), "{c:?}");

        // Without user-scope servers, the bad .mcp.json error is reported.
        std::fs::remove_file(&global).unwrap();
        let c = tools(&p, &e);
        assert_eq!(c.state, State::Fail, "{c:?}");
        assert!(
            c.detail.contains(&mcp_json.display().to_string())
                && c.detail.contains("is not in the format expected"),
            "{c:?}"
        );
        assert!(!c.detail.contains(SECRET), "{c:?}");

        // Restore servers and remove user settings: the bad local settings
        // error is reported.
        std::fs::write(
            &global,
            serde_json::json!({"mcpServers": {"autobahn": def(), "autobahn-client": def()}})
                .to_string(),
        )
        .unwrap();
        std::fs::remove_file(&settings).unwrap();
        let c = tools(&p, &e);
        assert_eq!(c.state, State::Fail, "{c:?}");
        assert!(
            c.detail.contains(&local_settings.display().to_string())
                && c.detail.contains("is not in the format expected"),
            "{c:?}"
        );
        assert!(!c.detail.contains(SECRET), "{c:?}");
    }

    #[test]
    fn null_project_entry_does_not_fail_global_config() {
        let w = w();
        let e = env(&w.home, None);
        let mut projects = Map::new();
        projects.insert(w.repo.to_str().unwrap().into(), Value::Null);
        projects.insert("/other".into(), Value::Null);
        std::fs::write(
            w.home.join(".claude.json"),
            serde_json::json!({
                "mcpServers": {"autobahn": def(), "autobahn-client": def()},
                "projects": projects,
            })
            .to_string(),
        )
        .unwrap();
        plugin(
            &w.home.join(".claude/settings.json"),
            "autobahn-skills@autobahn",
            true,
        );
        let c = tools(&project(&w.repo, &["claude"]), &e);
        assert_eq!(c.state, State::Ok, "{c:?}");
        assert!(!c.detail.contains(SECRET), "{c:?}");
    }

    #[test]
    fn worktree_reads_main_checkout_servers_and_parent_mcp_json() {
        let w = w();
        let e = env(&w.home, None);
        let main = w.home.join("main");
        let gitdir = main.join(".git/worktrees/wt");
        let parent = w.home.join("parent");
        let wt = parent.join("wt");
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(gitdir.join("commondir"), "../..\n").unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        let main_canon = std::fs::canonicalize(&main).unwrap();
        let mut projects = Map::new();
        projects.insert(
            main_canon.to_str().unwrap().into(),
            serde_json::json!({"mcpServers": {"autobahn": def()}}),
        );
        std::fs::write(
            w.home.join(".claude.json"),
            serde_json::json!({ "projects": projects }).to_string(),
        )
        .unwrap();
        std::fs::write(
            parent.join(".mcp.json"),
            serde_json::json!({"mcpServers": {"autobahn-client": def()}}).to_string(),
        )
        .unwrap();
        plugin(
            &w.home.join(".claude/settings.json"),
            "autobahn-skills@autobahn",
            true,
        );
        let c = tools(&project(&wt, &["claude"]), &e);
        assert_eq!(c.state, State::Ok, "{c:?}");
        assert!(!c.detail.contains(SECRET), "{c:?}");
    }

    #[test]
    fn disabled_servers_and_repo_plugin_false_fail() {
        let w = w();
        let e = env(&w.home, None);
        let global = w.home.join(".claude.json");
        let mut projects = Map::new();
        projects.insert(
            w.repo.to_str().unwrap().into(),
            serde_json::json!({"disabledMcpServers": ["autobahn-client"]}),
        );
        std::fs::write(
            &global,
            serde_json::json!({
                "mcpServers": {"autobahn": def(), "autobahn-client": def()},
                "projects": projects,
            })
            .to_string(),
        )
        .unwrap();
        plugin(
            &w.home.join(".claude/settings.json"),
            "autobahn-skills@autobahn",
            true,
        );
        let p = project(&w.repo, &["claude"]);
        let c = tools(&p, &e);
        assert_eq!(c.state, State::Fail, "{c:?}");
        assert!(c.detail.contains("no MCP server autobahn-client "), "{c:?}");
        assert!(!c.detail.contains(SECRET), "{c:?}");

        // Without disabledMcpServers, both tools are ok until repo settings
        // turn the plugin off.
        std::fs::write(
            &global,
            serde_json::json!({
                "mcpServers": {"autobahn": def(), "autobahn-client": def()},
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(tools(&p, &e).state, State::Ok);
        plugin(
            &w.repo.join(".claude/settings.local.json"),
            "autobahn-skills@autobahn",
            false,
        );
        let c = tools(&p, &e);
        assert_eq!(c.state, State::Fail, "{c:?}");
        assert!(
            c.detail.contains("enables no plugin autobahn-skills"),
            "{c:?}"
        );
        assert!(!c.detail.contains(SECRET), "{c:?}");
    }
}
