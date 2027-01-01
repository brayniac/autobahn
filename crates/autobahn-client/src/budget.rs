//! The automatic-work budget: automatic work pauses at a share of an
//! agent subscription's weekly quota (AB-2514; docs/design.md, "The
//! automatic-work budget").
//!
//! The account's weekly usage is read as a percentage from the provider,
//! the way Claude Code's own `/usage` display reads it: `GET` the OAuth
//! usage endpoint with the access token from the CLI's credentials file
//! or, on macOS, its keychain item.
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
/// How long a reading that names no reset still serves while every later
/// read fails (AB-4996). Nothing says when its window ends, so without a
/// bound a cached 100% would hold a pause for good. An hour outlasts a
/// passing outage of the endpoint (twelve refreshes) and is short beside
/// the week the reading describes.
pub const UNDATED_TTL: Duration = Duration::from_secs(60 * 60);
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
    /// keeps its login in on macOS; used when the file is absent, or holds
    /// no live token, or one that expires earlier (AB-5862).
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
    /// The account's own weekly limit is used up, with `automatic_share` 1
    /// (AB-4996). An account that may go on past it on paid extra usage is
    /// paused here too: automatic work does not start spending extra money
    /// by itself.
    Limit,
}

/// What the budget says about automatic work on one subscription now.
#[derive(Debug, Clone, PartialEq)]
pub enum Standing {
    /// `automatic_share` is 1 and the subscription's vendor has no usage
    /// reader: the budget never pauses automatic work.
    Ungated,
    /// `automatic_share` is 1 and the account's weekly limit is not known
    /// to be used up: the budget does not pause automatic work. A spent
    /// account is [`Standing::Over`] with [`Over::Limit`] (AB-4996).
    Unlimited {
        /// Why the usage could not be read, when it could not: a spent
        /// account is then not seen, so this is a notice too.
        unread: Option<String>,
    },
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
    /// Why the last fetch of each subscription failed, while it did; a
    /// fetch that works removes it. Read by the budget summary the client
    /// registers (AB-5349), which sends the reason, never the error.
    failures: Mutex<HashMap<String, Unread>>,
    fake: Option<FakeUsage>,
    /// The keychain [`token_for`] reads beside or instead of the
    /// credentials file: the macOS keychain on macOS, none elsewhere, or a
    /// test's fake.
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
            failures: Mutex::new(HashMap::new()),
            fake,
            keychain: platform_keychain(),
        }))
    }

    /// A budget that reads the provider for real but looks tokens up in
    /// `keychain` instead of the platform's keychain (a test's fake).
    pub fn with_keychain(keychain: Option<KeychainFn>) -> Self {
        Budget(Arc::new(Inner {
            cache: Mutex::new(HashMap::new()),
            failures: Mutex::new(HashMap::new()),
            fake: None,
            keychain,
        }))
    }

    /// What the budget says about launching automatic work billed to
    /// subscription `name` at `now_ms`.
    pub async fn standing(&self, name: &str, sub: &SubscriptionConfig, now_ms: i64) -> Standing {
        self.standing_with(name, sub, now_ms, true).await
    }

    /// [`Self::standing`] from what is cached, never reading the provider:
    /// for the budget summary of a subscription this round did not read
    /// (AB-5349). With nothing cached it is [`Standing::Unknown`], and
    /// [`Self::last_failure`] says [`Unread::NotRead`].
    pub(crate) async fn standing_cached(
        &self,
        name: &str,
        sub: &SubscriptionConfig,
        now_ms: i64,
    ) -> Standing {
        self.standing_with(name, sub, now_ms, false).await
    }

    /// The last reading cached for `name` and when it was fetched, whether
    /// or not it still serves. Reads nothing.
    pub(crate) fn cached(&self, name: &str) -> Option<(Reading, i64)> {
        let cache = self.0.cache.lock().unwrap();
        cache.get(name).map(|c| (c.reading.clone(), c.fetched_ms))
    }

    /// Why the last fetch for `name` failed, when it did; `NotRead` when
    /// nothing has fetched it yet and nothing is cached.
    pub(crate) fn last_failure(&self, name: &str) -> Option<Unread> {
        if let Some(u) = self.0.failures.lock().unwrap().get(name) {
            return Some(*u);
        }
        let cached = self.0.cache.lock().unwrap().contains_key(name);
        (!cached).then_some(Unread::NotRead)
    }

    async fn standing_with(
        &self,
        name: &str,
        sub: &SubscriptionConfig,
        now_ms: i64,
        may_fetch: bool,
    ) -> Standing {
        let share = sub.automatic_share();
        if share >= 1.0 {
            return self.whole_share(name, sub, now_ms, may_fetch).await;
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
        let r = match self.reading(name, sub, now_ms, may_fetch).await {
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

    /// The standing of a subscription whose `automatic_share` is 1
    /// (AB-4996): automatic work may use all of the account's weekly quota,
    /// so it pauses only once the account itself is spent. A share of 1
    /// means "use all of it", not "launch into a wall": leads launched into
    /// a spent account stop at its usage-limit banner, never claim their
    /// lease and are killed at the claim deadline. The usage is read for it
    /// as for any other share. A read that fails or a stale reading fails
    /// open, as a share of 1 did before, and says why; a vendor with no
    /// usage reader is never paused.
    async fn whole_share(
        &self,
        name: &str,
        sub: &SubscriptionConfig,
        now_ms: i64,
        may_fetch: bool,
    ) -> Standing {
        if sub.vendor() != crate::config::DEFAULT_VENDOR {
            return Standing::Ungated;
        }
        let r = match self.current_reading(name, sub, now_ms, may_fetch).await {
            Ok(r) => r,
            Err(e) => {
                return Standing::Unlimited {
                    unread: Some(format!(
                        "subscription {name}'s weekly usage could not be read: {e:#}"
                    )),
                };
            }
        };
        if r.used_percent < 100.0 {
            return Standing::Unlimited { unread: None };
        }
        let resets = r
            .resets_at_ms
            .map(|t| format!("; resets {}", crate::leads::rfc3339(t)))
            .unwrap_or_default();
        Standing::Over {
            case: Over::Limit,
            message: format!(
                "subscription {name}'s account has hit its weekly limit ({:.1}% of the \
                 account's weekly limit used{resets}); automatic work on it is paused until \
                 the reset",
                r.used_percent
            ),
            resets_at_ms: r.resets_at_ms,
            source: r.source,
        }
    }

    /// [`Self::reading`], refused when its window has reset: such a reading
    /// says nothing of the new window.
    async fn current_reading(
        &self,
        name: &str,
        sub: &SubscriptionConfig,
        now_ms: i64,
        may_fetch: bool,
    ) -> Result<Reading> {
        let r = self.reading(name, sub, now_ms, may_fetch).await?;
        // The same words as a fractional share's.
        allowance(sub, r.resets_at_ms, now_ms).map_err(anyhow::Error::msg)?;
        Ok(r)
    }

    /// The percentage of its weekly limit the account behind subscription
    /// `name` has used, whatever the share; an error when it cannot be
    /// read now, the vendor having no usage reader included. A cached
    /// reading that only stands in for a failed read is no answer: the
    /// account may have been spent since.
    pub(crate) async fn used_percent(
        &self,
        name: &str,
        sub: &SubscriptionConfig,
        now_ms: i64,
    ) -> Result<f64> {
        if sub.vendor() != crate::config::DEFAULT_VENDOR {
            bail!("vendor {:?} has no usage reader", sub.vendor());
        }
        let r = self.current_reading(name, sub, now_ms, true).await?;
        let cache = self.0.cache.lock().unwrap();
        let fresh = |c: &Cached| now_ms - c.fetched_ms < CACHE_TTL.as_millis() as i64;
        if !cache.get(name).is_some_and(fresh) {
            bail!("the usage could not be read since the cached reading");
        }
        Ok(r.used_percent)
    }

    /// A reading for `name`: the cache while it is fresh and its window has
    /// not reset, else a fetch. When a fetch fails, the last reading of the
    /// current window still serves: until its reset, or for [`UNDATED_TTL`]
    /// when it names none. Without `may_fetch`, the last reading of the
    /// current window serves however old, and with none it is an error:
    /// nothing is read.
    async fn reading(
        &self,
        name: &str,
        sub: &SubscriptionConfig,
        now_ms: i64,
        may_fetch: bool,
    ) -> Result<Reading> {
        let current = |c: &Cached| match c.reading.resets_at_ms {
            Some(t) => now_ms < t,
            None => now_ms - c.fetched_ms < UNDATED_TTL.as_millis() as i64,
        };
        {
            let cache = self.0.cache.lock().unwrap();
            if let Some(c) = cache.get(name)
                && (!may_fetch || now_ms - c.fetched_ms < CACHE_TTL.as_millis() as i64)
                && current(c)
            {
                return Ok(c.reading.clone());
            }
        }
        if !may_fetch {
            bail!("no current reading of subscription {name} is cached");
        }
        let fetched = match &self.0.fake {
            Some(f) => (f.0)(name, sub),
            None => fetch(sub, self.0.keychain.as_ref(), now_ms).await,
        };
        {
            let mut failures = self.0.failures.lock().unwrap();
            match &fetched {
                Ok(_) => failures.remove(name),
                Err(e) => failures.insert(name.to_string(), unread_of(e)),
            };
        }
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

/// One `GET` of the subscription's usage endpoint with the token
/// [`token_for`] chooses: from the credentials file, or on macOS from the
/// profile's keychain item when it is live and the file is not, or expires
/// later.
async fn fetch(
    sub: &SubscriptionConfig,
    keychain: Option<&KeychainFn>,
    now_ms: i64,
) -> Result<Reading> {
    // A Claude login is never read for another vendor (AB-3041).
    if sub.vendor() != crate::config::DEFAULT_VENDOR {
        bail!("vendor {:?} has no usage reader", sub.vendor());
    }
    // The keychain lookup runs a program and may wait up to its time
    // limit: off the async runtime.
    let has_keychain = keychain.is_some();
    let (token, source) = {
        let (sub, keychain) = (sub.clone(), keychain.cloned());
        tokio::task::spawn_blocking(move || {
            token_for(
                &sub,
                std::env::var_os("CLAUDE_CONFIG_DIR"),
                std::env::var_os("HOME"),
                keychain.as_ref(),
                now_ms,
            )
        })
        .await
        .context("the credentials lookup stopped")?
        .map_err(login_error)?
    };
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
        .with_context(|| format!("GET {url}"))
        .map_err(|e| tag(Unread::NoAnswer, e))?;
    let status = resp.status();
    let body = resp
        .text()
        .await
        .with_context(|| format!("GET {url}"))
        .map_err(|e| tag(Unread::NoAnswer, e))?;
    if !status.is_success() {
        let refused = if status.as_u16() == 401 {
            format!(
                "; the token in {source} was refused ({})",
                refused_advice(&source, has_keychain)
            )
        } else {
            String::new()
        };
        let why = if status.as_u16() == 401 {
            Unread::Expired
        } else {
            Unread::NoAnswer
        };
        return Err(tag(
            why,
            anyhow::anyhow!("GET {url} returned {status}{refused}"),
        ));
    }
    let v: Value = serde_json::from_str(&body).with_context(|| format!("GET {url}: not JSON"))?;
    let mut r = parse_usage(&v).with_context(|| format!("GET {url}"))?;
    r.source = Some(source);
    Ok(r)
}

/// What to do about a token the endpoint refused (401), by where it came
/// from. Off macOS the file is the login and an interactive session
/// refreshes it; on macOS the CLI refreshes its keychain item, and a file
/// beside it may be a copy it no longer writes.
fn refused_advice(source: &Source, has_keychain: bool) -> &'static str {
    match (source, has_keychain) {
        (Source::Keychain { .. }, _) => "an interactive session in the profile refreshes it",
        (Source::File(_), false) => "an interactive session refreshes it",
        (Source::File(_), true) => {
            "an interactive session in the profile refreshes its login, which on macOS the \
             CLI may keep in the keychain item instead; if so the file is stale and can be \
             removed"
        }
    }
}

/// The OAuth access token for `sub` and where it came from (AB-3693,
/// AB-5862). The file is the subscription's `credentials`, else its
/// `profile`'s (AB-3041), else the process environment's. With no keychain
/// (off macOS) the file is the only source. With one, a missing file leaves
/// the profile's keychain item as the login. Beside a file, the item is
/// read too when the file is the profile's own `.credentials.json` or
/// `keychain_service` names the item (a file of another name may be
/// another account's login, which the profile's item must not replace),
/// and the one with an unexpired access token is used, the later expiry
/// when both have one (a token with no expiry on file counts as the
/// earliest live one; a tie goes to the item, where the CLI keeps its login
/// on macOS). A file that exists but cannot be read is an error, not a
/// fallback: it is the owner's to fix. When neither holds a live token,
/// the error names both.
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
    let profiles_own = path.file_name() == Some(std::ffi::OsStr::new(".credentials.json"))
        || sub.keychain_service.is_some();
    let keychain = match (keychain, &file_text) {
        (Some(k), None) => k,
        (Some(k), Some(_)) if profiles_own => k,
        // Off macOS, or a file of another name: the file is the login, as
        // before AB-5862, and an interactive session refreshes it there.
        _ => {
            let text = file_text.expect("a missing file without a keychain errors above");
            return match token_in(&text, &file_source, now_ms) {
                Ok((token, _)) => Ok((token, file_source)),
                Err(e) if e.is::<Expired>() => Err(tag(
                    Unread::Expired,
                    anyhow::anyhow!("{e} (an interactive session refreshes it)"),
                )),
                Err(e) => Err(e),
            };
        }
    };
    let default_dir = home.map(|h| PathBuf::from(h).join(".claude"));
    let service = keychain_service(sub, &path, config_dir, default_dir.as_deref());
    let item_source = Source::Keychain {
        service: service.clone(),
    };
    let item = match keychain(&service) {
        Ok(Some(text)) => {
            lookup_recovered(&service);
            match token_in(&text, &item_source, now_ms) {
                Ok((token, exp)) => Item::Live(token, exp),
                Err(e) => Item::Bad(e),
            }
        }
        Ok(None) => {
            lookup_recovered(&service);
            Item::Missing
        }
        Err(e) => Item::Unreadable(e),
    };
    let Some(file_text) = file_text else {
        // No file: the item is the login.
        return match item {
            Item::Live(token, _) => Ok((token, item_source)),
            Item::Bad(e) => Err(e.context(format!(
                "reading {}: no such file, and no unexpired token in {item_source} (an \
                 interactive session in the profile refreshes it)",
                path.display()
            ))),
            Item::Unreadable(e) => Err(e.context(format!(
                "reading {}: no such file, and {item_source} could not be read",
                path.display()
            ))),
            Item::Missing => Err(tag(
                Unread::NotSignedIn,
                anyhow::anyhow!(
                    "reading {}: no such file, and the macOS keychain has no item \
                     {service:?} (set keychain_service on the subscription if Claude Code \
                     named it otherwise)",
                    path.display()
                ),
            )),
        };
    };
    let from_file = token_in(&file_text, &file_source, now_ms);
    match (from_file, item) {
        (Ok((f, f_exp)), Item::Live(k, k_exp)) => {
            // `None` (no expiry on file) sorts first: a known later expiry
            // wins over it.
            if f_exp > k_exp {
                Ok((f, file_source))
            } else {
                Ok((k, item_source))
            }
        }
        (Ok((f, _)), Item::Unreadable(e)) => {
            lookup_failed(&service, &e, &file_source);
            Ok((f, file_source))
        }
        (Ok((f, _)), _) => Ok((f, file_source)),
        (Err(fe), Item::Live(k, _)) => {
            tracing::info!(
                "budget: {fe:#}; the token in {item_source} is used instead (the file is stale \
                 and can be removed)"
            );
            Ok((k, item_source))
        }
        (Err(fe), Item::Bad(ke)) => Err(tag(
            expired_or_unreadable(&[&fe, &ke]),
            anyhow::anyhow!(
                "neither {file_source} nor {item_source} holds an unexpired token: {fe:#}; \
                 {ke:#} (an interactive session in the profile refreshes its login, which \
                 on macOS the CLI keeps in the keychain item; a file it no longer writes is \
                 stale and can be removed)"
            ),
        )),
        (Err(fe), Item::Unreadable(ke)) => bail!(
            "{fe:#}, and {item_source} could not be read: {ke:#} (if the CLI keeps the \
             profile's login there, the file is stale and can be removed)"
        ),
        (Err(fe), Item::Missing) => Err(tag(
            expired_or_unreadable(&[&fe]),
            anyhow::anyhow!(
                "{fe:#}, and the macOS keychain has no item {service:?} (an interactive \
                 session in the profile refreshes the file; set keychain_service on the \
                 subscription if Claude Code named the item otherwise)"
            ),
        )),
    }
}

/// What the profile's keychain item held.
enum Item {
    /// A token, unexpired, and its expiry when on file.
    Live(String, Option<i64>),
    /// An item with no usable token: garbled, with none, or expired.
    Bad(anyhow::Error),
    /// No such item.
    Missing,
    /// The lookup itself failed: the item was never read.
    Unreadable(anyhow::Error),
}

/// The services whose lookup failed beside a live file and was logged,
/// so a failing lookup is logged once, not on every read, until it works
/// again.
static LOOKUP_WARNED: Mutex<Option<std::collections::HashSet<String>>> = Mutex::new(None);

fn lookup_failed(service: &str, e: &anyhow::Error, file: &Source) {
    let mut warned = LOOKUP_WARNED.lock().unwrap();
    if warned.get_or_insert_default().insert(service.to_string()) {
        tracing::warn!(
            "budget: the keychain lookup of {service:?} failed ({e:#}); the token in {file} is \
             used (logged once until a lookup works again)"
        );
    }
}

fn lookup_recovered(service: &str) {
    if let Some(w) = LOOKUP_WARNED.lock().unwrap().as_mut() {
        w.remove(service);
    }
}

/// How long one keychain lookup may take. `security` can wait on a dialog
/// (a locked keychain, an access prompt), and the caller of the budget read
/// waits with it: a round of the leads loop, `leads` and `leads check`, or
/// the dispatch of a job billed to a subscription. This is the most one
/// lookup holds them up; a live file still serves when it runs out.
pub const KEYCHAIN_TIMEOUT: Duration = Duration::from_secs(8);

/// Runs `cmd` with stdin closed and its output captured, and kills and
/// reaps it when it has not exited within `limit`, which is then an error.
/// So is output still open at `limit` after it exited: a process it left
/// behind holds the pipe, and is not waited for. Blocking: call it off the
/// async runtime.
// Used by the macOS keychain lookup and by the tests elsewhere.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn output_within(
    mut cmd: std::process::Command,
    limit: Duration,
) -> Result<std::process::Output> {
    use std::io::Read;
    use std::process::Stdio;
    let program = cmd.get_program().to_string_lossy().into_owned();
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("running {program}"))?;
    // Read both pipes on threads, so a child that fills one does not stall.
    // Each sends its bytes at the end of the pipe rather than being joined,
    // so a pipe that something else holds open is waited for only to the
    // limit; its thread ends when the pipe closes.
    let pipe = |r: Option<Box<dyn Read + Send>>| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut r) = r {
                let _ = r.read_to_end(&mut buf);
            }
            let _ = tx.send(buf);
        });
        rx
    };
    let out = pipe(
        child
            .stdout
            .take()
            .map(|r| Box::new(r) as Box<dyn Read + Send>),
    );
    let err = pipe(
        child
            .stderr
            .take()
            .map(|r| Box::new(r) as Box<dyn Read + Send>),
    );
    let deadline = std::time::Instant::now() + limit;
    let status = loop {
        if let Some(status) = child
            .try_wait()
            .with_context(|| format!("waiting for {program}"))?
        {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "{program} did not finish within {}s and was stopped",
                limit.as_secs()
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let rest = |rx: std::sync::mpsc::Receiver<Vec<u8>>| {
        rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            .with_context(|| {
                format!(
                    "{program} exited, but its output was not closed within {}s",
                    limit.as_secs()
                )
            })
    };
    Ok(std::process::Output {
        status,
        stdout: rest(out)?,
        stderr: rest(err)?,
    })
}

pub use autobahn_types::budget::Unread;

/// An error that carries why a usage read failed, as a fixed [`Unread`]
/// reason (AB-5349). It prints as the error it wraps, whole, so the notice
/// text is unchanged.
#[derive(Debug)]
struct Tagged {
    why: Unread,
    inner: anyhow::Error,
}

impl std::fmt::Display for Tagged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.inner)
    }
}

impl std::error::Error for Tagged {}

fn tag(why: Unread, inner: anyhow::Error) -> anyhow::Error {
    anyhow::Error::new(Tagged { why, inner })
}

/// Why a usage read failed with `e`: the [`Tagged`] reason in its chain,
/// else the provider gave no usable answer (a test's fake included).
pub(crate) fn unread_of(e: &anyhow::Error) -> Unread {
    e.chain()
        .find_map(|c| c.downcast_ref::<Tagged>())
        .map(|t| t.why)
        .unwrap_or(Unread::NoAnswer)
}

fn is_expired(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.is::<Expired>())
}

fn expired_or_unreadable(errs: &[&anyhow::Error]) -> Unread {
    if errs.iter().any(|e| is_expired(e)) {
        Unread::Expired
    } else {
        Unread::Unreadable
    }
}

/// [`token_for`]'s error, tagged: a reason it already carries, an expired
/// token, a missing file (no login), else an unreadable login.
fn login_error(e: anyhow::Error) -> anyhow::Error {
    if e.chain().any(|c| c.is::<Tagged>()) {
        return e;
    }
    let why = if is_expired(&e) {
        Unread::Expired
    } else if e.chain().any(|c| {
        c.downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
    }) {
        Unread::NotSignedIn
    } else {
        Unread::Unreadable
    };
    tag(why, e)
}

/// An expired access token, as [`token_in`] reports it.
#[derive(Debug)]
struct Expired {
    source: String,
    at_ms: i64,
}

impl std::fmt::Display for Expired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the token in {} expired at {}",
            self.source,
            crate::leads::rfc3339(self.at_ms)
        )
    }
}

impl std::error::Error for Expired {}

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
    let mut cmd = std::process::Command::new("/usr/bin/security");
    cmd.args(["find-generic-password", "-s", service, "-w"]);
    let out = output_within(cmd, KEYCHAIN_TIMEOUT)?;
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
        return Err(Expired {
            source: source.to_string(),
            at_ms: exp,
        }
        .into());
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
    async fn share_zero_always_pauses_and_an_unread_share_one_does_not() {
        let b = Budget::with_fake(Some(FakeUsage(Arc::new(|_, _| bail!("no reading")))));
        let zero = sub("automatic_share = 0.0");
        assert!(matches!(
            b.standing("a", &zero, NOW).await,
            Standing::Over { .. }
        ));
        // Share 1 with no reading fails open (AB-4996).
        let one = sub("automatic_share = 1.0");
        assert_eq!(
            b.standing("a", &one, NOW).await,
            Standing::Unlimited {
                unread: Some("subscription a's weekly usage could not be read: no reading".into())
            }
        );
    }

    /// AB-4996: share 1 reads the usage, and pauses only once the account
    /// itself is spent, whatever the pace or the burn window; the message
    /// names the account and its reset. A stale reading fails open.
    #[tokio::test]
    async fn share_one_pauses_only_when_the_account_is_spent() {
        let one = sub("automatic_share = 1.0");
        let at = |used: f64, resets: Option<i64>| {
            Budget::with_fake(Some(FakeUsage(Arc::new(move |_, _| {
                Ok(Reading {
                    used_percent: used,
                    resets_at_ms: resets,
                    source: None,
                })
            }))))
        };
        // Early in the week, at 99%: far ahead of any pace, not paused.
        let early = Some(NOW + WINDOW_MS - 60_000);
        assert_eq!(
            at(99.0, early).standing("a", &one, NOW).await,
            Standing::Unlimited { unread: None }
        );
        let resets = NOW + 3_600_000;
        match at(100.0, Some(resets)).standing("a", &one, NOW).await {
            Standing::Over {
                case: Over::Limit,
                message,
                resets_at_ms,
                ..
            } => {
                assert!(
                    message.contains("subscription a's account has hit its weekly limit")
                        && message.contains("100.0%")
                        && message.contains(&format!("resets {}", crate::leads::rfc3339(resets))),
                    "{message}"
                );
                assert_eq!(resets_at_ms, Some(resets));
            }
            other => panic!("expected the account spent, got {other:?}"),
        }
        assert!(matches!(
            at(100.0, None).standing("a", &one, NOW).await,
            Standing::Over {
                case: Over::Limit,
                ..
            }
        ));
        // A reading of a window that has reset says nothing of the new one.
        let st = at(100.0, Some(NOW - 1)).standing("a", &one, NOW).await;
        assert!(
            matches!(&st, Standing::Unlimited { unread: Some(why) } if why.contains("window reset")),
            "{st:?}"
        );
    }

    /// A budget that serves `first` once and then fails every read.
    fn once(first: Reading) -> Budget {
        let first = Mutex::new(Some(first));
        Budget::with_fake(Some(FakeUsage(Arc::new(move |_, _| {
            first.lock().unwrap().take().context("the endpoint is down")
        }))))
    }

    /// AB-4996: at share 1 a cached 100% holds the pause through failed
    /// reads until the reset it names, and no longer.
    #[tokio::test]
    async fn a_cached_spent_account_pauses_share_one_until_its_reset() {
        let one = sub("automatic_share = 1.0");
        let resets = NOW + 3 * 24 * 60 * MIN;
        let b = once(Reading {
            used_percent: 100.0,
            resets_at_ms: Some(resets),
            source: None,
        });
        for at in [NOW, NOW + 30 * MIN, NOW + 24 * 60 * MIN, resets - 1] {
            match b.standing("a", &one, at).await {
                Standing::Over {
                    case: Over::Limit,
                    message,
                    resets_at_ms,
                    ..
                } => {
                    assert_eq!(resets_at_ms, Some(resets));
                    assert!(
                        message.contains(&crate::leads::rfc3339(resets)),
                        "{message}"
                    );
                }
                other => panic!("{at}: expected the pause to hold, got {other:?}"),
            }
        }
        let st = b.standing("a", &one, resets).await;
        assert!(
            matches!(&st, Standing::Unlimited { unread: Some(why) } if why.contains("is down")),
            "{st:?}"
        );
    }

    /// AB-4996: a cached reading that names no reset serves failed reads
    /// for [`UNDATED_TTL`] and is then unread: a pause at share 1 ends, and
    /// a fractional share is unknown.
    #[tokio::test]
    async fn a_cached_reading_with_no_reset_serves_for_a_bounded_time() {
        let undated = || {
            once(Reading {
                used_percent: 100.0,
                resets_at_ms: None,
                source: None,
            })
        };
        let ttl = UNDATED_TTL.as_millis() as i64;
        for (share, after) in [("1.0", "unlimited"), ("0.5", "unknown")] {
            let (b, s) = (undated(), sub(&format!("automatic_share = {share}")));
            for at in [NOW, NOW + ttl - 1] {
                let st = b.standing("a", &s, at).await;
                assert!(matches!(st, Standing::Over { .. }), "{share}: {st:?}");
            }
            let got = match b.standing("a", &s, NOW + ttl).await {
                Standing::Unlimited { unread: Some(_) } => "unlimited",
                Standing::Unknown { .. } => "unknown",
                other => panic!("{share}: {other:?}"),
            };
            assert_eq!(got, after);
        }
    }

    /// Share 0 pauses without reading the usage at all: the pause must not
    /// depend on the endpoint, the credentials file or the cache. Share 1
    /// reads it (AB-4996).
    #[tokio::test]
    async fn share_zero_makes_no_read_and_share_one_does() {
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
        assert_eq!(*calls.lock().unwrap(), 0);
        b.standing("a", &sub("automatic_share = 1.0"), NOW).await;
        assert_eq!(*calls.lock().unwrap(), 1);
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
        assert_eq!(b.standing("g", &agy(1.0), NOW).await, Standing::Ungated);
        assert!(b.used_percent("g", &agy(1.0), NOW).await.is_err());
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

    fn failing_keychain() -> KeychainFn {
        Arc::new(|_: &str| bail!("fake lookup failure"))
    }

    fn read_with(w: &World, sub: &SubscriptionConfig, kc: &KeychainFn) -> Result<(String, Source)> {
        let dir = Some(w.profile.as_os_str().to_os_string());
        token_for(sub, dir, None, Some(kc), NOW)
    }

    /// Both live with the same expiry: the item, where the CLI keeps its
    /// login on macOS.
    #[test]
    fn a_tie_goes_to_the_item() {
        let w = world(
            Some(login("fake-file-token", NOW + MIN)),
            Some(login("fake-kc-token", NOW + MIN)),
        );
        assert!(matches!(w.read().unwrap().1, Source::Keychain { .. }));
    }

    /// A token with no expiry on file counts as the earliest live one.
    #[test]
    fn a_token_with_no_expiry_counts_as_the_earliest() {
        let bare = |t: &str| format!(r#"{{"claudeAiOauth": {{"accessToken": "{t}"}}}}"#);
        let w = world(
            Some(bare("fake-file-token")),
            Some(login("fake-kc-token", NOW + MIN)),
        );
        assert!(matches!(w.read().unwrap().1, Source::Keychain { .. }));
        let w = world(
            Some(login("fake-file-token", NOW + MIN)),
            Some(bare("fake-kc-token")),
        );
        assert_eq!(w.read().unwrap().1, Source::File(w.file()));
    }

    /// A token expiring now is expired; one a millisecond later is live.
    #[test]
    fn the_expiry_boundary() {
        let w = world(Some(login("fake-file-token", NOW)), None);
        let e = format!("{:#}", w.read().unwrap_err());
        assert!(e.contains("expired at"), "{e}");
        let w = world(None, Some(login("fake-kc-token", NOW)));
        assert!(w.read().is_err());
        let w = world(Some(login("fake-file-token", NOW + 1)), None);
        assert_eq!(w.read().unwrap().1, Source::File(w.file()));
        let w = world(
            Some(login("fake-file-token", NOW)),
            Some(login("fake-kc-token", NOW + 1)),
        );
        assert!(matches!(w.read().unwrap().1, Source::Keychain { .. }));
        let w = world(
            Some(login("fake-file-token", NOW + 1)),
            Some(login("fake-kc-token", NOW)),
        );
        assert_eq!(w.read().unwrap().1, Source::File(w.file()));
    }

    /// A file that exists but cannot be read is an error, even beside a
    /// live item, and the keychain is not asked.
    #[test]
    fn an_unreadable_file_is_an_error() {
        let w = world(None, Some(login("fake-kc-token", NOW + MIN)));
        std::fs::create_dir(w.file()).unwrap();
        let e = format!("{:#}", w.read().unwrap_err());
        assert!(
            e.starts_with(&format!("reading {}", w.file().display())),
            "{e}"
        );
        assert!(w.asked.lock().unwrap().is_empty());
    }

    /// A garbled file, or one with no token, falls to a live item.
    #[test]
    fn a_garbled_file_falls_to_the_item() {
        for body in ["fake-not-json", r#"{"claudeAiOauth": {}}"#] {
            let w = world(Some(body.into()), Some(login("fake-kc-token", NOW + MIN)));
            let (tok, src) = w.read().unwrap();
            assert!(tok == "fake-kc-token", "{body}");
            assert!(matches!(src, Source::Keychain { .. }), "{body}");
        }
    }

    /// A lookup that fails beside a live file: the file serves. Beside an
    /// expired file, or with no file, the error says the item could not
    /// be read, not that it holds no token, and gives no refresh advice.
    #[test]
    fn a_failed_lookup_is_not_an_item_without_a_token() {
        let kc = failing_keychain();
        let s = SubscriptionConfig::default();
        let w = world(Some(login("fake-file-token", NOW + MIN)), None);
        assert_eq!(read_with(&w, &s, &kc).unwrap().1, Source::File(w.file()));

        let w = world(Some(login("fake-file-token", NOW - MIN)), None);
        let e = format!("{:#}", read_with(&w, &s, &kc).unwrap_err());
        assert_eq!(
            e,
            format!(
                "the token in the credentials file {} expired at {}, and the macOS keychain \
                 item {:?} could not be read: fake lookup failure (if the CLI keeps the \
                 profile's login there, the file is stale and can be removed)",
                w.file().display(),
                crate::leads::rfc3339(NOW - MIN),
                w.service
            )
        );

        let w = world(None, None);
        let e = format!("{:#}", read_with(&w, &s, &kc).unwrap_err());
        assert_eq!(
            e,
            format!(
                "reading {}: no such file, and the macOS keychain item {:?} could not be \
                 read: fake lookup failure",
                w.file().display(),
                w.service
            )
        );
    }

    /// The error texts: both expired gives the stale-file advice; a
    /// missing file says so.
    #[test]
    fn the_error_texts_give_the_stale_file_advice() {
        let w = world(
            Some(login("fake-file-token", NOW - MIN)),
            Some(login("fake-kc-token", NOW - MIN)),
        );
        let e = format!("{:#}", w.read().unwrap_err());
        assert!(
            e.ends_with("a file it no longer writes is stale and can be removed)"),
            "{e}"
        );
        let w = world(None, Some(login("fake-kc-token", NOW - MIN)));
        let e = format!("{:#}", w.read().unwrap_err());
        assert!(
            e.starts_with(&format!(
                "reading {}: no such file, and no unexpired token in",
                w.file().display()
            )),
            "{e}"
        );
    }

    /// A configured file of another name may be another account's login:
    /// the file alone decides, with the messages of before AB-5862, and
    /// the keychain is not asked. `keychain_service` makes the item a
    /// source again.
    #[test]
    fn a_file_of_another_name_alone_decides() {
        let w = world(None, Some(login("fake-kc-token", NOW + 90 * MIN)));
        let other = w.profile.join("other-account.json");
        let configured = format!("credentials = {other:?}");
        let s: SubscriptionConfig = toml::from_str(&configured).unwrap();

        std::fs::write(&other, login("fake-other-token", NOW + MIN)).unwrap();
        let (tok, src) = read_with(&w, &s, &w.keychain).unwrap();
        assert!(
            tok == "fake-other-token",
            "the configured file was not used"
        );
        assert_eq!(src, Source::File(other.clone()));

        std::fs::write(&other, login("fake-other-token", NOW - MIN)).unwrap();
        let e = format!("{:#}", read_with(&w, &s, &w.keychain).unwrap_err());
        assert_eq!(
            e,
            format!(
                "the token in the credentials file {} expired at {} (an interactive session \
                 refreshes it)",
                other.display(),
                crate::leads::rfc3339(NOW - MIN)
            )
        );
        assert!(w.asked.lock().unwrap().is_empty());

        let named: SubscriptionConfig =
            toml::from_str(&format!("{configured}\nkeychain_service = {:?}", w.service)).unwrap();
        let (_, src) = read_with(&w, &named, &w.keychain).unwrap();
        assert!(matches!(src, Source::Keychain { .. }));
    }

    /// Off macOS the messages are those of before AB-5862, whole.
    #[test]
    fn with_no_keychain_the_messages_are_unchanged() {
        let read = |body: &str| {
            let w = world(Some(body.into()), None);
            let dir = Some(w.profile.as_os_str().to_os_string());
            let e = token_for(&SubscriptionConfig::default(), dir, None, None, NOW).unwrap_err();
            (format!("{e}"), format!("{e:#}"), w)
        };
        let (e, _, w) = read(&login("fake-file-token", NOW - MIN));
        assert_eq!(
            e,
            format!(
                "the token in the credentials file {} expired at {} (an interactive session \
                 refreshes it)",
                w.file().display(),
                crate::leads::rfc3339(NOW - MIN)
            )
        );
        let (e, _, w) = read(r#"{"claudeAiOauth": {}}"#);
        assert_eq!(
            e,
            format!(
                "the credentials file {} has no claudeAiOauth.accessToken",
                w.file().display()
            )
        );
        let (e, full, w) = read("fake-not-json");
        assert_eq!(
            e,
            format!("parsing the credentials file {}", w.file().display())
        );
        assert!(
            !full.contains("refreshes") && !full.contains("fake-"),
            "{full}"
        );
    }

    /// The advice on a refused token, by source and platform.
    #[test]
    fn the_refused_advice_follows_the_source() {
        let file = Source::File("/p/.credentials.json".into());
        let item = Source::Keychain {
            service: "s".into(),
        };
        assert_eq!(
            refused_advice(&file, false),
            "an interactive session refreshes it"
        );
        assert!(refused_advice(&file, true).contains("stale and can be removed"));
        assert!(!refused_advice(&item, true).contains("stale"));
    }

    /// The bounded runner kills and reaps a program that overruns, and
    /// returns a quick one's output.
    #[cfg(unix)]
    #[test]
    fn a_lookup_that_overruns_its_limit_is_stopped() {
        let mut slow = std::process::Command::new("sleep");
        slow.arg("30");
        let t = std::time::Instant::now();
        let e = output_within(slow, Duration::from_millis(200)).unwrap_err();
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
        assert!(e.to_string().contains("did not finish within"), "{e}");

        let mut quick = std::process::Command::new("sh");
        quick.args(["-c", "printf out; printf err >&2; exit 3"]);
        let o = output_within(quick, Duration::from_secs(10)).unwrap();
        assert_eq!(o.stdout, b"out");
        assert_eq!(o.stderr, b"err");
        assert_eq!(o.status.code(), Some(3));
    }

    /// A program that exits but leaves a process holding its output open
    /// does not keep the runner past its limit.
    #[cfg(unix)]
    #[test]
    fn output_held_open_after_the_exit_is_waited_for_only_to_the_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let pid_file = tmp.path().join("pid");
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "sleep 20 & echo $! > \"$0\""])
            .arg(&pid_file);
        let t = std::time::Instant::now();
        let r = output_within(cmd, Duration::from_secs(1));
        let took = t.elapsed();
        // Stop the process left behind before any assertion can fail.
        if let Ok(pid) = std::fs::read_to_string(&pid_file)
            && let Ok(pid) = pid.trim().parse::<libc::pid_t>()
        {
            // SAFETY: kill has no memory-safety preconditions; the pid is
            // the `sleep` started above, which outlives the 1 s limit.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        assert!(took < Duration::from_secs(15), "{took:?}");
        let e = r.unwrap_err().to_string();
        // On a loaded machine `sh` itself can overrun the limit.
        assert!(
            e.contains("its output was not closed within 1s")
                || e.contains("did not finish within 1s"),
            "{e}"
        );
    }

    /// A 401 through [`Budget`]: a file's advice follows whether there is a
    /// keychain, so `fetch` must say which it had.
    #[tokio::test]
    async fn a_refused_file_token_gives_the_platforms_advice() {
        let app = axum::Router::new().route(
            "/usage",
            axum::routing::get(|| async { axum::http::StatusCode::UNAUTHORIZED }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });

        let now = chrono::Utc::now().timestamp_millis();
        let w = world(Some(login("fake-file-token", now + 60 * MIN)), None);
        let s: SubscriptionConfig = toml::from_str(&format!(
            "automatic_share = 0.5\ncredentials = {:?}\nusage_url = \"http://{addr}/usage\"\n",
            w.file()
        ))
        .unwrap();
        let refused = format!("returned 401 Unauthorized; the token in {}", {
            Source::File(w.file())
        });
        for (keychain, advice) in [
            (
                Some(w.keychain.clone()),
                "was refused (an interactive session in the profile refreshes its login, which \
                 on macOS the CLI may keep in the keychain item instead; if so the file is \
                 stale and can be removed)",
            ),
            (None, "was refused (an interactive session refreshes it)"),
        ] {
            let b = Budget::with_keychain(keychain);
            match b.standing("anthropic", &s, now).await {
                Standing::Unknown { message } => {
                    assert!(
                        message.ends_with(&format!("{refused} {advice}")),
                        "{message}"
                    );
                    assert!(!message.contains("fake-"), "{message}");
                }
                other => panic!("expected a refused read, got {other:?}"),
            }
        }
    }

    #[derive(Clone, Default)]
    struct LogBuf(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for LogBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuf {
        type Writer = Self;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// A lookup that keeps failing beside a live file is logged once; a
    /// lookup that works, with an item or without one, clears that, so the
    /// next failure is logged again.
    #[test]
    fn a_failing_lookup_is_logged_once_until_one_works() {
        // With a single dispatcher alive, tracing asks the current thread's
        // about a new call site, so another test reaching the warning first
        // would turn it off for this one. A second dispatcher avoids that.
        let _second = tracing::Dispatch::new(tracing_subscriber::fmt().finish());
        let buf = LogBuf::default();
        let log = tracing::Dispatch::new(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::WARN)
                .with_ansi(false)
                .with_writer(buf.clone())
                .finish(),
        );
        let failing = failing_keychain();
        let s = SubscriptionConfig::default();
        for item in [None, Some(login("fake-kc-token", NOW + 90 * MIN))] {
            let w = world(Some(login("fake-file-token", NOW + MIN)), item.clone());
            // The service is of this test's own directory, so no other
            // test's lookups count.
            let logged = || {
                let text = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
                assert!(!text.contains("fake-file") && !text.contains("fake-kc"));
                text.matches(&format!("the keychain lookup of {:?} failed", w.service))
                    .count()
            };
            tracing::dispatcher::with_default(&log, || {
                for _ in 0..3 {
                    read_with(&w, &s, &failing).unwrap();
                }
                assert_eq!(logged(), 1, "{item:?}");
                read_with(&w, &s, &w.keychain).unwrap();
                assert_eq!(logged(), 1, "{item:?}");
                for _ in 0..3 {
                    read_with(&w, &s, &failing).unwrap();
                }
                assert_eq!(logged(), 2, "{item:?}");
            });
        }
    }
}
