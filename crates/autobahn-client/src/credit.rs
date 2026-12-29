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

/// One reading of the cost endpoint: the cycle's spend it reports, and its
/// `data_refreshed_at`, after which its data is missing or partial (AB-3275).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CostReading {
    pub spent_usd: f64,
    /// `None` when the response's `data_refreshed_at` is null or absent: no
    /// data covers the range, so it is no reading and the guard refuses.
    pub refreshed_at_ms: Option<i64>,
}

/// One ended job of a worker backed by the credit, from the client's own
/// records on this machine: the credit's ledger, or the job's directory
/// while gc has not removed it (AB-3275, "Measured spend, covering the
/// lag"). A running job is not one: it has reported no cost yet.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JobCost {
    /// When it ended. A job is counted whole at this time, so one that ran
    /// across `data_refreshed_at` is counted after it too: the double
    /// count stops the guard early, the safe side.
    pub at_ms: i64,
    /// The cost its agent reported (`total_cost_usd` for claude); `None` for
    /// a job that reported none (killed before its result).
    pub cost_usd: Option<f64>,
    /// Its agent ended on the API's "credit balance is too low" error
    /// ([`is_terminal_too_low`]), or it failed with that error.
    pub too_low: bool,
}

/// What the API says when a request finds no credit left ("Your credit
/// balance is too low to access the Anthropic API"), and what `claude -p`
/// shows for it ("Credit balance too low · Add funds"), lower-cased
/// (AB-3275).
const TOO_LOW: [&str; 2] = ["credit balance is too low", "credit balance too low"];

/// Whether `text` carries the API's credit-exhausted error.
pub fn says_too_low(text: &str) -> bool {
    let t = text.to_lowercase();
    TOO_LOW.iter().any(|m| t.contains(m))
}

/// What a [`FakeCredit`] holds: a function from the subscription's name and
/// credit table to a reading of the cost endpoint.
pub type CreditFn = Arc<dyn Fn(&str, &ApiCreditConfig) -> Result<CostReading> + Send + Sync>;

/// A test's stand-in for the cost endpoint.
#[derive(Clone)]
pub struct FakeCredit(pub CreditFn);

impl std::fmt::Debug for FakeCredit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FakeCredit")
    }
}

struct Cached {
    reading: CostReading,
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

    /// What the credit of subscription `name` says at `now_ms`, given the
    /// client's own records of the ended credit-backed jobs (`jobs`, any
    /// cycle; `dispatch::credit_jobs` reads them from the credit's ledger,
    /// which outlives gc, and the job directories it lacks).
    ///
    /// The spend is the cost endpoint's total plus the recorded cost of the
    /// jobs since its `data_refreshed_at`, which the endpoint has not seen
    /// yet, or the recorded cost of the whole cycle when that is more
    /// (AB-3275: earlier data can be partial too). A job of this cycle that
    /// got the API's "credit balance is too low" error makes the credit
    /// exhausted until the cycle ends, whatever the reading says.
    pub async fn standing(
        &self,
        name: &str,
        credit: &ApiCreditConfig,
        jobs: &[JobCost],
        now_ms: i64,
    ) -> CreditStanding {
        let (start, end) = cycle(credit.cycle_day, now_ms);
        let this_cycle = || jobs.iter().filter(|j| j.at_ms >= start);
        if let Some(j) = this_cycle().filter(|j| j.too_low).max_by_key(|j| j.at_ms) {
            return CreditStanding::Exhausted {
                message: format!(
                    "the monthly API credit of subscription {name} is exhausted: a job on its \
                     key got the API's \"credit balance is too low\" error at {}; the cycle \
                     ends {}",
                    crate::leads::rfc3339(j.at_ms),
                    crate::leads::rfc3339(end)
                ),
                expires_at_ms: end,
            };
        }
        let reading = match self.reading(name, credit, start, now_ms).await {
            Ok(r) => r,
            Err(e) => {
                return CreditStanding::Unknown {
                    message: format!(
                        "the API credit of subscription {name} could not be read: {e:#}"
                    ),
                };
            }
        };
        let Some(refreshed) = reading.refreshed_at_ms else {
            return CreditStanding::Unknown {
                message: format!(
                    "the API credit of subscription {name} could not be read: the cost \
                     endpoint reports no data_refreshed_at, so no data covers the cycle yet"
                ),
            };
        };
        let cost = |j: &JobCost| j.cost_usd.unwrap_or(0.0);
        let since: f64 = this_cycle()
            .filter(|j| j.at_ms >= refreshed)
            .map(cost)
            .sum();
        let whole: f64 = this_cycle().map(cost).sum();
        let spent = (reading.spent_usd + since).max(whole);
        let grant = credit.grant_usd;
        let remaining = grant - spent;
        let reserve = credit.reserve_usd;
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

    /// The cost endpoint's reading of the cycle: the cache while it is
    /// fresh (`poll_minutes`) and of this cycle, else a fetch. A failed
    /// fetch reuses this cycle's last reading up to `stale_minutes` of age,
    /// then errors (the guard fails closed).
    async fn reading(
        &self,
        name: &str,
        credit: &ApiCreditConfig,
        cycle_start_ms: i64,
        now_ms: i64,
    ) -> Result<CostReading> {
        let poll_ms = credit.poll_minutes().saturating_mul(60_000) as i64;
        {
            let cache = self.0.cache.lock().unwrap();
            if let Some(c) = cache.get(name)
                && c.cycle_start_ms == cycle_start_ms
                && now_ms - c.fetched_ms < poll_ms
            {
                return Ok(c.reading);
            }
        }
        let fetched = match &self.0.fake {
            Some(f) => (f.0)(name, credit),
            None => fetch(credit, cycle_start_ms, now_ms).await,
        };
        let mut cache = self.0.cache.lock().unwrap();
        match fetched {
            Ok(reading) => {
                cache.insert(
                    name.to_string(),
                    Cached {
                        reading,
                        fetched_ms: now_ms,
                        cycle_start_ms,
                    },
                );
                Ok(reading)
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
                    Ok(c.reading)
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
/// than an undercount (AB-3275). Redirects are not followed: the request
/// carries the Admin API key in a header, which a redirect to another host
/// would send there.
async fn fetch(credit: &ApiCreditConfig, start_ms: i64, now_ms: i64) -> Result<CostReading> {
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
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("building the HTTP client")?;
    let resp = client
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

/// The total spend of a cost response, in USD, and its `data_refreshed_at`
/// (null or absent is `None`). Each row's `cost.amount` is a decimal string
/// in cents (AB-3275). `has_more` is an error: summing one page of several
/// would undercount, and the guard must not.
fn parse_cost(v: &Value) -> Result<CostReading> {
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
    let refreshed_at_ms = match &v["data_refreshed_at"] {
        Value::Null => None,
        Value::String(t) => Some(
            chrono::DateTime::parse_from_rfc3339(t)
                .with_context(|| format!("data_refreshed_at {t:?} is not RFC 3339"))?
                .timestamp_millis(),
        ),
        other => bail!("data_refreshed_at is not a string: {other}"),
    };
    Ok(CostReading {
        spent_usd: cents / 100.0,
        refreshed_at_ms,
    })
}

/// How long a ledger entry is kept: two of the longest cycles, so every
/// entry of the current cycle is kept whatever the cycle day.
const LEDGER_RETENTION_MS: i64 = 62 * 24 * 3_600_000;

/// One ended credit-backed job in the credit's ledger: what the guard needs
/// of it once gc has removed its job directory (AB-3041).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LedgerEntry {
    pub job: String,
    pub ended_at_ms: i64,
    pub cost_usd: Option<f64>,
    pub too_low: bool,
}

impl LedgerEntry {
    pub fn cost(&self) -> JobCost {
        JobCost {
            at_ms: self.ended_at_ms,
            cost_usd: self.cost_usd,
            too_low: self.too_low,
        }
    }
}

/// The ledger of the credit of subscription `name` in `state_dir`.
pub fn ledger_path(state_dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    state_dir
        .join("credit")
        .join(format!("{}.json", crate::jobfiles::hex(name)))
}

/// The entries of the ledger of `name`'s credit; none when it does not
/// exist yet. A ledger that exists but cannot be read or parsed is an
/// error, which the guard turns into a refusal.
pub fn read_ledger(state_dir: &std::path::Path, name: &str) -> Result<Vec<LedgerEntry>> {
    let p = ledger_path(state_dir, name);
    match std::fs::read(&p) {
        Ok(b) => serde_json::from_slice(&b)
            .with_context(|| format!("parsing the credit ledger {}", p.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e).with_context(|| format!("reading the credit ledger {}", p.display())),
    }
}

/// Add `entry` to the ledger of `name`'s credit, replacing an entry of the
/// same job, so a repeated write leaves one entry. Several supervisors and
/// gc passes write at once: each write holds the ledger's `flock` from the
/// read to the rename, and the rename replaces the file whole, so a reader
/// without the lock sees the old ledger or the new one. Entries older than
/// two cycles are dropped, and such an entry is not written. A ledger that
/// cannot be parsed is an error and is left as it is, not overwritten.
pub fn record_ledger(
    state_dir: &std::path::Path,
    name: &str,
    entry: LedgerEntry,
    now_ms: i64,
) -> Result<()> {
    if entry.ended_at_ms < now_ms - LEDGER_RETENTION_MS {
        return Ok(());
    }
    let p = ledger_path(state_dir, name);
    let dir = p.parent().expect("the ledger has a directory");
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let lock_path = p.with_extension("lock");
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("opening {}", lock_path.display()))?;
    crate::procs::lock_blocking(&lock)
        .with_context(|| format!("locking {}", lock_path.display()))?;
    let mut entries = read_ledger(state_dir, name)?;
    entries.retain(|e| e.job != entry.job && e.ended_at_ms >= now_ms - LEDGER_RETENTION_MS);
    entries.push(entry);
    entries.sort_by(|a, b| (a.ended_at_ms, &a.job).cmp(&(b.ended_at_ms, &b.job)));
    let tmp = p.with_extension("tmp");
    {
        use std::io::Write;
        let mut f =
            std::fs::File::create(&tmp).with_context(|| format!("writing {}", tmp.display()))?;
        f.write_all(&serde_json::to_vec_pretty(&entries).expect("entries serialize"))
            .and_then(|()| f.sync_all())
            .with_context(|| format!("writing {}", tmp.display()))?;
    }
    std::fs::rename(&tmp, &p).with_context(|| format!("renaming to {}", p.display()))?;
    Ok(())
}

/// Whether one line of a claude stream-json trajectory is the agent's own
/// terminal credit error: a `result` event with `is_error` whose `result`
/// carries the API's "credit balance is too low" error, or an assistant
/// message Claude Code wrote itself for an API error (model
/// `<synthetic>`, or `isApiErrorMessage`, or an `error` field) whose text
/// carries it. A user message, a tool_result, or an assistant message the
/// model wrote never matches, so a job that only quotes the error (reading
/// a file or a changelog that names it) does not exhaust the credit.
pub fn is_terminal_too_low(line: &str) -> bool {
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return false;
    };
    match v["type"].as_str() {
        Some("result") => {
            v["is_error"].as_bool() == Some(true) && v["result"].as_str().is_some_and(says_too_low)
        }
        Some("assistant") => {
            let synthetic = v["message"]["model"].as_str() == Some("<synthetic>")
                || v["isApiErrorMessage"].as_bool() == Some(true)
                || v.get("error").is_some_and(|e| !e.is_null());
            synthetic
                && v["message"]["content"].as_array().is_some_and(|c| {
                    c.iter().any(|b| {
                        b["type"].as_str() == Some("text")
                            && b["text"].as_str().is_some_and(says_too_low)
                    })
                })
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: i64 = 60_000;
    const DAY: i64 = 24 * 60 * MIN;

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
        let reserve = if extra.contains("reserve_usd") {
            ""
        } else {
            "reserve_usd = 0\n"
        };
        toml::from_str(&format!(
            "grant_usd = 100\ncycle_day = 14\n{reserve}{extra}"
        ))
        .unwrap()
    }

    /// A reading of `spent_usd` whose data is fresh up to `REFRESHED`.
    fn read(spent_usd: f64) -> CostReading {
        CostReading {
            spent_usd,
            refreshed_at_ms: Some(REFRESHED),
        }
    }

    fn serving(spent_usd: f64) -> CreditBudget {
        CreditBudget::with_fake(Some(FakeCredit(Arc::new(move |_, _| Ok(read(spent_usd))))))
    }

    const NOW: i64 = 1_798_000_000_000; // 2026-12-23T04:26:40Z
    /// The reading's `data_refreshed_at`: six hours before `NOW`.
    const REFRESHED: i64 = NOW - 360 * MIN;

    #[tokio::test]
    async fn under_at_the_reserve_and_exhausted() {
        let c = credit("reserve_usd = 10\n");
        match serving(50.0).standing("a", &c, &[], NOW).await {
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
            match serving(spent).standing("a", &c, &[], NOW).await {
                CreditStanding::Exhausted { message, .. } => {
                    assert!(message.contains(left), "{message}");
                    assert!(message.contains("reserve"), "{message}");
                }
                other => panic!("{spent} should be exhausted, got {other:?}"),
            }
        }
        // Without a reserve the floor is 0 and the message says exhausted.
        match serving(100.0).standing("a", &credit(""), &[], NOW).await {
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
        let open = serving(10.0)
            .standing("a", &c, &[], end - 24 * 60 * MIN)
            .await;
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
            .standing("a", &c, &[], end - 24 * 60 * MIN - 1)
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
            .standing("a", &credit("burn_window_hours = 0\n"), &[], end - MIN)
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
            Ok(read(20.0))
        }))));
        let c = credit("poll_minutes = 30\nstale_minutes = 120\n");
        assert!(matches!(
            b.standing("a", &c, &[], NOW).await,
            CreditStanding::Under { .. }
        ));
        *fail.lock().unwrap() = true;
        // Within stale_minutes the cached reading serves.
        assert!(matches!(
            b.standing("a", &c, &[], NOW + 119 * MIN).await,
            CreditStanding::Under { .. }
        ));
        // Past it, unknown — the guard refuses rather than guesses.
        let st = b.standing("a", &c, &[], NOW + 121 * MIN).await;
        assert!(
            matches!(&st, CreditStanding::Unknown { message } if message.contains("could not be read")),
            "{st:?}"
        );
        // A new cycle never reuses the old cycle's spend.
        let next_cycle = ms("2027-01-14T00:30:00Z");
        assert!(matches!(
            b.standing("a", &c, &[], next_cycle).await,
            CreditStanding::Unknown { .. }
        ));
    }

    #[tokio::test]
    async fn readings_are_cached_for_poll_minutes() {
        let calls = Arc::new(Mutex::new(0));
        let n = calls.clone();
        let b = CreditBudget::with_fake(Some(FakeCredit(Arc::new(move |_, _| {
            *n.lock().unwrap() += 1;
            Ok(read(1.0))
        }))));
        let c = credit("poll_minutes = 30\n");
        b.standing("a", &c, &[], NOW).await;
        b.standing("a", &c, &[], NOW + 29 * MIN).await;
        assert_eq!(*calls.lock().unwrap(), 1);
        b.standing("a", &c, &[], NOW + 30 * MIN).await;
        assert_eq!(*calls.lock().unwrap(), 2);
    }

    fn job(at_ms: i64, cost: f64) -> JobCost {
        JobCost {
            at_ms,
            cost_usd: Some(cost),
            too_low: false,
        }
    }

    fn remaining(st: &CreditStanding) -> f64 {
        match st {
            CreditStanding::Under { remaining_usd, .. } => *remaining_usd,
            other => panic!("expected Under, got {other:?}"),
        }
    }

    /// AB-3275's arithmetic: the endpoint's total plus the client's
    /// recorded cost since `data_refreshed_at`, with the recorded cost of
    /// the whole cycle as the floor.
    #[tokio::test]
    async fn the_clients_own_records_cover_the_lag_and_floor_the_spend() {
        let c = credit("");
        let cycle_start = ms("2026-12-14T00:00:00Z");
        // Before the refresh the endpoint has counted the job; after it,
        // not yet; the previous cycle's never counts.
        let jobs = [
            job(REFRESHED - MIN, 7.0),
            job(REFRESHED, 5.0),
            job(NOW - MIN, 3.0),
            job(cycle_start - MIN, 50.0),
        ];
        let st = serving(40.0).standing("a", &c, &jobs, NOW).await;
        assert_eq!(remaining(&st), 100.0 - 40.0 - 5.0 - 3.0);
        // The endpoint's data can be partial before the refresh too: the
        // whole cycle's records are the floor.
        let st = serving(1.0).standing("a", &c, &jobs, NOW).await;
        assert_eq!(remaining(&st), 100.0 - (7.0 + 5.0 + 3.0));
        // A job with no reported cost adds nothing.
        let unpriced = [JobCost {
            at_ms: NOW,
            cost_usd: None,
            too_low: false,
        }];
        let st = serving(40.0).standing("a", &c, &unpriced, NOW).await;
        assert_eq!(remaining(&st), 60.0);
    }

    /// The API's "credit balance is too low" error, seen in a job of this
    /// cycle, is exhaustion whatever the reading says; one from the last
    /// cycle is not.
    #[tokio::test]
    async fn a_jobs_credit_too_low_error_is_exhaustion() {
        assert!(says_too_low(
            "Your credit balance is too low to access the Anthropic API."
        ));
        assert!(says_too_low("Credit balance too low · Add funds: ..."));
        assert!(!says_too_low("rate limited"));
        let c = credit("");
        let too_low = |at_ms| JobCost {
            at_ms,
            cost_usd: None,
            too_low: true,
        };
        let st = serving(0.0)
            .standing("a", &c, &[too_low(NOW - MIN)], NOW)
            .await;
        assert!(
            matches!(&st, CreditStanding::Exhausted { message, .. }
                if message.contains("credit balance is too low")),
            "{st:?}"
        );
        let last_cycle = ms("2026-12-13T23:00:00Z");
        let st = serving(0.0)
            .standing("a", &c, &[too_low(last_cycle)], NOW)
            .await;
        assert_eq!(remaining(&st), 100.0);
    }

    /// A null or absent `data_refreshed_at` is no reading: unknown, so the
    /// guard refuses.
    #[tokio::test]
    async fn no_data_refreshed_at_is_no_reading() {
        let b = CreditBudget::with_fake(Some(FakeCredit(Arc::new(|_, _| {
            Ok(CostReading {
                spent_usd: 0.0,
                refreshed_at_ms: None,
            })
        }))));
        let st = b.standing("a", &credit(""), &[], NOW).await;
        assert!(
            matches!(&st, CreditStanding::Unknown { message } if message.contains("data_refreshed_at")),
            "{st:?}"
        );
    }

    /// The request carries the Admin API key, so a redirect is a failure,
    /// never followed to where it points.
    #[tokio::test]
    async fn a_redirect_from_the_cost_endpoint_is_not_followed() {
        use axum::http::StatusCode;
        let followed = Arc::new(Mutex::new(false));
        let f = followed.clone();
        let app = axum::Router::new()
            .route(
                "/cost",
                axum::routing::get(|| async {
                    (StatusCode::FOUND, [("location", "/elsewhere")], "")
                }),
            )
            .route(
                "/elsewhere",
                axum::routing::get(move || async move {
                    *f.lock().unwrap() = true;
                    r#"{"data": [], "has_more": false, "data_refreshed_at": null}"#
                }),
            );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        // SAFETY: test-only env mutation; no other test uses this variable.
        unsafe { std::env::set_var("FAKE_CREDIT_REDIRECT_KEY", "fake-admin-key") };
        let c = credit(&format!(
            "admin_key_env = \"FAKE_CREDIT_REDIRECT_KEY\"\napi_key_id = \"apikey_1\"\n\
             cost_url = \"http://{addr}/cost\"\n"
        ));
        let st = CreditBudget::new().standing("a", &c, &[], NOW).await;
        assert!(
            matches!(&st, CreditStanding::Unknown { message } if message.contains("302")),
            "{st:?}"
        );
        assert!(!*followed.lock().unwrap(), "the redirect was followed");
    }

    #[test]
    fn parse_cost_sums_cents_and_refuses_pagination() {
        let v: Value = serde_json::json!({
            "data": [
                {"cost": {"amount": "1234.5", "currency": "USD"}},
                {"cost": {"amount": "100", "currency": "USD"}}
            ],
            "has_more": false,
            "data_refreshed_at": "2026-12-22T22:26:40Z"
        });
        assert_eq!(
            parse_cost(&v).unwrap(),
            CostReading {
                spent_usd: 13.345,
                refreshed_at_ms: Some(REFRESHED)
            }
        );
        // Null or absent: no data covers the range, so no reading.
        for refreshed in [serde_json::json!(null), serde_json::json!("absent")] {
            let mut v = serde_json::json!({"data": [], "has_more": false});
            if refreshed.is_null() {
                v["data_refreshed_at"] = refreshed;
            }
            assert_eq!(parse_cost(&v).unwrap().refreshed_at_ms, None);
        }
        let bad_time = serde_json::json!({"data": [], "data_refreshed_at": "yesterday"});
        assert!(parse_cost(&bad_time).is_err());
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
                        r#"{"data": [{"cost": {"amount": "8800.0"}}], "has_more": false,
                            "data_refreshed_at": "2026-12-27T01:06:40Z"}"#
                            .into(),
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
        match b.standing("a", &c, &[], now).await {
            CreditStanding::Under { remaining_usd, .. } => assert_eq!(remaining_usd, 12.0),
            other => panic!("expected Under, got {other:?}"),
        }
        // Without the key variable the guard cannot read and fails closed.
        let missing = credit("admin_key_env = \"FAKE_CREDIT_MISSING\"\napi_key_id = \"k\"\n");
        let st = CreditBudget::new().standing("a", &missing, &[], now).await;
        assert!(
            matches!(&st, CreditStanding::Unknown { message } if message.contains("FAKE_CREDIT_MISSING")),
            "{st:?}"
        );
    }

    fn entry(job: &str, ended_at_ms: i64, cost: f64) -> LedgerEntry {
        LedgerEntry {
            job: job.into(),
            ended_at_ms,
            cost_usd: Some(cost),
            too_low: false,
        }
    }

    /// A repeated write of a job's entry leaves one entry; an entry older
    /// than two cycles is dropped.
    #[test]
    fn a_ledger_write_is_safe_to_repeat_and_drops_old_entries() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(read_ledger(d.path(), "a").unwrap(), vec![]);
        record_ledger(
            d.path(),
            "a",
            entry("old", NOW - 70 * DAY, 1.0),
            NOW - 70 * DAY,
        )
        .unwrap();
        record_ledger(d.path(), "a", entry("j1", NOW, 2.0), NOW).unwrap();
        record_ledger(d.path(), "a", entry("j1", NOW, 2.0), NOW).unwrap();
        assert_eq!(
            read_ledger(d.path(), "a").unwrap(),
            vec![entry("j1", NOW, 2.0)]
        );
        // Another credit's ledger is its own.
        assert_eq!(read_ledger(d.path(), "b").unwrap(), vec![]);
    }

    /// Several writers at once each keep their entry.
    #[test]
    fn concurrent_ledger_writes_keep_every_entry() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().to_path_buf();
        let threads: Vec<_> = (0..16)
            .map(|n| {
                let dir = dir.clone();
                std::thread::spawn(move || {
                    record_ledger(&dir, "a", entry(&format!("j{n}"), NOW, 1.0), NOW).unwrap()
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(read_ledger(&dir, "a").unwrap().len(), 16);
    }

    /// A ledger that cannot be parsed is an error to read and to write, and
    /// a write leaves it as it was.
    #[test]
    fn an_unparseable_ledger_is_an_error_and_is_not_overwritten() {
        let d = tempfile::tempdir().unwrap();
        let p = ledger_path(d.path(), "a");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, "{").unwrap();
        assert!(read_ledger(d.path(), "a").is_err());
        assert!(record_ledger(d.path(), "a", entry("j", NOW, 1.0), NOW).is_err());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "{");
    }

    /// Only the agent's own terminal error is the credit error: a result
    /// event with is_error, or a message Claude Code wrote for an API
    /// error. A user message, a tool_result, a model's reply, a successful
    /// result that mentions it, and a line that is not JSON never are.
    #[test]
    fn only_the_agents_terminal_error_is_the_credit_error() {
        let yes = [
            r#"{"type":"result","is_error":true,"result":"Credit balance is too low"}"#,
            r#"{"type":"assistant","message":{"model":"<synthetic>","content":[{"type":"text","text":"Credit balance is too low"}]}}"#,
            r#"{"type":"assistant","isApiErrorMessage":true,"message":{"model":"claude-opus-5-5","content":[{"type":"text","text":"Your credit balance is too low to access the Anthropic API."}]}}"#,
        ];
        let no = [
            r#"{"type":"result","is_error":false,"result":"I fixed the credit balance is too low check"}"#,
            r#"{"type":"result","is_error":true,"result":"rate limited"}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"credit balance is too low"}]}}"#,
            r#"{"type":"user","message":{"content":"Credit balance too low"}}"#,
            r#"{"type":"assistant","message":{"model":"claude-opus-5-5","content":[{"type":"text","text":"credit balance is too low"}]}}"#,
            r#"{"type":"assistant","message":{"model":"<synthetic>","content":[{"type":"tool_use","input":{"q":"credit balance is too low"}}]}}"#,
            "Credit balance too low · Add funds",
        ];
        for l in yes {
            assert!(is_terminal_too_low(l), "{l}");
        }
        for l in no {
            assert!(!is_terminal_too_low(l), "{l}");
        }
    }
}
