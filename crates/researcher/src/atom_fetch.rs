//! Date-window arXiv harvesting over the Atom 1.0 API
//! (`https://export.arxiv.org/api/query`), used both directly (`--source atom`)
//! and as an automatic fallback when OAI-PMH aborts with [`Unreachable`].

use anyhow::{Context, Result, bail};
use chrono::{NaiveDate, Utc};
use reqwest::Url;
use std::collections::BTreeSet;
use std::thread::sleep;
use std::time::Duration;
use tracing::{error, info, warn};

use crate::atom::{self, date_window_query};
use crate::db::{Db, PaperUpsert, Slot};
use crate::fetch_write::FetchWriter;
use crate::harvest::{
    DEFAULT_MAX_WAIT, DayResult, FetchPlan, FetchReport, Harvester, Unreachable, parse_retry_after,
    run_fetch_to,
};
use crate::plan::{DayState, day_state, days_newest_first, fetch_from};
use crate::write::{Counts, Target};

/// Default number of entries requested per Atom API date-window page.
pub const DEFAULT_ATOM_PAGE_SIZE: usize = 500;

/// Default maximum `opensearch:totalResults` fetched from one time window
/// before splitting the day into narrower minute sub-windows (safely under
/// arXiv's 30,000 pagination offset cap).
pub const DEFAULT_MAX_WINDOW_RESULTS: u64 = 10_000;

/// Full UTC day minute bounds (`00:00` through `23:59` inclusive).
const DAY_START_MINUTE: u16 = 0;
const DAY_END_MINUTE: u16 = 1439;

/// HTTP client for paced date-window harvesting over arXiv's Atom API.
pub struct AtomHarvester {
    client: reqwest::blocking::Client,
    base_url: String,
    /// Minimum pause between requests and minimum wait before a retry.
    delay: Duration,
    max_retries: u32,
    retry_base: Duration,
    max_wait: Duration,
    page_size: usize,
    max_window_results: u64,
}

impl AtomHarvester {
    pub fn new(base_url: &str, delay: Duration) -> Result<Self> {
        let client = reqwest::blocking::Client::builder()
            .user_agent(concat!("researcher/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(120))
            .build()?;
        Ok(Self {
            client,
            base_url: base_url.to_string(),
            delay,
            max_retries: 5,
            retry_base: delay.max(Duration::from_secs(5)),
            max_wait: DEFAULT_MAX_WAIT,
            page_size: DEFAULT_ATOM_PAGE_SIZE,
            max_window_results: DEFAULT_MAX_WINDOW_RESULTS,
        })
    }

    pub fn with_max_retries(mut self, max_retries: u32) -> Self {
        self.max_retries = max_retries;
        self
    }

    pub fn with_retry_base(mut self, retry_base: Duration) -> Self {
        self.retry_base = retry_base;
        self
    }

    pub fn with_max_wait(mut self, max_wait: Duration) -> Self {
        self.max_wait = max_wait;
        self
    }

    pub fn with_page_size(mut self, page_size: usize) -> Self {
        self.page_size = page_size.max(1);
        self
    }

    pub fn with_max_window_results(mut self, max_window_results: u64) -> Self {
        self.max_window_results = max_window_results.max(1);
        self
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn delay(&self) -> Duration {
        self.delay
    }

    pub fn page_url(&self, search_query: &str, start: u64, max_results: usize) -> Result<Url> {
        Url::parse_with_params(
            &self.base_url,
            [
                ("search_query", search_query),
                ("start", &start.to_string()),
                ("max_results", &max_results.to_string()),
                ("sortBy", "submittedDate"),
                ("sortOrder", "ascending"),
            ],
        )
        .context("building Atom date-window URL")
    }

    /// Harvest every paper submitted on UTC `day` in `set`, paginating until
    /// `start + returned >= totalResults` (splitting the day into narrower
    /// minute sub-windows if `totalResults` exceeds `max_window_results`),
    /// persisting each page non-destructively to SQLite, and updating the
    /// `harvests` row for `(set, day)` after the day's pages. This writes
    /// directly; [`run_atom_fetch`] writes through its plan's target.
    pub fn harvest_day(
        &self,
        db: &mut Db,
        set: &str,
        day: NaiveDate,
        accept_skipped: bool,
    ) -> Result<DayResult> {
        let mut sent = false;
        let mut w = FetchWriter::new(Target::Direct);
        self.harvest_day_paced(db, &mut w, set, day, accept_skipped, &mut sent)
    }

    fn harvest_day_paced(
        &self,
        db: &mut Db,
        w: &mut FetchWriter,
        set: &str,
        day: NaiveDate,
        accept_skipped: bool,
        sent: &mut bool,
    ) -> Result<DayResult> {
        let mut result = DayResult::default();
        let outcome = self.harvest_window(
            db,
            w,
            set,
            day,
            DAY_START_MINUTE,
            DAY_END_MINUTE,
            sent,
            &mut result,
        );
        let now = Utc::now();
        let (records, skipped) = (result.records, result.skipped);
        match outcome {
            Ok(()) if skipped == 0 || accept_skipped => {
                let as_of = result.as_of.unwrap_or(now);
                w.put_harvest(
                    db,
                    Slot::Set(set),
                    day,
                    records,
                    skipped,
                    Some(as_of),
                    None,
                    now,
                )?;
                result.complete = true;
                Ok(result)
            }
            Ok(()) => {
                let msg = format!("{skipped} records skipped");
                w.put_harvest(
                    db,
                    Slot::Set(set),
                    day,
                    records,
                    skipped,
                    None,
                    Some(&msg),
                    now,
                )?;
                Ok(result)
            }
            Err(e) => {
                let msg = format!("{e:#}");
                if let Err(db_err) = w.put_harvest(
                    db,
                    Slot::Set(set),
                    day,
                    records,
                    skipped,
                    None,
                    Some(&msg),
                    now,
                ) {
                    error!(
                        set,
                        %day,
                        error = format!("{db_err:#}"),
                        "could not record incomplete Atom day"
                    );
                }
                Err(e)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn harvest_window(
        &self,
        db: &mut Db,
        w: &mut FetchWriter,
        set: &str,
        day: NaiveDate,
        start_minute: u16,
        end_minute: u16,
        sent: &mut bool,
        result: &mut DayResult,
    ) -> Result<()> {
        let query = date_window_query(set, day, start_minute, end_minute)?;
        let mut start: u64 = 0;
        loop {
            if *sent {
                sleep(self.delay);
            }
            *sent = true;
            let url = self.page_url(&query, start, self.page_size)?;
            let body = self.get(&url)?;
            let feed = atom::parse_feed(&body).with_context(|| {
                format!("parsing Atom response for {set} {day} (start={start})")
            })?;
            result.pages += 1;

            if start == 0
                && let Some(total) = feed.total_results
                && total > self.max_window_results
            {
                if start_minute < end_minute {
                    let mid = start_minute + (end_minute - start_minute) / 2;
                    info!(
                        set,
                        %day,
                        start_minute,
                        end_minute,
                        total,
                        limit = self.max_window_results,
                        "Atom window exceeds pagination limit; splitting day window"
                    );
                    self.harvest_window(db, w, set, day, start_minute, mid, sent, result)?;
                    self.harvest_window(db, w, set, day, mid + 1, end_minute, sent, result)?;
                    return Ok(());
                }
                bail!(
                    "Atom window {day} {:02}:{:02} returned {total} results, exceeding pagination limit {}",
                    start_minute / 60,
                    start_minute % 60,
                    self.max_window_results
                );
            }

            if let Some(updated) = feed.updated {
                result.as_of = Some(result.as_of.map_or(updated, |t| t.min(updated)));
            }
            for err in &feed.skipped {
                warn!(set, %day, start, error = %err, "Atom entry skipped");
            }
            let returned = feed.entries.len();
            let skipped = feed.skipped.len();
            let page_items = returned + skipped;
            result.skipped += skipped;
            result.records += returned;

            if !feed.entries.is_empty() {
                let upserts: Vec<PaperUpsert> =
                    feed.entries.into_iter().map(entry_to_upsert).collect();
                w.upsert_papers(db, &upserts, Utc::now())?;
            }
            info!(
                set,
                %day,
                start,
                records = returned,
                total = feed.total_results,
                "Atom page stored"
            );

            start += page_items as u64;
            match feed.total_results {
                Some(total) => {
                    if start >= total {
                        return Ok(());
                    }
                    if page_items == 0 {
                        bail!(
                            "Atom API returned 0 entries at start={start} with totalResults={total}"
                        );
                    }
                }
                None => {
                    if page_items < self.page_size {
                        return Ok(());
                    }
                }
            }
        }
    }

    /// GET `url` with retries on 429, 5xx, transport, and body-read errors.
    ///
    /// Honours `Retry-After` (delay-seconds or HTTP-date), flooring every retry
    /// wait at `self.delay` so `Retry-After: 0` or a past HTTP-date never fires
    /// an immediate unpaced retry, and capping at `self.max_wait`. Fails with
    /// [`Unreachable`] when retries run out, `Retry-After` exceeds
    /// `self.max_wait`, or the server answers 401, 403, or 404.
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
                Ok(resp) => {
                    let status = resp.status();
                    let final_url = resp.url().to_string();
                    let body = resp.text().unwrap_or_default();
                    if let Err(atom::ParseError::Api { message }) = atom::parse_feed(&body) {
                        bail!("HTTP {status} from {final_url}: {message}");
                    }
                    bail!("HTTP {status} from {final_url}");
                }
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
            warn!(
                attempt,
                error = %last,
                wait_ms = wait.as_millis() as u64,
                "retrying Atom request"
            );
            sleep(wait);
        }
    }
}

fn entry_to_upsert(entry: atom::Entry) -> PaperUpsert {
    PaperUpsert {
        id: entry.id,
        datestamp: entry.datestamp,
        submitted: Some(entry.submitted),
        submitted_is_fallback: false,
        latest_version: entry.latest_version,
        latest_posted: Some(entry.latest_posted),
        categories: entry.categories,
        title: entry.title,
        authors: entry.authors,
        abstract_text: entry.abstract_text,
        comments: entry.comments,
        // Atom entries carry no license; Db::upsert_papers uses COALESCE so an
        // existing license from OAI-PMH or RSS is preserved.
        license: None,
    }
}

pub struct AtomFetchPlan {
    pub sets: Vec<String>,
    /// `None`: use [`fetch_from`].
    pub from: Option<NaiveDate>,
    pub until: NaiveDate,
    pub refresh_days: i64,
    pub accept_skipped: bool,
    /// `(set, day)` pairs already completed earlier in the same run (for
    /// example by OAI-PMH before it became unreachable) and therefore skipped
    /// even when younger than `refresh_days`.
    pub skip_days: BTreeSet<(String, NaiveDate)>,
    /// Where the run writes: through `serve`, or directly.
    pub writes: Target,
}

#[derive(Debug, Default)]
pub struct AtomFetchReport {
    pub from: Option<NaiveDate>,
    pub records: usize,
    pub pages: usize,
    pub days_attempted: usize,
    /// `"<set> <day>: <reason>"` for each set-day left incomplete.
    pub incomplete: Vec<String>,
    /// Days completed in this run that are at least `refresh_days` old but
    /// still unrefreshed according to the feed's `updated` timestamp.
    pub stale: Vec<(String, NaiveDate)>,
    /// Set when the Atom run ended early because the endpoint was unreachable.
    pub aborted: Option<String>,
    /// How the run's writes went.
    pub writes: Counts,
}

/// Harvest every set-day in `plan` that still needs harvesting over arXiv's
/// Atom API (`export.arxiv.org/api/query`), walking newest-first from
/// `plan.until` back to `from`.
///
/// Already-`Final` days in `harvests` and any `(set, day)` in `plan.skip_days`
/// are skipped without sending a request. A day that fails is recorded as
/// incomplete and the run moves on, except on [`Unreachable`], which aborts
/// the run and records remaining older set-days with
/// [`Db::record_not_attempted`]. A write that used up its retries ends the
/// walk in the same way, and the run then fails, as in
/// [`crate::harvest::run_fetch`].
pub fn run_atom_fetch(
    db: &mut Db,
    harvester: &AtomHarvester,
    plan: &AtomFetchPlan,
    today: NaiveDate,
) -> Result<AtomFetchReport> {
    let mut w = FetchWriter::new(plan.writes.clone());
    let r = run_atom_fetch_to(db, &mut w, harvester, plan, today);
    w.log_counts_on_error(r)
}

/// [`run_atom_fetch`], writing with `w` in place of a writer for
/// `plan.writes`. The report's counts are `w`'s.
pub fn run_atom_fetch_to(
    db: &mut Db,
    w: &mut FetchWriter,
    harvester: &AtomHarvester,
    plan: &AtomFetchPlan,
    today: NaiveDate,
) -> Result<AtomFetchReport> {
    if plan.sets.is_empty() {
        bail!("at least one --set is required for Atom fetch");
    }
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
    let mut report = AtomFetchReport {
        from: Some(from),
        ..Default::default()
    };
    let mut sent = false;
    let mut stopped_at: Option<NaiveDate> = None;
    // As in the OAI-PMH walk: a write that used up its retries stops it.
    let mut stalled: Option<anyhow::Error> = None;

    'days: for day in days_newest_first(from, plan.until) {
        for set in &plan.sets {
            if plan.skip_days.contains(&(set.clone(), day)) {
                continue;
            }
            let row = db.harvest_row(set, day)?;
            if !day_state(row.as_ref(), plan.refresh_days).needs_harvest() {
                continue;
            }
            report.days_attempted += 1;
            match harvester.harvest_day_paced(db, w, set, day, plan.accept_skipped, &mut sent) {
                Ok(r) => {
                    info!(
                        set,
                        %day,
                        records = r.records,
                        pages = r.pages,
                        skipped = r.skipped,
                        "Atom day harvested"
                    );
                    report.records += r.records;
                    report.pages += r.pages;
                    if !r.complete {
                        report
                            .incomplete
                            .push(format!("{set} {day}: {} records skipped", r.skipped));
                    } else {
                        let state =
                            day_state(db.harvest_row(set, day)?.as_ref(), plan.refresh_days);
                        if state == DayState::Unrefreshed
                            && (today - day).num_days() >= plan.refresh_days
                        {
                            report.stale.push((set.clone(), day));
                        }
                    }
                }
                Err(e) => {
                    error!(set, %day, error = format!("{e:#}"), "Atom day failed");
                    report.incomplete.push(format!("{set} {day}: {e:#}"));
                    if e.downcast_ref::<Unreachable>().is_some() {
                        report.aborted = Some(format!("{e:#}"));
                        stopped_at = Some(day);
                        break 'days;
                    }
                    if w.retries_used_up() {
                        stalled = Some(e);
                        stopped_at = Some(day);
                        break 'days;
                    }
                }
            }
        }
    }

    if let Some(stop) = stopped_at {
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

    report.writes = w.counts();
    Ok(report)
}

/// Combined outcome of an OAI-PMH fetch with optional automatic Atom fallback.
#[derive(Debug, Default)]
pub struct FallbackFetchReport {
    pub oai: FetchReport,
    /// Present when OAI-PMH aborted with [`Unreachable`] and Atom fallback ran.
    pub atom: Option<AtomFetchReport>,
    /// The writes of both, made with one writer, so a `serve` that cannot
    /// take them is warned about once.
    pub writes: Counts,
}

impl FallbackFetchReport {
    /// Final abort reason, if the run still ended early after any fallback.
    pub fn effective_aborted(&self) -> Option<&str> {
        match &self.atom {
            Some(a) => a.aborted.as_deref(),
            None => self.oai.aborted.as_deref(),
        }
    }

    /// Remaining incomplete set-days after any fallback ran.
    pub fn effective_incomplete(&self) -> &[String] {
        match &self.atom {
            Some(a) => &a.incomplete,
            None => &self.oai.incomplete,
        }
    }
}

/// Run an OAI-PMH date-range harvest, automatically falling back to Atom API
/// date-window backfill for the remaining unharvested set-days if OAI-PMH
/// aborts with [`Unreachable`] and `atom` is `Some`.
pub fn run_fetch_with_atom_fallback(
    db: &mut Db,
    oai: &Harvester,
    atom: Option<&AtomHarvester>,
    plan: &FetchPlan,
    today: NaiveDate,
) -> Result<FallbackFetchReport> {
    let mut w = FetchWriter::new(plan.writes.clone());
    let r = fallback_to(db, &mut w, oai, atom, plan, today);
    w.log_counts_on_error(r)
}

/// [`run_fetch_with_atom_fallback`], writing with `w`.
fn fallback_to(
    db: &mut Db,
    w: &mut FetchWriter,
    oai: &Harvester,
    atom: Option<&AtomHarvester>,
    plan: &FetchPlan,
    today: NaiveDate,
) -> Result<FallbackFetchReport> {
    let oai_report = run_fetch_to(db, w, oai, plan, today)?;
    if let (Some(reason), Some(atom_harvester)) = (oai_report.aborted.as_deref(), atom) {
        warn!(
            error = %reason,
            "OAI-PMH unreachable; falling back to Atom API date-window backfill for remaining set-days"
        );
        let atom_plan = AtomFetchPlan {
            sets: plan.sets.clone(),
            from: oai_report.from,
            until: plan.until,
            refresh_days: plan.refresh_days,
            accept_skipped: plan.accept_skipped,
            skip_days: oai_report.completed.iter().cloned().collect(),
            writes: plan.writes.clone(),
        };
        let atom_report = run_atom_fetch_to(db, w, atom_harvester, &atom_plan, today)?;
        return Ok(FallbackFetchReport {
            oai: oai_report,
            atom: Some(atom_report),
            writes: w.counts(),
        });
    }
    Ok(FallbackFetchReport {
        oai: oai_report,
        atom: None,
        writes: w.counts(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_url_matches_live_probed_encoding() {
        let h = AtomHarvester::new("https://export.arxiv.org/api/query", Duration::ZERO).unwrap();
        let q = date_window_query(
            "cs",
            NaiveDate::from_ymd_opt(2026, 12, 15).unwrap(),
            0,
            1439,
        )
        .unwrap();
        let url = h.page_url(&q, 5, 500).unwrap();
        assert_eq!(
            url.as_str(),
            "https://export.arxiv.org/api/query?search_query=cat%3Acs.*+AND+submittedDate%3A%5B202612150000+TO+202612152359%5D&start=5&max_results=500&sortBy=submittedDate&sortOrder=ascending"
        );
    }
}
