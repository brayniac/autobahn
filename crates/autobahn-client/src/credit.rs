//! The monthly API credit of an Anthropic account (AB-3041), read as the
//! configured grant minus the spend the Admin API's cost endpoint reports
//! for the billing cycle. No API reports the balance, the grant or the
//! cycle date, so the grant and the cycle day are configuration and the
//! spend is measured (AB-3275, docs/journal/2026-12-28-api-credit-reading.md).
//!
//! The guard this feeds is mandatory and fails closed, unlike the weekly
//! budget (AB-2514), which warns: API billing past the credit charges real
//! money, so a worker backed by an exhausted or unreadable credit is
//! refused unless the owner set `allow_over_credit` (and every such
//! dispatch is logged). The cost data lags 4 to 24 hours; `reserve_usd`
//! covers spend the reading has not seen yet.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::config::ApiCreditConfig;

/// The Admin API's cost endpoint (`[subscriptions.<name>.api_credit]
/// cost_url` when unset).
pub const COST_URL: &str = "https://api.anthropic.com/v1/organizations/analytics/cost";
/// The beta header the endpoint requires (AB-3275).
const ANALYTICS_BETA: &str = "analytics-usage-cost-2026-08-24";
/// The Admin API version header.
const API_VERSION: &str = "2023-06-01";
/// The request timeout.
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

/// The billing cycle `now_ms` is in: `[start, end)` in ms since the epoch,
/// where each bound is 00:00 UTC on `cycle_day` of its month, 29-31
/// clamping to the month's end (a day-31 cycle starts on Feb 28/29 in
/// February and on Mar 31 in March). The renewal's time of day is not
/// published, so midnight UTC starts the window early; the error counts
/// some of the previous cycle's spend, which stops the guard early — the
/// safe side (AB-3275).
pub fn cycle(cycle_day: u32, now_ms: i64) -> (i64, i64) {
    use chrono::{Datelike, NaiveDate};
    let clamped = |year: i32, month: u32| -> NaiveDate {
        let last = match month {
            12 => NaiveDate::from_ymd_opt(year + 1, 1, 1),
            _ => NaiveDate::from_ymd_opt(year, month + 1, 1),
        }
        .unwrap()
        .pred_opt()
        .unwrap()
        .day();
        NaiveDate::from_ymd_opt(year, month, cycle_day.clamp(1, last)).unwrap()
    };
    let today = chrono::DateTime::from_timestamp_millis(now_ms)
        .unwrap_or_default()
        .date_naive();
    let this_month = clamped(today.year(), today.month());
    let start = if this_month <= today {
        this_month
    } else {
        match today.month() {
            1 => clamped(today.year() - 1, 12),
            m => clamped(today.year(), m - 1),
        }
    };
    let end = match start.month() {
        12 => clamped(start.year() + 1, 1),
        m => clamped(start.year(), m + 1),
    };
    let ms = |d: NaiveDate| d.and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp_millis();
    (ms(start), ms(end))
}

/// What the credit says about dispatching work on its key now.
#[derive(Debug, Clone, PartialEq)]
pub enum CreditStanding {
    /// Credit left above the reserve.
    Under {
        remaining_usd: f64,
        grant_usd: f64,
        /// When the unspent remainder is lost: the cycle's end.
        expires_at_ms: i64,
        /// Within `burn_window_hours` of the cycle's end.
        burn_open: bool,
    },
    /// At or under the reserve (or past the grant); the message says so.
    /// The guard refuses a dispatch unless `allow_over_credit` overrides.
    Exhausted { message: String, expires_at_ms: i64 },
    /// The spend could not be read; the message says why. The guard fails
    /// closed: unreadable is refused like exhausted (AB-3275), unlike the
    /// weekly budget's fail-open warning.
    Unknown { message: String },
}

/// What a [`FakeCredit`] holds: a function from the subscription's name and
/// credit table to the cycle's spend in USD.
pub type CreditFn = Arc<dyn Fn(&str, &ApiCreditConfig) -> Result<f64> + Send + Sync>;

/// A test's stand-in for the cost endpoint.
#[derive(Clone)]
pub struct FakeCredit(pub CreditFn);

impl std::fmt::Debug for FakeCredit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FakeCredit")
    }
}

struct Cached {
    spent_usd: f64,
    fetched_ms: i64,
    cycle_start_ms: i64,
}

struct Inner {
    cache: Mutex<HashMap<String, Cached>>,
    fake: Option<FakeCredit>,
}

/// Reads and caches each credit pool's cycle spend. Clones share one cache.
#[derive(Clone)]
pub struct CreditBudget(Arc<Inner>);

impl Default for CreditBudget {
    fn default() -> Self {
        Self::new()
    }
}

impl CreditBudget {
    pub fn new() -> Self {
        Self::with_fake(None)
    }

    pub fn with_fake(fake: Option<FakeCredit>) -> Self {
        CreditBudget(Arc::new(Inner {
            cache: Mutex::new(HashMap::new()),
            fake,
        }))
    }

    /// What the credit of subscription `name` says at `now_ms`.
    pub async fn standing(
        &self,
        name: &str,
        credit: &ApiCreditConfig,
        now_ms: i64,
    ) -> CreditStanding {
        let (start, end) = cycle(credit.cycle_day, now_ms);
        let spent = match self.spent(name, credit, start, now_ms).await {
            Ok(s) => s,
            Err(e) => {
                return CreditStanding::Unknown {
                    message: format!(
                        "the API credit of subscription {name} could not be read: {e:#}"
                    ),
                };
            }
        };
        let grant = credit.grant_usd;
        let remaining = grant - spent;
        let reserve = credit.reserve_usd();
        if remaining <= reserve {
            let floor = if reserve > 0.0 {
                format!(" is at its reserve (${reserve:.2})")
            } else {
                " is exhausted".to_string()
            };
            return CreditStanding::Exhausted {
                message: format!(
                    "the monthly API credit of subscription {name}{floor}: ${remaining:.2} of \
                     ${grant:.2} left; the cycle ends {}",
                    crate::leads::rfc3339(end)
                ),
                expires_at_ms: end,
            };
        }
        let burn_ms = (credit.burn_window_hours() * 3_600_000.0) as i64;
        CreditStanding::Under {
            remaining_usd: remaining,
            grant_usd: grant,
            expires_at_ms: end,
            burn_open: burn_ms > 0 && end - now_ms <= burn_ms,
        }
    }

    /// The cycle's spend in USD: the cache while it is fresh
    /// (`poll_minutes`) and of this cycle, else a fetch. A failed fetch
    /// reuses this cycle's last reading up to `stale_minutes` of age, then
    /// errors (the guard fails closed).
    async fn spent(
        &self,
        name: &str,
        credit: &ApiCreditConfig,
        cycle_start_ms: i64,
        now_ms: i64,
    ) -> Result<f64> {
        let poll_ms = credit.poll_minutes().saturating_mul(60_000) as i64;
        {
            let cache = self.0.cache.lock().unwrap();
            if let Some(c) = cache.get(name)
                && c.cycle_start_ms == cycle_start_ms
                && now_ms - c.fetched_ms < poll_ms
            {
                return Ok(c.spent_usd);
            }
        }
        let fetched = match &self.0.fake {
            Some(f) => (f.0)(name, credit),
            None => fetch(credit, cycle_start_ms, now_ms).await,
        };
        let mut cache = self.0.cache.lock().unwrap();
        match fetched {
            Ok(spent_usd) => {
                cache.insert(
                    name.to_string(),
                    Cached {
                        spent_usd,
                        fetched_ms: now_ms,
                        cycle_start_ms,
                    },
                );
                Ok(spent_usd)
            }
            Err(e) => match cache.get(name) {
                Some(c)
                    if c.cycle_start_ms == cycle_start_ms
                        && now_ms - c.fetched_ms
                            < credit.stale_minutes().saturating_mul(60_000) as i64 =>
                {
                    tracing::warn!(
                        "credit {name}: reading the spend failed ({e:#}); the reading of {} \
                         still serves",
                        crate::leads::rfc3339(c.fetched_ms)
                    );
                    Ok(c.spent_usd)
                }
                _ => Err(e),
            },
        }
    }
}

/// One `GET` of the cost endpoint for the spend since the cycle's start,
/// with the Admin API key from the configured environment variable. The
/// query is always filtered to the configured key or workspace
/// (`check_subscriptions` requires one), so other organization spend is not
/// charged to this pool. No `time_bucket_width` is sent, so the range comes
/// back as one total row per group; a paginated response is an error rather
/// than an undercount (AB-3275).
async fn fetch(credit: &ApiCreditConfig, start_ms: i64, now_ms: i64) -> Result<f64> {
    let Some(var) = credit.admin_key_env.as_deref() else {
        bail!("no admin_key_env on the api_credit table, so the spend cannot be read");
    };
    let key = std::env::var(var)
        .ok()
        .filter(|k| !k.is_empty())
        .with_context(|| format!("the Admin API key variable {var} is not set"))?;
    let base = credit.cost_url.as_deref().unwrap_or(COST_URL);
    if base != COST_URL {
        tracing::warn!("credit: reading spend from the non-default endpoint {base}");
    }
    let mut url = url::Url::parse(base).with_context(|| format!("cost_url {base}"))?;
    {
        let mut q = url.query_pairs_mut();
        q.append_pair("starting_at", &crate::leads::rfc3339(start_ms));
        q.append_pair("ending_at", &crate::leads::rfc3339(now_ms));
        q.append_pair("limit", "1000");
        if let Some(id) = &credit.api_key_id {
            q.append_pair("api_key_ids[]", id);
        }
        if let Some(id) = &credit.workspace_id {
            q.append_pair("workspace_ids[]", id);
        }
    }
    let resp = reqwest::Client::new()
        .get(url.clone())
        .header("x-api-key", key)
        .header("anthropic-version", API_VERSION)
        .header("anthropic-beta", ANALYTICS_BETA)
        .timeout(FETCH_TIMEOUT)
        .send()
        .await
        .with_context(|| format!("GET {base}"))?;
    let status = resp.status();
    let body = resp.text().await.with_context(|| format!("GET {base}"))?;
    if !status.is_success() {
        bail!("GET {base} returned {status}");
    }
    let v: Value = serde_json::from_str(&body).with_context(|| format!("GET {base}: not JSON"))?;
    parse_cost(&v).with_context(|| format!("GET {base}"))
}

/// The total spend of a cost response, in USD. Each row's `cost.amount` is
/// a decimal string in cents (AB-3275). `has_more` is an error: summing one
/// page of several would undercount, and the guard must not.
fn parse_cost(v: &Value) -> Result<f64> {
    if v["has_more"].as_bool() == Some(true) {
        bail!(
            "the cost response is paginated (has_more); refusing to undercount the cycle's spend"
        );
    }
    let rows = v["data"]
        .as_array()
        .context("the cost response has no data array")?;
    let mut cents = 0.0;
    for row in rows {
        let amount = &row["cost"]["amount"];
        let a = amount
            .as_str()
            .map(str::parse::<f64>)
            .transpose()
            .ok()
            .flatten()
            .or_else(|| amount.as_f64())
            .with_context(|| format!("a cost row has no readable cost.amount: {row}"))?;
        cents += a;
    }
    Ok(cents / 100.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: i64 = 60_000;

    fn ms(s: &str) -> i64 {
        chrono::DateTime::parse_from_rfc3339(s)
            .unwrap()
            .timestamp_millis()
    }

    #[test]
    fn the_cycle_brackets_now_and_clamps_short_months() {
        // Mid-cycle: the 14th behind, the next 14th ahead.
        let (s, e) = cycle(14, ms("2026-12-20T10:00:00Z"));
        assert_eq!(
            (s, e),
            (ms("2026-12-14T00:00:00Z"), ms("2027-01-14T00:00:00Z"))
        );
        // Before the cycle day: the previous month's 14th, across the year.
        let (s, e) = cycle(14, ms("2027-01-05T10:00:00Z"));
        assert_eq!(
            (s, e),
            (ms("2026-12-14T00:00:00Z"), ms("2027-01-14T00:00:00Z"))
        );
        // On the cycle day, the new cycle has begun.
        let (s, e) = cycle(14, ms("2026-12-14T00:00:00Z"));
        assert_eq!(
            (s, e),
            (ms("2026-12-14T00:00:00Z"), ms("2027-01-14T00:00:00Z"))
        );
        // Day 31 clamps to each month's end: a cycle starting Jan 31 ends
        // Feb 28 (2027 is not a leap year), and the next ends Mar 31.
        let (s, e) = cycle(31, ms("2027-02-10T00:00:00Z"));
        assert_eq!(
            (s, e),
            (ms("2027-01-31T00:00:00Z"), ms("2027-02-28T00:00:00Z"))
        );
        let (s, e) = cycle(31, ms("2027-03-01T00:00:00Z"));
        assert_eq!(
            (s, e),
            (ms("2027-02-28T00:00:00Z"), ms("2027-03-31T00:00:00Z"))
        );
    }

    fn credit(extra: &str) -> ApiCreditConfig {
        toml::from_str(&format!("grant_usd = 100\ncycle_day = 14\n{extra}")).unwrap()
    }

    fn serving(spent_usd: f64) -> CreditBudget {
        CreditBudget::with_fake(Some(FakeCredit(Arc::new(move |_, _| Ok(spent_usd)))))
    }

    const NOW: i64 = 1_798_000_000_000; // 2026-12-27T07:06:40Z

    #[tokio::test]
    async fn under_at_the_reserve_and_exhausted() {
        let c = credit("reserve_usd = 10\n");
        match serving(50.0).standing("a", &c, NOW).await {
            CreditStanding::Under {
                remaining_usd,
                burn_open,
                expires_at_ms,
                ..
            } => {
                assert_eq!(remaining_usd, 50.0);
                assert!(!burn_open);
                assert_eq!(expires_at_ms, ms("2027-01-14T00:00:00Z"));
            }
            other => panic!("expected Under, got {other:?}"),
        }
        // At the reserve, and past the grant: exhausted, named in dollars.
        for (spent, left) in [(90.0, "$10.00"), (105.0, "$-5.00")] {
            match serving(spent).standing("a", &c, NOW).await {
                CreditStanding::Exhausted { message, .. } => {
                    assert!(message.contains(left), "{message}");
                    assert!(message.contains("reserve"), "{message}");
                }
                other => panic!("{spent} should be exhausted, got {other:?}"),
            }
        }
        // Without a reserve the floor is 0 and the message says exhausted.
        match serving(100.0).standing("a", &credit(""), NOW).await {
            CreditStanding::Exhausted { message, .. } => {
                assert!(message.contains("is exhausted"), "{message}")
            }
            other => panic!("expected Exhausted, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_burn_window_opens_before_the_cycles_end() {
        let c = credit("");
        let end = ms("2027-01-14T00:00:00Z");
        let open = serving(10.0).standing("a", &c, end - 24 * 60 * MIN).await;
        assert!(
            matches!(
                open,
                CreditStanding::Under {
                    burn_open: true,
                    ..
                }
            ),
            "{open:?}"
        );
        let before = serving(10.0)
            .standing("a", &c, end - 24 * 60 * MIN - 1)
            .await;
        assert!(
            matches!(
                before,
                CreditStanding::Under {
                    burn_open: false,
                    ..
                }
            ),
            "{before:?}"
        );
        // 0 disables the window.
        let off = serving(10.0)
            .standing("a", &credit("burn_window_hours = 0\n"), end - MIN)
            .await;
        assert!(
            matches!(
                off,
                CreditStanding::Under {
                    burn_open: false,
                    ..
                }
            ),
            "{off:?}"
        );
    }

    /// The guard fails closed: a failed read is Unknown once the cached
    /// reading is stale, and a fresh cycle drops the old cycle's reading.
    #[tokio::test]
    async fn a_failed_read_fails_closed_after_the_stale_bound() {
        let fail = Arc::new(Mutex::new(false));
        let f = fail.clone();
        let b = CreditBudget::with_fake(Some(FakeCredit(Arc::new(move |_, _| {
            if *f.lock().unwrap() {
                bail!("unreachable");
            }
            Ok(20.0)
        }))));
        let c = credit("poll_minutes = 30\nstale_minutes = 120\n");
        assert!(matches!(
            b.standing("a", &c, NOW).await,
            CreditStanding::Under { .. }
        ));
        *fail.lock().unwrap() = true;
        // Within stale_minutes the cached reading serves.
        assert!(matches!(
            b.standing("a", &c, NOW + 119 * MIN).await,
            CreditStanding::Under { .. }
        ));
        // Past it, unknown — the guard refuses rather than guesses.
        let st = b.standing("a", &c, NOW + 121 * MIN).await;
        assert!(
            matches!(&st, CreditStanding::Unknown { message } if message.contains("could not be read")),
            "{st:?}"
        );
        // A new cycle never reuses the old cycle's spend.
        let next_cycle = ms("2027-01-14T00:30:00Z");
        assert!(matches!(
            b.standing("a", &c, next_cycle).await,
            CreditStanding::Unknown { .. }
        ));
    }

    #[tokio::test]
    async fn readings_are_cached_for_poll_minutes() {
        let calls = Arc::new(Mutex::new(0));
        let n = calls.clone();
        let b = CreditBudget::with_fake(Some(FakeCredit(Arc::new(move |_, _| {
            *n.lock().unwrap() += 1;
            Ok(1.0)
        }))));
        let c = credit("poll_minutes = 30\n");
        b.standing("a", &c, NOW).await;
        b.standing("a", &c, NOW + 29 * MIN).await;
        assert_eq!(*calls.lock().unwrap(), 1);
        b.standing("a", &c, NOW + 30 * MIN).await;
        assert_eq!(*calls.lock().unwrap(), 2);
    }

    #[test]
    fn parse_cost_sums_cents_and_refuses_pagination() {
        let v: Value = serde_json::json!({
            "data": [
                {"cost": {"amount": "1234.5", "currency": "USD"}},
                {"cost": {"amount": "100", "currency": "USD"}}
            ],
            "has_more": false
        });
        assert_eq!(parse_cost(&v).unwrap(), 13.345);
        let paged: Value = serde_json::json!({"data": [], "has_more": true});
        let e = parse_cost(&paged).unwrap_err().to_string();
        assert!(e.contains("undercount"), "{e}");
        assert!(parse_cost(&serde_json::json!({})).is_err());
        let bad: Value = serde_json::json!({"data": [{"cost": {}}]});
        assert!(parse_cost(&bad).is_err());
    }

    /// End to end: a loopback cost endpoint checks the admin key and the
    /// filter, serves one total row, and the standing reads it.
    #[tokio::test]
    async fn the_spend_is_read_with_the_admin_key_and_the_filter() {
        use axum::http::{HeaderMap, StatusCode};
        let app = axum::Router::new().route(
            "/cost",
            axum::routing::get(
                |h: HeaderMap, axum::extract::RawQuery(q): axum::extract::RawQuery| async move {
                    let q = q.unwrap_or_default();
                    let ok = h.get("x-api-key").and_then(|v| v.to_str().ok())
                        == Some("fake-admin-key")
                        && h.contains_key("anthropic-beta")
                        && q.contains("api_key_ids%5B%5D=apikey_1")
                        && q.contains("starting_at=");
                    if !ok {
                        return (StatusCode::BAD_REQUEST, String::new());
                    }
                    (
                        StatusCode::OK,
                        r#"{"data": [{"cost": {"amount": "8800.0"}}], "has_more": false}"#.into(),
                    )
                },
            ),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });

        // SAFETY: test-only env mutation; tests that read it are in this
        // process but no other test uses this variable.
        unsafe { std::env::set_var("FAKE_CREDIT_ADMIN_KEY", "fake-admin-key") };
        let c = credit(&format!(
            "admin_key_env = \"FAKE_CREDIT_ADMIN_KEY\"\napi_key_id = \"apikey_1\"\n\
             cost_url = \"http://{addr}/cost\"\n"
        ));
        let b = CreditBudget::new();
        let now = chrono::Utc::now().timestamp_millis();
        match b.standing("a", &c, now).await {
            CreditStanding::Under { remaining_usd, .. } => assert_eq!(remaining_usd, 12.0),
            other => panic!("expected Under, got {other:?}"),
        }
        // Without the key variable the guard cannot read and fails closed.
        let missing = credit("admin_key_env = \"FAKE_CREDIT_MISSING\"\napi_key_id = \"k\"\n");
        let st = CreditBudget::new().standing("a", &missing, now).await;
        assert!(
            matches!(&st, CreditStanding::Unknown { message } if message.contains("FAKE_CREDIT_MISSING")),
            "{st:?}"
        );
    }
}
