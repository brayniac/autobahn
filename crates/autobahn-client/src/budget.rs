//! The automatic-work budget: automatic work pauses at a share of an
//! agent subscription's weekly quota (AB-2514; docs/design.md, "The
//! automatic-work budget").
//!
//! The account's weekly usage is read as a percentage from the provider,
//! the way Claude Code's own `/usage` display reads it: `GET` the OAuth
//! usage endpoint with the access token from the CLI's credentials file.
//! No token arithmetic and no attribution: every client of the account
//! reads the same percentage, and the owner's own interactive use eating
//! into the first half only pauses automatic work earlier, which is what
//! "reserved" means.
//!
//! The budget applies per subscription (`[subscriptions.<name>]` in
//! client.toml), not globally, so AB-3041 can route automatic work across
//! several subscriptions later. A worker names its subscription with
//! `subscription = "<name>"`; `[leads]` names the one its lead sessions
//! bill. API-billed, gateway and local-model workers touch no subscription
//! quota and are never paused by this.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::config::SubscriptionConfig;

/// The OAuth endpoint behind Claude Code's `/usage` display
/// (`[subscriptions.<name>] usage_url` when unset).
pub const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
/// The beta header the endpoint requires of OAuth clients.
const OAUTH_BETA: &str = "oauth-2025-04-20";
/// How long one reading serves; the window's own reset ends it earlier.
pub const CACHE_TTL: Duration = Duration::from_secs(5 * 60);
/// The request timeout.
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);

/// One reading of a subscription's weekly usage.
#[derive(Debug, Clone, PartialEq)]
pub struct Reading {
    /// Percent of the weekly quota used, 0 to 100.
    pub used_percent: f64,
    /// When the weekly window resets, in ms since the epoch, when the
    /// provider says.
    pub resets_at_ms: Option<i64>,
    /// Where the token that read it came from; `None` for a test's fake.
    pub source: Option<Source>,
}

/// Where the OAuth token behind a reading came from (AB-3693). Never the
/// token itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// The agent CLI's credentials file.
    File(PathBuf),
    /// The macOS keychain item of this service name, which Claude Code
    /// keeps its login in on macOS when it writes no credentials file.
    Keychain { service: String },
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Source::File(p) => write!(f, "the credentials file {}", p.display()),
            Source::Keychain { service } => write!(f, "the macOS keychain item {service:?}"),
        }
    }
}

/// A keychain lookup: the secret of the generic-password item of a service
/// name, `Ok(None)` when there is no such item. The secret is returned to
/// the caller only; it is never logged or put in an error.
pub type KeychainFn = Arc<dyn Fn(&str) -> Result<Option<String>> + Send + Sync>;

/// The service name Claude Code gives its keychain item for the default
/// profile (`~/.claude`, no `CLAUDE_CONFIG_DIR`).
pub const KEYCHAIN_SERVICE: &str = "Claude Code-credentials";

/// The weekly window's length: the provider's `seven_day` limit resets
/// once a week, so the window a reading describes starts a week before its
/// `resets_at`.
pub const WINDOW_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// How the allowance at one moment was set (AB-3628).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Phase {
    /// The whole share, from the window's start: `pacing = "none"`, or no
    /// `resets_at` to pace against.
    Flat,
    /// `automatic_share` × the window's elapsed fraction.
    Paced {
        /// The window's elapsed fraction, 0 to 1.
        elapsed: f64,
    },
    /// The burn window is open: the reset is at most `burn_window_hours`
    /// away, and what is unused then is lost.
    Burn,
}

/// What automatic work may use of a subscription's weekly quota now.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Allowance {
    /// The allowed share of the weekly quota now, 0 to 1.
    pub allowed: f64,
    /// `automatic_share`.
    pub share: f64,
    pub phase: Phase,
    /// The reset of the window the reading describes, when known.
    pub resets_at_ms: Option<i64>,
    /// When the burn window opens, while it is ahead.
    pub burn_opens_ms: Option<i64>,
}

/// The allowance for `sub` at `now_ms`, given the reset of the window the
/// reading describes. `Err` when that reset is not in the future: the
/// reading is stale, and nothing can be said about the new window.
pub fn allowance(
    sub: &SubscriptionConfig,
    resets_at_ms: Option<i64>,
    now_ms: i64,
) -> std::result::Result<Allowance, String> {
    let share = sub.automatic_share();
    let Some(resets) = resets_at_ms else {
        // Nothing to pace against and no reset to burn toward: the flat
        // share.
        return Ok(Allowance {
            allowed: share,
            share,
            phase: Phase::Flat,
            resets_at_ms: None,
            burn_opens_ms: None,
        });
    };
    let remaining = resets - now_ms;
    if remaining <= 0 {
        return Err(format!(
            "the reading's window reset at {} and no reading of the new window is in",
            crate::leads::rfc3339(resets)
        ));
    }
    let paced = match sub.pacing() {
        crate::config::Pacing::None => (share, Phase::Flat),
        crate::config::Pacing::Linear => {
            // The window's length is a constant, so the division is always
            // defined; a clock behind the provider's (remaining over a week)
            // or ahead of it clamps to the window's ends.
            let elapsed = ((WINDOW_MS - remaining) as f64 / WINDOW_MS as f64).clamp(0.0, 1.0);
            ((share * elapsed).min(share), Phase::Paced { elapsed })
        }
    };
    let burn_ms = (sub.burn_window_hours() * 3_600_000.0) as i64;
    if burn_ms > 0 && remaining <= burn_ms {
        return Ok(Allowance {
            allowed: sub.burn_share().max(paced.0),
            share,
            phase: Phase::Burn,
            resets_at_ms: Some(resets),
            burn_opens_ms: None,
        });
    }
    Ok(Allowance {
        allowed: paced.0,
        share,
        phase: paced.1,
        resets_at_ms: Some(resets),
        burn_opens_ms: (burn_ms > 0).then(|| resets - burn_ms),
    })
}

/// Why automatic work is over budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Over {
    /// Ahead of pace: the paced allowance is used, the share is not.
    Paced,
    /// The automatic share is spent (or is 0).
    Spent,
    /// The burn window is open and its allowance is used too.
    Burn,
}

/// What the budget says about automatic work on one subscription now.
#[derive(Debug, Clone, PartialEq)]
pub enum Standing {
    /// `automatic_share` is 1: the budget never pauses automatic work.
    Unlimited,
    /// Under the allowance: automatic work may run.
    Under {
        used_percent: f64,
        allowance: Allowance,
        /// Where the reading's token came from, when known.
        source: Option<Source>,
    },
    /// At or over the allowance (or the share is 0); `case` says which
    /// limit, and the message says so. `resets_at_ms` is the reading's
    /// window reset, when known: the notice this standing raises expires
    /// there (`crate::leads::current_notices`).
    Over {
        case: Over,
        message: String,
        resets_at_ms: Option<i64>,
        /// Where the reading's token came from, when a reading was taken.
        source: Option<Source>,
    },
    /// The usage could not be read, or the reading is of a window that has
    /// reset; the message says why. The message is a notice. The leads loop
    /// launches no unattended lead on an unknown budget (AB-3693): failing
    /// open there would leave the share unenforced on a client that can
    /// never read it. A dispatch warns and proceeds.
    Unknown { message: String },
}

impl Standing {
    /// True while the burn window is open.
    pub fn burn_open(&self) -> bool {
        match self {
            Standing::Under { allowance, .. } => allowance.phase == Phase::Burn,
            Standing::Over { case, .. } => *case == Over::Burn,
            _ => false,
        }
    }
}

/// What a [`FakeUsage`] holds: a function from the subscription's name and
/// table to a reading.
pub type UsageFn = Arc<dyn Fn(&str, &SubscriptionConfig) -> Result<Reading> + Send + Sync>;

/// A test's stand-in for the provider.
#[derive(Clone)]
pub struct FakeUsage(pub UsageFn);

impl std::fmt::Debug for FakeUsage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FakeUsage")
    }
}

struct Cached {
    reading: Reading,
    fetched_ms: i64,
}

struct Inner {
    cache: Mutex<HashMap<String, Cached>>,
    fake: Option<FakeUsage>,
    /// The keychain consulted when the credentials file is absent: the
    /// macOS keychain on macOS, none elsewhere, or a test's fake.
    keychain: Option<KeychainFn>,
}

/// Reads and caches each subscription's weekly usage. Clones share one
/// cache.
#[derive(Clone)]
pub struct Budget(Arc<Inner>);

impl Default for Budget {
    fn default() -> Self {
        Self::new()
    }
}

impl Budget {
    pub fn new() -> Self {
        Self::with_fake(None)
    }

    pub fn with_fake(fake: Option<FakeUsage>) -> Self {
        Budget(Arc::new(Inner {
            cache: Mutex::new(HashMap::new()),
            fake,
            keychain: platform_keychain(),
        }))
    }

    /// A budget that reads the provider for real but looks tokens up in
    /// `keychain` instead of the platform's keychain (a test's fake).
    pub fn with_keychain(keychain: Option<KeychainFn>) -> Self {
        Budget(Arc::new(Inner {
            cache: Mutex::new(HashMap::new()),
            fake: None,
            keychain,
        }))
    }

    /// What the budget says about launching automatic work billed to
    /// subscription `name` at `now_ms`.
    pub async fn standing(&self, name: &str, sub: &SubscriptionConfig, now_ms: i64) -> Standing {
        let share = sub.automatic_share();
        if share >= 1.0 {
            return Standing::Unlimited;
        }
        if share <= 0.0 {
            return Standing::Over {
                case: Over::Spent,
                message: format!(
                    "automatic_share on subscription {name} is 0, so automatic work on it is \
                     paused"
                ),
                resets_at_ms: None,
                source: None,
            };
        }
        // Only claude has a usage reader (AB-3041); the parse refuses a
        // share between 0 and 1 for another vendor, and this guards a built
        // `Config`. Its login is never read as a Claude one.
        if sub.vendor() != crate::config::DEFAULT_VENDOR {
            return Standing::Unknown {
                message: format!(
                    "subscription {name} is of vendor {:?}, which has no usage reader; set \
                     its automatic_share to 1 or 0",
                    sub.vendor()
                ),
            };
        }
        let r = match self.reading(name, sub, now_ms).await {
            Ok(r) => r,
            Err(e) => {
                return Standing::Unknown {
                    message: format!("subscription {name}'s weekly usage could not be read: {e:#}"),
                };
            }
        };
        // A reading whose window has reset is stale: unknown (fail open),
        // never a burn window left open past its reset.
        let a = match allowance(sub, r.resets_at_ms, now_ms) {
            Ok(a) => a,
            Err(why) => {
                return Standing::Unknown {
                    message: format!("subscription {name}'s weekly usage is stale: {why}"),
                };
            }
        };
        if r.used_percent < a.allowed * 100.0 {
            return Standing::Under {
                used_percent: r.used_percent,
                allowance: a,
                source: r.source,
            };
        }
        let resets = a
            .resets_at_ms
            .map(|t| format!("; resets {}", crate::leads::rfc3339(t)))
            .unwrap_or_default();
        let used = r.used_percent;
        let share = share * 100.0;
        let (case, message) = match a.phase {
            Phase::Burn => (
                Over::Burn,
                format!(
                    "burn window open, and its allowance ({:.0}%) of subscription {name}'s \
                     weekly quota is spent too ({used:.1}% of the account's weekly limit \
                     used{resets})",
                    a.allowed * 100.0
                ),
            ),
            Phase::Paced { elapsed } if used < share => (
                Over::Paced,
                format!(
                    "automatic work on subscription {name} is ahead of pace: the paced limit \
                     is {:.1}% now ({:.0}% of the week elapsed, of an automatic share of \
                     {share:.0}%, which is not spent) and {used:.1}% of the account's weekly \
                     limit is used{resets}",
                    a.allowed * 100.0,
                    elapsed * 100.0
                ),
            ),
            _ => (
                Over::Spent,
                format!(
                    "the automatic share ({share:.0}%) of subscription {name}'s weekly quota is \
                     spent ({used:.1}% of the account's weekly limit used{resets})"
                ),
            ),
        };
        Standing::Over {
            case,
            message,
            resets_at_ms: a.resets_at_ms,
            source: r.source,
        }
    }

    /// A reading for `name`: the cache while it is fresh and its window has
    /// not reset, else a fetch. When a fetch fails, the last reading of the
    /// current window still serves.
    async fn reading(&self, name: &str, sub: &SubscriptionConfig, now_ms: i64) -> Result<Reading> {
        let current = |c: &Cached| c.reading.resets_at_ms.is_none_or(|t| now_ms < t);
        {
            let cache = self.0.cache.lock().unwrap();
            if let Some(c) = cache.get(name)
                && now_ms - c.fetched_ms < CACHE_TTL.as_millis() as i64
                && current(c)
            {
                return Ok(c.reading.clone());
            }
        }
        let fetched = match &self.0.fake {
            Some(f) => (f.0)(name, sub),
            None => fetch(sub, self.0.keychain.as_ref(), now_ms).await,
        };
        let mut cache = self.0.cache.lock().unwrap();
        match fetched {
            Ok(reading) => {
                cache.insert(
                    name.to_string(),
                    Cached {
                        reading: reading.clone(),
                        fetched_ms: now_ms,
                    },
                );
                Ok(reading)
            }
            Err(e) => match cache.get(name) {
                Some(c) if current(c) => {
                    tracing::warn!(
                        "budget {name}: reading the usage failed ({e:#}); the reading of {} \
                         still serves",
                        crate::leads::rfc3339(c.fetched_ms)
                    );
                    Ok(c.reading.clone())
                }
                _ => Err(e),
            },
        }
    }
}

/// One `GET` of the subscription's usage endpoint with the token from its
/// credentials file, or from the keychain when the file is absent.
async fn fetch(
    sub: &SubscriptionConfig,
    keychain: Option<&KeychainFn>,
    now_ms: i64,
) -> Result<Reading> {
    // A Claude login is never read for another vendor (AB-3041).
    if sub.vendor() != crate::config::DEFAULT_VENDOR {
        bail!("vendor {:?} has no usage reader", sub.vendor());
    }
    let (token, source) = token_for(
        sub,
        std::env::var_os("CLAUDE_CONFIG_DIR"),
        std::env::var_os("HOME"),
        keychain,
        now_ms,
    )?;
    let url = sub.usage_url.as_deref().unwrap_or(USAGE_URL);
    // The parse requires https (or loopback) for a custom usage_url; a
    // non-default host is legal but worth a line in the log, since the
    // token in this request belongs to the account.
    if url != USAGE_URL {
        tracing::warn!("budget: reading usage from the non-default endpoint {url}");
    }
    let resp = reqwest::Client::new()
        .get(url)
        .bearer_auth(token)
        .header("anthropic-beta", OAUTH_BETA)
        .timeout(FETCH_TIMEOUT)
        .send()
        .await
        .with_context(|| format!("GET {url}"))?;
    let status = resp.status();
    let body = resp.text().await.with_context(|| format!("GET {url}"))?;
    if !status.is_success() {
        let refused = if status.as_u16() == 401 {
            format!("; the token in {source} was refused (an interactive session refreshes it)")
        } else {
            String::new()
        };
        bail!("GET {url} returned {status}{refused}");
    }
    let v: Value = serde_json::from_str(&body).with_context(|| format!("GET {url}: not JSON"))?;
    let mut r = parse_usage(&v).with_context(|| format!("GET {url}"))?;
    r.source = Some(source);
    Ok(r)
}

/// The OAuth access token for `sub` and where it came from (AB-3693,
/// AB-5862). The file is the subscription's `credentials`, else its
/// `profile`'s (AB-3041), else the process environment's. With no keychain
/// (off macOS) the file is the only source. With one, the file and the
/// profile's keychain item are both read, and the one with an unexpired
/// access token is used, the later expiry when both have one (a token with
/// no expiry on file counts as the earliest live one; a tie goes to the
/// item, where the CLI keeps its login on macOS). A file that exists but
/// cannot be read is an error, not a fallback: it is the owner's to fix.
/// When neither holds a live token, the error names both.
fn token_for(
    sub: &SubscriptionConfig,
    config_dir: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
    keychain: Option<&KeychainFn>,
    now_ms: i64,
) -> Result<(String, Source)> {
    let configured = sub.credentials_file();
    let path = resolve_credentials_path(configured.as_deref(), config_dir.clone(), home.clone())?;
    let file_text = match std::fs::read_to_string(&path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && keychain.is_some() => None,
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let file_source = Source::File(path.clone());
    let Some(keychain) = keychain else {
        // Off macOS: the CLI keeps its login in the file and an interactive
        // session refreshes it there.
        let text = file_text.expect("a missing file without a keychain errors above");
        return match token_in(&text, &file_source, now_ms) {
            Ok((token, _)) => Ok((token, file_source)),
            Err(e) => Err(e.context(format!(
                "no unexpired token in {file_source} (an interactive session refreshes it)"
            ))),
        };
    };
    let default_dir = home.map(|h| PathBuf::from(h).join(".claude"));
    let service = keychain_service(sub, &path, config_dir, default_dir.as_deref());
    let item =
        keychain(&service).with_context(|| format!("the keychain lookup of {service:?} failed"));
    let item_source = Source::Keychain {
        service: service.clone(),
    };
    let from_item = match item {
        Ok(Some(text)) => Some(token_in(&text, &item_source, now_ms)),
        Ok(None) => None,
        Err(e) => Some(Err(e)),
    };
    let Some(file_text) = file_text else {
        // No file: the item is the login.
        return match from_item {
            Some(Ok((token, _))) => Ok((token, item_source)),
            Some(Err(e)) => Err(e.context(format!(
                "reading {}: no such file, and no unexpired token in {item_source} (an \
                 interactive session in the profile refreshes it)",
                path.display()
            ))),
            None => bail!(
                "reading {}: no such file, and the macOS keychain has no item {service:?} \
                 (set keychain_service on the subscription if Claude Code named it \
                 otherwise)",
                path.display()
            ),
        };
    };
    let from_file = token_in(&file_text, &file_source, now_ms);
    match (from_file, from_item) {
        (Ok((f, f_exp)), Some(Ok((k, k_exp)))) => {
            // `None` (no expiry on file) sorts first: a known later expiry
            // wins over it.
            if f_exp > k_exp {
                Ok((f, file_source))
            } else {
                Ok((k, item_source))
            }
        }
        (Ok((f, _)), _) => Ok((f, file_source)),
        (Err(fe), Some(Ok((k, _)))) => {
            tracing::info!(
                "budget: {fe:#}; the token in {item_source} is used instead (the file is stale \
                 and can be removed)"
            );
            Ok((k, item_source))
        }
        (Err(fe), Some(Err(ke))) => bail!(
            "neither {file_source} nor {item_source} holds an unexpired token: {fe:#}; \
             {ke:#} (an interactive session in the profile refreshes its login, which on \
             macOS the CLI keeps in the keychain item; a file it no longer writes is stale \
             and can be removed)"
        ),
        (Err(fe), None) => bail!(
            "{fe:#}, and the macOS keychain has no item {service:?} (an interactive session \
             in the profile refreshes the file; set keychain_service on the subscription if \
             Claude Code named the item otherwise)"
        ),
    }
}

/// The keychain service name Claude Code stores the login of a profile
/// under: [`KEYCHAIN_SERVICE`] for the default profile, and for a
/// `CLAUDE_CONFIG_DIR` profile the same with `-` and the first 8 hex
/// digits of the SHA-256 of the profile directory appended, so profiles
/// do not share an item. The profile is the configured `credentials`
/// file's directory when that or `profile` is set (AB-3041), else
/// `CLAUDE_CONFIG_DIR`. The subscription's `keychain_service` overrides
/// the rule.
fn keychain_service(
    sub: &SubscriptionConfig,
    path: &Path,
    config_dir: Option<std::ffi::OsString>,
    default_dir: Option<&Path>,
) -> String {
    if let Some(s) = &sub.keychain_service {
        return s.clone();
    }
    let profile = match sub.credentials_file() {
        // A configured file in `~/.claude` is the default profile's, whose
        // item has no hash (AB-4113: compared as the launch compares it,
        // so `profile = "~/.claude"` reads the item the CLI wrote).
        Some(_) => path
            .parent()
            .filter(|p| {
                !crate::leads::preflight::is_default_profile(p, default_dir.and_then(Path::parent))
            })
            .map(|p| p.as_os_str().to_os_string()),
        None => config_dir.filter(|d| !d.is_empty()),
    };
    match profile {
        Some(dir) => {
            use sha2::{Digest, Sha256};
            let digest = Sha256::digest(dir.as_encoded_bytes());
            let hex: String = digest[..4].iter().map(|b| format!("{b:02x}")).collect();
            format!("{KEYCHAIN_SERVICE}-{hex}")
        }
        None => KEYCHAIN_SERVICE.to_string(),
    }
}

/// The keychain this platform has: macOS's, through `/usr/bin/security`.
#[cfg(target_os = "macos")]
fn platform_keychain() -> Option<KeychainFn> {
    Some(Arc::new(macos_keychain))
}

/// No keychain off macOS: a missing credentials file is an error.
#[cfg(not(target_os = "macos"))]
fn platform_keychain() -> Option<KeychainFn> {
    None
}

/// The secret of the generic-password item `service` in the login
/// keychain, as `security find-generic-password -w` prints it. Its stdout
/// (the secret) is returned and nothing else is done with it; its stderr,
/// which carries no secret, goes into the error.
#[cfg(target_os = "macos")]
fn macos_keychain(service: &str) -> Result<Option<String>> {
    // `security` exits 44 when no item matches (errSecItemNotFound).
    const NOT_FOUND: i32 = 44;
    let out = std::process::Command::new("/usr/bin/security")
        .args(["find-generic-password", "-s", service, "-w"])
        .stdin(std::process::Stdio::null())
        .output()
        .context("running /usr/bin/security")?;
    if out.status.success() {
        let s = String::from_utf8(out.stdout).context("the keychain item is not UTF-8")?;
        return Ok(Some(s.trim_end_matches('\n').to_string()));
    }
    if out.status.code() == Some(NOT_FOUND) {
        return Ok(None);
    }
    bail!(
        "/usr/bin/security find-generic-password -s {service:?} exited with {}: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr).trim()
    )
}

/// `credentials` (a leading `~/` expanded against HOME), else
/// `$CLAUDE_CONFIG_DIR/.credentials.json` when that variable is set (the
/// agent CLI keeps its credentials in the profile it runs with), else
/// `~/.claude/.credentials.json`.
pub(crate) fn resolve_credentials_path(
    configured: Option<&Path>,
    config_dir: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> Result<PathBuf> {
    let home_dir =
        || -> Result<PathBuf> { Ok(PathBuf::from(home.clone().context("HOME is not set")?)) };
    if let Some(p) = configured {
        // The documented example is "~/.claude/.credentials.json"; without
        // this a copied example reads a file that does not exist and the
        // budget silently fails open.
        if let Ok(rest) = p.strip_prefix("~") {
            return Ok(home_dir()?.join(rest));
        }
        return Ok(p.to_path_buf());
    }
    if let Some(dir) = config_dir
        && !dir.is_empty()
    {
        return Ok(PathBuf::from(dir).join(".credentials.json"));
    }
    Ok(home_dir()?.join(".claude").join(".credentials.json"))
}

/// The OAuth access token in the text of a credentials document (the
/// file's, or the keychain item's, which has the same shape). The agent
/// CLI refreshes it itself; an expired token is an error that says so
/// rather than a refused request. Errors name `source`, never the text.
fn token_in(text: &str, source: &Source, now_ms: i64) -> Result<(String, Option<i64>)> {
    // serde_json's error names a line and column, never the text.
    let v: Value = serde_json::from_str(text).with_context(|| format!("parsing {source}"))?;
    let oauth = &v["claudeAiOauth"];
    let token = oauth["accessToken"]
        .as_str()
        .filter(|t| !t.is_empty())
        .with_context(|| format!("{source} has no claudeAiOauth.accessToken"))?;
    let expires_at = oauth["expiresAt"].as_i64();
    if let Some(exp) = expires_at
        && exp <= now_ms
    {
        bail!(
            "the token in {source} expired at {}",
            crate::leads::rfc3339(exp)
        );
    }
    Ok((token.to_string(), expires_at))
}

/// The weekly percentage of the usage response: `seven_day`, else the
/// `limits` entry whose kind is `weekly_all`. Checked against a live
/// response on 2026-12-27 (docs/journal/2026-12-27-automatic-work-budget.md).
fn parse_usage(v: &Value) -> Result<Reading> {
    let weekly_all = v["limits"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|l| l["kind"] == "weekly_all");
    let seven = &v["seven_day"];
    let used_percent = seven["utilization_precise"]
        .as_f64()
        .or_else(|| seven["utilization"].as_f64())
        .or_else(|| {
            weekly_all.and_then(|l| {
                l["percent_precise"]
                    .as_f64()
                    .or_else(|| l["percent"].as_f64())
            })
        })
        .context("the usage response has no seven_day utilization and no weekly_all limit")?;
    let resets_at_ms = seven["resets_at"]
        .as_str()
        .or_else(|| weekly_all.and_then(|l| l["resets_at"].as_str()))
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|t| t.timestamp_millis());
    Ok(Reading {
        used_percent,
        resets_at_ms,
        source: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const MIN: i64 = 60_000;
    const NOW: i64 = 1_000_000 * MIN;

    fn sub(toml: &str) -> SubscriptionConfig {
        toml::from_str(toml).unwrap()
    }

    fn fake(reading: Reading) -> Budget {
        Budget::with_fake(Some(FakeUsage(Arc::new(move |_, _| Ok(reading.clone())))))
    }

    /// The shape the endpoint served on 2026-12-27, abridged to the fields
    /// read; `utilization` 58.0 was the displayed (rounded) value.
    #[test]
    fn parses_the_live_responses_shape() {
        let r = parse_usage(&json!({
            "five_hour": null,
            "seven_day": {"utilization": 58.0, "utilization_precise": 57.3,
                          "resets_at": "2027-01-02T23:00:00+00:00"},
            "limits": [{"kind": "weekly_all", "group": "weekly", "percent": 58,
                        "percent_precise": 57.3,
                        "resets_at": "2027-01-02T23:00:00+00:00"}]
        }))
        .unwrap();
        assert_eq!(r.used_percent, 57.3);
        assert_eq!(r.resets_at_ms, Some(1_798_930_800_000));
    }

    #[test]
    fn falls_back_to_the_weekly_all_limit_and_errors_without_either() {
        let r = parse_usage(&json!({
            "limits": [
                {"kind": "weekly_scoped", "percent_precise": 87.5},
                {"kind": "weekly_all", "percent": 58,
                 "resets_at": "2027-01-02T23:00:00Z"}
            ]
        }))
        .unwrap();
        assert_eq!(r.used_percent, 58.0);
        assert!(r.resets_at_ms.is_some());
        assert!(parse_usage(&json!({"limits": []})).is_err());
    }

    /// `pacing = "none"` with the burn window off is AB-2514's flat
    /// threshold: at or over the share is spent, whatever the time in the
    /// window.
    #[tokio::test]
    async fn under_at_and_over_the_share() {
        let s = sub("pacing = \"none\"\nburn_window_hours = 0");
        let under = fake(Reading {
            used_percent: 49.9,
            resets_at_ms: None,
            source: None,
        });
        assert!(matches!(
            under.standing("a", &s, NOW).await,
            Standing::Under { .. }
        ));
        for used in [50.0, 80.0] {
            let b = fake(Reading {
                used_percent: used,
                resets_at_ms: Some(NOW + 60 * MIN),
                source: None,
            });
            match b.standing("a", &s, NOW).await {
                Standing::Over {
                    case: Over::Spent,
                    message,
                    ..
                } => {
                    assert!(message.contains("50%"), "{message}");
                }
                other => panic!("{used}% should be spent, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn share_zero_always_pauses_and_share_one_never_does() {
        let b = Budget::with_fake(Some(FakeUsage(Arc::new(|_, _| bail!("no reading")))));
        let zero = sub("automatic_share = 0.0");
        assert!(matches!(
            b.standing("a", &zero, NOW).await,
            Standing::Over { .. }
        ));
        let one = sub("automatic_share = 1.0");
        assert!(matches!(
            b.standing("a", &one, NOW).await,
            Standing::Unlimited
        ));
    }

    /// Share 0 pauses without reading the usage at all: the pause must not
    /// depend on the endpoint, the credentials file or the cache.
    #[tokio::test]
    async fn share_zero_and_share_one_make_no_read() {
        let calls = Arc::new(Mutex::new(0));
        let c = calls.clone();
        let b = Budget::with_fake(Some(FakeUsage(Arc::new(move |_, _| {
            *c.lock().unwrap() += 1;
            Ok(Reading {
                used_percent: 10.0,
                resets_at_ms: None,
                source: None,
            })
        }))));
        b.standing("a", &sub("automatic_share = 0.0"), NOW).await;
        b.standing("a", &sub("automatic_share = 1.0"), NOW).await;
        assert_eq!(*calls.lock().unwrap(), 0);
    }

    fn token_of(p: &Path, now_ms: i64) -> Result<String> {
        let text = std::fs::read_to_string(p).unwrap();
        token_in(&text, &Source::File(p.to_path_buf()), now_ms).map(|(t, _)| t)
    }

    fn creds_file(dir: &std::path::Path, body: &str) -> PathBuf {
        let p = dir.join(".credentials.json");
        std::fs::write(&p, body).unwrap();
        p
    }

    #[test]
    fn token_of_reads_a_live_token_and_refuses_an_expired_or_missing_one() {
        let dir = tempfile::tempdir().unwrap();
        let live = creds_file(
            dir.path(),
            &format!(
                r#"{{"claudeAiOauth": {{"accessToken": "tok-1", "expiresAt": {}}}}}"#,
                NOW + MIN
            ),
        );
        assert_eq!(token_of(&live, NOW).unwrap(), "tok-1");

        let expired = creds_file(
            dir.path(),
            &format!(
                r#"{{"claudeAiOauth": {{"accessToken": "tok-1", "expiresAt": {}}}}}"#,
                NOW - MIN
            ),
        );
        let e = token_of(&expired, NOW).unwrap_err().to_string();
        assert!(e.contains("expired"), "{e}");

        let empty = creds_file(dir.path(), r#"{"claudeAiOauth": {}}"#);
        let e = token_of(&empty, NOW).unwrap_err().to_string();
        assert!(e.contains("no claudeAiOauth.accessToken"), "{e}");

        // A garbled file errors with the path, never with its contents.
        let garbled = creds_file(dir.path(), "tok-secret-not-json");
        let err = format!("{:#}", token_of(&garbled, NOW).unwrap_err());
        assert!(!err.contains("tok-secret"), "{err}");
    }

    #[test]
    fn the_credentials_path_expands_tilde_and_honors_the_profile_dir() {
        let home = Some(std::ffi::OsString::from("/home/u"));
        let profile = Some(std::ffi::OsString::from("/profiles/p"));
        // A configured "~/..." reads under HOME, as the README's example.
        let p = resolve_credentials_path(
            Some(Path::new("~/.claude/.credentials.json")),
            profile.clone(),
            home.clone(),
        )
        .unwrap();
        assert_eq!(p, Path::new("/home/u/.claude/.credentials.json"));
        // An absolute path is taken as given.
        let p = resolve_credentials_path(
            Some(Path::new("/etc/c.json")),
            profile.clone(),
            home.clone(),
        )
        .unwrap();
        assert_eq!(p, Path::new("/etc/c.json"));
        // Unset: the agent profile's file when CLAUDE_CONFIG_DIR is set,
        // else ~/.claude/.credentials.json.
        let p = resolve_credentials_path(None, profile, home.clone()).unwrap();
        assert_eq!(p, Path::new("/profiles/p/.credentials.json"));
        let p = resolve_credentials_path(None, None, home).unwrap();
        assert_eq!(p, Path::new("/home/u/.claude/.credentials.json"));
    }

    /// AB-2514 counted a reading past its reset as a fresh, unspent window.
    /// Under pacing that guess would pause (the new window's allowance
    /// starts at 0) or, worse, keep a burn window open; so a stale reading
    /// is unknown, which fails open with a notice.
    #[tokio::test]
    async fn a_reading_past_its_reset_is_unknown_and_never_a_burn_window() {
        let resets = NOW + 10 * MIN;
        let b = fake(Reading {
            used_percent: 80.0,
            resets_at_ms: Some(resets),
            source: None,
        });
        let s = sub("");
        // Inside the burn window, under its allowance (1.0).
        assert!(b.standing("a", &s, NOW).await.burn_open());
        for at in [resets, resets + 3 * WINDOW_MS] {
            let st = b.standing("a", &s, at).await;
            assert!(
                matches!(&st, Standing::Unknown { message } if message.contains("stale")),
                "{st:?}"
            );
            assert!(!st.burn_open());
        }
        assert!(allowance(&s, Some(resets), resets).is_err());
    }

    #[tokio::test]
    async fn a_failed_read_is_unknown_and_a_cached_reading_outlives_a_failure() {
        let fail = Arc::new(Mutex::new(false));
        let f = fail.clone();
        let b = Budget::with_fake(Some(FakeUsage(Arc::new(move |_, _| {
            if *f.lock().unwrap() {
                bail!("unreachable");
            }
            Ok(Reading {
                used_percent: 80.0,
                resets_at_ms: Some(NOW + 600 * MIN),
                source: None,
            })
        }))));
        let s = sub("burn_window_hours = 0");
        assert!(matches!(
            b.standing("a", &s, NOW).await,
            Standing::Over { .. }
        ));
        // The provider goes away: the cached reading still answers, past
        // its TTL too, while its window lasts.
        *fail.lock().unwrap() = true;
        assert!(matches!(
            b.standing("a", &s, NOW + 30 * MIN).await,
            Standing::Over { .. }
        ));
        // Past the window's reset the stale reading is not trusted: unknown.
        assert!(matches!(
            b.standing("a", &s, NOW + 601 * MIN).await,
            Standing::Unknown { .. }
        ));
    }

    #[tokio::test]
    async fn readings_are_cached_for_the_ttl() {
        let calls = Arc::new(Mutex::new(0));
        let c = calls.clone();
        let b = Budget::with_fake(Some(FakeUsage(Arc::new(move |_, _| {
            *c.lock().unwrap() += 1;
            Ok(Reading {
                used_percent: 10.0,
                resets_at_ms: None,
                source: None,
            })
        }))));
        let s = sub("");
        b.standing("a", &s, NOW).await;
        b.standing("a", &s, NOW + MIN).await;
        assert_eq!(*calls.lock().unwrap(), 1);
        b.standing("a", &s, NOW + CACHE_TTL.as_millis() as i64)
            .await;
        assert_eq!(*calls.lock().unwrap(), 2);
    }
    const HOUR: i64 = 60 * MIN;

    fn at(used: f64, resets: i64) -> Budget {
        fake(Reading {
            used_percent: used,
            resets_at_ms: Some(resets),
            source: None,
        })
    }

    /// Linear accrual: 0 at the window's start, half the share at its
    /// middle, the whole share at its end; a clock behind the provider's
    /// (the reset over a week away) clamps to the start, not below it.
    #[test]
    fn the_allowance_accrues_linearly_over_the_window() {
        let s = sub("burn_window_hours = 0");
        let allowed = |resets: i64| allowance(&s, Some(resets), NOW).unwrap().allowed;
        assert_eq!(allowed(NOW + WINDOW_MS), 0.0);
        assert_eq!(allowed(NOW + WINDOW_MS / 2), 0.25);
        assert!((allowed(NOW + 1) - 0.5).abs() < 1e-6);
        assert!(allowed(NOW + 1) <= 0.5);
        assert_eq!(allowed(NOW + WINDOW_MS + 3 * HOUR), 0.0);
        let a = allowance(&s, Some(NOW + WINDOW_MS / 4), NOW).unwrap();
        assert_eq!(a.phase, Phase::Paced { elapsed: 0.75 });
        assert_eq!(a.allowed, 0.375);
        // Without a reset to pace against, the flat share.
        let a = allowance(&s, None, NOW).unwrap();
        assert_eq!((a.allowed, a.phase), (0.5, Phase::Flat));
        // `pacing = "none"`: the whole share from the window's start.
        let flat = sub("pacing = \"none\"\nburn_window_hours = 0");
        let a = allowance(&flat, Some(NOW + WINDOW_MS), NOW).unwrap();
        assert_eq!((a.allowed, a.phase), (0.5, Phase::Flat));
    }

    /// The same utilization is over pace early in the window and under it
    /// later; over pace is its own case, not "spent".
    #[tokio::test]
    async fn the_same_usage_is_over_pace_early_and_under_it_later() {
        let s = sub("burn_window_hours = 0");
        // A quarter of the week elapsed: the paced limit is 12.5%.
        match at(20.0, NOW + 3 * WINDOW_MS / 4)
            .standing("a", &s, NOW)
            .await
        {
            Standing::Over {
                case: Over::Paced,
                message,
                ..
            } => {
                assert!(message.contains("ahead of pace"), "{message}");
                assert!(message.contains("paced limit is 12.5%"), "{message}");
            }
            other => panic!("20% at a quarter of the week should be paced, got {other:?}"),
        }
        // Half the week elapsed: the paced limit is 25%.
        assert!(matches!(
            at(20.0, NOW + WINDOW_MS / 2).standing("a", &s, NOW).await,
            Standing::Under { .. }
        ));
        // Past the share is spent, wherever the pace is.
        assert!(matches!(
            at(50.0, NOW + WINDOW_MS / 2).standing("a", &s, NOW).await,
            Standing::Over {
                case: Over::Spent,
                ..
            }
        ));
        // With `pacing = "none"`, the same 20% early in the week is under.
        let flat = sub("pacing = \"none\"\nburn_window_hours = 0");
        assert!(matches!(
            at(20.0, NOW + 3 * WINDOW_MS / 4)
                .standing("a", &flat, NOW)
                .await,
            Standing::Under { .. }
        ));
    }

    /// The burn window opens at exactly `burn_window_hours` before the
    /// reset, lifts the allowance to `burn_share`, and at the reset the new
    /// window's paced allowance applies again.
    #[tokio::test]
    async fn the_burn_window_opens_before_the_reset_and_pacing_returns_after() {
        let s = sub("");
        let resets = NOW + 12 * HOUR;
        let before = at(60.0, resets + 1);
        assert!(matches!(
            before.standing("a", &s, NOW).await,
            Standing::Over {
                case: Over::Spent,
                ..
            }
        ));
        let open = at(60.0, resets);
        let st = open.standing("a", &s, NOW).await;
        match &st {
            Standing::Under { allowance, .. } => {
                assert_eq!(allowance.phase, Phase::Burn);
                assert_eq!(allowance.allowed, 1.0);
            }
            other => panic!("the burn window should be open, got {other:?}"),
        }
        assert!(st.burn_open());
        // Its allowance used too: over, and named as the burn window's.
        match at(100.0, resets).standing("a", &s, NOW).await {
            Standing::Over {
                case: Over::Burn,
                message,
                ..
            } => assert!(message.contains("burn window open"), "{message}"),
            other => panic!("100% in the burn window should be over, got {other:?}"),
        }
        // A lower burn_share caps the window at it.
        let capped = sub("burn_share = 0.8");
        assert!(matches!(
            at(85.0, resets).standing("a", &capped, NOW).await,
            Standing::Over {
                case: Over::Burn,
                ..
            }
        ));
        // After the reset, the provider serves the new window: 5% used, an
        // hour into it, is ahead of its pace (0.3%), and no burn window.
        let after = resets + HOUR;
        let st = at(5.0, resets + WINDOW_MS).standing("a", &s, after).await;
        assert!(
            matches!(
                st,
                Standing::Over {
                    case: Over::Paced,
                    ..
                }
            ),
            "{st:?}"
        );
        assert!(!st.burn_open());
    }

    /// `burn_window_hours = 0` disables the window: a minute before the
    /// reset the share still applies.
    #[tokio::test]
    async fn burn_window_hours_zero_disables_the_burn_window() {
        let s = sub("burn_window_hours = 0");
        let resets = NOW + MIN;
        let a = allowance(&s, Some(resets), NOW).unwrap();
        assert!(matches!(a.phase, Phase::Paced { .. }), "{a:?}");
        assert_eq!(a.burn_opens_ms, None);
        assert!(matches!(
            at(60.0, resets).standing("a", &s, NOW).await,
            Standing::Over {
                case: Over::Spent,
                ..
            }
        ));
        // The default does open it, and says when ahead of time.
        let d = allowance(&sub(""), Some(NOW + WINDOW_MS / 2), NOW).unwrap();
        assert_eq!(d.burn_opens_ms, Some(NOW + WINDOW_MS / 2 - 12 * HOUR));
    }

    /// The burn window only lifts the allowance: with `burn_share` below
    /// the paced limit, the paced limit still applies (the `max` in
    /// `allowance`).
    #[tokio::test]
    async fn the_burn_window_never_lowers_the_paced_allowance() {
        let s = sub("burn_share = 0.2");
        // 6 hours left: the burn window is open and the paced limit is
        // 0.5 * (162/168), about 48%, above burn_share's 20%.
        let resets = NOW + 6 * HOUR;
        let a = allowance(&s, Some(resets), NOW).unwrap();
        assert_eq!(a.phase, Phase::Burn);
        assert!(a.allowed > 0.45, "{a:?}");
        let st = at(30.0, resets).standing("a", &s, NOW).await;
        assert!(matches!(&st, Standing::Under { .. }), "{st:?}");
        assert!(st.burn_open());
        match at(49.0, resets).standing("a", &s, NOW).await {
            Standing::Over {
                case: Over::Burn,
                message,
                resets_at_ms,
                ..
            } => {
                assert!(message.contains("allowance (48%)"), "{message}");
                assert_eq!(resets_at_ms, Some(resets));
            }
            other => panic!("49% is over the paced burn allowance, got {other:?}"),
        }
    }

    /// AB-3693: a stand-in for the macOS keychain that records the service
    /// names it is asked for and serves `item` for `service`.
    fn fake_keychain(
        service: &'static str,
        item: Option<String>,
    ) -> (KeychainFn, Arc<Mutex<Vec<String>>>) {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let a = asked.clone();
        let f: KeychainFn = Arc::new(move |s: &str| {
            a.lock().unwrap().push(s.to_string());
            Ok(if s == service { item.clone() } else { None })
        });
        (f, asked)
    }

    fn item(token: &str) -> String {
        format!(
            r#"{{"claudeAiOauth": {{"accessToken": "{token}", "expiresAt": {}}}}}"#,
            NOW + MIN
        )
    }

    fn suffixed(dir: &Path) -> String {
        use sha2::{Digest, Sha256};
        let d = Sha256::digest(dir.as_os_str().as_encoded_bytes());
        let hex: String = d[..4].iter().map(|b| format!("{b:02x}")).collect();
        format!("Claude Code-credentials-{hex}")
    }

    /// With no credentials file, the token comes from the keychain item of
    /// the profile: `Claude Code-credentials` for the default profile, the
    /// same with the profile directory's hash for a `CLAUDE_CONFIG_DIR`
    /// one, and the subscription's `keychain_service` when set.
    #[test]
    fn a_missing_credentials_file_reads_the_profiles_keychain_item() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let profile = tmp.path().join("home/.claude-work");
        let os = |p: &Path| Some(p.as_os_str().to_os_string());

        // A CLAUDE_CONFIG_DIR profile.
        let service: &'static str = Box::leak(suffixed(&profile).into_boxed_str());
        let (kc, asked) = fake_keychain(service, Some(item("fake-token-1")));
        let (tok, src) = token_for(&sub(""), os(&profile), os(&home), Some(&kc), NOW).unwrap();
        assert!(
            tok == "fake-token-1",
            "the keychain item's token was not used"
        );
        assert_eq!(
            src,
            Source::Keychain {
                service: service.into()
            }
        );
        assert_eq!(*asked.lock().unwrap(), vec![service.to_string()]);
        assert!(src.to_string().contains("keychain item"), "{src}");

        // The same profile named by a configured credentials path.
        let configured = sub(&format!(
            "credentials = {:?}",
            profile.join(".credentials.json")
        ));
        let (_, src) = token_for(&configured, None, os(&home), Some(&kc), NOW).unwrap();
        assert_eq!(
            src,
            Source::Keychain {
                service: service.into()
            }
        );

        // The default profile, unset or configured as ~/.claude.
        let (kc, _) = fake_keychain(KEYCHAIN_SERVICE, Some(item("fake-token-2")));
        let (_, src) = token_for(&sub(""), None, os(&home), Some(&kc), NOW).unwrap();
        assert_eq!(
            src,
            Source::Keychain {
                service: KEYCHAIN_SERVICE.into()
            }
        );
        let tilde = sub(r#"credentials = "~/.claude/.credentials.json""#);
        let (_, src) = token_for(&tilde, None, os(&home), Some(&kc), NOW).unwrap();
        assert_eq!(
            src,
            Source::Keychain {
                service: KEYCHAIN_SERVICE.into()
            }
        );
        // AB-4113: a subscription whose profile is the default directory,
        // however written, reads the default profile's item.
        for p in ["~/.claude", "~/.claude/", "~/.claude/."] {
            let s = sub(&format!("profile = {p:?}"));
            let (_, src) = token_for(&s, None, os(&home), Some(&kc), NOW).unwrap();
            assert_eq!(
                src,
                Source::Keychain {
                    service: KEYCHAIN_SERVICE.into()
                },
                "{p}"
            );
        }

        // keychain_service overrides the rule.
        let (kc, _) = fake_keychain("mine", Some(item("fake-token-3")));
        let named = sub(r#"keychain_service = "mine""#);
        let (_, src) = token_for(&named, os(&profile), os(&home), Some(&kc), NOW).unwrap();
        assert_eq!(
            src,
            Source::Keychain {
                service: "mine".into()
            }
        );
    }

    /// AB-3041: a subscription with only `profile` reads the token from
    /// `<profile>/.credentials.json`, not the process profile's file, and
    /// with no file its keychain item is that profile's hashed name.
    #[test]
    fn a_subscriptions_profile_selects_its_credentials_and_keychain_item() {
        let tmp = tempfile::tempdir().unwrap();
        let process_profile = tmp.path().join("proc");
        std::fs::create_dir(&process_profile).unwrap();
        creds_file(&process_profile, &item("fake-wrong-token"));
        let own = tmp.path().join("own");
        std::fs::create_dir(&own).unwrap();
        creds_file(&own, &item("fake-own-token"));
        let os = |p: &Path| Some(p.as_os_str().to_os_string());
        let s = sub(&format!("profile = {:?}", own));
        let (tok, src) = token_for(&s, os(&process_profile), None, None, NOW).unwrap();
        assert!(tok == "fake-own-token", "the profile's token was not used");
        assert_eq!(src, Source::File(own.join(".credentials.json")));
        std::fs::remove_file(own.join(".credentials.json")).unwrap();
        let service: &'static str = Box::leak(suffixed(&own).into_boxed_str());
        let (kc, _) = fake_keychain(service, Some(item("fake-kc-token")));
        let (tok, src) = token_for(&s, os(&process_profile), None, Some(&kc), NOW).unwrap();
        assert!(tok == "fake-kc-token", "the profile's item was not used");
        assert_eq!(
            src,
            Source::Keychain {
                service: service.into()
            }
        );
    }

    /// AB-3041: a subscription of another vendor has no usage reader. Its
    /// stated share decides (1 never gates, 0 pauses); any other share is
    /// unknown, and nothing reads a Claude login for it — the real budget,
    /// no fake reading, with a credentials file that would serve a token.
    #[tokio::test]
    async fn another_vendor_is_never_metered_with_a_claude_login() {
        let tmp = tempfile::tempdir().unwrap();
        creds_file(tmp.path(), &item("fake-claude-token"));
        let agy = |share: f64| SubscriptionConfig {
            vendor: Some("agy".into()),
            automatic_share: Some(share),
            credentials: Some(tmp.path().join(".credentials.json")),
            usage_url: Some("http://127.0.0.1:9/usage".into()),
            ..Default::default()
        };
        let b = Budget::with_keychain(None);
        assert_eq!(b.standing("g", &agy(1.0), NOW).await, Standing::Unlimited);
        assert!(matches!(
            b.standing("g", &agy(0.0), NOW).await,
            Standing::Over {
                case: Over::Spent,
                ..
            }
        ));
        let st = b.standing("g", &agy(0.5), NOW).await;
        assert!(
            matches!(&st, Standing::Unknown { message } if message.contains("no usage reader")),
            "{st:?}"
        );
        let e = fetch(&agy(0.5), None, NOW).await.unwrap_err().to_string();
        assert!(e.contains("no usage reader"), "{e}");
    }

    /// A live file with no item is used (AB-5862: the keychain is asked
    /// too); with no keychain (off macOS) a missing file is the file's
    /// error; a missing item names the service and the override; no error
    /// carries the item's text.
    #[test]
    fn a_live_file_serves_and_a_missing_item_says_where_it_looked() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("p");
        std::fs::create_dir(&profile).unwrap();
        let os = |p: &Path| Some(p.as_os_str().to_os_string());
        let (kc, asked) = fake_keychain("unused", None);

        creds_file(&profile, &item("fake-file-token"));
        let (tok, src) = token_for(&sub(""), os(&profile), None, Some(&kc), NOW).unwrap();
        assert!(tok == "fake-file-token", "the file's token was not used");
        assert_eq!(src, Source::File(profile.join(".credentials.json")));
        assert_eq!(*asked.lock().unwrap(), vec![suffixed(&profile)]);

        let empty = tmp.path().join("empty");
        let e = format!(
            "{:#}",
            token_for(&sub(""), os(&empty), None, None, NOW).unwrap_err()
        );
        assert!(e.contains("No such file") && !e.contains("keychain"), "{e}");

        let e = format!(
            "{:#}",
            token_for(&sub(""), os(&empty), None, Some(&kc), NOW).unwrap_err()
        );
        assert!(
            e.contains(&suffixed(&empty)) && e.contains("keychain_service"),
            "{e}"
        );

        // A garbled or expired item errors with the service, never its text.
        let service: &'static str = Box::leak(suffixed(&empty).into_boxed_str());
        let (kc, _) = fake_keychain(service, Some("fake-secret-not-json".into()));
        let e = format!(
            "{:#}",
            token_for(&sub(""), os(&empty), None, Some(&kc), NOW).unwrap_err()
        );
        assert!(e.contains(service) && !e.contains("fake-secret"), "{e}");
        let expired = format!(
            r#"{{"claudeAiOauth": {{"accessToken": "fake-secret", "expiresAt": {}}}}}"#,
            NOW - MIN
        );
        let (kc, _) = fake_keychain(service, Some(expired));
        let e = format!(
            "{:#}",
            token_for(&sub(""), os(&empty), None, Some(&kc), NOW).unwrap_err()
        );
        assert!(e.contains("expired") && !e.contains("fake-secret"), "{e}");
    }

    /// End to end: no credentials file, the login in a (fake) keychain, a
    /// loopback usage endpoint that accepts only that token. The reading
    /// is taken and the budget line names the keychain as its source.
    #[tokio::test]
    async fn the_budget_reads_usage_with_the_keychains_token() {
        use axum::http::{HeaderMap, StatusCode};
        let app = axum::Router::new().route(
            "/usage",
            axum::routing::get(|h: HeaderMap| async move {
                let ok = h.get("authorization").and_then(|v| v.to_str().ok())
                    == Some("Bearer fake-keychain-token");
                if !ok {
                    return (StatusCode::UNAUTHORIZED, String::new());
                }
                (
                    StatusCode::OK,
                    r#"{"seven_day": {"utilization_precise": 12.5}}"#.to_string(),
                )
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });

        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join(".claude-work");
        let s = sub(&format!(
            "automatic_share = 0.5\npacing = \"none\"\n\
             credentials = {:?}\nusage_url = \"http://{addr}/usage\"\n",
            profile.join(".credentials.json")
        ));
        let service: &'static str = Box::leak(suffixed(&profile).into_boxed_str());
        // The real clock is used here, not NOW, so the item has no expiry.
        let (kc, _) = fake_keychain(
            service,
            Some(r#"{"claudeAiOauth": {"accessToken": "fake-keychain-token"}}"#.into()),
        );
        let b = Budget::with_keychain(Some(kc));
        let now = chrono::Utc::now().timestamp_millis();
        let st = b.standing("anthropic", &s, now).await;
        match &st {
            Standing::Under {
                used_percent,
                source,
                ..
            } => {
                assert_eq!(*used_percent, 12.5);
                assert_eq!(
                    source,
                    &Some(Source::Keychain {
                        service: service.into()
                    })
                );
            }
            other => panic!("expected a reading under the share, got {other:?}"),
        }
        let line = crate::leads::cli::budget_text("anthropic", &st);
        assert!(line.contains("12.5% of the weekly quota used"), "{line}");
        assert!(
            line.contains(&format!("the macOS keychain item {service:?}")),
            "{line}"
        );
        assert!(!line.contains("fake-keychain-token"), "{line}");
    }
}

#[cfg(test)]
mod file_and_keychain {
    //! AB-5862: on macOS a credentials file and the profile's keychain item
    //! can both exist; the one with an unexpired access token is used.
    use super::*;
    use std::sync::Mutex;

    const NOW: i64 = 1_800_000_000_000;
    const MIN: i64 = 60_000;

    fn login(token: &str, expires_at: i64) -> String {
        format!(r#"{{"claudeAiOauth": {{"accessToken": "{token}", "expiresAt": {expires_at}}}}}"#)
    }

    fn service_of(dir: &Path) -> String {
        use sha2::{Digest, Sha256};
        let d = Sha256::digest(dir.as_os_str().as_encoded_bytes());
        let hex: String = d[..4].iter().map(|b| format!("{b:02x}")).collect();
        format!("Claude Code-credentials-{hex}")
    }

    /// A profile directory holding `file` as its `.credentials.json` (none
    /// when `None`), and a fake keychain serving `item` for its service.
    struct World {
        _tmp: tempfile::TempDir,
        profile: PathBuf,
        service: String,
        keychain: KeychainFn,
        asked: Arc<Mutex<Vec<String>>>,
    }

    fn world(file: Option<String>, item: Option<String>) -> World {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join(".claude-work");
        std::fs::create_dir(&profile).unwrap();
        if let Some(body) = file {
            std::fs::write(profile.join(".credentials.json"), body).unwrap();
        }
        let service = service_of(&profile);
        let asked = Arc::new(Mutex::new(Vec::new()));
        let (a, s) = (asked.clone(), service.clone());
        let keychain: KeychainFn = Arc::new(move |name: &str| {
            a.lock().unwrap().push(name.to_string());
            Ok(if name == s { item.clone() } else { None })
        });
        World {
            _tmp: tmp,
            profile,
            service,
            keychain,
            asked,
        }
    }

    impl World {
        fn read(&self) -> Result<(String, Source)> {
            let dir = Some(self.profile.as_os_str().to_os_string());
            token_for(
                &SubscriptionConfig::default(),
                dir,
                None,
                Some(&self.keychain),
                NOW,
            )
        }
        fn file(&self) -> PathBuf {
            self.profile.join(".credentials.json")
        }
    }

    /// The incident: an expired file beside a live keychain item. The
    /// item's token is used.
    #[test]
    fn an_expired_file_does_not_hide_a_live_keychain_item() {
        let w = world(
            Some(login("fake-file-token", NOW - MIN)),
            Some(login("fake-kc-token", NOW + 60 * MIN)),
        );
        let (tok, src) = w.read().unwrap();
        assert!(
            tok == "fake-kc-token",
            "the keychain item's token was not used"
        );
        assert_eq!(
            src,
            Source::Keychain {
                service: w.service.clone()
            }
        );
        assert_eq!(*w.asked.lock().unwrap(), vec![w.service.clone()]);
    }

    /// The reverse: a live file beside an expired, garbled or missing item.
    #[test]
    fn a_live_file_is_used_beside_an_expired_or_missing_item() {
        for item in [
            Some(login("fake-kc-token", NOW - MIN)),
            Some("fake-secret-not-json".to_string()),
            None,
        ] {
            let w = world(Some(login("fake-file-token", NOW + MIN)), item.clone());
            let (tok, src) = w.read().unwrap();
            assert!(tok == "fake-file-token", "the file's token was not used");
            assert_eq!(src, Source::File(w.file()), "{item:?}");
        }
    }

    /// Both live: the later expiry wins, either way round.
    #[test]
    fn with_both_live_the_later_expiry_wins() {
        let w = world(
            Some(login("fake-file-token", NOW + 90 * MIN)),
            Some(login("fake-kc-token", NOW + 60 * MIN)),
        );
        assert_eq!(w.read().unwrap().1, Source::File(w.file()));
        let w = world(
            Some(login("fake-file-token", NOW + 60 * MIN)),
            Some(login("fake-kc-token", NOW + 90 * MIN)),
        );
        assert!(matches!(w.read().unwrap().1, Source::Keychain { .. }));
    }

    /// Both expired: the error names the file and the item, gives both
    /// expiries, does not say an interactive session refreshes the file,
    /// and carries no token.
    #[test]
    fn with_both_expired_the_error_names_both() {
        let w = world(
            Some(login("fake-file-token", NOW - 60 * MIN)),
            Some(login("fake-kc-token", NOW - MIN)),
        );
        let e = format!("{:#}", w.read().unwrap_err());
        assert!(e.contains(&w.file().display().to_string()), "{e}");
        assert!(e.contains(&w.service), "{e}");
        assert!(e.contains(&crate::leads::rfc3339(NOW - 60 * MIN)), "{e}");
        assert!(e.contains(&crate::leads::rfc3339(NOW - MIN)), "{e}");
        assert!(!e.contains("an interactive session refreshes it"), "{e}");
        assert!(!e.contains("fake-"), "{e}");
    }

    /// An expired file with no item: the file is the login, and the error
    /// says the keychain was checked too.
    #[test]
    fn an_expired_file_with_no_item_says_the_keychain_was_checked() {
        let w = world(Some(login("fake-file-token", NOW - MIN)), None);
        let e = format!("{:#}", w.read().unwrap_err());
        assert!(e.contains(&w.file().display().to_string()), "{e}");
        assert!(e.contains(&w.service) && e.contains("no item"), "{e}");
    }

    /// Off macOS (no keychain) the file is the only source, and its
    /// expired token's error keeps the refresh advice.
    #[test]
    fn with_no_keychain_the_file_alone_decides() {
        let w = world(Some(login("fake-file-token", NOW - MIN)), None);
        let dir = Some(w.profile.as_os_str().to_os_string());
        let e = format!(
            "{:#}",
            token_for(&SubscriptionConfig::default(), dir, None, None, NOW).unwrap_err()
        );
        assert!(e.contains("expired") && !e.contains("keychain"), "{e}");
        assert!(e.contains("an interactive session refreshes it"), "{e}");
    }
}
