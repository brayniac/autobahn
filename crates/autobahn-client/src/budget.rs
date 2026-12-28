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
}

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
    },
    /// At or over the allowance (or the share is 0); `case` says which
    /// limit, and the message says so. `resets_at_ms` is the reading's
    /// window reset, when known: the notice this standing raises expires
    /// there (`crate::leads::current_notices`).
    Over {
        case: Over,
        message: String,
        resets_at_ms: Option<i64>,
    },
    /// The usage could not be read, or the reading is of a window that has
    /// reset; the message says why. Automatic work is not paused on an
    /// unreadable budget, but the message is a notice.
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
            None => fetch(sub, now_ms).await,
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
/// credentials file.
async fn fetch(sub: &SubscriptionConfig, now_ms: i64) -> Result<Reading> {
    let path = credentials_path(sub)?;
    let token = token_of(&path, now_ms)?;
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
            format!(
                "; the token in {} was refused (an interactive session refreshes it)",
                path.display()
            )
        } else {
            String::new()
        };
        bail!("GET {url} returned {status}{refused}");
    }
    let v: Value = serde_json::from_str(&body).with_context(|| format!("GET {url}: not JSON"))?;
    parse_usage(&v).with_context(|| format!("GET {url}"))
}

/// `credentials` (a leading `~/` expanded against HOME), else
/// `$CLAUDE_CONFIG_DIR/.credentials.json` when that variable is set (the
/// agent CLI keeps its credentials in the profile it runs with), else
/// `~/.claude/.credentials.json`.
fn credentials_path(sub: &SubscriptionConfig) -> Result<PathBuf> {
    resolve_credentials_path(
        sub.credentials.as_deref(),
        std::env::var_os("CLAUDE_CONFIG_DIR"),
        std::env::var_os("HOME"),
    )
}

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

/// The OAuth access token of the CLI's credentials file. The agent CLI
/// refreshes the file itself; an expired token is an error that says so
/// rather than a refused request.
fn token_of(path: &Path, now_ms: i64) -> Result<String> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let v: Value =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    let oauth = &v["claudeAiOauth"];
    let token = oauth["accessToken"]
        .as_str()
        .filter(|t| !t.is_empty())
        .with_context(|| format!("{} has no claudeAiOauth.accessToken", path.display()))?;
    if let Some(exp) = oauth["expiresAt"].as_i64()
        && exp <= now_ms
    {
        bail!(
            "the token in {} expired at {} (an interactive session refreshes it)",
            path.display(),
            crate::leads::rfc3339(exp)
        );
    }
    Ok(token.to_string())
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
        });
        assert!(matches!(
            under.standing("a", &s, NOW).await,
            Standing::Under { .. }
        ));
        for used in [50.0, 80.0] {
            let b = fake(Reading {
                used_percent: used,
                resets_at_ms: Some(NOW + 60 * MIN),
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
            })
        }))));
        b.standing("a", &sub("automatic_share = 0.0"), NOW).await;
        b.standing("a", &sub("automatic_share = 1.0"), NOW).await;
        assert_eq!(*calls.lock().unwrap(), 0);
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
            } => {
                assert!(message.contains("allowance (48%)"), "{message}");
                assert_eq!(resets_at_ms, Some(resets));
            }
            other => panic!("49% is over the paced burn allowance, got {other:?}"),
        }
    }
}
