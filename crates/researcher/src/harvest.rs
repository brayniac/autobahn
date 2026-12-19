//! Harvest arXiv over OAI-PMH, one datestamp day at a time.

use anyhow::{Context, Result, bail};
use chrono::{DateTime, NaiveDate, Utc};
use reqwest::Url;
use std::thread::sleep;
use std::time::{Duration, SystemTime};
use tracing::{error, info, warn};

use crate::db::{Db, Slot};
use crate::fetch_write::FetchWriter;
use crate::oai::{Page, ParseError, parse_list_records, parse_list_sets};
use crate::plan::{
    DayState, SetDay, day_state, days_newest_first, derive_set_day, fetch_from, leaf_subsets,
};
use crate::write::{Counts, Target};

pub const DEFAULT_BASE_URL: &str = "https://oaipmh.arxiv.org/oai";

/// Default for `--refresh-days`.
pub const DEFAULT_REFRESH_DAYS: i64 = 3;

/// A page whose `responseDate` is older than this, relative to when it was
/// fetched, is logged as stale.
const STALE_WARNING: chrono::Duration = chrono::Duration::hours(6);

/// A first page answering `noRecordsMatch` whose `responseDate` is more than
/// this before the time the request was sent was served from the CDN's cache,
/// and says nothing about the day now. The CDN caches these answers for hours,
/// including one requested before the day's records existed
/// (tests/fixtures/oai/README.md).
const CACHED_EMPTY_AGE: chrono::Duration = chrono::Duration::minutes(15);

/// Most further first-page requests made in one run, each in the next
/// parameter order, after a cached `noRecordsMatch` answer
/// (tests/fixtures/oai/README.md).
const CACHED_EMPTY_RETRIES: u32 = 3;

/// Default longest single wait between retries. A server asking for longer
/// ends the run.
pub const DEFAULT_MAX_WAIT: Duration = Duration::from_secs(600);

/// Paging is by offset. A past day's list only loses records (a revision
/// moves a record to the revision's day). When a later page is generated
/// after an earlier one, each record removed from before the page boundary
/// in between shifts the later page by one, so one record at the boundary
/// is missed. A later page generated more than this after the oldest
/// earlier dated page marks the day incomplete. Pages generated for one
/// request sequence are seconds apart (the request delay is 3 s). A later
/// page generated before an earlier one can only repeat records, which the
/// upsert absorbs, once the day's list has stopped growing.
const MAX_PAGE_LAG: chrono::Duration = chrono::Duration::minutes(5);

/// The endpoint could not be reached, refused the request (401, 403, 404),
/// or asked for a longer wait than the maximum. `run_fetch` ends the run on
/// this error instead of moving on to the next day.
#[derive(Debug, thiserror::Error)]
pub enum Unreachable {
    #[error("giving up after {attempts} attempts; last error: {last}")]
    Exhausted { attempts: u32, last: String },
    #[error("server asked to wait {secs} s (Retry-After), more than the {max} s limit")]
    WaitTooLong { secs: u64, max: u64 },
    #[error("HTTP {status} from {url}")]
    Refused { status: u16, url: String },
}

pub struct Harvester {
    client: reqwest::blocking::Client,
    base_url: String,
    /// Pause between requests.
    delay: Duration,
    max_retries: u32,
    /// Backoff unit: retry n waits n times this, unless the server sends
    /// `Retry-After`.
    retry_base: Duration,
    max_wait: Duration,
}

/// A day's first page, as [`Harvester::first_page`] got it.
struct FirstPage {
    page: Page,
    /// When its request was sent.
    sent: DateTime<Utc>,
    /// The attempt number whose parameter order it used.
    attempts: i64,
}

#[derive(Debug, Default)]
pub struct DayResult {
    pub records: usize,
    pub pages: usize,
    /// Records that could not be parsed.
    pub skipped: usize,
    /// Oldest `responseDate` across the day's pages.
    pub as_of: Option<DateTime<Utc>>,
    /// Whether the day was recorded as complete.
    pub complete: bool,
}

impl Harvester {
    pub fn new(base_url: &str, delay: Duration) -> Result<Self> {
        let client = reqwest::blocking::Client::builder()
            .user_agent(concat!("researcher/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(300))
            .build()?;
        Ok(Self {
            client,
            base_url: base_url.to_string(),
            delay,
            max_retries: 5,
            retry_base: Duration::from_secs(10),
            max_wait: DEFAULT_MAX_WAIT,
        })
    }

    pub fn with_max_wait(mut self, max_wait: Duration) -> Self {
        self.max_wait = max_wait;
        self
    }

    pub fn with_retry_base(mut self, retry_base: Duration) -> Self {
        self.retry_base = retry_base;
        self
    }

    pub fn with_max_retries(mut self, max_retries: u32) -> Self {
        self.max_retries = max_retries;
        self
    }

    /// Harvest every record with datestamp `day` in `set_spec`, storing each
    /// page as it arrives, and record the outcome in `harvests`. See
    /// [`Harvester::harvest_slot`].
    pub fn harvest_day(
        &self,
        db: &mut Db,
        set_spec: &str,
        day: NaiveDate,
        accept_skipped: bool,
    ) -> Result<DayResult> {
        self.harvest_slot(db, Slot::Set(set_spec), day, accept_skipped)
    }

    /// Harvest every record with datestamp `day` in `slot`'s set, storing
    /// each page as it arrives, and record the outcome in the slot's row.
    ///
    /// The day is recorded as complete when the last page has arrived and
    /// every record on every page parsed, or when `accept_skipped` is set.
    /// Otherwise it is recorded as incomplete, with the reason: an error, a
    /// `noRecordsMatch` answer to a resumption token (the list changed
    /// between pages), a later page generated more than [`MAX_PAGE_LAG`]
    /// after an earlier one, or skipped records. An incomplete day is harvested
    /// again by the next `fetch`.
    ///
    /// A first page answering `noRecordsMatch` from the CDN's cache (its
    /// `responseDate` more than [`CACHED_EMPTY_AGE`] before the request) is
    /// requested again in the next parameter order, at most
    /// [`CACHED_EMPTY_RETRIES`] times, each adding one to the slot's attempts.
    ///
    /// This writes directly; [`run_fetch`] writes through its plan's
    /// target.
    pub fn harvest_slot(
        &self,
        db: &mut Db,
        slot: Slot,
        day: NaiveDate,
        accept_skipped: bool,
    ) -> Result<DayResult> {
        let mut w = FetchWriter::new(Target::Direct);
        self.harvest_slot_to(db, &mut w, slot, day, accept_skipped)
    }

    /// [`Harvester::harvest_slot`], writing with `w`. The slot's row is
    /// written after the day's pages, so a page whose write failed leaves
    /// the day incomplete.
    fn harvest_slot_to(
        &self,
        db: &mut Db,
        w: &mut FetchWriter,
        slot: Slot,
        day: NaiveDate,
        accept_skipped: bool,
    ) -> Result<DayResult> {
        let set_spec = slot.query_set();
        let attempts = db.slot_row(slot, day)?.map_or(0, |r| r.attempts);
        let mut result = DayResult::default();
        let outcome = self
            .harvest_pages(db, w, slot, day, attempts, &mut result)
            .and_then(|lag| {
                if lag > MAX_PAGE_LAG {
                    bail!(
                        "a later page was generated {} s after an earlier one (limit {} s); \
                         records may have shifted between pages",
                        lag.num_seconds(),
                        MAX_PAGE_LAG.num_seconds()
                    )
                }
                Ok(())
            });
        let now = Utc::now();
        let (records, skipped) = (result.records, result.skipped);
        match outcome {
            Ok(()) if skipped == 0 || accept_skipped => {
                let as_of = result.as_of.unwrap_or(now);
                w.put_harvest(db, slot, day, records, skipped, Some(as_of), None, now)?;
                result.complete = true;
                Ok(result)
            }
            Ok(()) => {
                let msg = format!("{skipped} records skipped");
                w.put_harvest(db, slot, day, records, skipped, None, Some(&msg), now)?;
                Ok(result)
            }
            Err(e) => {
                let msg = format!("{e:#}");
                if let Err(db_err) =
                    w.put_harvest(db, slot, day, records, skipped, None, Some(&msg), now)
                {
                    error!(set_spec, %day, error = format!("{db_err:#}"), "could not record incomplete day");
                }
                Err(e)
            }
        }
    }

    /// Every `setSpec` the endpoint lists (`verb=ListSets`), following
    /// resumption tokens.
    pub fn list_sets(&self) -> Result<Vec<String>> {
        let mut url = Url::parse_with_params(&self.base_url, [("verb", "ListSets")])?;
        let mut sets: Vec<String> = Vec::new();
        loop {
            let page = match parse_list_sets(&self.get(&url)?) {
                Ok(p) => p,
                Err(ParseError::Oai { code, message }) => {
                    bail!("OAI-PMH error {code} to ListSets: {message}")
                }
                Err(e) => return Err(e).context("parsing the ListSets response"),
            };
            for s in page.sets {
                if !sets.contains(&s) {
                    sets.push(s);
                }
            }
            match page.resumption_token {
                Some(token) => {
                    let mut next = Url::parse(&self.base_url)?;
                    next.query_pairs_mut()
                        .extend_pairs([("verb", "ListSets"), ("resumptionToken", &token)]);
                    url = next;
                    sleep(self.delay);
                }
                None => return Ok(sets),
            }
        }
    }

    /// Request the first page of `set_spec`'s `day` and store its records.
    /// Returns the page's `responseDate` if the answer was `noRecordsMatch`
    /// (the start of `day` if it has none, so that the day stays
    /// unrefreshed), and `None` if the page had records.
    ///
    /// `attempts` is the set row's attempt count. A cached `noRecordsMatch`
    /// is retried as in [`Harvester::harvest_slot`], adding to that count.
    pub fn first_page_if_empty(
        &self,
        db: &mut Db,
        set_spec: &str,
        day: NaiveDate,
        attempts: i64,
    ) -> Result<Option<DateTime<Utc>>> {
        let mut w = FetchWriter::new(Target::Direct);
        self.first_page_if_empty_to(db, &mut w, set_spec, day, attempts)
    }

    /// [`Harvester::first_page_if_empty`], writing with `w`.
    fn first_page_if_empty_to(
        &self,
        db: &mut Db,
        w: &mut FetchWriter,
        set_spec: &str,
        day: NaiveDate,
        attempts: i64,
    ) -> Result<Option<DateTime<Utc>>> {
        let first = self.first_page(db, w, Slot::Set(set_spec), day, attempts)?;
        let page = first.page;
        w.upsert_records(db, &page.records, Utc::now())?;
        if !page.no_records_match {
            return Ok(None);
        }
        Ok(Some(page.response_date.unwrap_or_else(|| {
            warn!(set_spec, %day, "page has no parseable responseDate");
            day.and_hms_opt(0, 0, 0).unwrap_or_default().and_utc()
        })))
    }

    /// Request `url` and parse the answer as page `number` of a day.
    fn list_records(&self, url: &Url, number: usize) -> Result<Page> {
        match parse_list_records(&self.get(url)?) {
            Ok(p) => Ok(p),
            Err(ParseError::Oai { code, message }) => bail!("OAI-PMH error {code}: {message}"),
            Err(e) => Err(e).with_context(|| format!("parsing page {number}")),
        }
    }

    /// Request the first page of `slot`'s `day`, in the parameter order of
    /// attempt `attempts`. While the answer is a `noRecordsMatch` generated
    /// more than [`CACHED_EMPTY_AGE`] before the request, ask again in the
    /// next order, at most [`CACHED_EMPTY_RETRIES`] times. Before each further
    /// request the slot's row is written as incomplete, which adds one to its
    /// attempts, so that no later run repeats an order already used. If every
    /// answer is cached, the last one is returned, dated as the oldest.
    fn first_page(
        &self,
        db: &mut Db,
        w: &mut FetchWriter,
        slot: Slot,
        day: NaiveDate,
        mut attempts: i64,
    ) -> Result<FirstPage> {
        let set_spec = slot.query_set();
        let mut retries = 0;
        // Oldest `responseDate` of the cached answers.
        let mut oldest: Option<DateTime<Utc>> = None;
        loop {
            let url =
                Url::parse_with_params(&self.base_url, first_page_query(set_spec, day, attempts))?;
            let sent = Utc::now();
            let mut page = self.list_records(&url, 1)?;
            let cached = page
                .response_date
                .filter(|t| page.no_records_match && sent - *t > CACHED_EMPTY_AGE);
            let Some(response_date) = cached else {
                if retries > 0 {
                    info!(
                        set_spec,
                        %day,
                        attempt = attempts,
                        records = page.records.len(),
                        no_records_match = page.no_records_match,
                        "answer after cached noRecordsMatch"
                    );
                }
                return Ok(FirstPage {
                    page,
                    sent,
                    attempts,
                });
            };
            info!(set_spec, %day, %response_date, attempt = attempts, "cached noRecordsMatch");
            let oldest_date = oldest.map_or(response_date, |t| t.min(response_date));
            oldest = Some(oldest_date);
            if retries == CACHED_EMPTY_RETRIES {
                info!(set_spec, %day, response_date = %oldest_date, "every answer was cached; recording the day as empty");
                page.response_date = oldest;
                return Ok(FirstPage {
                    page,
                    sent,
                    attempts,
                });
            }
            let msg =
                format!("cached noRecordsMatch generated at {response_date}; not yet retried");
            w.put_harvest(db, slot, day, 0, 0, None, Some(&msg), Utc::now())?;
            retries += 1;
            attempts += 1;
            sleep(self.delay);
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Fetch and store every page. Returns the largest amount by which a
    /// page's `responseDate` is later than the oldest earlier page's (zero
    /// for one page, or pages generated oldest last). Pages without a
    /// `responseDate` take no part in it.
    fn harvest_pages(
        &self,
        db: &mut Db,
        w: &mut FetchWriter,
        slot: Slot,
        day: NaiveDate,
        attempts: i64,
        result: &mut DayResult,
    ) -> Result<chrono::Duration> {
        let set_spec = slot.query_set();
        let FirstPage {
            mut page,
            sent: mut fetched_at,
            attempts,
        } = self.first_page(db, w, slot, day, attempts)?;
        let mut lag = chrono::Duration::zero();
        let mut oldest_dated: Option<DateTime<Utc>> = None;
        loop {
            result.pages += 1;
            if page.no_records_match && result.pages > 1 {
                bail!(
                    "noRecordsMatch on page {} after {} records; the list changed between pages",
                    result.pages,
                    result.records
                );
            }
            if let Some(t) = page.response_date {
                if let Some(oldest) = oldest_dated {
                    lag = lag.max(t - oldest);
                }
                oldest_dated = Some(oldest_dated.map_or(t, |o| o.min(t)));
            }
            let response_date = match page.response_date {
                Some(t) => t,
                None => {
                    // Unknown age: date the page at the start of the day, so
                    // the day stays unrefreshed and is harvested again.
                    warn!(set_spec, %day, "page has no parseable responseDate");
                    day.and_hms_opt(0, 0, 0).unwrap_or_default().and_utc()
                }
            };
            if fetched_at - response_date > STALE_WARNING {
                warn!(set_spec, %day, %response_date, "page was generated more than 6 hours before the request");
            }
            result.as_of = Some(result.as_of.map_or(response_date, |t| t.min(response_date)));
            for e in &page.skipped {
                warn!(set_spec, %day, error = %e, "record skipped");
            }
            result.skipped += page.skipped.len();
            result.records += page.records.len();
            w.upsert_records(db, &page.records, Utc::now())?;
            info!(set_spec, %day, page = result.pages, records = page.records.len(), "page stored");
            match page.resumption_token {
                Some(token) => {
                    let url = self.token_url(&token, attempts)?;
                    sleep(self.delay);
                    fetched_at = Utc::now();
                    page = self.list_records(&url, result.pages + 1)?;
                }
                None => return Ok(lag),
            }
        }
    }

    /// GET and read the body, with retries. Honours `Retry-After` (seconds
    /// or HTTP-date) on 503 and 429, flooring every retry wait at `self.delay`
    /// so `Retry-After: 0` or a past HTTP-date never fires an immediate
    /// unpaced retry; retries other 5xx, transport errors and body read errors
    /// with linear backoff. Fails with [`Unreachable`] when retries run out,
    /// `Retry-After` exceeds the maximum wait, or the server answers 401, 403
    /// or 404.
    fn get(&self, url: &Url) -> Result<String> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            let backoff = self.retry_base * attempt;
            let (wait, last) = match self.client.get(url.clone()).send() {
                Ok(resp) if resp.status().is_success() => match resp.text() {
                    Ok(t) => return Ok(t),
                    Err(e) => (backoff, format!("reading body: {e}")),
                },
                Ok(resp)
                    if resp.status().is_server_error()
                        || resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS =>
                {
                    let retry_after = resp
                        .headers()
                        .get(reqwest::header::RETRY_AFTER)
                        .and_then(|v| v.to_str().ok())
                        .and_then(parse_retry_after);
                    if let Some(w) = retry_after
                        && w > self.max_wait
                    {
                        return Err(Unreachable::WaitTooLong {
                            secs: w.as_secs(),
                            max: self.max_wait.as_secs(),
                        }
                        .into());
                    }
                    (
                        retry_after.unwrap_or(backoff),
                        format!("HTTP {}", resp.status()),
                    )
                }
                Ok(resp) if matches!(resp.status().as_u16(), 401 | 403 | 404) => {
                    return Err(Unreachable::Refused {
                        status: resp.status().as_u16(),
                        url: resp.url().to_string(),
                    }
                    .into());
                }
                Ok(resp) => bail!("HTTP {} from {}", resp.status(), resp.url()),
                Err(e) => (backoff, e.to_string()),
            };
            if attempt > self.max_retries {
                return Err(Unreachable::Exhausted {
                    attempts: attempt,
                    last,
                }
                .into());
            }
            let wait = wait.max(self.delay).min(self.max_wait);
            warn!(attempt, error = %last, wait_secs = wait.as_secs(), "retrying");
            sleep(wait);
        }
    }

    /// The URL for the page after the one that returned `token`. The token
    /// does not depend on the first page's parameter order, so every attempt
    /// at a day would request the same token URLs; attempts cycle through up
    /// to four forms instead (two distinct URLs when encoding the token again
    /// changes nothing), for the same reason as [`first_page_query`]:
    /// `verb` first or `resumptionToken` first, and the token sent as
    /// received (it is already percent-encoded; only when it contains none of
    /// `& + =`) or encoded again. The server
    /// accepts both encodings; decoding the token gives badArgument
    /// (tests/fixtures/oai/README.md).
    pub fn token_url(&self, token: &str, attempts: i64) -> Result<Url> {
        // Sent as received, `&` would split the query and `+` would decode as
        // a space. `=` is also excluded: this parser splits a pair on the
        // first `=`, and whether the server does too is not checked.
        let raw_ok = !token.contains(['&', '+', '=']);
        let form = attempts.rem_euclid(if raw_ok { 4 } else { 2 });
        let mut url = Url::parse(&self.base_url)?;
        let pairs = if form % 2 == 0 {
            [("verb", "ListRecords"), ("resumptionToken", token)]
        } else {
            [("resumptionToken", token), ("verb", "ListRecords")]
        };
        if form < 2 {
            url.query_pairs_mut().extend_pairs(pairs);
        } else {
            let mut raw: Vec<String> = url
                .query()
                .filter(|q| !q.is_empty())
                .map(String::from)
                .into_iter()
                .collect();
            raw.extend(pairs.iter().map(|(k, v)| format!("{k}={v}")));
            url.set_query(Some(&raw.join("&")));
        }
        Ok(url)
    }

    pub fn delay(&self) -> Duration {
        self.delay
    }
}

/// The query for a day's first page. Attempt `n` uses the `n`th (mod 120)
/// ordering of the five parameters, in lexicographic order of positions;
/// attempt 0 is `verb`, `metadataPrefix`, `set`, `from`, `until`. The CDN
/// in front of the endpoint keys its cache on the URL including the
/// parameter order (tests/fixtures/oai/README.md), so a re-attempt's first
/// page is generated fresh unless that ordering was requested while it is
/// still cached.
pub fn first_page_query(
    set_spec: &str,
    day: NaiveDate,
    attempts: i64,
) -> Vec<(&'static str, String)> {
    let d = day.to_string();
    let mut params: Vec<(&'static str, String)> = vec![
        ("verb", "ListRecords".into()),
        ("metadataPrefix", "arXivRaw".into()),
        ("set", set_spec.into()),
        ("from", d.clone()),
        ("until", d),
    ];
    // Decode the index as a Lehmer code: digit i picks among the remaining.
    let mut index = attempts.rem_euclid(120) as usize;
    let mut query = Vec::with_capacity(params.len());
    for remaining in (1..=params.len()).rev() {
        let block: usize = (1..remaining).product();
        query.push(params.remove(index / block));
        index %= block;
    }
    query
}

/// `Retry-After` as delay-seconds or an HTTP-date.
pub(crate) fn parse_retry_after(v: &str) -> Option<Duration> {
    let v = v.trim();
    if let Ok(secs) = v.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    let at = httpdate::parse_http_date(v).ok()?;
    Some(at.duration_since(SystemTime::now()).unwrap_or_default())
}

pub struct FetchPlan {
    pub sets: Vec<String>,
    /// `None`: use [`fetch_from`].
    pub from: Option<NaiveDate>,
    pub until: NaiveDate,
    pub refresh_days: i64,
    pub accept_skipped: bool,
    /// Where the run writes: through `serve`, or directly.
    pub writes: Target,
}

#[derive(Debug, Default)]
pub struct FetchReport {
    pub from: Option<NaiveDate>,
    pub records: usize,
    pub days_attempted: usize,
    /// `"<set> <day>: <reason>"` for each day left incomplete; for a set
    /// harvested as its subsets, one per subset, named by the subset.
    pub incomplete: Vec<String>,
    /// Days completed in this run that are at least `refresh_days` old but
    /// still not refreshed: the oldest page was dated less than
    /// `refresh_days` after the day (a cached response, or a page without a
    /// `responseDate`).
    pub stale: Vec<(String, NaiveDate)>,
    /// Set when the run ended early because the endpoint was unreachable.
    pub aborted: Option<String>,
    /// `(set, day)` pairs completed in this run.
    pub completed: Vec<(String, NaiveDate)>,
    /// How the run's writes went.
    pub writes: Counts,
}

/// How long a stored `ListSets` answer is used before `fetch` asks again.
pub const SET_LIST_MAX_AGE: chrono::Duration = chrono::Duration::hours(24);

/// Harvest every day in the plan that needs it. The days are walked from
/// `--until` back to `--from`, newest first, so that a run stopped early leaves
/// the newest days done. A day that fails is recorded as incomplete and the run
/// moves on, except on [`Unreachable`], which ends the run, and a write
/// that used up its retries (below), which fails it. A run ended that
/// way writes a row with zero attempts for each set on each day from `--from`
/// to the day it stopped at that has none ([`Db::record_not_attempted`]), so
/// that the next run's default `--from` reaches them. The day whose
/// whole-set first page ended the run is written with that request's error
/// and one more attempt instead, so the next attempt takes another parameter
/// order.
///
/// A set with sets under it in the endpoint's `ListSets` answer (`cs`, whose
/// category sets are `cs:cs:AI` ... `cs:cs:SY`) is harvested as those of
/// them with no set under them in turn ([`leaf_subsets`]), each in its own
/// request series, so that each fits on one page. Only the subsets whose own
/// row needs it are harvested; the set's row is then derived from the
/// subsets' ([`derive_set_day`]). A day whose set row is final, including
/// one written by a harvest of the whole set before subsets were used, is
/// not harvested again. The `ListSets` answer is stored and used for
/// [`SET_LIST_MAX_AGE`]; it is requested only when a day needs harvesting.
/// If that request fails, the stored answer is used whatever its age; the
/// run fails only when none is stored, or stops when the endpoint is
/// unreachable.
///
/// Before a set's subsets are requested for a day on which none of them has
/// records stored, the whole set's first page is requested. If that answers
/// `noRecordsMatch` (a weekend), the set's day is recorded complete, as of
/// that page's `responseDate`, with no subset rows, and no subset is
/// requested. A cached `noRecordsMatch` is first retried, as in
/// [`Harvester::harvest_slot`]. If it has records, they are stored and the
/// subsets are harvested as usual.
///
/// Once a write has used up its retries ([`FetchWriter::retries_used_up`]),
/// `serve` is taken as stalled: the walk stops as on [`Unreachable`], the
/// rows written after that have one attempt each, and the run fails.
pub fn run_fetch(
    db: &mut Db,
    harvester: &Harvester,
    plan: &FetchPlan,
    today: NaiveDate,
) -> Result<FetchReport> {
    let mut w = FetchWriter::new(plan.writes.clone());
    let r = run_fetch_to(db, &mut w, harvester, plan, today);
    w.log_counts_on_error(r)
}

/// [`run_fetch`], writing with `w` in place of a writer for
/// `plan.writes`. The report's counts are `w`'s.
pub fn run_fetch_to(
    db: &mut Db,
    w: &mut FetchWriter,
    harvester: &Harvester,
    plan: &FetchPlan,
    today: NaiveDate,
) -> Result<FetchReport> {
    let from = match plan.from {
        Some(f) => f,
        None => {
            let rows = plan
                .sets
                .iter()
                .map(|s| db.harvests(s))
                .collect::<Result<Vec<_>>>()?;
            fetch_from(&rows, plan.until, plan.refresh_days)
        }
    };
    if from > plan.until {
        bail!("--from {from} is after --until {}", plan.until);
    }
    let mut report = FetchReport {
        from: Some(from),
        ..Default::default()
    };
    run_days(db, w, harvester, plan, today, from, &mut report)?;
    report.writes = w.counts();
    Ok(report)
}

/// The walk of [`run_fetch`] from `plan.until` back to `from`, writing
/// with `w`.
fn run_days(
    db: &mut Db,
    w: &mut FetchWriter,
    harvester: &Harvester,
    plan: &FetchPlan,
    today: NaiveDate,
    from: NaiveDate,
    report: &mut FetchReport,
) -> Result<()> {
    let mut listed: Option<Vec<String>> = None;
    // Whether this run has sent a request yet: every later one waits the
    // delay first.
    let mut sent = false;
    // The day an aborted run stopped at.
    let mut stopped_at = None;
    // The error of a write that used up its retries: `serve` is stalled,
    // so the walk stops and the run fails.
    let mut stalled: Option<anyhow::Error> = None;
    'days: for day in days_newest_first(from, plan.until) {
        for set in &plan.sets {
            // A write that fails ends the run. One that used up its retries
            // stops the walk instead, as a stalled day does, so the days not
            // attempted are still recorded.
            macro_rules! write_or_stop {
                ($written:expr) => {
                    if let Err(e) = $written {
                        if !w.retries_used_up() {
                            return Err(e);
                        }
                        error!(set, %day, error = format!("{e:#}"), "a write failed");
                        stalled.get_or_insert(e);
                        stopped_at = Some(day);
                        break 'days;
                    }
                };
            }
            let row = db.harvest_row(set, day)?;
            if !day_state(row.as_ref(), plan.refresh_days).needs_harvest() {
                continue;
            }
            if listed.is_none() {
                let stored = db.listed_sets(harvester.base_url())?;
                let fresh = stored
                    .as_ref()
                    .filter(|(_, at)| *at >= Utc::now() - SET_LIST_MAX_AGE)
                    .map(|(sets, _)| sets.clone());
                let sets = match fresh {
                    Some(sets) => sets,
                    None => {
                        let fetched = harvester.list_sets();
                        sent = true;
                        match (fetched, stored) {
                            (Ok(sets), _) => {
                                info!(sets = sets.len(), "set list fetched");
                                write_or_stop!(w.store_listed_sets(
                                    db,
                                    harvester.base_url(),
                                    &sets,
                                    Utc::now()
                                ));
                                sets
                            }
                            (Err(e), _) if e.downcast_ref::<Unreachable>().is_some() => {
                                error!(error = format!("{e:#}"), "ListSets failed");
                                report.aborted = Some(format!("{e:#}"));
                                stopped_at = Some(day);
                                break 'days;
                            }
                            (Err(e), Some((sets, listed_at))) => {
                                warn!(
                                    error = format!("{e:#}"),
                                    %listed_at,
                                    "ListSets failed; using the stored set list, which is stale"
                                );
                                sets
                            }
                            (Err(e), None) => {
                                return Err(e.context("listing the endpoint's sets"));
                            }
                        }
                    }
                };
                listed = Some(sets);
            }
            let subsets = leaf_subsets(listed.as_deref().unwrap_or_default(), set);
            report.days_attempted += 1;
            let slots: Vec<Slot> = if subsets.is_empty() {
                vec![Slot::Set(set)]
            } else {
                subsets
                    .iter()
                    .map(|subset| Slot::Subset { set, subset })
                    .collect()
            };
            // A day with no records in the set (a weekend) has none in any
            // subset: one request for the whole set's first page saves one
            // per subset. Skipped once a subset of the day has records.
            let probe =
                !subsets.is_empty() && db.subset_rows(set, day)?.values().all(|r| r.records == 0);
            if probe {
                if sent {
                    sleep(harvester.delay());
                }
                sent = true;
                let attempts = row.as_ref().map_or(0, |r| r.attempts);
                match harvester.first_page_if_empty_to(db, w, set, day, attempts) {
                    Ok(Some(as_of)) => {
                        info!(set, %day, "no records in the set's day; its subsets are not requested");
                        write_or_stop!(w.put_harvest(
                            db,
                            Slot::Set(set),
                            day,
                            0,
                            0,
                            Some(as_of),
                            None,
                            Utc::now(),
                        ));
                        report.completed.push((set.clone(), day));
                        let state =
                            day_state(db.harvest_row(set, day)?.as_ref(), plan.refresh_days);
                        if state == DayState::Unrefreshed
                            && (today - day).num_days() >= plan.refresh_days
                        {
                            report.stale.push((set.clone(), day));
                        }
                        continue;
                    }
                    Ok(None) => {}
                    Err(e) if e.downcast_ref::<Unreachable>().is_some() => {
                        let msg = format!("{e:#}");
                        error!(set, %day, error = %msg, "day failed");
                        report.incomplete.push(format!("{set} {day}: {msg}"));
                        report.aborted = Some(msg.clone());
                        // The probe was sent and failed, so the day counts as
                        // attempted with that error, not as one the run never
                        // reached: the next attempt's first page then uses the
                        // next URL form (`first_page_query`), instead of the
                        // same one the CDN may serve from cache. The
                        // `record_not_attempted` below keeps this row.
                        write_or_stop!(w.put_harvest(
                            db,
                            Slot::Set(set),
                            day,
                            0,
                            0,
                            None,
                            Some(&msg),
                            Utc::now()
                        ));
                        stopped_at = Some(day);
                        break 'days;
                    }
                    Err(e) if w.retries_used_up() => {
                        error!(set, %day, error = format!("{e:#}"), "day failed");
                        report.incomplete.push(format!("{set} {day}: {e:#}"));
                        stalled = Some(e);
                        stopped_at = Some(day);
                        break 'days;
                    }
                    Err(e) => {
                        warn!(set, %day, error = format!("{e:#}"), "first page of the whole set failed; requesting the subsets");
                    }
                }
            }
            let mut aborted = false;
            for slot in slots {
                if let Slot::Subset { .. } = slot
                    && !day_state(db.slot_row(slot, day)?.as_ref(), plan.refresh_days)
                        .needs_harvest()
                {
                    continue;
                }
                let name = slot.query_set();
                if sent {
                    sleep(harvester.delay());
                }
                sent = true;
                match harvester.harvest_slot_to(db, w, slot, day, plan.accept_skipped) {
                    Ok(r) => {
                        info!(set = name, %day, records = r.records, pages = r.pages, skipped = r.skipped, "day harvested");
                        report.records += r.records;
                        if !r.complete {
                            report
                                .incomplete
                                .push(format!("{name} {day}: {} records skipped", r.skipped));
                        } else if subsets.is_empty() {
                            report.completed.push((set.clone(), day));
                        }
                    }
                    Err(e) => {
                        error!(set = name, %day, error = format!("{e:#}"), "day failed");
                        report.incomplete.push(format!("{name} {day}: {e:#}"));
                        if e.downcast_ref::<Unreachable>().is_some() {
                            report.aborted = Some(format!("{e:#}"));
                            aborted = true;
                            break;
                        }
                        if w.retries_used_up() {
                            stalled = Some(e);
                            aborted = true;
                            break;
                        }
                    }
                }
            }
            if !subsets.is_empty() {
                let now = Utc::now();
                match derive_set_day(&subsets, &db.subset_rows(set, day)?) {
                    SetDay::Complete {
                        records,
                        skipped,
                        as_of,
                    } => {
                        write_or_stop!(w.put_harvest(
                            db,
                            Slot::Set(set),
                            day,
                            records as usize,
                            skipped as usize,
                            Some(as_of),
                            None,
                            now,
                        ));
                        report.completed.push((set.clone(), day));
                    }
                    SetDay::Incomplete {
                        records,
                        skipped,
                        error,
                    } => write_or_stop!(w.put_harvest(
                        db,
                        Slot::Set(set),
                        day,
                        records as usize,
                        skipped as usize,
                        None,
                        Some(&error),
                        now,
                    )),
                }
            }
            if aborted {
                stopped_at = Some(day);
                break 'days;
            }
            let state = day_state(db.harvest_row(set, day)?.as_ref(), plan.refresh_days);
            if state == DayState::Unrefreshed && (today - day).num_days() >= plan.refresh_days {
                report.stale.push((set.clone(), day));
            }
        }
    }
    if let Some(stop) = stopped_at {
        // The stop day is included: its other sets, and a set whose ListSets
        // request failed, have no row yet. A set whose whole-set first page
        // ended the run already has its row, which this leaves as it is.
        let written = w.record_not_attempted(
            db,
            &plan.sets,
            &days_newest_first(from, stop),
            &format!("not attempted: run stopped at {stop}"),
            Utc::now(),
        );
        // A stalled run fails with the write that stopped it.
        match (written, &stalled) {
            (Err(e), Some(_)) => {
                error!(
                    error = format!("{e:#}"),
                    "could not record the days not attempted"
                )
            }
            (r, _) => r?,
        }
    }
    if let Some(e) = stalled {
        return Err(e.context("stopped early: a write used up its retries"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_forms() {
        assert_eq!(parse_retry_after("120"), Some(Duration::from_secs(120)));
        assert_eq!(parse_retry_after(" 5 "), Some(Duration::from_secs(5)));
        // A date in the past means retry now.
        assert_eq!(
            parse_retry_after("Wed, 21 Oct 2015 07:28:00 GMT"),
            Some(Duration::ZERO)
        );
        let future = httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(300));
        let d = parse_retry_after(&future).unwrap();
        assert!(
            d > Duration::from_secs(290) && d <= Duration::from_secs(300),
            "{d:?}"
        );
        assert_eq!(parse_retry_after("soon"), None);
    }

    /// A direct harvest whose `harvests` row cannot be committed fails the
    /// day and leaves no row. Before the row was written in an explicit
    /// transaction, the failed commit was dropped and the day passed.
    #[test]
    fn a_harvest_row_that_cannot_be_committed_fails_the_day() {
        use std::io::{BufRead, BufReader, Write};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/oai", listener.local_addr().unwrap());
        let stamp = Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <OAI-PMH xmlns=\"http://www.openarchives.org/OAI/2.0/\">\
             <responseDate>{stamp}</responseDate>\
             <request verb=\"ListRecords\">x</request>\
             <error code=\"noRecordsMatch\">none</error></OAI-PMH>"
        );
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            loop {
                let mut h = String::new();
                reader.read_line(&mut h).unwrap();
                if h == "\r\n" || h.is_empty() {
                    break;
                }
            }
            write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: text/xml\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });

        let mut db = Db::open_in_memory().unwrap();
        // Refuse the commit of any transaction that wrote to `harvests`.
        let touched = Arc::new(AtomicBool::new(false));
        let t = touched.clone();
        db.conn
            .update_hook(Some(
                move |_: rusqlite::hooks::Action, _: &str, table: &str, _: i64| {
                    if table == "harvests" {
                        t.store(true, Ordering::SeqCst);
                    }
                },
            ))
            .unwrap();
        db.conn
            .commit_hook(Some(move || touched.swap(false, Ordering::SeqCst)))
            .unwrap();
        let day = NaiveDate::from_ymd_opt(2026, 12, 3).unwrap();
        let h = Harvester::new(&url, Duration::ZERO).unwrap();
        let r = h.harvest_day(&mut db, "cs", day, false);
        server.join().unwrap();
        assert!(r.is_err(), "the day passed: {r:?}");
        db.conn.commit_hook(None::<fn() -> bool>).unwrap();
        assert_eq!(db.harvest_row("cs", day).unwrap(), None);
    }
}
