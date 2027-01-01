//! The person's local configuration: which headless workers exist, how
//! each is billed, and whether it may run headless at all.
//!
//! ```toml
//! # ~/.config/autobahn/client.toml
//! server = "http://127.0.0.1:7400"
//!
//! [workers.pi-local]
//! agent = "pi"
//! model = "qwen3-coder"
//! billing = "local"
//! headless = true
//! command = ["pi", "-p", "--no-skills", "--no-extensions", "--no-mcp", "--no-prompt-templates", "--no-context-files", "--session-dir", "{trajectory_dir}", "--model", "{model}", "{prompt}"]
//! trajectory_format = "pi-session-jsonl"
//! token_env = "AUTOBAHN_TOKEN_PI_LOCAL"
//! notes = "Small edits and test scaffolding. Weak at multi-file refactors."
//!
//! [workers.claude]
//! agent = "claude-code"
//! model = "claude-sonnet-5-5"
//! billing = "subscription"
//! headless = true
//! command = ["claude", "-p", "--output-format", "stream-json", "--verbose", "--model", "{model}", "{prompt}"]
//! trajectory_format = "claude-stream-json"
//! trajectory_stdout = true
//! token_env = "AUTOBAHN_TOKEN_CLAUDE_WORKER"
//!
//! [workers.agy]
//! agent = "antigravity"
//! model = "gemini-4-hydrogen-high"
//! billing = "subscription"
//! headless = true
//! command = ["agy", "--dangerously-skip-permissions", "--disable-slash-commands", "--settings", '{"permissions":{"deny":["mcp(autobahn/*)","mcp(autobahn-client/*)"]}}', "--output-format", "stream-json", "--model", "{model}", "-p", "{prompt}"]
//! trajectory_format = "antigravity-stream-json"
//! trajectory_stdout = true
//! token_env = "AUTOBAHN_TOKEN_AGY_WORKER"
//! ```

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

/// Environment variables that switch an agent CLI to per-token API billing
/// or to a different provider. Never passed to a worker unless its billing
/// is `api`. (Claude Code uses `ANTHROPIC_API_KEY` ahead of a subscription
/// login in `-p` mode without asking.)
pub const BILLING_ENV_VARS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "AWS_BEARER_TOKEN_BEDROCK",
    "OPENAI_API_KEY",
    "CODEX_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
];

/// Whether an environment variable can route an agent CLI to per-token
/// billing or another provider: the names above, anything ending in
/// `_API_KEY`, cloud credentials (`AWS_*`, `GOOGLE_APPLICATION_CREDENTIALS`,
/// `AZURE_*`), and endpoint overrides (`*_BASE_URL`). The list cannot be
/// complete; it errs toward dropping a variable.
pub fn is_billing_var(name: &str) -> bool {
    BILLING_ENV_VARS.contains(&name)
        || name.ends_with("_API_KEY")
        || name.ends_with("_BASE_URL")
        || name.ends_with("_AUTH_TOKEN")
        || name.starts_with("AWS_")
        || name.starts_with("AZURE_")
        || name.starts_with("ANTHROPIC_")
        || name.starts_with("CLAUDE_CODE_USE_")
        || name == "GOOGLE_APPLICATION_CREDENTIALS"
        || name == "GOOGLE_GENAI_USE_VERTEXAI"
        || name == "OPENROUTER_API_KEY"
}

/// Arguments known to force API billing on a subscription-billed CLI.
/// `claude --bare` skips the OAuth login and requires an API key.
const API_BILLING_ARGS: &[&str] = &["--bare"];

/// `max_minutes` when unset.
pub const DEFAULT_MAX_MINUTES: u64 = 240;
/// `idle_timeout_minutes` when unset.
pub const DEFAULT_IDLE_MINUTES: u64 = 20;

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// autobahn-server base URL. The command line and AUTOBAHN_URL win.
    pub server: Option<String>,
    /// Allow workers with `billing = "api"`. Off by default.
    #[serde(default)]
    pub allow_api_billing: bool,
    /// Free text from the user on how to choose a worker. Shown to a
    /// non-worker session in the MCP instructions.
    pub dispatch_policy: Option<String>,
    #[serde(default)]
    pub workers: BTreeMap<String, WorkerConfig>,
    /// The factory roles a job can be dispatched with, by role name
    /// (docs/design.md, "Tokens and authorization by role"). A client.toml
    /// with this table is refused by clients from before it was added.
    #[serde(default)]
    pub roles: BTreeMap<String, RoleConfig>,
    /// How long job directories are kept (docs/design.md, "Job
    /// directories"). A client.toml with this table is refused by clients
    /// from before it was added.
    #[serde(default)]
    pub gc: GcConfig,
    /// The maintainer's sweep (`autobahn-client maintain`; docs/design.md,
    /// "Maintainer"). A client.toml with this table is refused by clients
    /// from before it was added.
    #[serde(default)]
    pub maintain: MaintainConfig,
    /// Resuming parked experiment tasks (`autobahn-client resume` and the
    /// MCP client's loop; docs/design.md, "Experiments"). A client.toml with
    /// this table is refused by clients from before it was added.
    #[serde(default)]
    pub resume: ResumeConfig,
    /// The inference gateway whose URL and token a `gateway = true` worker
    /// gets (docs/inference-gateway.md, A2). A client.toml with this table is
    /// refused by clients from before it was added.
    #[serde(default)]
    pub gateway: GatewayConfig,
    /// Where a dispatched job may push other than its remote's fetch URL
    /// (docs/design.md, "Push target"). A client.toml with this table is
    /// refused by clients from before it was added.
    #[serde(default)]
    pub push: PushConfig,
    /// Which of a job's processes are left running, and which are stopped
    /// as inference engines while it runs (docs/design.md, "Ending a job's
    /// processes"). A client.toml with this table is refused by clients from
    /// before it was added.
    #[serde(default)]
    pub sweep: SweepConfig,
    /// Review tiers (`review_tier`; docs/design.md, "Review tiers"). A
    /// client.toml with this table is refused by clients from before it was
    /// added.
    #[serde(default)]
    pub review: ReviewConfig,
    /// Shared memory settings (`memory-pending`, `memory-approve`,
    /// `memory-verify`, and delivery in `pickup` and `dispatch`;
    /// `docs/memory.md`, Sections 3, 6 and 10). Delivery is off by default
    /// until Stage 1 passes and Stage 2 is in place. A client.toml with this
    /// table is refused by clients from before it was added.
    #[serde(default)]
    pub memory: MemoryConfig,
    /// The names a worker's agent registers the autobahn MCP servers under.
    /// The results of their tools are the source `server` in an attempt's
    /// `sibling_refs` (docs/design.md, "Attempts are not independent").
    /// Default `["autobahn", "autobahn-client"]`. `autobahn_mcp_servers` in
    /// a worker's table replaces it for that worker. A client.toml with
    /// this key is refused by clients from before it was added.
    pub autobahn_mcp_servers: Option<Vec<String>>,
    /// Running workers under the Seatbelt profile (docs/design.md, "Worker
    /// isolation"; AB-87). Off by default. A client.toml with this table is
    /// refused by clients from before it was added.
    #[serde(default)]
    pub isolation: IsolationConfig,
    /// Lead sessions the client service launches and manages in tmux
    /// (docs/design.md, "Lead sessions in tmux"). Off by default. A
    /// client.toml with this table is refused by clients from before it was
    /// added.
    #[serde(default)]
    pub leads: LeadsConfig,
    /// Agent subscriptions whose weekly quota automatic work shares with
    /// the owner (docs/design.md, "The automatic-work budget"; AB-2514). A
    /// client.toml with this table is refused by clients from before it was
    /// added.
    #[serde(default)]
    pub subscriptions: BTreeMap<String, SubscriptionConfig>,
    /// Bounded agent load on this host (docs/design.md, "The host gate";
    /// AB-4231): the admission gates for lead launches and dispatches, and
    /// the memory bounds of lead and job scopes. A client.toml with this
    /// table is refused by clients from before it was added.
    #[serde(default)]
    pub host: HostConfig,
}

/// `[subscriptions.<name>] automatic_share` when unset.
pub const DEFAULT_AUTOMATIC_SHARE: f64 = 0.5;
/// `[subscriptions.<name>] burn_window_hours` when unset.
pub const DEFAULT_BURN_WINDOW_HOURS: f64 = 12.0;
/// `[subscriptions.<name>] burn_share` when unset.
pub const DEFAULT_BURN_SHARE: f64 = 1.0;

/// `[subscriptions.<name>] pacing`: how the automatic share accrues over
/// the weekly window (AB-3628).
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Pacing {
    /// The allowed share grows with the window's elapsed fraction:
    /// `automatic_share` × elapsed, reaching the full share at the reset.
    #[default]
    Linear,
    /// The full share is allowed from the window's start (AB-2514's flat
    /// threshold).
    None,
}

/// One `[subscriptions.<name>]` table: an agent subscription whose weekly
/// quota automatic work must share with the owner's interactive use
/// (AB-2514). A `billing = "subscription"` worker names its entry with
/// `subscription = "<name>"`, and `[leads]` names the one its lead
/// sessions bill. At or past the share, the leads loop stops launching and
/// every dispatch of a worker on the subscription carries a warning;
/// nothing running is stopped.
///
/// ```toml
/// [subscriptions.anthropic]
/// automatic_share = 0.5
/// pacing = "linear"
/// burn_window_hours = 12
/// burn_share = 1.0
/// ```
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SubscriptionConfig {
    /// The vendor whose CLI this subscription signs in: `"claude"`,
    /// `"agy"`, or another CLI's program name, as the first word of a
    /// `[leads.projects]` command names it. Lead-launch routing (AB-3041)
    /// picks a subscription with an explicit `vendor` only for a lead
    /// command of that vendor, so one vendor's spent quota never pauses
    /// another's leads; an entry without it applies to every lead command,
    /// as the singular `[leads] subscription` always does. Unset reads as
    /// `"claude"` for the profile variable and the usage reading. Only
    /// claude has a usage reader: a subscription of another vendor must set
    /// `automatic_share` to 1 (never gated) or 0 (paused), and never reads
    /// a Claude login.
    pub vendor: Option<String>,
    /// The CLI profile directory of this subscription's login, which a lead
    /// launched under it runs with (`CLAUDE_CONFIG_DIR` for a claude lead;
    /// `profile_env` names the variable for another vendor). A leading `~/`
    /// expands against HOME. Required on every entry of `[leads]
    /// subscriptions` when more than one is listed, since the launch selects
    /// the login by it (AB-3041). When `credentials` is unset, the usage
    /// token is read from `<profile>/.credentials.json`. `~/.claude` (the
    /// CLI's default directory, however written) is the default login: a
    /// claude lead under it runs with `CLAUDE_CONFIG_DIR` unset, since set
    /// to `~/.claude` the CLI reads `~/.claude/.claude.json` instead of
    /// `~/.claude.json` (AB-4113). Another profile needs, set up with
    /// `CLAUDE_CONFIG_DIR` pointing at it: a login, the MCP servers
    /// `autobahn` and `autobahn-client`, and the plugin
    /// `autobahn-skills@autobahn`; the launch preflight checks for each, and
    /// a subscription whose login lacks one is not launched into.
    pub profile: Option<PathBuf>,
    /// The environment variable a lead launch sets to `profile`. Default
    /// `CLAUDE_CONFIG_DIR` for vendor `"claude"`; required with `profile`
    /// for any other vendor, since this client knows no other vendor's
    /// variable.
    pub profile_env: Option<String>,
    /// The share of the weekly quota automatic work may spend, 0 to 1.
    /// Default 0.5. 0 pauses automatic work on this subscription. 1 pauses
    /// it only once the account's own weekly limit is used up (AB-4996), and
    /// not while the usage cannot be read; for a vendor with no usage reader
    /// 1 never pauses it.
    pub automatic_share: Option<f64>,
    /// How the share accrues over the weekly window (AB-3628). Default
    /// `"linear"`: at time t the allowed share is `automatic_share` × the
    /// window's elapsed fraction. `"none"` allows the whole share from the
    /// window's start.
    pub pacing: Option<Pacing>,
    /// Hours before the weekly reset in which the burn window is open and
    /// automatic work may use up to `burn_share` of the quota, since what is
    /// unused at the reset is lost. Default 12; 0 disables the window.
    pub burn_window_hours: Option<f64>,
    /// The share of the weekly quota automatic work may use while the burn
    /// window is open, 0 to 1. Default 1. It only lifts the limit: below
    /// the paced allowance it has no effect.
    pub burn_share: Option<f64>,
    /// The agent CLI's OAuth credentials file, whose access token reads the
    /// account's usage. A leading `~/` expands against HOME. Default
    /// `$CLAUDE_CONFIG_DIR/.credentials.json` when that variable is set,
    /// else `~/.claude/.credentials.json`. On macOS the token is also read
    /// from the keychain item Claude Code keeps its login in: when the file
    /// does not exist (AB-3693), and beside a file named
    /// `.credentials.json`, where the live one is used, the later expiry
    /// when both are live (AB-5862). A file of another name alone decides,
    /// unless `keychain_service` is set.
    pub credentials: Option<PathBuf>,
    /// macOS only: the keychain service name to read the login from.
    /// Default `Claude Code-credentials` for the default profile, and for a
    /// `CLAUDE_CONFIG_DIR` profile the same with `-` and the first 8 hex
    /// digits of the SHA-256 of the profile directory appended, which is
    /// how Claude Code names it. `security dump-keychain` (without `-d`)
    /// lists the names and no secrets.
    pub keychain_service: Option<String>,
    /// The usage endpoint. Default [`crate::budget::USAGE_URL`], the OAuth
    /// endpoint behind Claude Code's `/usage` display.
    pub usage_url: Option<String>,
    /// The monthly API credit of the account behind this subscription (a
    /// Max or Ultra plan carries one), spent only through API keys of the
    /// account's linked Console organization (AB-3041; the reading is
    /// AB-3275, docs/journal/2026-12-28-api-credit-reading.md). A `billing =
    /// "api"` worker names this pool with `api_credit = "<name>"`, and its
    /// dispatch is refused when the credit is exhausted or unreadable,
    /// unless `allow_over_credit` overrides.
    pub api_credit: Option<ApiCreditConfig>,
}

impl SubscriptionConfig {
    /// `"claude"` when unset.
    pub fn vendor(&self) -> &str {
        self.vendor.as_deref().unwrap_or(DEFAULT_VENDOR)
    }

    /// The variable a lead launch sets to `profile`:
    /// `profile_env`, else `CLAUDE_CONFIG_DIR` for vendor `"claude"`.
    pub fn profile_env(&self) -> Option<&str> {
        self.profile_env
            .as_deref()
            .or_else(|| (self.vendor() == DEFAULT_VENDOR).then_some(CLAUDE_PROFILE_ENV))
    }

    /// The OAuth credentials file the usage reading's token comes from:
    /// `credentials`, else `<profile>/.credentials.json` when `profile` is
    /// set, else `None` (the process environment decides). Always `None`
    /// for a vendor other than claude, whose login is not a Claude one.
    pub fn credentials_file(&self) -> Option<PathBuf> {
        if self.vendor() != DEFAULT_VENDOR {
            return None;
        }
        self.credentials
            .clone()
            .or_else(|| self.profile.as_ref().map(|p| p.join(".credentials.json")))
    }

    pub fn automatic_share(&self) -> f64 {
        self.automatic_share.unwrap_or(DEFAULT_AUTOMATIC_SHARE)
    }

    pub fn pacing(&self) -> Pacing {
        self.pacing.unwrap_or_default()
    }

    pub fn burn_window_hours(&self) -> f64 {
        self.burn_window_hours.unwrap_or(DEFAULT_BURN_WINDOW_HOURS)
    }

    pub fn burn_share(&self) -> f64 {
        self.burn_share.unwrap_or(DEFAULT_BURN_SHARE)
    }
}

/// `[subscriptions.<name>] vendor` when unset.
pub const DEFAULT_VENDOR: &str = "claude";
/// The profile variable of vendor `"claude"`.
pub const CLAUDE_PROFILE_ENV: &str = "CLAUDE_CONFIG_DIR";
/// `api_credit burn_window_hours` when unset. The credit expires monthly,
/// so its burn window is longer than the weekly default.
pub const DEFAULT_CREDIT_BURN_WINDOW_HOURS: f64 = 24.0;
/// `api_credit poll_minutes` when unset; the cost data itself lags 4 to 24
/// hours, so polling faster gains nothing (AB-3275).
pub const DEFAULT_CREDIT_POLL_MINUTES: u64 = 30;
/// `api_credit stale_minutes` when unset.
pub const DEFAULT_CREDIT_STALE_MINUTES: u64 = 120;

/// One `[subscriptions.<name>.api_credit]` table: the monthly API credit of
/// the account, read as the configured grant minus the spend the Admin
/// API's cost endpoint reports for the billing cycle (AB-3275; no API
/// reports the balance or the cycle date, so `grant_usd` and `cycle_day`
/// are configuration). The guard is mandatory and fails closed: a worker
/// backed by an exhausted or unreadable credit is refused, unless
/// `allow_over_credit` is set, and every override is logged.
///
/// ```toml
/// [subscriptions.anthropic.api_credit]
/// grant_usd = 100            # Max 100, Ultra 200
/// cycle_day = 14             # day of month the plan renews; 29-31 clamp
/// admin_key_env = "AUTOBAHN_CREDIT_ADMIN_KEY"
/// api_key_id = "apikey_..."  # cost filter: the key's id, not its secret
/// reserve_usd = 10          # required; 0 keeps nothing back
/// ```
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ApiCreditConfig {
    /// The monthly grant in USD. Required; no API reports it.
    pub grant_usd: f64,
    /// The day of the month the billing cycle starts (the plan's renewal
    /// day, from the Console's Billing page), 1 to 31; 29-31 clamp to the
    /// month's end. Required; no API reports it.
    pub cycle_day: u32,
    /// The environment variable (of the client process) holding an Admin
    /// API key of the linked Console organization, which reads the cycle's
    /// spend from the cost endpoint. Without it the credit is unreadable
    /// and the guard fails closed.
    pub admin_key_env: Option<String>,
    /// The id (`apikey_...`, not the secret) of the API key whose spend
    /// counts against the credit; filters the cost query so other
    /// organization spend is not charged to this pool. With
    /// `admin_key_env`, this or `workspace_id` is required.
    pub api_key_id: Option<String>,
    /// The workspace (`wrkspc_...`) whose spend counts; an alternative to
    /// `api_key_id`.
    pub workspace_id: Option<String>,
    /// Stop dispatching credit-backed workers when the remaining credit is
    /// at or under this, in USD. Required, so the owner chooses it; 0 is
    /// allowed when written out. The cost data lags 4 to 24 hours and a
    /// running job reports its cost only when it ends, so the reserve is
    /// what covers that spend: what the reading and the client's records
    /// have not seen yet.
    pub reserve_usd: f64,
    /// Hours before the cycle's end in which the credit pool's burn window
    /// is open (what is unspent then is lost). Default 24; 0 disables it.
    pub burn_window_hours: Option<f64>,
    /// The explicit owner override (AB-3041): dispatch credit-backed
    /// workers even when the credit is exhausted or unreadable, billing
    /// money past the grant. Every dispatch under it is logged and carries
    /// a job warning. Default false.
    #[serde(default)]
    pub allow_over_credit: bool,
    /// Minutes one spend reading serves. Default 30.
    pub poll_minutes: Option<u64>,
    /// A last successful reading older than this fails closed (the poll's
    /// age, not the data's, which lawfully lags). Default 120.
    pub stale_minutes: Option<u64>,
    /// The cost endpoint. Default [`crate::credit::COST_URL`]. https, or
    /// plain http to loopback for tests.
    pub cost_url: Option<String>,
}

impl ApiCreditConfig {
    pub fn burn_window_hours(&self) -> f64 {
        self.burn_window_hours
            .unwrap_or(DEFAULT_CREDIT_BURN_WINDOW_HOURS)
    }

    pub fn poll_minutes(&self) -> u64 {
        self.poll_minutes.unwrap_or(DEFAULT_CREDIT_POLL_MINUTES)
    }

    pub fn stale_minutes(&self) -> u64 {
        self.stale_minutes.unwrap_or(DEFAULT_CREDIT_STALE_MINUTES)
    }
}

/// `[leads] max_concurrent` when unset.
pub const DEFAULT_LEADS_MAX_CONCURRENT: u32 = 2;
/// `[leads.projects.<KEY>] start_after_minutes` when unset.
pub const DEFAULT_LEAD_START_AFTER_MINUTES: u64 = 10;
/// `[leads.projects.<KEY>] ready_aged_minutes` (AB-3694): how long a ready
/// task goes untouched before it counts as lead demand, when the project
/// sets `ready_aged = true`.
pub const DEFAULT_LEAD_READY_AGED_MINUTES: u32 = 45;
/// The largest `ready_aged_minutes` the server takes: 30 days. A value
/// outside 1 to this makes the server refuse every `lead_demand` call for
/// the project, so the config is refused when loaded instead.
pub const MAX_LEAD_READY_AGED_MINUTES: u32 = 30 * 24 * 60;
/// `min_gap_minutes` when unset.
pub const DEFAULT_LEAD_MIN_GAP_MINUTES: u64 = 30;
/// `max_sessions_per_day` when unset.
pub const DEFAULT_LEAD_MAX_SESSIONS_PER_DAY: u32 = 6;
/// `[leads] stale_demand_minutes` when unset (AB-4263).
pub const DEFAULT_LEADS_STALE_DEMAND_MINUTES: u64 = 60;
/// `suspend_grace_minutes` when unset.
pub const DEFAULT_LEAD_SUSPEND_GRACE_MINUTES: u64 = 15;
/// `idle_minutes` when unset.
pub const DEFAULT_LEAD_IDLE_MINUTES: u64 = 30;

/// The `[leads]` table: which projects the client service starts lead
/// sessions for, in tmux, when the server reports that they need one.
///
/// ```toml
/// [leads]
/// enabled = true
/// max_concurrent = 2
/// labels = ["gpu"]
///
/// [leads.projects.AB]
/// repo = "/Users/me/src/autobahn"
/// command = ["claude"]
/// ```
///
/// The service reads it again before every pass, so a change takes effect
/// without a restart.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LeadsConfig {
    /// The master switch. Default false.
    #[serde(default)]
    pub enabled: bool,
    /// Lead sessions at once on this client, all projects. Default 2.
    pub max_concurrent: Option<u32>,
    /// The tmux binary. Default `tmux` on PATH.
    pub tmux: Option<PathBuf>,
    /// Capability labels for this client, registered as `label:<x>`.
    #[serde(default)]
    pub labels: Vec<String>,
    /// Launch leads even though a headless worker on this client runs
    /// without `[isolation]`, and so could reach the leads' tmux socket.
    /// Default false.
    #[serde(default)]
    pub allow_unsandboxed_workers: bool,
    /// The `[subscriptions.<name>]` entry lead sessions bill (one login per
    /// profile, so one for every project), for the automatic-work budget
    /// (AB-2514). Without it, no budget applies to leads. A client.toml
    /// with this key is refused by clients from before it was added.
    pub subscription: Option<String>,
    /// Several `[subscriptions]` entries lead launches route across
    /// (AB-3041): each launch runs under the one, among those whose
    /// `vendor` is the lead command's and those with no `vendor`, whose
    /// window resets soonest and still has budget, preferring an open burn
    /// window; a spent one falls through, and a command none of them
    /// applies to is not launched. With more than one
    /// entry, each must set `profile`, since the launch selects the login
    /// by it. Mutually exclusive with `subscription`. A client.toml with
    /// this key is refused by clients from before it was added.
    #[serde(default)]
    pub subscriptions: Vec<String>,
    /// Hours before the lead login's expiry at which the launch preflight
    /// tells the owner (AB-3647); launches go on until it expires. Default
    /// 48.
    pub credentials_warn_hours: Option<u64>,
    /// How long after a clean end a demand reason that session is presumed
    /// to have handled still holds a launch back (AB-4263): a reason older
    /// than the session's launch, or a `ready_dispatch` older than its end
    /// for a task a demand reason named at that launch (AB-4867). Past it
    /// the reason launches a lead again. Default 60. Clients from before
    /// AB-4263 refuse a client.toml with it.
    pub stale_demand_minutes: Option<u64>,
    /// Per project key, matched without regard to case. A project not listed
    /// is never led automatically by this client.
    #[serde(default)]
    pub projects: BTreeMap<String, LeadProject>,
}

/// One `[leads.projects.<KEY>]` table.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LeadProject {
    /// The checkout of the project's repository the lead starts in.
    pub repo: PathBuf,
    /// The interactive agent CLI, as an argv list (no shell). Default
    /// `["claude"]`. The resume prompt is added as the last argument.
    #[serde(default = "default_lead_command")]
    pub command: Vec<String>,
    /// Default true.
    pub enabled: Option<bool>,
    /// Count open research flags as demand. Default false.
    #[serde(default)]
    pub research_inbox: bool,
    /// Count a ready task that no one holds, in no running attempt group,
    /// not proposed and not labelled `needs-owner`, untouched for
    /// `ready_aged_minutes`, as demand (AB-3694): work filed outside a lead
    /// session then wakes a lead.
    /// Default false. A client.toml with this key is refused by clients
    /// from before it was added; a server from before it ignores it.
    #[serde(default)]
    pub ready_aged: bool,
    /// The age for `ready_aged`, from the later of the task's last update
    /// and its newest attempt group's end. Default 45; 1 to 43200, else the
    /// file is refused. Read only with `ready_aged = true`.
    pub ready_aged_minutes: Option<u32>,
    /// The oldest reason must be this old before a launch. Default 10.
    pub start_after_minutes: Option<u64>,
    /// No launch within this long of the last session's end. Default 30.
    pub min_gap_minutes: Option<u64>,
    /// Launches per UTC day. Default 6.
    pub max_sessions_per_day: Option<u32>,
    /// After the suspend instruction, the session is killed when it still
    /// runs this long after. Default 15.
    pub suspend_grace_minutes: Option<u64>,
    /// A session at its prompt with no output change for this long is wound
    /// down. Default 30.
    pub idle_minutes: Option<u64>,
}

fn default_lead_command() -> Vec<String> {
    vec!["claude".to_string()]
}

impl LeadsConfig {
    pub fn max_concurrent(&self) -> u32 {
        self.max_concurrent.unwrap_or(DEFAULT_LEADS_MAX_CONCURRENT)
    }

    /// [`Self::stale_demand_minutes`] as a duration.
    pub fn stale_demand(&self) -> Duration {
        minutes(
            self.stale_demand_minutes
                .unwrap_or(DEFAULT_LEADS_STALE_DEMAND_MINUTES),
        )
    }

    /// The preflight's warning before the lead login expires.
    pub fn credentials_warn(&self) -> Duration {
        Duration::from_secs(
            self.credentials_warn_hours
                .unwrap_or(crate::leads::preflight::DEFAULT_WARN_HOURS)
                .saturating_mul(3600),
        )
    }

    /// `project`'s table and its key as written, matching the key without
    /// regard to case.
    pub fn project(&self, project: &str) -> Option<&LeadProject> {
        self.projects
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(project))
            .map(|(_, v)| v)
    }

    /// The listed projects whose own switch is on, by upper-case key. Empty
    /// when `enabled` is off.
    pub fn enabled_projects(&self) -> Vec<(String, &LeadProject)> {
        if !self.enabled {
            return Vec::new();
        }
        let mut out: Vec<(String, &LeadProject)> = self
            .projects
            .iter()
            .filter(|(_, p)| p.enabled())
            .map(|(k, p)| (k.to_ascii_uppercase(), p))
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out.dedup_by(|a, b| a.0 == b.0);
        out
    }
}

impl LeadProject {
    pub fn enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }
    /// The `ready_aged` threshold in minutes to pass to `lead_demand`, or
    /// none when the project has not opted in.
    pub fn ready_aged_threshold(&self) -> Option<u32> {
        self.ready_aged.then(|| {
            self.ready_aged_minutes
                .unwrap_or(DEFAULT_LEAD_READY_AGED_MINUTES)
        })
    }
    pub fn start_after(&self) -> Duration {
        minutes(
            self.start_after_minutes
                .unwrap_or(DEFAULT_LEAD_START_AFTER_MINUTES),
        )
    }
    pub fn min_gap(&self) -> Duration {
        minutes(self.min_gap_minutes.unwrap_or(DEFAULT_LEAD_MIN_GAP_MINUTES))
    }
    pub fn max_sessions_per_day(&self) -> u32 {
        self.max_sessions_per_day
            .unwrap_or(DEFAULT_LEAD_MAX_SESSIONS_PER_DAY)
    }
    pub fn suspend_grace(&self) -> Duration {
        minutes(
            self.suspend_grace_minutes
                .unwrap_or(DEFAULT_LEAD_SUSPEND_GRACE_MINUTES),
        )
    }
    pub fn idle(&self) -> Duration {
        minutes(self.idle_minutes.unwrap_or(DEFAULT_LEAD_IDLE_MINUTES))
    }
}

fn minutes(n: u64) -> Duration {
    Duration::from_secs(n.saturating_mul(60))
}

/// The `[host]` table: bounded agent load on a shared host (AB-4231).
///
/// ```toml
/// [host]
/// min_available_mib = 16384   # floor of MemAvailable; launches and
///                             #   dispatches under it wait
/// max_agent_jobs = 12         # lead sessions + jobs at once, this client
/// admission_settle_secs = 30  # after an admission, the floor holds the
///                             #   next one this long (0: off)
/// lead_memory_high_mib = 24576  # MemoryHigh= of each lead's scope
/// lead_memory_max_mib = 32768   # MemoryMax= of each lead's scope
/// job_memory_high_mib = 12288   # MemoryHigh= of each job's scope
/// job_memory_max_mib = 16384    # MemoryMax= of each job's scope
/// ```
///
/// Everything is optional; an absent key means no gate or no bound. The
/// floor should cover the host's non-agent peak: what services, page cache
/// and the owner's own work need (memory already carved out, such as VM
/// hugepages, is outside MemAvailable and needs no part of the floor).
/// `MemAvailable` is read from /proc/meminfo, so on an OS without it
/// (macOS) only `max_agent_jobs` gates and the scope bounds are no-ops; the
/// gate then says so once in the log.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostConfig {
    /// The floor of the host's MemAvailable, in MiB. A lead launch waits
    /// and a dispatch queues while a reading is under it.
    pub min_available_mib: Option<u64>,
    /// Lead sessions plus jobs (attended or dispatched by a lead) at once
    /// on this client, all workers. A launch or dispatch at the cap waits
    /// or queues. Workers' own `max_jobs` still apply within it.
    pub max_agent_jobs: Option<u32>,
    /// With `min_available_mib` set: for this long after an admission (a
    /// lead launch or a job leaving the queue) the next one waits, so
    /// MemAvailable shows what the last one uses before the floor is read
    /// again; without it a burst would all pass on one stale reading.
    /// [`DEFAULT_SETTLE_SECS`] when unset; 0 turns it off.
    pub admission_settle_secs: Option<u64>,
    /// `MemoryHigh=` of each lead session's scope, in MiB: the kernel
    /// reclaims from the scope above it. Linux with systemd only; where the
    /// scope cannot be started the lead runs bare, as before (AB-3891).
    pub lead_memory_high_mib: Option<u64>,
    /// `MemoryMax=` of each lead session's scope, in MiB: above it the
    /// kernel OOM-kills inside the scope. With `OOMPolicy=continue` on the
    /// scope (AB-3891) one process dies, not the session.
    pub lead_memory_max_mib: Option<u64>,
    /// `MemoryHigh=` of each job's scope (the supervisor, the worker and
    /// its builds), in MiB. Linux with systemd only; where the scope cannot
    /// be started the job runs unscoped, as before, with a log line.
    pub job_memory_high_mib: Option<u64>,
    /// `MemoryMax=` of each job's scope, in MiB.
    pub job_memory_max_mib: Option<u64>,
}

impl HostConfig {
    /// Whether a launch or dispatch is gated at all.
    pub fn gates(&self) -> bool {
        self.min_available_mib.is_some() || self.max_agent_jobs.is_some()
    }

    /// The settle time after an admission, in seconds.
    pub fn settle_secs(&self) -> u64 {
        self.admission_settle_secs.unwrap_or(DEFAULT_SETTLE_SECS)
    }

    /// Whether lead scopes carry memory bounds. A lead's jobs then get a
    /// scope of their own even without job bounds, so they do not count
    /// against their lead's limit (the MCP process that starts them runs
    /// in the lead's scope).
    pub fn lead_bounded(&self) -> bool {
        self.lead_memory_high_mib.is_some() || self.lead_memory_max_mib.is_some()
    }

    /// A warning when the agent cap leaves no room for jobs once the
    /// leads service runs its `max_concurrent` sessions: the leads would
    /// then fill the cap and wait on their own queued jobs.
    pub fn cap_warning(&self, leads: &LeadsConfig) -> Option<String> {
        let cap = self.max_agent_jobs?;
        let n = leads.max_concurrent();
        (leads.enabled && cap <= n).then(|| {
            format!(
                "[host] max_agent_jobs ({cap}) is not above [leads] max_concurrent ({n}): \
                 the lead sessions alone can fill the cap, and their dispatches then \
                 queue until a lead ends"
            )
        })
    }

    /// The lead scope's extra `--property=` arguments.
    pub fn lead_properties(&self) -> Vec<String> {
        properties(self.lead_memory_high_mib, self.lead_memory_max_mib)
    }

    /// The job scope's extra `--property=` arguments.
    pub fn job_properties(&self) -> Vec<String> {
        properties(self.job_memory_high_mib, self.job_memory_max_mib)
    }

    /// Refuse values that cannot mean what was asked. `total_mib` is the
    /// host's MemTotal, when it is known.
    fn check(&self, total_mib: Option<u64>) -> Result<()> {
        for (key, v) in [
            ("min_available_mib", self.min_available_mib),
            ("lead_memory_high_mib", self.lead_memory_high_mib),
            ("lead_memory_max_mib", self.lead_memory_max_mib),
            ("job_memory_high_mib", self.job_memory_high_mib),
            ("job_memory_max_mib", self.job_memory_max_mib),
        ] {
            if v == Some(0) {
                bail!("[host] {key} must be above 0 (leave it out for no limit)");
            }
        }
        if self.max_agent_jobs == Some(0) {
            bail!("[host] max_agent_jobs must be above 0 (leave it out for no cap)");
        }
        if let (Some(floor), Some(total)) = (self.min_available_mib, total_mib)
            && floor >= total
        {
            bail!(
                "[host] min_available_mib ({floor} MiB) is not under this host's MemTotal \
                 ({total} MiB); nothing would ever launch"
            );
        }
        for (what, high, max) in [
            (
                "lead_memory_high_mib",
                self.lead_memory_high_mib,
                self.lead_memory_max_mib,
            ),
            (
                "job_memory_high_mib",
                self.job_memory_high_mib,
                self.job_memory_max_mib,
            ),
        ] {
            if let (Some(h), Some(m)) = (high, max)
                && m < h
            {
                bail!(
                    "[host] {} ({m} MiB) is under {what} ({h} MiB); the hard limit would \
                     undercut the reclaim threshold",
                    what.replace("_high_", "_max_")
                );
            }
        }
        Ok(())
    }
}

/// `[host] admission_settle_secs` when unset: long enough for a new
/// agent's runtime to load and show in MemAvailable.
pub const DEFAULT_SETTLE_SECS: u64 = 30;

/// `--property=` arguments for a scope's memory bounds.
fn properties(high_mib: Option<u64>, max_mib: Option<u64>) -> Vec<String> {
    let mut v = Vec::new();
    if let Some(h) = high_mib {
        v.push(format!("--property=MemoryHigh={h}M"));
    }
    if let Some(m) = max_mib {
        v.push(format!("--property=MemoryMax={m}M"));
    }
    v
}

/// The `[isolation]` table: whether dispatched workers run under the
/// sandbox profile, and what each project or worker is granted.
///
/// ```toml
/// [isolation]
/// enabled = true
/// deny_read = ["~/.config/some-tool"]
///
/// [isolation.workers.codex]
/// enabled = false
///
/// [isolation.projects.INFRA]
/// read = ["~/.ssh/rack-key"]
/// ports = [9000]
/// ```
///
/// For a job, the project's entry wins over the worker's, which wins over
/// the table's own `enabled`; `read` and `ports` add up.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct IsolationConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Files and directories a sandboxed worker may neither read nor
    /// write, added to the built-in list (docs/design.md, "Worker
    /// isolation"). A leading `~/` is the home directory.
    #[serde(default)]
    pub deny_read: Vec<PathBuf>,
    /// Per worker name.
    #[serde(default)]
    pub workers: BTreeMap<String, IsolationGrant>,
    /// Per project key.
    #[serde(default)]
    pub projects: BTreeMap<String, IsolationGrant>,
    /// Linux only: the TCP ports a sandboxed worker may connect to on any
    /// host, besides the server's, the gateway's and `ports` grants
    /// (Landlock filters TCP by port, not by address). macOS ignores it.
    #[serde(default = "default_tcp_ports")]
    pub tcp_ports: Vec<u16>,
}

/// `[isolation] tcp_ports` when unset: HTTP and HTTPS.
pub const DEFAULT_TCP_PORTS: [u16; 2] = [80, 443];

fn default_tcp_ports() -> Vec<u16> {
    DEFAULT_TCP_PORTS.to_vec()
}

impl Default for IsolationConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            deny_read: Vec::new(),
            workers: BTreeMap::new(),
            projects: BTreeMap::new(),
            tcp_ports: default_tcp_ports(),
        }
    }
}

/// One `[isolation.workers.<name>]` or `[isolation.projects.<KEY>]` table.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct IsolationGrant {
    /// Replaces `[isolation] enabled` for this worker or project.
    pub enabled: Option<bool>,
    /// Files the worker may read in spite of the credential denies (a rack
    /// ssh key, never an agent socket). A leading `~/` is the home
    /// directory.
    #[serde(default)]
    pub read: Vec<PathBuf>,
    /// Ports on this Mac the worker may connect to, in addition to the
    /// server's and the gateway's. On Linux, TCP ports on any host.
    #[serde(default)]
    pub ports: Vec<u16>,
}

/// What [`IsolationConfig::for_job`] decides for one job.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JobIsolation {
    pub read: Vec<PathBuf>,
    pub ports: Vec<u16>,
    /// `[isolation] deny_read`.
    pub deny: Vec<PathBuf>,
    /// `[isolation] tcp_ports` (Linux).
    pub tcp_ports: Vec<u16>,
}

impl IsolationConfig {
    /// Whether a job of `worker` (whose agent is `agent`) on `project` runs
    /// sandboxed, and with what grants. `Ok(None)`: not sandboxed. `Err`:
    /// isolation was asked for and cannot be given; the dispatch is refused.
    ///
    /// A codex worker is refused: it is not known whether codex rotates its
    /// refresh token, so a per-job copy of its login might invalidate the
    /// owner's (design doc, 3h). The refusal names the setting that turned
    /// isolation on for the job, which is the one to set to `false` to run
    /// it unsandboxed.
    pub fn for_job(
        &self,
        worker: &str,
        agent: &str,
        project: &str,
    ) -> Result<Option<JobIsolation>> {
        let w = self.workers.get(worker);
        let p = self.projects.get(project);
        let (enabled, setting) = if let Some(e) = p.and_then(|g| g.enabled) {
            (e, format!("[isolation.projects.{project}] enabled"))
        } else if let Some(e) = w.and_then(|g| g.enabled) {
            (e, format!("[isolation.workers.{worker}] enabled"))
        } else {
            (self.enabled, "[isolation] enabled".to_string())
        };
        if !enabled {
            return Ok(None);
        }
        if agent == "codex" {
            // Only the table's own setting can also be overridden per worker.
            let alt = match setting.as_str() {
                "[isolation] enabled" => {
                    format!(" (or [isolation.workers.{worker}] enabled = false)")
                }
                _ => String::new(),
            };
            bail!(
                "worker {worker} is a codex worker, which cannot run sandboxed yet (whether codex \
                 rotates its refresh token is not known); {setting} = true turned isolation on \
                 for this job, so set {setting} = false{alt} to run it without the sandbox"
            );
        }
        let mut out = JobIsolation {
            deny: self.deny_read.clone(),
            tcp_ports: self.tcp_ports.clone(),
            ..Default::default()
        };
        for g in [w, p].into_iter().flatten() {
            out.read.extend(g.read.iter().cloned());
            out.ports.extend(g.ports.iter().copied());
        }
        Ok(Some(out))
    }
}

/// One `[roles.<role>]` table. `dispatch` with that role mints the job's two
/// tokens with the role's token; the job never uses the role's token itself.
///
/// ```toml
/// [roles.integrator]
/// token_env = "AUTOBAHN_TOKEN_INTEGRATOR"
/// extra_mcp_servers = ["systemslab"]
/// ```
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RoleConfig {
    /// The variable of the client's environment that holds the role's
    /// long-lived token (`autobahn-admin token-create --role`). Without it
    /// the role cannot be dispatched.
    #[serde(default)]
    pub token_env: Option<String>,
    /// MCP servers a worker of this role may have besides autobahn and
    /// autobahn-client, by their name in the worker's `--mcp-config` file.
    /// Listing one states that its entry carries no tracker token. Empty by
    /// default. Not `autobahn_mcp_servers`, which names autobahn's own.
    #[serde(default)]
    pub extra_mcp_servers: Vec<String>,
}

/// The MCP server names docs/agents.md registers.
pub fn default_mcp_servers() -> Vec<String> {
    vec!["autobahn".to_string(), "autobahn-client".to_string()]
}

/// The `[review]` table: whether `review_tier`'s tier is used, and the
/// model of a light (T1) review.
///
/// ```toml
/// [review]
/// tiers = true
/// t1_model = "..."
/// ```
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReviewConfig {
    /// Review at the tier `review_tier` gives. Off (the default): every
    /// attempt gets a full (T2) review and the tier is only reported.
    #[serde(default)]
    pub tiers: bool,
    /// The model of a T1 review. Default: the session's model.
    pub t1_model: Option<String>,
}

/// The `[memory]` table: shared memory commands and delivery in `pickup` and
/// `dispatch` (`docs/memory.md` Sections 3, 6 and 10).
///
/// ```toml
/// [memory]
/// enabled = false
/// human_token_cmd = ["security", "find-generic-password", "-a", "me", "-s", "autobahn-human", "-w"]
/// ```
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MemoryConfig {
    /// Fetch and deliver shared memories in `pickup` and `dispatch`. Off
    /// (the default): the client makes no request for memories and every
    /// prompt is unchanged.
    #[serde(default)]
    pub enabled: bool,
    /// Program and arguments run (without a shell) to read the owner's
    /// `kind = 'human'` bearer token from stdout. Never prints or logs the
    /// token.
    #[serde(default)]
    pub human_token_cmd: Option<Vec<String>>,
}

/// `[gateway].lease_wait_s` when unset.
pub const DEFAULT_LEASE_WAIT_S: u64 = 1800;
/// `[gateway].lease_ttl_s` when unset.
pub const DEFAULT_LEASE_TTL_S: u64 = 120;

/// The `[gateway]` table: the inference endpoint whose URL and token a
/// worker with `gateway = true` gets (docs/inference-gateway.md, A2). A
/// client.toml with this table is refused by clients from before it was
/// added.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayConfig {
    /// The endpoint's base URL, e.g. `http://gateway:8080`. Dispatch sets
    /// it as `AUTOBAHN_GATEWAY_URL` for a `gateway = true` worker. pi's
    /// `baseUrl` is this URL plus `/v1`, written literally: pi copies a
    /// `baseUrl` unchanged.
    #[serde(default)]
    pub url: Option<String>,
    /// A file whose contents are the gateway token. Dispatch reads
    /// `[gateway].token_file` when the task is dispatched; a queued job keeps
    /// the value read then. `AUTOBAHN_GATEWAY_TOKEN` is set to the contents
    /// with trailing whitespace removed; a missing, unreadable or empty file
    /// fails the dispatch before the claim.
    #[serde(default)]
    pub token_file: Option<PathBuf>,
    /// Seconds to wait for a model's lease (docs/inference-gateway.md, A4).
    /// Default 1800. `needs_lease`, `lease_wait_s` and `lease_ttl_s` are
    /// parsed and have no effect yet.
    #[serde(default)]
    pub lease_wait_s: Option<u64>,
    /// Lease lifetime in seconds (docs/inference-gateway.md, A4). Default
    /// 120. Parsed and has no effect yet.
    #[serde(default)]
    pub lease_ttl_s: Option<u64>,
}

impl GatewayConfig {
    /// `lease_wait_s`, default 1800.
    pub fn lease_wait(&self) -> Duration {
        Duration::from_secs(self.lease_wait_s.unwrap_or(DEFAULT_LEASE_WAIT_S))
    }

    /// `lease_ttl_s`, default 120.
    pub fn lease_ttl(&self) -> Duration {
        Duration::from_secs(self.lease_ttl_s.unwrap_or(DEFAULT_LEASE_TTL_S))
    }

    /// The environment variables a `gateway = true` worker gets, in the
    /// order dispatch pushes them after the allowlist:
    /// `AUTOBAHN_GATEWAY_URL` and `AUTOBAHN_GATEWAY_TOKEN`. A missing,
    /// unreadable or empty token file is an error naming its path; the
    /// dispatch fails before it claims the task.
    pub fn resolve(&self, worker: &str) -> Result<Vec<(String, String)>> {
        let url = self
            .url
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .with_context(|| {
                format!("worker {worker} has gateway = true but [gateway] sets no url")
            })?;
        let token_file = self.token_file.as_ref().with_context(|| {
            format!("worker {worker} has gateway = true but [gateway] sets no token_file")
        })?;
        let token = std::fs::read_to_string(token_file)
            .with_context(|| format!("reading the gateway token file {}", token_file.display()))?;
        let token = token.trim_end_matches(['\n', '\r', ' ', '\t']);
        if token.is_empty() {
            bail!(
                "the gateway token file {} holds no token",
                token_file.display()
            );
        }
        Ok(vec![
            ("AUTOBAHN_GATEWAY_URL".to_string(), url.to_string()),
            ("AUTOBAHN_GATEWAY_TOKEN".to_string(), token.to_string()),
        ])
    }
}

/// The `[push]` table: push configuration a repository may have that
/// dispatch otherwise refuses at spawn, because a worker's `git config` in an
/// earlier job can leave it behind. It lives here and not in the repository's
/// config, which a worker can write.
///
/// ```toml
/// [push]
/// urls = ["git@github.com:me/fork.git"]
/// ssh_commands = ["ssh -i ~/.ssh/work_key"]
/// receive_packs = []
/// ```
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PushConfig {
    /// Push URLs a remote may have that differ from its fetch URL. Compared
    /// after `git::normalize_url`.
    #[serde(default)]
    pub urls: Vec<String>,
    /// `core.sshCommand` values the repository's own config may set.
    /// Compared exactly.
    #[serde(default)]
    pub ssh_commands: Vec<String>,
    /// `remote.<r>.receivepack` values the repository's own config may set.
    /// Compared exactly.
    #[serde(default)]
    pub receive_packs: Vec<String>,
}

/// `[sweep] keep` when unset.
pub const DEFAULT_SWEEP_KEEP: [&str; 3] = ["sccache", "gpg-agent", "git-credential-cache--daemon"];

/// The `[sweep]` table: executable names (not paths) for the job-end sweep
/// and the in-job inference-engine check.
///
/// ```toml
/// [sweep]
/// keep = ["sccache", "gpg-agent", "git-credential-cache--daemon"]
/// engines = ["my-engine"]
/// ```
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SweepConfig {
    /// A job's process with one of these names is left running and named in
    /// the job's warnings. Default [`DEFAULT_SWEEP_KEEP`]; a list set here
    /// replaces the default, and `[]` keeps none.
    #[serde(default = "default_sweep_keep")]
    pub keep: Vec<String>,
    /// Inference engines in addition to `procs::ENGINE_NAMES` and
    /// `procs::ENGINE_MODULES`.
    #[serde(default)]
    pub engines: Vec<String>,
}

fn default_sweep_keep() -> Vec<String> {
    DEFAULT_SWEEP_KEEP.map(String::from).to_vec()
}

impl Default for SweepConfig {
    fn default() -> Self {
        SweepConfig {
            keep: default_sweep_keep(),
            engines: Vec::new(),
        }
    }
}

/// `interval_minutes` in `[resume]` when unset.
pub const DEFAULT_RESUME_INTERVAL_MINUTES: u64 = 5;

/// The `[resume]` table: which projects' parked experiment tasks a running
/// MCP client dispatches again once their SystemsLab experiments finish,
/// and with which worker.
///
/// ```toml
/// [resume]
/// interval_minutes = 5
///
/// [resume.projects.INFRA]
/// worker = "claude-opus"
/// repo = "/Users/me/src/infra"
/// systemslab_url = "http://systemslab"
/// ```
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ResumeConfig {
    /// Time between two passes of a running MCP client. Default 5; 0 turns
    /// the client's loop off (`autobahn-client resume` still runs).
    pub interval_minutes: Option<u64>,
    /// Per project key. A project not listed here is not resumed by the
    /// MCP client's loop.
    #[serde(default)]
    pub projects: BTreeMap<String, ResumeProject>,
}

/// One `[resume.projects.<KEY>]` table.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ResumeProject {
    /// The worker a resumed task is dispatched to. A `[workers]` entry.
    pub worker: String,
    /// The repository checkout the job's worktree is made from.
    pub repo: PathBuf,
    /// The `systemslab` binary. Default: `systemslab` on PATH.
    pub systemslab: Option<PathBuf>,
    /// SystemsLab instance. Default: the CLI's own (`SYSTEMSLAB_URL` in the
    /// client's environment).
    pub systemslab_url: Option<String>,
}

impl ResumeConfig {
    /// The MCP client's interval between passes; `None` when it is off.
    pub fn interval(&self) -> Option<Duration> {
        match self
            .interval_minutes
            .unwrap_or(DEFAULT_RESUME_INTERVAL_MINUTES)
        {
            0 => None,
            m => Some(Duration::from_secs(m.saturating_mul(60))),
        }
    }

    /// `project`'s table, matching the key without regard to case.
    pub fn project(&self, project: &str) -> Option<&ResumeProject> {
        self.projects
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(project))
            .map(|(_, v)| v)
    }
}

/// `interval_minutes` when unset.
pub const DEFAULT_MAINTAIN_INTERVAL_MINUTES: u64 = 60;
/// `worker` when unset.
pub const DEFAULT_MAINTAIN_WORKER: &str = "triage";

/// The `[maintain]` table.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MaintainConfig {
    /// Least time between two sweeps of a project. A timer may run
    /// `maintain` more often; a run before the interval has passed since
    /// the last sweep exits without reading anything. Default 60.
    pub interval_minutes: Option<u64>,
    /// The worker dispatched to triage a non-empty diff. Default "triage".
    /// `maintain` refuses a worker that could write to GitHub
    /// (`maintain::triage_worker_problems`).
    pub worker: Option<String>,
}

impl MaintainConfig {
    pub fn interval(&self) -> Duration {
        Duration::from_secs(
            self.interval_minutes
                .unwrap_or(DEFAULT_MAINTAIN_INTERVAL_MINUTES)
                .saturating_mul(60),
        )
    }

    pub fn worker(&self) -> &str {
        self.worker.as_deref().unwrap_or(DEFAULT_MAINTAIN_WORKER)
    }
}

/// `worktree_retention_days` when unset.
pub const DEFAULT_WORKTREE_RETENTION_DAYS: u64 = 3;
/// `job_dir_retention_days` when unset.
pub const DEFAULT_JOB_DIR_RETENTION_DAYS: u64 = 14;
/// `uploaded_retention_days` when unset.
pub const DEFAULT_UPLOADED_RETENTION_DAYS: u64 = 1;
/// `build_dirs` when unset.
pub const DEFAULT_BUILD_DIRS: &[&str] = &["target", "node_modules", ".venv"];

/// The `[gc]` table: what the client removes from `<state_dir>/jobs/`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GcConfig {
    /// Days after a job ends before its kept worktree is removed, if it
    /// has no uncommitted change and no commit missing from every remote.
    /// Default 3; 0 removes it at the next sweep.
    pub worktree_retention_days: Option<u64>,
    /// Days after a job ends before its whole job directory is removed,
    /// once its worktree is gone and its attempt is uploaded. Default 14.
    pub job_dir_retention_days: Option<u64>,
    /// Days after a job ends before its job directory is removed, or, while
    /// its worktree is kept, its `trajectory/`, `worker.log` and
    /// `prompt.txt`, once its attempt is on the server with the whole
    /// trajectory, no attempt or release is pending, and its handoff does
    /// not park the task on experiments. Default 1; 0 removes at the next
    /// sweep. Jobs that do not qualify wait for `job_dir_retention_days`.
    pub uploaded_retention_days: Option<u64>,
    /// Paths relative to a job's worktree removed when the job ends, if git
    /// ignores them. Default `["target", "node_modules", ".venv"]`; `[]`
    /// turns it off.
    pub build_dirs: Option<Vec<String>>,
}

impl GcConfig {
    pub fn worktree_retention(&self) -> Duration {
        days(
            self.worktree_retention_days
                .unwrap_or(DEFAULT_WORKTREE_RETENTION_DAYS),
        )
    }

    pub fn job_dir_retention(&self) -> Duration {
        days(
            self.job_dir_retention_days
                .unwrap_or(DEFAULT_JOB_DIR_RETENTION_DAYS),
        )
    }

    pub fn uploaded_retention(&self) -> Duration {
        days(
            self.uploaded_retention_days
                .unwrap_or(DEFAULT_UPLOADED_RETENTION_DAYS),
        )
    }

    pub fn build_dirs(&self) -> Vec<String> {
        match &self.build_dirs {
            Some(v) => v.clone(),
            None => DEFAULT_BUILD_DIRS.iter().map(|s| s.to_string()).collect(),
        }
    }
}

fn days(n: u64) -> Duration {
    Duration::from_secs(n.saturating_mul(24 * 60 * 60))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Billing {
    /// A monthly subscription the CLI is logged in to.
    Subscription,
    /// A model running on this machine or network; no vendor billing.
    Local,
    /// Per-token API billing.
    Api,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerConfig {
    /// Agent program, recorded in events and handoffs: "claude-code", "codex", "pi".
    pub agent: String,
    pub model: Option<String>,
    pub billing: Billing,
    /// The `[subscriptions.<name>]` entry this worker's jobs bill, for the
    /// automatic-work budget (AB-2514). Only on a `billing = "subscription"`
    /// worker; without it, no budget applies to the worker. A client.toml
    /// with this key is refused by clients from before it was added. Never
    /// written to a job's `spec.json`, so a client from before this key can
    /// still read the spec.
    #[serde(default, skip_serializing)]
    pub subscription: Option<String>,
    /// The `[subscriptions.<name>]` entry whose monthly API credit this
    /// worker's key spends (AB-3041): only on a `billing = "api"` worker,
    /// and the named subscription must have an `api_credit` table. The
    /// dispatch is refused while that credit is exhausted or unreadable,
    /// unless the table's `allow_over_credit` overrides. A client.toml with
    /// this key is refused by clients from before it was added. Never
    /// written to a job's `spec.json`, so a client from before this key can
    /// still read the spec.
    #[serde(default, skip_serializing)]
    pub api_credit: Option<String>,
    /// Whether this agent+model may run headless at all. A pair whose
    /// headless use would not bill against a subscription stays false and
    /// is interactive-only.
    #[serde(default)]
    pub headless: bool,
    /// Program and arguments. `{prompt}` is replaced by the task prompt and
    /// `{model}` by `model`. Without `{prompt}`, the prompt goes to stdin.
    pub command: Vec<String>,
    /// autobahn token for this worker's actor, inline or from an environment
    /// variable of the client process.
    pub token: Option<String>,
    pub token_env: Option<String>,
    /// Extra environment variables passed through to the worker, beyond the
    /// base allowlist.
    #[serde(default)]
    pub env: Vec<String>,
    /// Variables set to these literal values in the worker's environment,
    /// after the base allowlist and `env` and before everything dispatch
    /// sets, which replaces a value of the same name (docs/design.md, "Fixed
    /// environment values"). A client.toml with a `set_env` must not be
    /// readable by others. A client.toml with this key is refused by clients
    /// from before it was added. Never written to a job's `spec.json`: the
    /// values may be credentials.
    #[serde(default, skip_serializing)]
    pub set_env: BTreeMap<String, String>,
    /// Variables set to the contents of a file, without its trailing
    /// newline, in the same place as `set_env`. The files are read when the
    /// task is dispatched, before the claim; one that is missing, unreadable
    /// or not UTF-8 fails the dispatch. A client.toml with this key is
    /// refused by clients from before it was added. Never written to a job's
    /// `spec.json`.
    #[serde(default, skip_serializing)]
    pub set_env_from_file: BTreeMap<String, PathBuf>,
    /// Stop the worker after this long whatever it is doing, 1-1440.
    /// Default 240. Its earlier name, `timeout_minutes`, is accepted too,
    /// and is the name written to a job's `spec.json`, so a client from
    /// before the rename can still read it.
    #[serde(rename(serialize = "timeout_minutes"), alias = "timeout_minutes")]
    pub max_minutes: Option<u64>,
    /// Stop the worker when it has shown no progress for this long, 1-1440;
    /// 0 turns the idle stop off, leaving only `max_minutes`. Default 20.
    /// Progress is new output, a new commit, a change to the handoff file,
    /// or a tool call running; `extend_job` can push the deadline out
    /// (docs/design.md, "Worker deadlines"). A client.toml with this key
    /// is refused by clients from before it was added. Never written to a
    /// job's `spec.json`, which carries the value as `idle_timeout_ms`, so a
    /// client from before this key can still read the spec.
    #[serde(default, skip_serializing)]
    pub idle_timeout_minutes: Option<u64>,
    /// For a `claude-stream-json` worker: how long the worker may stay
    /// alive after its final `result` event before it is stopped with
    /// SIGTERM, then SIGKILL, in seconds; 0 turns the rule off, and values
    /// above 3600 are clamped to 3600. Default 60.
    /// The job's outcome then comes from the result event
    /// (docs/design.md, "Worker deadlines"). Ignored for other formats. A
    /// client.toml with this key is refused by clients from before it was
    /// added. Never written to a job's `spec.json`, which carries the value
    /// as `result_grace_ms`.
    #[serde(default, skip_serializing)]
    pub result_grace_seconds: Option<u64>,
    /// At most this many jobs of this worker run at once on this machine
    /// (per state directory); further dispatches are queued. Unset:
    /// unlimited. 0 counts as 1. A client.toml with this key is refused by clients from
    /// before it was added.
    #[serde(default)]
    pub max_jobs: Option<u32>,
    /// `gateway = true` sets `AUTOBAHN_GATEWAY_URL` and
    /// `AUTOBAHN_GATEWAY_TOKEN` in the worker's environment, after the
    /// allowlist; the agent's own configuration sends its requests there
    /// (docs/inference-gateway.md, A2).
    /// A client.toml with this key is refused by clients from before it
    /// was added. Never written to a job's `spec.json`, so a client from
    /// before this key can still read the spec.
    #[serde(default, skip_serializing)]
    pub gateway: bool,
    /// Marks a worker whose model needs a lease
    /// (docs/inference-gateway.md, A4). `needs_lease`, `lease_wait_s` and
    /// `lease_ttl_s` are parsed and have no effect yet. A client.toml with this
    /// key is refused by clients from before it was added. Never written to
    /// a job's `spec.json`.
    #[serde(default, skip_serializing)]
    pub needs_lease: bool,
    /// What this worker is good and bad at, shown to the dispatching session.
    pub notes: Option<String>,
    /// Format of the session record the agent writes to `{trajectory_dir}`:
    /// `"pi-session-jsonl"` for pi run with `--session-dir {trajectory_dir}`,
    /// `"claude-stream-json"` for Claude Code run with
    /// `--output-format stream-json --verbose` and `trajectory_stdout = true`,
    /// or `"antigravity-stream-json"` for Antigravity (`agy`) run with
    /// `--output-format stream-json` and `trajectory_stdout = true`
    /// (usage-only: token and turn counts are extracted and uploaded, while
    /// the transcript content is kept out of the attempt).
    pub trajectory_format: Option<String>,
    /// Write the worker's stdout to `stdout.jsonl` in `{trajectory_dir}`
    /// instead of the job's log, for an agent that prints its session
    /// record. stderr still goes to the log. Only that file is uploaded;
    /// other files the worker writes to `{trajectory_dir}` are not.
    /// Requires `trajectory_format`.
    #[serde(default)]
    pub trajectory_stdout: bool,
    /// The name shown in the commit trailer, e.g. `Qwen/Qwen3.8-27B` or
    /// `Inkling 2 Mini`, for when `model` is a pi provider ID such as
    /// `local-mac/inkling-2-mini`. Unset or blank: `model`, then `agent`. A
    /// 0.1.10 client refuses a client.toml with this key. It is left out of
    /// `spec.json` when unset, so a 0.1.10 binary can still read the spec.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_name: Option<String>,
    /// The trailer line added to the job's commits, e.g.
    /// `Co-Authored-By: {model} <noreply@localhost>`. Every `{model}` is
    /// replaced with `model_name`, else `model`; a worker that uses `{model}`
    /// with neither set is refused. Unset, the line is
    /// `Co-Authored-By: <model_name, else model, else agent> <noreply@localhost>`.
    /// `""` turns it off. A Claude Code worker adds its own
    /// `Co-Authored-By`; set `attribution = ""` on it to avoid a second one.
    /// Added by a git hook to commits
    /// made with `git commit` (including `--no-verify` and `--amend`),
    /// merges, cherry-picks, reverts and `git rebase` (not `--apply`), and
    /// by the client to its own commit.
    pub attribution: Option<String>,
    /// Replaces the top-level `autobahn_mcp_servers` for this worker, for a
    /// `command` that starts the agent in a profile with other MCP server
    /// names. A client.toml with this key is refused by clients from before
    /// it was added. Never written to a job's `spec.json` worker table; the
    /// spec carries the resolved list.
    #[serde(default, skip_serializing)]
    pub autobahn_mcp_servers: Option<Vec<String>>,
}

impl WorkerConfig {
    /// This worker's table in [`Config::worker_view`]: every field but
    /// `token`, `set_env` and `set_env_from_file`, which may hold
    /// credentials. The destructuring names every field with no `..`, so a
    /// field added to `WorkerConfig` fails to compile here until someone
    /// decides whether a sandboxed worker may read it (AB-2384). Dispatch
    /// writes the view as TOML, which leaves out the `skip_serializing`
    /// fields as well (`subscription`, `api_credit`, `idle_timeout_minutes`,
    /// `result_grace_seconds`, `gateway`, `needs_lease`,
    /// `autobahn_mcp_servers`); no tool a worker's client serves reads them
    /// (AB-4316).
    pub fn worker_view(&self) -> WorkerConfig {
        let WorkerConfig {
            agent,
            model,
            billing,
            subscription,
            api_credit,
            headless,
            command,
            token: _,
            token_env,
            env,
            set_env: _,
            set_env_from_file: _,
            max_minutes,
            idle_timeout_minutes,
            result_grace_seconds,
            max_jobs,
            gateway,
            needs_lease,
            notes,
            trajectory_format,
            trajectory_stdout,
            model_name,
            attribution,
            autobahn_mcp_servers,
        } = self;
        WorkerConfig {
            agent: agent.clone(),
            model: model.clone(),
            billing: *billing,
            subscription: subscription.clone(),
            api_credit: api_credit.clone(),
            headless: *headless,
            command: command.clone(),
            token: None,
            token_env: token_env.clone(),
            env: env.clone(),
            set_env: BTreeMap::new(),
            set_env_from_file: BTreeMap::new(),
            max_minutes: *max_minutes,
            idle_timeout_minutes: *idle_timeout_minutes,
            result_grace_seconds: *result_grace_seconds,
            max_jobs: *max_jobs,
            gateway: *gateway,
            needs_lease: *needs_lease,
            notes: notes.clone(),
            trajectory_format: trajectory_format.clone(),
            trajectory_stdout: *trajectory_stdout,
            model_name: model_name.clone(),
            attribution: attribution.clone(),
            autobahn_mcp_servers: autobahn_mcp_servers.clone(),
        }
    }
}

impl Config {
    /// The MCP server names that count as autobahn's for `worker`: its own
    /// list, else the top-level one, else [`default_mcp_servers`].
    pub fn mcp_servers(&self, worker: &WorkerConfig) -> Vec<String> {
        worker
            .autobahn_mcp_servers
            .clone()
            .or_else(|| self.autobahn_mcp_servers.clone())
            .unwrap_or_else(default_mcp_servers)
    }

    /// What a sandboxed worker's own client reads in place of client.toml,
    /// which the profile denies it (AB-2361): the server URL `server`, the
    /// billing switch, the dispatch policy and the workers without their
    /// `token`, `set_env` and `set_env_from_file`, for `list_workers`.
    /// Every other table (roles, maintain, gateway, memory, push and the
    /// rest) is left out: a worker's client refuses the tools that use
    /// them, and some name tokens.
    pub fn worker_view(&self, server: &str) -> Config {
        let workers = self
            .workers
            .iter()
            .map(|(name, w)| (name.clone(), w.worker_view()))
            .collect();
        Config {
            server: Some(server.to_string()),
            allow_api_billing: self.allow_api_billing,
            dispatch_policy: self.dispatch_policy.clone(),
            workers,
            ..Config::default()
        }
    }

    /// `$AUTOBAHN_CONFIG`, else `$XDG_CONFIG_HOME/autobahn/client.toml`, else
    /// `~/.config/autobahn/client.toml`.
    pub fn default_path() -> Option<PathBuf> {
        if let Some(p) = std::env::var_os(crate::dispatch::CONFIG_ENV) {
            return Some(PathBuf::from(p));
        }
        let base = match std::env::var_os("XDG_CONFIG_HOME") {
            Some(x) => PathBuf::from(x),
            None => PathBuf::from(std::env::var_os("HOME")?).join(".config"),
        };
        Some(base.join("autobahn").join("client.toml"))
    }

    /// Load the file at `path`; a missing file is an empty config.
    pub fn load(path: &Path) -> Result<Self> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        Self::parse(path, &text)
    }

    /// Parse `text`, the contents of the file at `path`, and check the
    /// file's mode if it holds tokens.
    pub(crate) fn parse(path: &Path, text: &str) -> Result<Self> {
        let cfg: Config =
            toml::from_str(text).with_context(|| format!("parsing {}", path.display()))?;
        cfg.check_subscriptions()
            .with_context(|| format!("in {}", path.display()))?;
        cfg.check_leads()
            .with_context(|| format!("in {}", path.display()))?;
        cfg.host
            .check(crate::host::total_mib(Path::new(crate::host::MEMINFO)))
            .with_context(|| format!("in {}", path.display()))?;
        #[cfg(unix)]
        if cfg
            .workers
            .values()
            .any(|w| w.token.is_some() || !w.set_env.is_empty())
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(path)?.permissions().mode();
            if mode & 0o077 != 0 {
                bail!(
                    "{} holds tokens or set_env values but is readable by others (mode {:o}); \
                     chmod 600 it",
                    path.display(),
                    mode & 0o777
                );
            }
        }
        Ok(cfg)
    }

    /// The `[subscriptions]` references of workers and `[leads]`, and each
    /// entry's share (AB-2514).
    fn check_subscriptions(&self) -> Result<()> {
        for (name, s) in &self.subscriptions {
            // The name becomes part of a notice file's name, so keep it to
            // one path segment's worth of safe characters.
            if name.is_empty()
                || !name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
            {
                bail!(
                    "subscriptions.{name:?}: the name may hold only ASCII letters, digits, \
                     '-', '_' and '.'"
                );
            }
            if let Some(share) = s.automatic_share
                && !(0.0..=1.0).contains(&share)
            {
                bail!("subscriptions.{name}: automatic_share must be between 0 and 1");
            }
            if let Some(share) = s.burn_share
                && !(0.0..=1.0).contains(&share)
            {
                bail!("subscriptions.{name}: burn_share must be between 0 and 1");
            }
            // The window is a week long; a burn window as long would be
            // open from the window's start.
            if let Some(h) = s.burn_window_hours
                && !(0.0..168.0).contains(&h)
            {
                bail!(
                    "subscriptions.{name}: burn_window_hours must be at least 0 and under \
                     168 (the weekly window)"
                );
            }
            // The usage request carries the account's OAuth token as a
            // bearer header; a plain-http URL would send it in clear text.
            // Loopback is allowed so tests can run a local endpoint. Parse
            // the URL rather than match prefixes: in
            // "http://localhost:x@evil.example/" the host is evil.example,
            // the text before the "@" is userinfo.
            if let Some(url) = &s.usage_url {
                check_token_url(url, &format!("subscriptions.{name}: usage_url"))?;
            }
            // Only claude has a usage reader (AB-3041): another vendor's
            // subscription states its standing outright, and never names a
            // Claude login to read.
            if s.vendor() != DEFAULT_VENDOR {
                let v = s.vendor();
                if !matches!(s.automatic_share, Some(x) if x == 0.0 || x == 1.0) {
                    bail!(
                        "subscriptions.{name}: vendor {v:?} has no usage reader, so its \
                         budget cannot be gated; set automatic_share = 1 (never paused) or \
                         0 (paused)"
                    );
                }
                for (key, set) in [
                    ("credentials", s.credentials.is_some()),
                    ("keychain_service", s.keychain_service.is_some()),
                    ("usage_url", s.usage_url.is_some()),
                ] {
                    if set {
                        bail!(
                            "subscriptions.{name}: {key} reads a Claude login, which vendor \
                             {v:?} does not have"
                        );
                    }
                }
            }
            if s.profile_env.is_some() && s.profile.is_none() {
                bail!("subscriptions.{name}: profile_env without profile has nothing to point at");
            }
            // A claude login is metered from `<profile>/.credentials.json`;
            // a launch that sets the profile in another variable runs
            // another login than the one the budget reads.
            if s.vendor() == DEFAULT_VENDOR
                && let Some(e) = s.profile_env.as_deref()
                && e != CLAUDE_PROFILE_ENV
            {
                bail!(
                    "subscriptions.{name}: profile_env = {e:?} for vendor \"claude\": the claude \
                     CLI reads its login from {CLAUDE_PROFILE_ENV}, which the usage reading \
                     meters, so leave profile_env out or set it to {CLAUDE_PROFILE_ENV}"
                );
            }
            if s.profile.is_some() && s.profile_env().is_none() {
                bail!(
                    "subscriptions.{name}: vendor {:?} has no known profile variable; set \
                     profile_env to the variable its CLI reads the profile directory from",
                    s.vendor()
                );
            }
            if let Some(c) = &s.api_credit {
                let at = |k: &str| format!("subscriptions.{name}.api_credit: {k}");
                if !c.grant_usd.is_finite() || c.grant_usd <= 0.0 {
                    bail!("{} must be above 0", at("grant_usd"));
                }
                if !(1..=31).contains(&c.cycle_day) {
                    bail!("{} must be a day of the month, 1 to 31", at("cycle_day"));
                }
                if !(0.0..c.grant_usd).contains(&c.reserve_usd) {
                    bail!(
                        "{} must be at least 0 and under grant_usd",
                        at("reserve_usd")
                    );
                }
                // A month is at least 28 days; a longer window would be open
                // from the cycle's start.
                if let Some(h) = c.burn_window_hours
                    && !(0.0..28.0 * 24.0).contains(&h)
                {
                    bail!(
                        "{} must be at least 0 and under 672 (the shortest cycle)",
                        at("burn_window_hours")
                    );
                }
                // An unfiltered cost query counts the whole organization,
                // including spend the credit does not cover (AB-3275).
                if c.admin_key_env.is_some() && c.api_key_id.is_none() && c.workspace_id.is_none() {
                    bail!(
                        "subscriptions.{name}.api_credit: with admin_key_env, api_key_id or \
                         workspace_id is required, so the cost query is never unfiltered"
                    );
                }
                if let Some(url) = &c.cost_url {
                    check_token_url(url, &format!("subscriptions.{name}.api_credit: cost_url"))?;
                }
            }
        }
        let named = |what: &str, sub: &str| -> Result<()> {
            if !self.subscriptions.contains_key(sub) {
                bail!("{what} names subscription {sub:?}, which [subscriptions] does not have");
            }
            Ok(())
        };
        for (name, w) in &self.workers {
            if let Some(sub) = &w.subscription {
                named(&format!("worker {name}"), sub)?;
                if w.billing != Billing::Subscription {
                    bail!(
                        "worker {name} names a subscription but its billing is not \
                         \"subscription\", so no subscription quota applies to it"
                    );
                }
            }
            if let Some(sub) = &w.api_credit {
                named(&format!("worker {name}"), sub)?;
                if w.billing != Billing::Api {
                    bail!(
                        "worker {name} names an api_credit pool but its billing is not \
                         \"api\", so its jobs do not spend that credit"
                    );
                }
                if self
                    .subscriptions
                    .get(sub)
                    .is_some_and(|s| s.api_credit.is_none())
                {
                    bail!(
                        "worker {name} names the api_credit of subscription {sub:?}, which \
                         has no [subscriptions.{sub}.api_credit] table"
                    );
                }
            }
        }
        if let Some(sub) = &self.leads.subscription {
            named("[leads]", sub)?;
            if !self.leads.subscriptions.is_empty() {
                bail!(
                    "[leads] sets both subscription and subscriptions; use subscriptions \
                     alone (its first entry is the primary)"
                );
            }
        }
        let list = &self.leads.subscriptions;
        for (i, sub) in list.iter().enumerate() {
            named("[leads] subscriptions", sub)?;
            if list[..i].contains(sub) {
                bail!("[leads] subscriptions lists {sub:?} twice");
            }
            // The launch selects the login by the profile; without one,
            // every candidate would run the same login.
            if list.len() > 1
                && self
                    .subscriptions
                    .get(sub)
                    .is_some_and(|s| s.profile.is_none())
            {
                bail!(
                    "[leads] subscriptions lists {sub:?}, which has no profile; with more \
                     than one subscription the launch selects the login by profile (AB-3041)"
                );
            }
        }
        Ok(())
    }

    /// Refuse a `[leads.projects]` value the server would refuse on every
    /// `lead_demand` call (AB-3694).
    fn check_leads(&self) -> Result<()> {
        for (key, p) in &self.leads.projects {
            if let Some(m) = p
                .ready_aged_minutes
                .filter(|m| !(1..=MAX_LEAD_READY_AGED_MINUTES).contains(m))
            {
                bail!(
                    "[leads.projects.{key}] ready_aged_minutes must be 1 to \
                     {MAX_LEAD_READY_AGED_MINUTES}, not {m}"
                );
            }
        }
        Ok(())
    }

    /// The `[subscriptions]` entry `w`'s jobs bill, when its billing is
    /// subscription and it names one (AB-2514).
    pub fn subscription_of<'a>(
        &'a self,
        w: &'a WorkerConfig,
    ) -> Option<(&'a str, &'a SubscriptionConfig)> {
        if w.billing != Billing::Subscription {
            return None;
        }
        let name = w.subscription.as_deref()?;
        Some((name, self.subscriptions.get(name)?))
    }

    /// The `[subscriptions]` entries lead launches may run under, in the
    /// owner's order: `[leads] subscriptions` when set, else `[leads]
    /// subscription` alone (AB-3041). An entry the `[subscriptions]` table
    /// does not have is left out (`check_subscriptions` refuses it at parse;
    /// this also guards a built `Config`).
    pub fn lead_subscriptions(&self) -> Vec<(&str, &SubscriptionConfig)> {
        let names: Vec<&str> = if self.leads.subscriptions.is_empty() {
            self.leads.subscription.as_deref().into_iter().collect()
        } else {
            self.leads
                .subscriptions
                .iter()
                .map(String::as_str)
                .collect()
        };
        names
            .into_iter()
            .filter_map(|n| Some((n, self.subscriptions.get(n)?)))
            .collect()
    }

    /// The primary `[subscriptions]` entry lead sessions bill (AB-2514):
    /// the first of [`Self::lead_subscriptions`]. The launch may route a
    /// lead to a later one (AB-3041).
    pub fn lead_subscription(&self) -> Option<(&str, &SubscriptionConfig)> {
        self.lead_subscriptions().into_iter().next()
    }

    /// The monthly API-credit pool `w`'s jobs spend, when its billing is
    /// api and it names one (AB-3041): the subscription's name, its table
    /// and the credit table.
    pub fn credit_of<'a>(
        &'a self,
        w: &'a WorkerConfig,
    ) -> Option<(&'a str, &'a SubscriptionConfig, &'a ApiCreditConfig)> {
        if w.billing != Billing::Api {
            return None;
        }
        let name = w.api_credit.as_deref()?;
        let sub = self.subscriptions.get(name)?;
        Some((name, sub, sub.api_credit.as_ref()?))
    }

    /// Why `name` may not be dispatched, or `Ok` if it may.
    pub fn check_dispatch(&self, name: &str) -> Result<&WorkerConfig> {
        let w = self
            .workers
            .get(name)
            .with_context(|| format!("no worker named {name:?} in the client config"))?;
        w.check(name, self.allow_api_billing)?;
        Ok(w)
    }
}

/// Refuse `url` (named `what` in the error) unless it is https, or plain
/// http to a parsed loopback host (for tests): the request it is used for
/// carries an account credential, which a plain-http URL would send in
/// clear text. Userinfo is refused in every scheme.
fn check_token_url(url: &str, what: &str) -> Result<()> {
    let parsed = url::Url::parse(url).map_err(|e| anyhow!("{what}: {e}"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("{what} must not carry userinfo");
    }
    let loopback = match parsed.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        None => false,
    };
    if !(parsed.scheme() == "https" || (parsed.scheme() == "http" && loopback)) {
        bail!(
            "{what} must use https (the request carries the account's credential); plain \
             http is allowed only to a loopback address"
        );
    }
    Ok(())
}

/// Why no worker key may set the variable `name`, if none may: dispatch owns
/// the `AUTOBAHN_` names, and the git names would point git at another
/// repository or replace the job's git configuration (docs/design.md, "Fixed
/// environment values").
fn reserved_env(name: &str) -> Option<&'static str> {
    if name.starts_with("AUTOBAHN_") {
        return Some("names starting with AUTOBAHN_ are set by dispatch");
    }
    if name.starts_with("GIT_CONFIG_") {
        return Some("names starting with GIT_CONFIG_ carry the job's git configuration");
    }
    [
        "GIT_DIR",
        "GIT_COMMON_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
    ]
    .contains(&name)
    .then_some("it points git away from the job's worktree")
}

/// Whether `k` can name an environment variable.
pub(crate) fn valid_env_name(k: &str) -> bool {
    let mut c = k.chars();
    c.next()
        .is_some_and(|f| f.is_ascii_alphabetic() || f == '_')
        && c.all(|x| x.is_ascii_alphanumeric() || x == '_')
}

/// Reject a value `git interpret-trailers --parse` does not read back as
/// exactly this one trailer.
fn check_trailer(line: &str) -> Result<()> {
    use std::io::Write;
    if line.contains(['\n', '\r']) {
        bail!("{line:?} must be a single line");
    }
    let mut child = std::process::Command::new("git")
        .args(["interpret-trailers", "--parse"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("running git interpret-trailers")?;
    // A blank line first, so the line is read as a trailer block rather
    // than as the message subject.
    child
        .stdin
        .take()
        .context("no stdin")?
        .write_all(format!("subject\n\n{line}\n").as_bytes())?;
    let out = child.wait_with_output()?;
    let parsed = String::from_utf8_lossy(&out.stdout);
    if !out.status.success() || parsed.trim_end() != line.trim_end() {
        bail!("{line:?} is not a single `Key: value` trailer");
    }
    Ok(())
}

impl WorkerConfig {
    /// The hard cap on a job's run time: `max_minutes`, default 240,
    /// clamped to 1-1440.
    pub fn max_duration(&self) -> Duration {
        Duration::from_secs(
            60 * self
                .max_minutes
                .unwrap_or(DEFAULT_MAX_MINUTES)
                .clamp(1, 24 * 60),
        )
    }

    /// How long the worker may show no progress: `idle_timeout_minutes`,
    /// default 20, clamped to 1-1440; `None` for 0, which turns it off.
    pub fn idle_timeout(&self) -> Option<Duration> {
        match self.idle_timeout_minutes.unwrap_or(DEFAULT_IDLE_MINUTES) {
            0 => None,
            m => Some(Duration::from_secs(60 * m.min(24 * 60))),
        }
    }

    /// How long a `claude-stream-json` worker may stay alive after its
    /// final `result` event: `result_grace_seconds`, default 60, with values
    /// above 3600 clamped to 3600; `None` for 0 (0 turns the rule off) and
    /// for any other trajectory format.
    pub fn result_grace(&self) -> Option<Duration> {
        if self.trajectory_format.as_deref() != Some(crate::progress::CLAUDE_STREAM_JSON) {
            return None;
        }
        match self
            .result_grace_seconds
            .unwrap_or(crate::progress::RESULT_GRACE.as_secs())
        {
            0 => None,
            s => Some(Duration::from_secs(s.min(3600))),
        }
    }

    /// The names the worker's three environment keys use, with their key.
    fn env_names(&self) -> impl Iterator<Item = (&'static str, &str)> {
        let pass = self.env.iter().map(|n| ("env", n.as_str()));
        let set = self.set_env.keys().map(|n| ("set_env", n.as_str()));
        let file = self.set_env_from_file.keys();
        pass.chain(set)
            .chain(file.map(|n| ("set_env_from_file", n.as_str())))
    }

    /// The rules on `env`, `set_env` and `set_env_from_file` that need only
    /// the configuration (docs/design.md, "Fixed environment values").
    fn check_env_names(&self, name: &str) -> Result<()> {
        let mut seen: BTreeMap<&str, &str> = BTreeMap::new();
        for (key, var) in self.env_names() {
            if let Some(why) = reserved_env(var) {
                bail!("worker {name} has {var} in {key}, which no worker may set: {why}");
            }
            if key != "env" && !valid_env_name(var) {
                bail!("worker {name}: {var:?} in {key} is not a variable name");
            }
            if self.billing != Billing::Api && is_billing_var(var) {
                let how = if key == "env" { "passes" } else { "sets" };
                bail!(
                    "worker {name} {how} {var} through {key}, which can switch it to API billing"
                );
            }
            if let Some(other) = seen.insert(var, key)
                && other != key
            {
                bail!("worker {name} has {var} in both {other} and {key}; keep it in one");
            }
        }
        Ok(())
    }

    /// The values `set_env` and `set_env_from_file` give the worker. Reads
    /// the files. An error names the variable and its file, never a value.
    pub fn fixed_env(&self, name: &str) -> Result<Vec<(String, String)>> {
        let mut out: Vec<(String, String)> = self
            .set_env
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (k, path) in &self.set_env_from_file {
            let text = std::fs::read(path)
                .map_err(anyhow::Error::from)
                .and_then(|b| String::from_utf8(b).map_err(|_| anyhow::anyhow!("not UTF-8")))
                .with_context(|| {
                    format!(
                        "worker {name}: reading {} for {k} (set_env_from_file)",
                        path.display()
                    )
                })?;
            let v = text
                .strip_suffix("\r\n")
                .or_else(|| text.strip_suffix('\n'))
                .unwrap_or(&text);
            out.push((k.clone(), v.to_string()));
        }
        if let Some((k, _)) = out.iter().find(|(_, v)| v.contains('\0')) {
            bail!("worker {name}: the value for {k} has a NUL byte");
        }
        Ok(out)
    }

    /// The billing and safety policy for running this worker headless.
    pub fn check(&self, name: &str, allow_api_billing: bool) -> Result<()> {
        if !self.headless {
            bail!("worker {name} is interactive-only (headless = false)");
        }
        if self.billing == Billing::Api && !allow_api_billing {
            bail!(
                "worker {name} bills per token through an API; set allow_api_billing = true to permit it"
            );
        }
        if self.command.is_empty() {
            bail!("worker {name} has an empty command");
        }
        if self.billing != Billing::Api
            && let Some(a) = self
                .command
                .iter()
                .find(|a| API_BILLING_ARGS.contains(&a.as_str()))
        {
            bail!("worker {name} passes {a}, which forces API billing");
        }
        self.check_env_names(name)?;
        if self.trajectory_stdout && self.trajectory_format.is_none() {
            bail!("worker {name} sets trajectory_stdout but no trajectory_format");
        }
        if self.trajectory_format.as_deref() == Some(autobahn_types::ANTIGRAVITY_STREAM)
            && !self.trajectory_stdout
        {
            bail!(
                "worker {name} sets trajectory_format = {:?} without trajectory_stdout = true",
                autobahn_types::ANTIGRAVITY_STREAM
            );
        }
        if self.command.iter().any(|a| a.contains("{model}")) && self.model.is_none() {
            bail!("worker {name} uses {{model}} but sets no model");
        }
        if let Some(a) = &self.attribution
            && a.contains("{model}")
            && self.model_name().is_none()
            && self.model.is_none()
        {
            bail!(
                "worker {name}: attribution uses {{model}} but sets neither model_name nor model"
            );
        }
        if let Some(line) = self.attribution_line() {
            let what = if self.attribution.is_some() {
                format!("worker {name}: attribution")
            } else {
                format!("worker {name}: default trailer from model_name/model")
            };
            check_trailer(&line).with_context(|| what)?;
        }
        Ok(())
    }

    /// `model_name`, treated as unset when empty or only whitespace.
    fn model_name(&self) -> Option<&str> {
        self.model_name.as_deref().filter(|n| !n.trim().is_empty())
    }

    /// The trailer line for this worker's commits, or `None` when it is
    /// turned off with `attribution = ""`.
    pub fn attribution_line(&self) -> Option<String> {
        let who = self
            .model_name()
            .or(self.model.as_deref())
            .unwrap_or(&self.agent);
        match &self.attribution {
            Some(a) if a.is_empty() => None,
            Some(a) => Some(a.replace("{model}", who)),
            None => Some(format!("Co-Authored-By: {who} <noreply@localhost>")),
        }
    }

    /// The worker's autobahn token.
    pub fn resolve_token(&self, name: &str, env: &[(String, String)]) -> Result<String> {
        if let Some(t) = &self.token {
            return Ok(t.clone());
        }
        if let Some(var) = &self.token_env {
            return env
                .iter()
                .find(|(k, _)| k == var)
                .map(|(_, v)| v.clone())
                .with_context(|| format!("worker {name}: {var} is not set"));
        }
        bail!("worker {name} has neither token nor token_env")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worker() -> WorkerConfig {
        WorkerConfig {
            agent: "claude-code".into(),
            model: None,
            billing: Billing::Subscription,
            subscription: None,
            api_credit: None,
            headless: true,
            command: vec!["claude".into(), "-p".into(), "{prompt}".into()],
            token: Some("t".into()),
            token_env: None,
            env: vec![],
            set_env: BTreeMap::new(),
            set_env_from_file: BTreeMap::new(),
            max_minutes: None,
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

    fn parse_worker(extra: &str) -> std::result::Result<WorkerConfig, toml::de::Error> {
        toml::from_str(&format!(
            "agent = \"pi\"\nbilling = \"local\"\ncommand = [\"pi\"]\n{extra}"
        ))
    }

    /// The `[host]` table of AB-4231: zero and inverted values are refused
    /// at parse, and a floor above the host's total memory is refused when
    /// the total is known.
    #[test]
    fn host_values_that_cannot_gate_are_refused() {
        let host = |text: &str| toml::from_str::<HostConfig>(text).unwrap();
        let refused = |text: &str, total: Option<u64>, what: &str| {
            let e = format!("{:#}", host(text).check(total).unwrap_err());
            assert!(e.contains(what), "{e} lacks {what}");
        };
        refused("min_available_mib = 0", None, "min_available_mib");
        refused("max_agent_jobs = 0", None, "max_agent_jobs");
        refused("job_memory_high_mib = 0", None, "job_memory_high_mib");
        // The floor against MemTotal, when the host's total is known.
        refused(
            "min_available_mib = 9000",
            Some(8192),
            "not under this host's MemTotal",
        );
        host("min_available_mib = 9000").check(None).unwrap();
        // A floor of all the memory can never pass (M10 of the review).
        refused(
            "min_available_mib = 8192",
            Some(8192),
            "not under this host's MemTotal",
        );
        host("min_available_mib = 8191").check(Some(8192)).unwrap();
        // MemoryMax under MemoryHigh would undercut the reclaim threshold.
        refused(
            "lead_memory_high_mib = 2048\nlead_memory_max_mib = 1024",
            None,
            "lead_memory_max_mib",
        );
        refused(
            "job_memory_high_mib = 2048\njob_memory_max_mib = 1024",
            None,
            "job_memory_max_mib",
        );
        host("job_memory_high_mib = 1024\njob_memory_max_mib = 1024")
            .check(None)
            .unwrap();
        // Negative values are not a u64.
        assert!(toml::from_str::<HostConfig>("min_available_mib = -1").is_err());
        assert!(toml::from_str::<HostConfig>("max_agent_jobs = -2").is_err());
        // The gates and the scope properties read back.
        let h = host(
            "min_available_mib = 8192\nmax_agent_jobs = 4\n\
             lead_memory_high_mib = 24576\nlead_memory_max_mib = 32768\n\
             job_memory_high_mib = 12288\n",
        );
        h.check(Some(128000)).unwrap();
        assert!(h.gates());
        assert_eq!(
            h.lead_properties(),
            [
                "--property=MemoryHigh=24576M",
                "--property=MemoryMax=32768M"
            ]
        );
        assert_eq!(h.job_properties(), ["--property=MemoryHigh=12288M"]);
        assert!(!HostConfig::default().gates());
        assert!(HostConfig::default().lead_properties().is_empty());
        // Loading a client.toml runs the check (M4 of the review).
        let e =
            Config::parse(Path::new("client.toml"), "[host]\nmax_agent_jobs = 0\n").unwrap_err();
        assert!(format!("{e:#}").contains("max_agent_jobs"), "{e:#}");
        Config::parse(Path::new("client.toml"), "[host]\nmax_agent_jobs = 2\n").unwrap();
        // A cap the leads alone can fill is warned about (M6).
        let leads = |n: u32| LeadsConfig {
            enabled: true,
            max_concurrent: Some(n),
            ..LeadsConfig::default()
        };
        let h = host("max_agent_jobs = 4");
        assert!(
            h.cap_warning(&leads(4))
                .unwrap()
                .contains("max_concurrent (4)")
        );
        assert!(h.cap_warning(&leads(5)).is_some());
        assert_eq!(h.cap_warning(&leads(3)), None);
        assert_eq!(h.cap_warning(&LeadsConfig::default()), None);
        assert_eq!(HostConfig::default().cap_warning(&leads(9)), None);
    }

    /// The pacing keys of AB-3628: defaults when unset, values when set.
    #[test]
    fn subscription_pacing_keys_parse_with_defaults() {
        let parse = |text: &str| Config::parse(Path::new("client.toml"), text).unwrap();
        let d = &parse("[subscriptions.a]\n").subscriptions["a"];
        assert_eq!(d.pacing(), Pacing::Linear);
        assert_eq!(d.burn_window_hours(), 12.0);
        assert_eq!(d.burn_share(), 1.0);
        let s = &parse(
            "[subscriptions.a]\npacing = \"none\"\nburn_window_hours = 0\n\
             burn_share = 0.8\n",
        )
        .subscriptions["a"];
        assert_eq!(s.pacing(), Pacing::None);
        assert_eq!(s.burn_window_hours(), 0.0);
        assert_eq!(s.burn_share(), 0.8);
        let s = &parse("[subscriptions.a]\npacing = \"linear\"\nburn_window_hours = 6.5\n")
            .subscriptions["a"];
        assert_eq!(s.pacing(), Pacing::Linear);
        assert_eq!(s.burn_window_hours(), 6.5);
        let s = &parse("[subscriptions.a]\nautomatic_share = 0.25\n").subscriptions["a"];
        assert_eq!(s.automatic_share(), 0.25);
    }

    #[test]
    fn subscriptions_resolve_and_bad_references_are_refused() {
        let parse = |text: &str| Config::parse(Path::new("client.toml"), text);
        let err = |text: &str| format!("{:#}", parse(text).unwrap_err());
        let cfg = parse(
            "[subscriptions.anthropic]\nautomatic_share = 0.5\n\
             [workers.claude]\nagent = \"claude-code\"\nbilling = \"subscription\"\n\
             command = [\"claude\"]\nsubscription = \"anthropic\"\n\
             [leads]\nsubscription = \"anthropic\"\n",
        )
        .unwrap();
        let w = &cfg.workers["claude"];
        assert_eq!(cfg.subscription_of(w).unwrap().0, "anthropic");
        assert_eq!(cfg.lead_subscription().unwrap().0, "anthropic");
        // spec.json never carries the key, so older clients read the spec.
        let v = serde_json::to_value(w).unwrap();
        assert!(v.get("subscription").is_none());
        // A local-billed worker is outside every subscription quota.
        let mut local = w.clone();
        local.billing = Billing::Local;
        assert_eq!(cfg.subscription_of(&local), None);

        let e = err(
            "[workers.c]\nagent = \"a\"\nbilling = \"subscription\"\ncommand = [\"c\"]\n\
             subscription = \"x\"\n",
        );
        assert!(e.contains("names subscription \"x\""), "{e}");
        let e = err(
            "[subscriptions.a]\n[workers.c]\nagent = \"a\"\nbilling = \"local\"\n\
             command = [\"c\"]\nsubscription = \"a\"\n",
        );
        assert!(e.contains("billing is not \"subscription\""), "{e}");
        let e = err("[leads]\nsubscription = \"x\"\n");
        assert!(e.contains("[leads] names subscription \"x\""), "{e}");
        let e = err("[subscriptions.a]\nautomatic_share = 1.5\n");
        assert!(e.contains("between 0 and 1"), "{e}");
        for v in ["-0.1", "1.5"] {
            let e = err(&format!("[subscriptions.a]\nburn_share = {v}\n"));
            assert!(e.contains("burn_share must be between 0 and 1"), "{e}");
        }
        for h in ["-1.0", "168.0"] {
            let e = err(&format!("[subscriptions.a]\nburn_window_hours = {h}\n"));
            assert!(e.contains("burn_window_hours"), "{e}");
        }
        let e = err("[subscriptions.a]\npacing = \"quadratic\"\n");
        assert!(e.contains("pacing"), "{e}");

        // The name becomes part of a notice file name: "org/one" would
        // write outside the notices directory and never be read back.
        let e = err("[subscriptions.\"org/one\"]\n");
        assert!(e.contains("ASCII letters"), "{e}");

        // The usage request carries the account's OAuth token: https only,
        // except to a loopback address for tests.
        let e = err("[subscriptions.a]\nusage_url = \"http://api.evil.example/usage\"\n");
        assert!(e.contains("https"), "{e}");
        for ok in [
            "https://api.anthropic.com/api/oauth/usage",
            "http://127.0.0.1:7999/usage",
            "http://localhost/usage",
            "http://[::1]:7999/usage",
        ] {
            parse(&format!("[subscriptions.a]\nusage_url = \"{ok}\"\n")).unwrap();
        }
        // A non-loopback host that merely starts with a loopback prefix.
        let e = err("[subscriptions.a]\nusage_url = \"http://localhost.evil.example/\"\n");
        assert!(e.contains("https"), "{e}");
        // Userinfo: in "http://localhost:x@evil.example/" the host is
        // evil.example ("localhost:x" is userinfo), and the token would go
        // to it over plain http. Refused in every scheme.
        for bad in [
            "http://localhost:x@evil.example/",
            "http://localhost:x@127.0.0.2:7999/",
            "https://u:p@api.example/usage",
        ] {
            let e = err(&format!("[subscriptions.a]\nusage_url = \"{bad}\"\n"));
            assert!(e.contains("userinfo"), "{bad}: {e}");
        }
        let e = err("[subscriptions.a]\nusage_url = \"not a url\"\n");
        assert!(e.contains("usage_url"), "{e}");
    }

    /// The routing keys of AB-3041: `[leads] subscriptions`, `vendor`,
    /// `profile` and `profile_env`, with their checks.
    #[test]
    fn lead_subscriptions_route_by_profile_and_are_checked() {
        let parse = |text: &str| Config::parse(Path::new("client.toml"), text);
        let err = |text: &str| format!("{:#}", parse(text).unwrap_err());
        let cfg = parse(
            "[subscriptions.a]\nprofile = \"~/.claude\"\n\
             [subscriptions.b]\nprofile = \"~/.claude-b\"\n\
             [leads]\nsubscriptions = [\"a\", \"b\"]\n",
        )
        .unwrap();
        let subs = cfg.lead_subscriptions();
        assert_eq!(subs.iter().map(|(n, _)| *n).collect::<Vec<_>>(), ["a", "b"]);
        // The primary is the first; vendor and profile_env default to
        // claude's.
        assert_eq!(cfg.lead_subscription().unwrap().0, "a");
        let a = &cfg.subscriptions["a"];
        assert_eq!(a.vendor(), "claude");
        assert_eq!(a.profile_env(), Some("CLAUDE_CONFIG_DIR"));
        assert_eq!(
            a.credentials_file().unwrap(),
            Path::new("~/.claude/.credentials.json")
        );
        // The singular key still works and is the one-entry list.
        let cfg = parse("[subscriptions.a]\n[leads]\nsubscription = \"a\"\n").unwrap();
        assert_eq!(cfg.lead_subscriptions().len(), 1);

        let e = err(
            "[subscriptions.a]\nprofile = \"/p\"\n[leads]\nsubscription = \"a\"\n\
             subscriptions = [\"a\"]\n",
        );
        assert!(e.contains("both subscription and subscriptions"), "{e}");
        let e = err("[leads]\nsubscriptions = [\"x\"]\n");
        assert!(e.contains("names subscription \"x\""), "{e}");
        let e =
            err("[subscriptions.a]\nprofile = \"/p\"\n[leads]\nsubscriptions = [\"a\", \"a\"]\n");
        assert!(e.contains("twice"), "{e}");
        // More than one entry: each selects its login by profile.
        let e = err("[subscriptions.a]\nprofile = \"/p\"\n[subscriptions.b]\n\
             [leads]\nsubscriptions = [\"a\", \"b\"]\n");
        assert!(e.contains("\"b\", which has no profile"), "{e}");
        // Another vendor has no known profile variable.
        let e = err("[subscriptions.g]\nvendor = \"agy\"\nautomatic_share = 1\nprofile = \"/p\"\n");
        assert!(e.contains("profile_env"), "{e}");
        let g = &parse(
            "[subscriptions.g]\nvendor = \"agy\"\nautomatic_share = 1\nprofile = \"/p\"\n\
             profile_env = \"AGY_HOME\"\n",
        )
        .unwrap()
        .subscriptions["g"];
        assert_eq!(g.profile_env(), Some("AGY_HOME"));
        // It never names a Claude login.
        assert_eq!(g.credentials_file(), None);
        // Another vendor has no usage reader: its standing is stated
        // outright, and no key that reads a Claude login is accepted.
        let e = err("[subscriptions.g]\nvendor = \"agy\"\n");
        assert!(e.contains("no usage reader"), "{e}");
        let e = err("[subscriptions.g]\nvendor = \"agy\"\nautomatic_share = 0.5\n");
        assert!(e.contains("no usage reader"), "{e}");
        parse("[subscriptions.g]\nvendor = \"agy\"\nautomatic_share = 0\n").unwrap();
        for key in [
            "credentials = \"/c.json\"",
            "keychain_service = \"k\"",
            "usage_url = \"https://u.example/\"",
        ] {
            let e = err(&format!(
                "[subscriptions.g]\nvendor = \"agy\"\nautomatic_share = 1\n{key}\n"
            ));
            assert!(e.contains("reads a Claude login"), "{e}");
        }
        let e = err("[subscriptions.a]\nprofile_env = \"X\"\n");
        assert!(e.contains("profile_env without profile"), "{e}");
        // A claude login is read from CLAUDE_CONFIG_DIR; another variable
        // would launch one login and meter another.
        let e = err("[subscriptions.a]\nprofile = \"/p\"\nprofile_env = \"HOME\"\n");
        assert!(
            e.contains("profile_env = \"HOME\" for vendor \"claude\""),
            "{e}"
        );
        parse("[subscriptions.a]\nprofile = \"/p\"\nprofile_env = \"CLAUDE_CONFIG_DIR\"\n")
            .unwrap();
    }

    /// The API-credit arm's keys (AB-3041; the reading is AB-3275).
    #[test]
    fn api_credit_tables_parse_and_are_checked() {
        let parse = |text: &str| Config::parse(Path::new("client.toml"), text);
        let err = |text: &str| format!("{:#}", parse(text).unwrap_err());
        const CREDIT: &str =
            "[subscriptions.a.api_credit]\ngrant_usd = 100\ncycle_day = 14\nreserve_usd = 0\n";
        let cfg = parse(&format!(
            "{CREDIT}admin_key_env = \"K\"\napi_key_id = \"apikey_1\"\n\
             [workers.burn]\nagent = \"claude-code\"\nbilling = \"api\"\n\
             command = [\"claude\"]\napi_credit = \"a\"\ntoken_env = \"T\"\n"
        ))
        .unwrap();
        let w = &cfg.workers["burn"];
        let (name, _, credit) = cfg.credit_of(w).unwrap();
        assert_eq!(name, "a");
        assert_eq!(credit.reserve_usd, 0.0);
        assert_eq!(credit.burn_window_hours(), 24.0);
        assert_eq!(credit.poll_minutes(), 30);
        assert_eq!(credit.stale_minutes(), 120);
        assert!(!credit.allow_over_credit);
        // spec.json never carries the key, so older clients read the spec.
        let v = serde_json::to_value(w).unwrap();
        assert!(v.get("api_credit").is_none());

        let e = err("[subscriptions.a.api_credit]\ncycle_day = 14\nreserve_usd = 0\n");
        assert!(e.contains("grant_usd"), "{e}");
        // The reserve is the owner's choice: required, 0 allowed.
        let e = err("[subscriptions.a.api_credit]\ngrant_usd = 100\ncycle_day = 14\n");
        assert!(e.contains("reserve_usd"), "{e}");
        let e = err(
            "[subscriptions.a.api_credit]\ngrant_usd = 100\ncycle_day = 14\nreserve_usd = -1\n",
        );
        assert!(e.contains("reserve_usd must be at least 0"), "{e}");
        let e =
            err("[subscriptions.a.api_credit]\ngrant_usd = 0\ncycle_day = 14\nreserve_usd = 0\n");
        assert!(e.contains("grant_usd must be above 0"), "{e}");
        for d in ["0", "32"] {
            let e = err(&format!(
                "[subscriptions.a.api_credit]\ngrant_usd = 100\ncycle_day = {d}\nreserve_usd = 0\n"
            ));
            assert!(e.contains("cycle_day"), "{e}");
        }
        let e = err(&CREDIT.replace("reserve_usd = 0", "reserve_usd = 100"));
        assert!(e.contains("under grant_usd"), "{e}");
        let e = err(&format!("{CREDIT}burn_window_hours = 672\n"));
        assert!(e.contains("burn_window_hours"), "{e}");
        // Unfiltered cost queries count the whole organization.
        let e = err(&format!("{CREDIT}admin_key_env = \"K\"\n"));
        assert!(e.contains("never unfiltered"), "{e}");
        // The cost request carries the admin key: https or loopback only.
        let e = err(&format!(
            "{CREDIT}cost_url = \"http://api.evil.example/\"\n"
        ));
        assert!(e.contains("https"), "{e}");
        parse(&format!("{CREDIT}cost_url = \"http://127.0.0.1:9/\"\n")).unwrap();

        // The worker key needs api billing and an api_credit table.
        let e = err(&format!(
            "{CREDIT}[workers.w]\nagent = \"a\"\nbilling = \"local\"\ncommand = [\"w\"]\n\
             api_credit = \"a\"\n"
        ));
        assert!(e.contains("billing is not \"api\""), "{e}");
        let e = err(
            "[subscriptions.a]\n[workers.w]\nagent = \"a\"\nbilling = \"api\"\n\
             command = [\"w\"]\napi_credit = \"a\"\n",
        );
        assert!(e.contains("no [subscriptions.a.api_credit] table"), "{e}");
        let e = err(
            "[workers.w]\nagent = \"a\"\nbilling = \"api\"\ncommand = [\"w\"]\n\
             api_credit = \"x\"\n",
        );
        assert!(e.contains("names subscription \"x\""), "{e}");
    }

    #[test]
    fn max_minutes_takes_the_old_name_and_writes_it() {
        let w = parse_worker("timeout_minutes = 90").unwrap();
        assert_eq!(w.max_minutes, Some(90));
        let w = parse_worker("max_minutes = 300").unwrap();
        assert_eq!(w.max_minutes, Some(300));
        assert!(parse_worker("max_minutes = 1\ntimeout_minutes = 2").is_err());
        // spec.json carries the old name, which every client reads.
        let v = serde_json::to_value(&w).unwrap();
        assert_eq!(v["timeout_minutes"], 300);
        assert!(v.get("max_minutes").is_none());
        assert!(v.get("idle_timeout_minutes").is_none());
        let back: WorkerConfig = serde_json::from_value(v).unwrap();
        assert_eq!(back.max_minutes, Some(300));
        // A set idle timeout is not written either: spec.json carries it as
        // `idle_timeout_ms`, and a client from before the key refuses it.
        let w = parse_worker("idle_timeout_minutes = 30").unwrap();
        assert_eq!(w.idle_timeout_minutes, Some(30));
        let v = serde_json::to_value(&w).unwrap();
        assert!(v.get("idle_timeout_minutes").is_none(), "{v}");
    }

    #[test]
    fn deadline_defaults_and_clamps() {
        let mut w = worker();
        assert_eq!(w.max_duration(), Duration::from_secs(240 * 60));
        assert_eq!(w.idle_timeout(), Some(Duration::from_secs(20 * 60)));
        w.max_minutes = Some(0);
        assert_eq!(w.max_duration(), Duration::from_secs(60));
        w.max_minutes = Some(5000);
        assert_eq!(w.max_duration(), Duration::from_secs(1440 * 60));
        w.idle_timeout_minutes = Some(0);
        assert_eq!(w.idle_timeout(), None);
        w.idle_timeout_minutes = Some(5000);
        assert_eq!(w.idle_timeout(), Some(Duration::from_secs(1440 * 60)));
    }

    #[test]
    fn result_grace_defaults_clamps_and_applies_to_claude_stream_json_only() {
        let mut w = worker();
        assert_eq!(w.result_grace(), None, "no trajectory format");
        w.trajectory_format = Some("pi-session-jsonl".into());
        w.result_grace_seconds = Some(30);
        assert_eq!(w.result_grace(), None);
        w.trajectory_format = Some("claude-stream-json".into());
        assert_eq!(w.result_grace(), Some(Duration::from_secs(30)));
        w.result_grace_seconds = None;
        assert_eq!(w.result_grace(), Some(Duration::from_secs(60)));
        w.result_grace_seconds = Some(0);
        assert_eq!(w.result_grace(), None);
        w.result_grace_seconds = Some(99_999);
        assert_eq!(w.result_grace(), Some(Duration::from_secs(3600)));
        // Not written to spec.json, which carries it as `result_grace_ms`.
        let w = parse_worker("result_grace_seconds = 90").unwrap();
        assert_eq!(w.result_grace_seconds, Some(90));
        let v = serde_json::to_value(&w).unwrap();
        assert!(v.get("result_grace_seconds").is_none(), "{v}");
    }

    #[test]
    fn attribution_default_off_and_validation() {
        let mut w = worker();
        assert_eq!(
            w.attribution_line().unwrap(),
            "Co-Authored-By: claude-code <noreply@localhost>"
        );
        w.model = Some("m".into());
        assert_eq!(
            w.attribution_line().unwrap(),
            "Co-Authored-By: m <noreply@localhost>"
        );
        w.attribution = Some(String::new());
        assert_eq!(w.attribution_line(), None);
        assert!(w.check("w", false).is_ok());
        w.attribution = Some("Co-Authored-By: A <a@b.c>".into());
        assert_eq!(w.attribution_line().unwrap(), "Co-Authored-By: A <a@b.c>");
        assert!(w.check("w", false).is_ok());
        for bad in ["no trailer here", "A: b\nC: d", ": x"] {
            w.attribution = Some(bad.into());
            assert!(w.check("w", false).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn model_name_wins_over_model() {
        let mut w = worker();
        w.model = Some("local-mac/inkling-2-mini".into());
        w.model_name = Some("Inkling 2 Mini".into());
        assert_eq!(
            w.attribution_line().unwrap(),
            "Co-Authored-By: Inkling 2 Mini <noreply@localhost>"
        );
        assert!(w.check("w", false).is_ok());
    }

    #[test]
    fn model_placeholder_expands() {
        let mut w = worker();
        w.model = Some("m".into());
        w.model_name = Some("Qwen/Qwen3.8-27B".into());
        w.attribution = Some("Co-Authored-By: {model} <noreply@localhost>".into());
        assert_eq!(
            w.attribution_line().unwrap(),
            "Co-Authored-By: Qwen/Qwen3.8-27B <noreply@localhost>"
        );
        w.attribution = Some("Co-Authored-By: {model} ({model}) <x@y.z>".into());
        assert_eq!(
            w.attribution_line().unwrap(),
            "Co-Authored-By: Qwen/Qwen3.8-27B (Qwen/Qwen3.8-27B) <x@y.z>"
        );
        w.model_name = None;
        assert_eq!(
            w.attribution_line().unwrap(),
            "Co-Authored-By: m (m) <x@y.z>"
        );
        assert!(w.check("w", false).is_ok());
    }

    #[test]
    fn model_placeholder_without_a_model_is_an_error() {
        let mut w = worker();
        w.attribution = Some("Co-Authored-By: {model} <noreply@localhost>".into());
        let e = w.check("w", false).unwrap_err().to_string();
        assert!(e.contains("{model}"), "{e}");
        w.model_name = Some("N".into());
        assert!(w.check("w", false).is_ok());
    }

    #[test]
    fn blank_model_name_is_unset() {
        let mut w = worker();
        w.model = Some("m".into());
        for blank in ["", "  "] {
            w.model_name = Some(blank.into());
            assert_eq!(
                w.attribution_line().unwrap(),
                "Co-Authored-By: m <noreply@localhost>"
            );
            assert!(w.check("w", false).is_ok());
        }
        w.model = None;
        w.model_name = Some("".into());
        w.attribution = Some("Co-Authored-By: {model} <x@y.z>".into());
        assert!(w.check("w", false).is_err());
    }

    #[test]
    fn bad_default_trailer_names_model_keys() {
        let mut w = worker();
        w.model = Some(" m".into());
        let e = format!("{:#}", w.check("w", false).unwrap_err());
        assert!(
            e.contains("worker w: default trailer from model_name/model"),
            "{e}"
        );
        w.model = Some("m".into());
        w.attribution = Some("bad".into());
        let e = format!("{:#}", w.check("w", false).unwrap_err());
        assert!(e.contains("worker w: attribution"), "{e}");
    }

    #[test]
    fn spec_omits_unset_model_name() {
        let mut w = worker();
        let v = serde_json::to_value(&w).unwrap();
        assert!(v.get("model_name").is_none(), "{v}");
        w.model_name = Some("N".into());
        let v = serde_json::to_value(&w).unwrap();
        assert_eq!(v["model_name"], "N");
    }

    #[test]
    fn newline_in_model_name_is_an_error() {
        let mut w = worker();
        w.model_name = Some("A\nB: c".into());
        assert!(w.check("w", false).is_err());
        w.attribution = Some("Co-Authored-By: {model} <x@y.z>".into());
        assert!(w.check("w", false).is_err());
    }

    #[test]
    fn policy() {
        assert!(worker().check("w", false).is_ok());

        let mut w = worker();
        w.headless = false;
        assert!(
            w.check("w", false)
                .unwrap_err()
                .to_string()
                .contains("interactive-only")
        );

        let mut w = worker();
        w.billing = Billing::Api;
        assert!(w.check("w", false).is_err());
        assert!(w.check("w", true).is_ok());

        let mut w = worker();
        w.command.push("--bare".into());
        assert!(
            w.check("w", false)
                .unwrap_err()
                .to_string()
                .contains("--bare")
        );

        let mut w = worker();
        w.env.push("ANTHROPIC_API_KEY".into());
        assert!(w.check("w", false).is_err());

        let mut w = worker();
        w.command.push("{model}".into());
        assert!(w.check("w", false).is_err());

        let mut w = worker();
        w.trajectory_stdout = true;
        assert!(w.check("w", false).is_err());
        w.trajectory_format = Some("claude-stream-json".into());
        assert!(w.check("w", false).is_ok());
    }

    #[test]
    fn dispatch_policy_parses_and_is_optional() {
        let cfg: Config = toml::from_str("dispatch_policy = \"small tasks to pi-local\"").unwrap();
        assert_eq!(
            cfg.dispatch_policy.as_deref(),
            Some("small tasks to pi-local")
        );
        let cfg: Config = toml::from_str("").unwrap();
        assert_eq!(cfg.dispatch_policy, None);
    }

    /// The copy a sandboxed worker's client reads (AB-2361, AB-2384): the
    /// server it was dispatched with, not client.toml's, and each worker
    /// without its secrets but otherwise whole.
    #[test]
    fn worker_view_names_the_dispatched_server_and_drops_secrets() {
        let cfg: Config = toml::from_str(
            r#"
            server = "http://configured"
            dispatch_policy = "small tasks to pi"
            [workers.pi]
            agent = "pi"
            model = "m"
            billing = "local"
            headless = true
            command = ["pi", "{prompt}"]
            token = "dummy-secret"
            token_env = "PI_TOKEN"
            env = ["FOO"]
            set_env = { A = "dummy-value" }
            set_env_from_file = { B = "/dummy/file" }
            max_minutes = 30
            notes = "n"
            [roles.reviewer]
            token_env = "ROLE_TOKEN"
            "#,
        )
        .unwrap();
        let view = cfg.worker_view("http://dispatched");
        assert_eq!(view.server.as_deref(), Some("http://dispatched"));
        assert_eq!(view.dispatch_policy, cfg.dispatch_policy);
        assert!(view.roles.is_empty());
        let w = &view.workers["pi"];
        assert_eq!(w.token, None);
        assert!(w.set_env.is_empty() && w.set_env_from_file.is_empty());
        let mut want = cfg.workers["pi"].clone();
        want.token = None;
        assert_eq!(
            serde_json::to_value(w).unwrap(),
            serde_json::to_value(&want).unwrap()
        );
        let text = toml::to_string(&view).unwrap();
        assert!(!text.contains("dummy"), "{text}");
    }

    #[test]
    fn leads_tables_parse_with_defaults_and_case_insensitive_keys() {
        let cfg: Config = toml::from_str(
            r#"
            [leads]
            enabled = true
            labels = ["gpu"]

            [leads.projects.ab]
            repo = "/src/ab"

            [leads.projects.WEB]
            repo = "/src/web"
            command = ["claude", "--model", "opus"]
            enabled = false
            research_inbox = true
            ready_aged = true
            ready_aged_minutes = 90
            start_after_minutes = 1
            min_gap_minutes = 2
            max_sessions_per_day = 3
            suspend_grace_minutes = 4
            idle_minutes = 5
            "#,
        )
        .unwrap();
        let l = &cfg.leads;
        assert!(l.enabled && !l.allow_unsandboxed_workers);
        assert_eq!(l.max_concurrent(), 2);
        assert_eq!(l.labels, ["gpu"]);
        let ab = l.project("AB").unwrap();
        assert_eq!(ab.command, ["claude"]);
        assert!(ab.enabled() && !ab.research_inbox);
        assert_eq!(ab.ready_aged_threshold(), None);
        assert_eq!(ab.start_after(), Duration::from_secs(600));
        assert_eq!(ab.min_gap(), Duration::from_secs(1800));
        assert_eq!(ab.max_sessions_per_day(), 6);
        assert_eq!(ab.suspend_grace(), Duration::from_secs(900));
        assert_eq!(ab.idle(), Duration::from_secs(1800));
        let web = l.project("web").unwrap();
        assert!(!web.enabled() && web.research_inbox);
        assert_eq!(web.ready_aged_threshold(), Some(90));
        // Each key set away from its default (AB-4316), so a key the
        // parser dropped fails here.
        assert_eq!(web.repo, PathBuf::from("/src/web"));
        assert_eq!(web.command, ["claude", "--model", "opus"]);
        assert_eq!(web.start_after(), Duration::from_secs(60));
        assert_eq!(web.min_gap(), Duration::from_secs(120));
        assert_eq!(web.max_sessions_per_day(), 3);
        assert_eq!(web.suspend_grace(), Duration::from_secs(240));
        assert_eq!(web.idle(), Duration::from_secs(300));
        let on: Config =
            toml::from_str("[leads.projects.AB]\nrepo = \"/x\"\nready_aged = true\n").unwrap();
        assert_eq!(
            on.leads.project("AB").unwrap().ready_aged_threshold(),
            Some(45)
        );
        assert_eq!(web.idle(), Duration::from_secs(300));
        let on: Vec<String> = l.enabled_projects().into_iter().map(|(k, _)| k).collect();
        assert_eq!(on, ["AB"]);
        // Off by default, and the master switch hides every project.
        assert!(!Config::default().leads.enabled);
        let off: Config = toml::from_str("[leads.projects.AB]\nrepo = \"/x\"\n").unwrap();
        assert!(off.leads.enabled_projects().is_empty());
        assert!(toml::from_str::<Config>("[leads]\nbogus = 1\n").is_err());
        assert!(
            toml::from_str::<Config>("[leads.projects.AB]\nrepo = \"/x\"\nbogus = 1\n").is_err()
        );
    }

    #[test]
    fn ready_aged_minutes_out_of_range_is_refused_on_load() {
        let parse = |m: u32| {
            Config::parse(
                Path::new("client.toml"),
                &format!(
                    "[leads.projects.AB]\nrepo = \"/x\"\nready_aged = true\n\
                     ready_aged_minutes = {m}\n"
                ),
            )
        };
        for m in [1, 45, MAX_LEAD_READY_AGED_MINUTES] {
            parse(m).unwrap();
        }
        for m in [0, MAX_LEAD_READY_AGED_MINUTES + 1] {
            let e = format!("{:#}", parse(m).unwrap_err());
            assert!(
                e.contains("[leads.projects.AB] ready_aged_minutes must be 1 to 43200"),
                "{e}"
            );
        }
    }

    #[test]
    fn resume_takes_its_worker_per_project() {
        let cfg: Config = toml::from_str(
            r#"
            [resume]
            interval_minutes = 2
            [resume.projects.INFRA]
            worker = "claude-opus"
            repo = "/src/infra"
            systemslab_url = "http://systemslab"
            [resume.projects.ab]
            worker = "claude"
            repo = "/src/autobahn"
            "#,
        )
        .unwrap();
        assert_eq!(cfg.resume.interval(), Some(Duration::from_secs(120)));
        let infra = cfg.resume.project("infra").unwrap();
        assert_eq!(infra.worker, "claude-opus");
        assert_eq!(infra.repo, PathBuf::from("/src/infra"));
        assert_eq!(infra.systemslab_url.as_deref(), Some("http://systemslab"));
        assert_eq!(cfg.resume.project("AB").unwrap().worker, "claude");
        assert!(cfg.resume.project("WEB").is_none());
        let none: Config = toml::from_str("").unwrap();
        assert_eq!(none.resume.interval(), Some(Duration::from_secs(300)));
        assert!(none.resume.projects.is_empty());
        let off: Config = toml::from_str("[resume]\ninterval_minutes = 0\n").unwrap();
        assert_eq!(off.resume.interval(), None);
        // A project with no repo is refused: the worktree would otherwise be
        // made from whatever repository the lead session started in.
        assert!(toml::from_str::<Config>("[resume.projects.X]\nworker = \"w\"\n").is_err());
    }

    #[test]
    fn review_tiers_are_off_by_default() {
        let none: Config = toml::from_str("").unwrap();
        assert_eq!(none.review, ReviewConfig::default());
        assert!(!none.review.tiers);
        let on: Config = toml::from_str("[review]\ntiers = true\nt1_model = \"m\"\n").unwrap();
        assert!(on.review.tiers);
        assert_eq!(on.review.t1_model.as_deref(), Some("m"));
        assert!(toml::from_str::<Config>("[review]\ntier = true\n").is_err());
    }

    #[test]
    fn parses_example() {
        let cfg: Config = toml::from_str(
            r#"
            server = "http://x"
            [workers.pi-local]
            agent = "pi"
            model = "qwen3-coder"
            billing = "local"
            headless = true
            command = ["pi", "-p", "--model", "{model}", "{prompt}"]
            token_env = "T"
            "#,
        )
        .unwrap();
        assert_eq!(cfg.server.as_deref(), Some("http://x"));
        let w = &cfg.workers["pi-local"];
        assert_eq!(
            (w.agent.as_str(), w.model.as_deref()),
            ("pi", Some("qwen3-coder"))
        );
        assert!(w.headless);
        assert_eq!(w.command, ["pi", "-p", "--model", "{model}", "{prompt}"]);
        assert_eq!(cfg.dispatch_policy, None);
        assert!(cfg.check_dispatch("pi-local").is_ok());
        assert!(cfg.check_dispatch("nope").is_err());
        let env = vec![("T".to_string(), "tok".to_string())];
        assert_eq!(
            cfg.workers["pi-local"]
                .resolve_token("pi-local", &env)
                .unwrap(),
            "tok"
        );
    }

    /// The names no worker may set or pass, billing variables, and a name in
    /// two keys make a worker not dispatchable, in each of the three keys.
    #[test]
    fn environment_names_are_checked_in_all_three_keys() {
        let put = |key: &str, var: &str, billing: Billing| {
            let mut w = worker();
            w.billing = billing;
            match key {
                "env" => w.env.push(var.into()),
                "set_env" => {
                    w.set_env.insert(var.into(), "v".into());
                }
                _ => {
                    w.set_env_from_file.insert(var.into(), "/f".into());
                }
            }
            w.check("w", true).map_err(|e| format!("{e:#}"))
        };
        for key in ["env", "set_env", "set_env_from_file"] {
            for var in [
                "AUTOBAHN_URL",
                "AUTOBAHN_TOKEN",
                "AUTOBAHN_WORKER",
                "GIT_CONFIG_COUNT",
                "GIT_CONFIG_GLOBAL",
                "GIT_DIR",
                "GIT_COMMON_DIR",
                "GIT_WORK_TREE",
                "GIT_INDEX_FILE",
            ] {
                for billing in [Billing::Subscription, Billing::Api] {
                    let e = put(key, var, billing).unwrap_err();
                    assert!(e.contains(var) && e.contains(key), "{e}");
                }
            }
            for var in ["ANTHROPIC_API_KEY", "ANTHROPIC_BASE_URL", "X_AUTH_TOKEN"] {
                let e = put(key, var, Billing::Subscription).unwrap_err();
                assert!(e.contains("API billing") && e.contains(key), "{e}");
                put(key, var, Billing::Api).unwrap();
            }
            for var in ["HOME", "CLAUDE_CONFIG_DIR", "CLAUDE_CODE_OAUTH_TOKEN"] {
                put(key, var, Billing::Subscription).unwrap();
            }
        }
        for key in ["set_env", "set_env_from_file"] {
            for var in ["", "A=B", "A B", "1A"] {
                assert!(put(key, var, Billing::Api).is_err(), "{var:?}");
            }
        }
        let mut w = worker();
        w.env = vec!["A".into()];
        w.set_env.insert("B".into(), "v".into());
        w.set_env_from_file.insert("C".into(), "/f".into());
        w.check("w", false).unwrap();
        for (key, var) in [("env", "B"), ("env", "C"), ("set_env", "C")] {
            let mut w = w.clone();
            match key {
                "env" => w.env.push(var.into()),
                _ => {
                    w.set_env.insert(var.into(), "v".into());
                }
            }
            let e = format!("{:#}", w.check("w", false).unwrap_err());
            assert!(e.contains("keep it in one"), "{e}");
        }
    }

    #[test]
    fn fixed_values_are_read_with_one_newline_removed() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("v");
        let mut w = worker();
        w.set_env.insert("A".into(), "x\n".into());
        w.set_env_from_file.insert("B".into(), f.clone());
        for (bytes, want) in [
            (&b"tok\n"[..], "tok"),
            (b"tok\r\n", "tok"),
            (b"tok", "tok"),
            (b"tok\n\n", "tok\n"),
        ] {
            std::fs::write(&f, bytes).unwrap();
            let got = w.fixed_env("w").unwrap();
            let want = [("A", "x\n"), ("B", want)].map(|(k, v)| (k.to_string(), v.to_string()));
            assert_eq!(got, want);
        }
        for bytes in [&b"sec\xffret"[..], b"sec\0ret"] {
            std::fs::write(&f, bytes).unwrap();
            let e = format!("{:#}", w.fixed_env("w").unwrap_err());
            assert!(e.contains('B') && !e.contains("sec"), "{e}");
        }
        std::fs::remove_file(&f).unwrap();
        let e = format!("{:#}", w.fixed_env("w").unwrap_err());
        assert!(e.contains(&f.display().to_string()), "{e}");
    }

    /// `set_env` values may be credentials, so the file must be private; and
    /// neither key is written where a job's configuration is.
    #[test]
    fn set_env_needs_a_private_file_and_is_not_serialized() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("client.toml");
        let w = "[workers.w]\nagent = \"pi\"\nbilling = \"local\"\ncommand = [\"pi\"]\n";
        let value = dir.path().join("value");
        std::fs::write(&value, "from-file\n").unwrap();
        let from_file = format!(
            "[workers.w.set_env_from_file]\nA = {:?}\n",
            value.display().to_string()
        );
        for (extra, private, want) in [
            ("[workers.w.set_env]\nA = \"v\"\n", true, "v"),
            (from_file.as_str(), false, "from-file"),
        ] {
            std::fs::write(&p, format!("{w}{extra}")).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o640)).unwrap();
            let r = Config::load(&p);
            assert_eq!(r.is_err(), private, "{extra}");
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
            let c = Config::load(&p).unwrap();
            let json = serde_json::to_string(&c.workers["w"]).unwrap();
            assert!(!json.contains("set_env"), "{json}");
            // What dispatch gives the worker (AB-4316): the value is read.
            let got = c.workers["w"].fixed_env("w").unwrap();
            assert_eq!(got, [("A".to_string(), want.to_string())], "{extra}");
        }
    }

    /// A worker's `autobahn_mcp_servers` replaces the top-level list, which
    /// replaces the default.
    #[test]
    fn autobahn_mcp_servers_per_worker_top_level_and_default() {
        let worker = "agent = \"pi\"\nbilling = \"local\"\ncommand = [\"pi\"]\n";
        let of = |top: &str, own: &str| {
            let c: Config =
                toml::from_str(&format!("{top}\n[workers.w]\n{worker}{own}\n")).unwrap();
            c.mcp_servers(&c.workers["w"])
        };
        let (top, own) = (
            "autobahn_mcp_servers = [\"work-tracker\"]",
            "autobahn_mcp_servers = [\"other\"]",
        );
        assert_eq!(of("", ""), ["autobahn", "autobahn-client"]);
        assert_eq!(of(top, ""), ["work-tracker"]);
        assert_eq!(of(top, own), ["other"]);
        assert_eq!(of("", own), ["other"]);
    }

    #[test]
    fn isolation_for_job() {
        let cfg: Config = toml::from_str("").unwrap();
        assert_eq!(cfg.isolation.for_job("w", "claude", "AB").unwrap(), None);
        let cfg: Config = toml::from_str(
            r#"
            [isolation]
            enabled = true
            [isolation.workers.w]
            ports = [9000]
            [isolation.workers.off]
            enabled = false
            [isolation.projects.INFRA]
            read = ["/k"]
            [isolation.projects.OPEN]
            enabled = false
            "#,
        )
        .unwrap();
        let i = &cfg.isolation;
        let got = i.for_job("w", "claude", "INFRA").unwrap().unwrap();
        assert_eq!(got.ports, [9000]);
        assert_eq!(got.read, [PathBuf::from("/k")]);
        assert_eq!(i.for_job("off", "claude", "AB").unwrap(), None);
        // The project's entry wins over the worker's.
        assert_eq!(i.for_job("w", "claude", "OPEN").unwrap(), None);
        // A project entry without `enabled` leaves the worker's in force.
        assert_eq!(i.for_job("off", "claude", "INFRA").unwrap(), None);
        let e = i.for_job("cx", "codex", "AB").unwrap_err().to_string();
        assert!(e.contains("[isolation] enabled = false"), "{e}");
        assert!(e.contains("[isolation.workers.cx] enabled = false"), "{e}");
        // A project that turns isolation on wins over the worker's entry, so
        // the refusal names the project's setting only.
        let cfg: Config = toml::from_str(
            "[isolation.workers.cx]\nenabled = false\n[isolation.projects.P]\nenabled = true\n",
        )
        .unwrap();
        let e = cfg
            .isolation
            .for_job("cx", "codex", "P")
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("set [isolation.projects.P] enabled = false to"),
            "{e}"
        );
        assert!(!e.contains("isolation.workers"), "{e}");
        assert!(toml::from_str::<Config>("[isolation]\nenable = true\n").is_err());
    }

    #[test]
    fn isolation_tcp_ports_parse_and_default_to_http_and_https() {
        let cfg: Config = toml::from_str("").unwrap();
        assert_eq!(cfg.isolation.tcp_ports, [80, 443]);
        let cfg: Config = toml::from_str("[isolation]\nenabled = true\n").unwrap();
        assert_eq!(cfg.isolation.tcp_ports, [80, 443]);
        let got = cfg.isolation.for_job("w", "claude", "AB").unwrap().unwrap();
        assert_eq!(got.tcp_ports, [80, 443]);
        let cfg: Config =
            toml::from_str("[isolation]\nenabled = true\ntcp_ports = [443, 22]\n").unwrap();
        assert_eq!(cfg.isolation.tcp_ports, [443, 22]);
        let cfg: Config = toml::from_str("[isolation]\ntcp_ports = []\n").unwrap();
        assert!(cfg.isolation.tcp_ports.is_empty());
    }

    #[test]
    fn parses_sweep() {
        let cfg: Config = toml::from_str("").unwrap();
        assert_eq!(cfg.sweep.keep, DEFAULT_SWEEP_KEEP);
        assert!(cfg.sweep.engines.is_empty());
        let cfg: Config = toml::from_str("[sweep]\nengines = [\"my-engine\"]\n").unwrap();
        assert_eq!(cfg.sweep.keep, DEFAULT_SWEEP_KEEP);
        assert_eq!(cfg.sweep.engines, ["my-engine"]);
        let cfg: Config = toml::from_str("[sweep]\nkeep = []\n").unwrap();
        assert!(cfg.sweep.keep.is_empty());
        let cfg: Config = toml::from_str("[sweep]\nkeep = [\"my-daemon\"]\n").unwrap();
        assert_eq!(cfg.sweep.keep, ["my-daemon"]);
        assert!(toml::from_str::<Config>("[sweep]\nkept = []\n").is_err());
    }

    #[test]
    fn parses_gateway() {
        let cfg: Config = toml::from_str(
            r#"
            [gateway]
            url = "http://gateway.test:8080"
            token_file = "/run/autobahn/gateway-token"
            [workers.pi-local]
            agent = "pi"
            model = "qwen3-coder"
            billing = "local"
            headless = true
            command = ["pi", "-p", "{prompt}"]
            gateway = true
            needs_lease = true
            "#,
        )
        .unwrap();
        assert_eq!(cfg.gateway.url.as_deref(), Some("http://gateway.test:8080"));
        assert_eq!(
            cfg.gateway.token_file,
            Some(PathBuf::from("/run/autobahn/gateway-token"))
        );
        // The lease keys default; a worker without `gateway` is unaffected.
        assert_eq!(cfg.gateway.lease_wait(), Duration::from_secs(1800));
        assert_eq!(cfg.gateway.lease_ttl(), Duration::from_secs(120));
        assert!(cfg.workers["pi-local"].gateway);
        assert!(cfg.workers["pi-local"].needs_lease);
        // Neither new key is written to a job's spec.json.
        let w = cfg.workers["pi-local"].clone();
        let text = toml::to_string(&w).unwrap();
        assert!(!text.contains("gateway"), "{text}");
        assert!(!text.contains("needs_lease"), "{text}");
        // An unknown key in [gateway] is refused, as elsewhere.
        assert!(
            toml::from_str::<Config>("[gateway]\nnope = true\n").is_err(),
            "[gateway] must reject unknown fields"
        );
        // An absent [gateway] leaves the defaults in place.
        let none: Config = toml::from_str("").unwrap();
        assert_eq!(none.gateway.url, None);
        assert_eq!(none.gateway.lease_wait(), Duration::from_secs(1800));
        assert_eq!(none.gateway.lease_ttl(), Duration::from_secs(120));
    }

    #[test]
    fn antigravity_stream_requires_trajectory_stdout() {
        let bad: Config = toml::from_str(
            r#"
            [workers.agy]
            agent = "antigravity"
            model = "gemini-example"
            billing = "subscription"
            headless = true
            command = ["agy", "--output-format", "stream-json", "{prompt}"]
            trajectory_format = "antigravity-stream-json"
            "#,
        )
        .unwrap();
        let err = bad.check_dispatch("agy").unwrap_err();
        assert!(
            format!("{err:#}").contains("trajectory_stdout = true"),
            "{err:#}"
        );

        let good: Config = toml::from_str(
            r#"
            [workers.agy]
            agent = "antigravity"
            model = "gemini-example"
            billing = "subscription"
            headless = true
            command = ["agy", "--output-format", "stream-json", "{prompt}"]
            trajectory_format = "antigravity-stream-json"
            trajectory_stdout = true
            "#,
        )
        .unwrap();
        assert!(good.check_dispatch("agy").is_ok());
    }

    #[test]
    fn memory_delivery_is_off_by_default() {
        let c: Config = toml::from_str("").unwrap();
        assert!(!c.memory.enabled);
        let c: Config = toml::from_str("[memory]\nenabled = true\n").unwrap();
        assert!(c.memory.enabled);
        let c: Config = toml::from_str("[memory]\n").unwrap();
        assert!(!c.memory.enabled);
        assert!(toml::from_str::<Config>("[memory]\nunknown = 1\n").is_err());
    }

    /// The keys no other test read through the parser (AB-4316; the audit
    /// is `docs/journal/2026-12-30-config-loader-audit.md`). Each is set in
    /// text that goes through `Config::parse`, and read back through the
    /// accessor or check that dispatch uses.
    #[test]
    fn config_keys_without_another_loader_test_reach_their_readers() {
        let parse = |text: &str| Config::parse(Path::new("client.toml"), text);
        const API: &str = "[workers.api]\nagent = \"claude-code\"\nbilling = \"api\"\n\
                           headless = true\ncommand = [\"claude\"]\n";
        // allow_api_billing: off refuses an API worker, on lets it through.
        let e = format!(
            "{:#}",
            parse(API).unwrap().check_dispatch("api").unwrap_err()
        );
        assert!(e.contains("allow_api_billing = true"), "{e}");
        let on = parse(&format!("allow_api_billing = true\n{API}")).unwrap();
        on.check_dispatch("api").unwrap();
        let off = parse(&format!("allow_api_billing = false\n{API}")).unwrap();
        assert!(off.check_dispatch("api").is_err());

        // [leads] credentials_warn_hours.
        let c = parse("[leads]\ncredentials_warn_hours = 12\n").unwrap();
        assert_eq!(c.leads.credentials_warn(), Duration::from_secs(12 * 3600));

        // [isolation] deny_read is every isolated job's deny list.
        let c = parse("[isolation]\nenabled = true\ndeny_read = [\"/secret\"]\n").unwrap();
        let job = c.isolation.for_job("w", "claude", "AB").unwrap().unwrap();
        assert_eq!(job.deny, [PathBuf::from("/secret")]);

        // [gateway] lease_wait_s and lease_ttl_s (parsed, no effect yet).
        let c = parse("[gateway]\nlease_wait_s = 7\nlease_ttl_s = 9\n").unwrap();
        assert_eq!(c.gateway.lease_wait(), Duration::from_secs(7));
        assert_eq!(c.gateway.lease_ttl(), Duration::from_secs(9));

        // api_credit workspace_id is a filter that satisfies admin_key_env.
        let credit = "[subscriptions.a.api_credit]\ngrant_usd = 100\ncycle_day = 14\n\
                      reserve_usd = 0\nadmin_key_env = \"K\"\n";
        assert!(parse(credit).is_err());
        let c = parse(&format!("{credit}workspace_id = \"wrkspc_1\"\n")).unwrap();
        let got = c.subscriptions["a"].api_credit.as_ref().unwrap();
        assert_eq!(got.workspace_id.as_deref(), Some("wrkspc_1"));
        assert!(!got.allow_over_credit);
        // allow_over_credit, the override dispatch reads from the credit.
        let c = parse(&format!(
            "{credit}workspace_id = \"w\"\nallow_over_credit = true\n"
        ))
        .unwrap();
        assert!(
            c.subscriptions["a"]
                .api_credit
                .as_ref()
                .unwrap()
                .allow_over_credit
        );

        // api_credit poll_minutes and stale_minutes, away from 30 and 120.
        let c = parse(&format!(
            "{credit}workspace_id = \"w\"\npoll_minutes = 7\nstale_minutes = 11\n"
        ))
        .unwrap();
        let got = c.subscriptions["a"].api_credit.as_ref().unwrap();
        assert_eq!((got.poll_minutes(), got.stale_minutes()), (7, 11));

        // [maintain] interval_minutes and worker.
        let c = parse("[maintain]\ninterval_minutes = 7\nworker = \"sweeper\"\n").unwrap();
        assert_eq!(c.maintain.interval(), Duration::from_secs(7 * 60));
        assert_eq!(c.maintain.worker(), "sweeper");

        // model_name and attribution make the commit trailer.
        let w = "[workers.w]\nagent = \"pi\"\nbilling = \"local\"\nheadless = true\n\
                 command = [\"pi\"]\nmodel = \"m\"\n";
        let c = parse(&format!("{w}model_name = \"Name 1\"\n")).unwrap();
        assert_eq!(
            c.workers["w"].attribution_line().as_deref(),
            Some("Co-Authored-By: Name 1 <noreply@localhost>")
        );
        let c = parse(&format!("{w}attribution = \"Assisted-by: {{model}}\"\n")).unwrap();
        assert_eq!(
            c.workers["w"].attribution_line().as_deref(),
            Some("Assisted-by: m")
        );
        let c = parse(&format!("{w}attribution = \"\"\n")).unwrap();
        assert_eq!(c.workers["w"].attribution_line(), None);
        c.check_dispatch("w").unwrap();

        // An inline worker token is the one the job gets. (`Config::parse`
        // checks the file's mode when a token is inline, so `toml` here.)
        let c: Config = toml::from_str(&format!("{w}token = \"inline-token\"\n")).unwrap();
        assert_eq!(
            c.workers["w"].resolve_token("w", &[]).unwrap(),
            "inline-token"
        );

        // [push] and [gc] build_dirs, which dispatch copies into spec.json.
        let c = parse(
            "[push]\nurls = [\"u\"]\nssh_commands = [\"s\"]\nreceive_packs = [\"r\"]\n\
             [gc]\nbuild_dirs = [\"out\"]\n",
        )
        .unwrap();
        assert_eq!(c.push.urls, ["u"]);
        assert_eq!(c.push.ssh_commands, ["s"]);
        assert_eq!(c.push.receive_packs, ["r"]);
        assert_eq!(c.gc.build_dirs(), ["out"]);
        let c = parse("[gc]\nbuild_dirs = []\n").unwrap();
        assert!(c.gc.build_dirs().is_empty());
    }

    /// The file a sandboxed worker's client reads, written as dispatch
    /// writes it and read back through the parser (AB-4316). `toml` drops
    /// the `skip_serializing` fields, which `worker_view` itself keeps; no
    /// tool a worker's client serves reads them. What `list_workers` shows
    /// (agent, model, billing, notes, and whether the worker is
    /// dispatchable and why not) must come out the same.
    #[test]
    fn config_worker_view_file_reads_back_what_list_workers_shows() {
        let cfg: Config = toml::from_str(
            r#"
            allow_api_billing = false
            dispatch_policy = "p"
            [subscriptions.s]
            automatic_share = 1
            [workers.pi]
            agent = "pi"
            model = "m"
            billing = "subscription"
            subscription = "s"
            headless = true
            command = ["pi", "{prompt}"]
            max_minutes = 30
            idle_timeout_minutes = 5
            result_grace_seconds = 7
            max_jobs = 2
            gateway = true
            needs_lease = true
            notes = "n"
            model_name = "Name"
            attribution = "Assisted-by: {model}"
            autobahn_mcp_servers = ["x"]
            [workers.api]
            agent = "claude-code"
            billing = "api"
            headless = true
            command = ["claude"]
            [workers.inter]
            agent = "claude-code"
            billing = "subscription"
            command = ["claude"]
            [workers.stream]
            agent = "claude-code"
            billing = "subscription"
            headless = true
            command = ["claude"]
            trajectory_stdout = true
            "#,
        )
        .unwrap();
        let text = toml::to_string(&cfg.worker_view("http://dispatched")).unwrap();
        let back = Config::parse(Path::new("worker-client.toml"), &text).unwrap();
        assert_eq!(back.server.as_deref(), Some("http://dispatched"));
        assert_eq!(back.dispatch_policy, cfg.dispatch_policy);
        assert_eq!(back.allow_api_billing, cfg.allow_api_billing);
        assert_eq!(
            back.workers.keys().collect::<Vec<_>>(),
            cfg.workers.keys().collect::<Vec<_>>()
        );
        for (name, w) in &cfg.workers {
            let b = &back.workers[name];
            assert_eq!(
                (&b.agent, &b.model, b.billing, &b.notes),
                (&w.agent, &w.model, w.billing, &w.notes),
                "{name}"
            );
            let why = |c: &Config| c.check_dispatch(name).err().map(|e| format!("{e:#}"));
            assert_eq!(why(&back), why(&cfg), "{name}");
        }
        // Read back too, though list_workers does not show them.
        let (w, b) = (&cfg.workers["pi"], &back.workers["pi"]);
        // Absolute values, so a key dropped on both sides fails too.
        assert_eq!(w.max_duration(), Duration::from_secs(30 * 60));
        assert_eq!(b.max_duration(), w.max_duration());
        assert_eq!((w.max_jobs, b.max_jobs), (Some(2), Some(2)));
        assert_eq!(w.attribution_line().as_deref(), Some("Assisted-by: Name"));
        assert_eq!(b.attribution_line(), w.attribution_line());
        // Dropped from the file (each is `skip_serializing`). If one of
        // them comes to matter in a worker's client, this fails first.
        assert_eq!(b.subscription, None);
        assert_eq!(b.idle_timeout_minutes, None);
        assert_eq!(b.result_grace_seconds, None);
        assert!(!b.gateway && !b.needs_lease);
        assert_eq!(b.autobahn_mcp_servers, None);
        assert!(back.subscriptions.is_empty());
    }
}
