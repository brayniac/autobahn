//! Daily arXiv ingest from RSS 2.0 (`rss.arxiv.org`) with batched Atom API
//! (`export.arxiv.org/api/query`) enrichment.

use anyhow::{Context, Result, bail};
use chrono::{DateTime, NaiveDate, Utc};
use reqwest::Url;
use std::collections::{HashMap, HashSet};
use std::thread::sleep;
use std::time::Duration;
use tracing::{error, info, warn};

use crate::atom;
use crate::db::{Db, PaperUpsert, Slot};
use crate::fetch_write::FetchWriter;
use crate::harvest::{DEFAULT_MAX_WAIT, DEFAULT_REFRESH_DAYS, Unreachable, parse_retry_after};
use crate::plan::{DayState, day_state};
use crate::rss::{self, AnnounceType};
use crate::write::{Counts, Target};

pub const DEFAULT_RSS_BASE_URL: &str = "https://rss.arxiv.org/rss";
pub const DEFAULT_ATOM_BASE_URL: &str = "https://export.arxiv.org/api/query";

/// Default number of arXiv IDs requested per Atom API `id_list` call.
pub const DEFAULT_ATOM_BATCH_SIZE: usize = 75;

/// Minimum pacing delay enforced against arXiv's live Atom API endpoint.
pub const MIN_ATOM_DELAY: Duration = Duration::from_secs(3);

/// HTTP client for fetching arXiv RSS feeds and enriching paper IDs through
/// the Atom API.
pub struct RssFetcher {
    client: reqwest::blocking::Client,
    rss_base_url: String,
    atom_base_url: String,
    /// Minimum pause between Atom API requests and minimum wait before a retry.
    delay: Duration,
    max_retries: u32,
    retry_base: Duration,
    max_wait: Duration,
}

impl RssFetcher {
    pub fn new(rss_base_url: &str, atom_base_url: &str, delay: Duration) -> Result<Self> {
        let client = reqwest::blocking::Client::builder()
            .user_agent(concat!("researcher/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(60))
            .build()?;
        Ok(Self {
            client,
            rss_base_url: rss_base_url.trim_end_matches('/').to_string(),
            atom_base_url: atom_base_url.to_string(),
            delay,
            max_retries: 3,
            retry_base: delay.max(Duration::from_secs(5)),
            max_wait: DEFAULT_MAX_WAIT,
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

    pub fn delay(&self) -> Duration {
        self.delay
    }

    pub fn rss_url_for(&self, set: &str) -> Result<Url> {
        let rss_set = rss_set_spec(set)?;
        Url::parse(&format!("{}/{rss_set}", self.rss_base_url))
            .with_context(|| format!("building RSS URL for set {set:?}"))
    }

    pub fn atom_url_for(&self, ids: &[String]) -> Result<Url> {
        let joined = ids.join(",");
        let max_results = ids.len().to_string();
        Url::parse_with_params(
            &self.atom_base_url,
            [
                ("id_list", joined.as_str()),
                ("max_results", max_results.as_str()),
            ],
        )
        .context("building Atom id_list URL")
    }

    /// GET `url` with retries on 429, 5xx, transport and body-read errors.
    ///
    /// Honours `Retry-After` on 429/5xx, flooring every retry wait at
    /// `self.delay` (never 0 s when `delay` is non-zero) and capping at
    /// `self.max_wait`. Returns [`Unreachable::WaitTooLong`] if `Retry-After`
    /// exceeds `self.max_wait`, [`Unreachable::Refused`] on 401/403/404, and
    /// [`Unreachable::Exhausted`] once retries run out.
    ///
    /// HTTP 400 is returned as a non-retryable error carrying any arXiv RSS or
    /// Atom XML error message found in the response body.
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
                    if let Err(rss::ParseError::FeedError(msg)) = rss::parse_feed(&body) {
                        bail!("HTTP {status} from {final_url}: {msg}");
                    }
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
            warn!(attempt, error = %last, wait_ms = wait.as_millis() as u64, "retrying");
            sleep(wait);
        }
    }
}

/// Convert a configured `--set` value into the path segment accepted by
/// `https://rss.arxiv.org/rss/<segment>`.
///
/// Native RSS specs (`cs`, `stat`, `cs.DC`, `cs+stat`, `astro-ph`) pass
/// through unchanged. OAI-PMH colon specs are translated to RSS syntax
/// (`cs:cs:DC` -> `cs.DC`, `cs:cs` -> `cs`, `physics:astro-ph` -> `astro-ph`,
/// `physics:astro-ph:CO` -> `astro-ph.CO`). Note that `physics` in RSS selects
/// the `physics.*` archive only, not the full OAI-PMH physics group.
pub fn rss_set_spec(set: &str) -> Result<String> {
    let trimmed = set.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(char::is_whitespace)
        || trimmed.contains(['/', '?', '#'])
    {
        bail!("invalid RSS set {set:?}");
    }
    if !trimmed.contains(':') {
        return Ok(trimmed.to_string());
    }
    let parts: Vec<&str> = trimmed.split(':').collect();
    if parts.iter().any(|p| p.is_empty()) {
        bail!("invalid RSS set {set:?}");
    }
    match parts.as_slice() {
        [_, archive] => Ok((*archive).to_string()),
        [_, archive, category] => Ok(format!("{archive}.{category}")),
        _ => bail!("invalid RSS set {set:?}"),
    }
}

pub struct RssFetchPlan {
    pub sets: Vec<String>,
    /// Number of IDs per Atom API `id_list` request (`1..=100`).
    pub atom_batch_size: usize,
    /// Record a set's day complete even if some RSS items failed to parse.
    pub accept_skipped: bool,
    /// Where the run writes: through `serve`, or directly.
    pub writes: Target,
}

#[derive(Debug, Default)]
pub struct RssFetchReport {
    /// Total parsed RSS items summed across sets before deduplication.
    pub rss_items: usize,
    /// Unique papers persisted after deduplicating across sets.
    pub unique_papers: usize,
    /// Unique papers enriched from the Atom API.
    pub enriched: usize,
    /// Unique papers persisted from RSS-only metadata because Atom failed or
    /// omitted them.
    pub fallback: usize,
    /// Malformed RSS items skipped across all sets.
    pub skipped: usize,
    /// Atom API batch requests sent.
    pub atom_batches: usize,
    /// Atom API batch requests that failed or returned an unparseable response.
    pub atom_failed_batches: usize,
    /// `"<set>: <reason>"` for each set whose RSS fetch or parse failed.
    pub failed_sets: Vec<String>,
    /// How the run's writes went.
    pub writes: Counts,
}

struct SetFetch {
    set: String,
    announce_day: NaiveDate,
    pub_date: Option<DateTime<Utc>>,
    last_build_date: Option<DateTime<Utc>>,
    item_ids: Vec<String>,
    skipped: usize,
}

struct DedupItem {
    item: rss::Item,
    announce_day: NaiveDate,
    feed_pub_date: Option<DateTime<Utc>>,
}

/// Fetch arXiv RSS feeds for every configured set, deduplicate paper IDs,
/// enrich them in batches via the Atom API, persist non-destructively to
/// SQLite, and record the per-set outcome in `harvests`.
///
/// If Atom enrichment fails or times out, papers are still persisted from
/// their RSS metadata (with a warning) so daily judging continues to run.
/// Existing `DayState::Final` rows in `harvests` (for example from an earlier
/// OAI-PMH harvest) are never downgraded.
pub fn run_rss_fetch(
    db: &mut Db,
    fetcher: &RssFetcher,
    plan: &RssFetchPlan,
    now: DateTime<Utc>,
) -> Result<RssFetchReport> {
    if plan.sets.is_empty() {
        bail!("at least one --set is required for RSS fetch");
    }
    if plan.atom_batch_size == 0 || plan.atom_batch_size > 100 {
        bail!(
            "--atom-batch-size must be between 1 and 100, got {}",
            plan.atom_batch_size
        );
    }

    let mut w = FetchWriter::new(plan.writes.clone());
    let r = rss_fetch_to(db, &mut w, fetcher, plan, now);
    w.log_counts_on_error(r)
}

/// [`run_rss_fetch`] after its checks, writing with `w`.
fn rss_fetch_to(
    db: &mut Db,
    w: &mut FetchWriter,
    fetcher: &RssFetcher,
    plan: &RssFetchPlan,
    now: DateTime<Utc>,
) -> Result<RssFetchReport> {
    let mut report = RssFetchReport::default();
    let mut set_fetches: Vec<SetFetch> = Vec::new();
    let mut order: Vec<String> = Vec::new();
    let mut dedup: HashMap<String, DedupItem> = HashMap::new();

    for set in &plan.sets {
        let fetched = fetcher.rss_url_for(set).and_then(|url| {
            let body = fetcher.get(&url)?;
            rss::parse_feed(&body).with_context(|| format!("parsing RSS feed for set {set:?}"))
        });
        let feed = match fetched {
            Ok(f) => f,
            Err(e) => {
                let msg = format!("{e:#}");
                error!(set, error = %msg, "RSS fetch failed");
                report.failed_sets.push(format!("{set}: {msg}"));
                record_rss_harvest(db, w, set, now.date_naive(), 0, 0, None, Some(&msg), now)?;
                continue;
            }
        };

        let announce_day = feed
            .pub_date
            .or(feed.last_build_date)
            .unwrap_or(now)
            .date_naive();
        for err in &feed.skipped {
            warn!(set, error = %err, "RSS item skipped");
        }
        report.rss_items += feed.items.len();
        report.skipped += feed.skipped.len();
        info!(
            set,
            %announce_day,
            items = feed.items.len(),
            skipped = feed.skipped.len(),
            "RSS feed fetched"
        );

        let mut item_ids = Vec::with_capacity(feed.items.len());
        for item in feed.items {
            item_ids.push(item.id.clone());
            let item_day = item
                .pub_date
                .or(feed.pub_date)
                .or(feed.last_build_date)
                .unwrap_or(now)
                .date_naive();
            if let Some(existing) = dedup.get_mut(&item.id) {
                merge_rss_item(&mut existing.item, item);
                existing.announce_day = existing.announce_day.max(item_day);
                if existing.feed_pub_date.is_none() {
                    existing.feed_pub_date = feed.pub_date;
                }
            } else {
                order.push(item.id.clone());
                dedup.insert(
                    item.id.clone(),
                    DedupItem {
                        item,
                        announce_day: item_day,
                        feed_pub_date: feed.pub_date,
                    },
                );
            }
        }

        set_fetches.push(SetFetch {
            set: set.clone(),
            announce_day,
            pub_date: feed.pub_date,
            last_build_date: feed.last_build_date,
            item_ids,
            skipped: feed.skipped.len(),
        });
    }

    // Enrich deduplicated IDs in batches via Atom API.
    let mut atom_by_id: HashMap<String, atom::Entry> = HashMap::new();
    for (idx, chunk) in order.chunks(plan.atom_batch_size).enumerate() {
        if idx > 0 {
            sleep(fetcher.delay());
        }
        report.atom_batches += 1;
        let ids: Vec<String> = chunk.to_vec();
        let batch_result = fetcher.atom_url_for(&ids).and_then(|url| {
            let body = fetcher.get(&url)?;
            atom::parse_feed(&body).context("parsing Atom enrichment response")
        });
        match batch_result {
            Ok(feed) => {
                for err in &feed.skipped {
                    warn!(batch = idx + 1, error = %err, "Atom entry skipped");
                }
                info!(
                    batch = idx + 1,
                    requested = chunk.len(),
                    returned = feed.entries.len(),
                    "Atom enrichment batch fetched"
                );
                for entry in feed.entries {
                    atom_by_id.insert(entry.id.clone(), entry);
                }
            }
            Err(e) => {
                report.atom_failed_batches += 1;
                warn!(
                    batch = idx + 1,
                    requested = chunk.len(),
                    error = format!("{e:#}"),
                    "Atom enrichment batch failed; falling back to RSS metadata"
                );
                if e.downcast_ref::<Unreachable>().is_some() {
                    let remaining = order.len().saturating_sub((idx + 1) * plan.atom_batch_size);
                    if remaining > 0 {
                        warn!(
                            remaining,
                            "Atom API unreachable; skipping further Atom requests and persisting remaining papers from RSS metadata"
                        );
                    }
                    break;
                }
            }
        }
    }

    // Build non-destructive PaperUpsert rows and persist them: in requests of
    // at most 1,000 papers or 1 MiB, unless `RESEARCHER_WRITES=direct` is set.
    let mut upserts = Vec::with_capacity(order.len());
    let mut fallback_ids: HashSet<String> = HashSet::new();
    for id in &order {
        let d = &dedup[id];
        if let Some(entry) = atom_by_id.get(id) {
            report.enriched += 1;
            upserts.push(PaperUpsert {
                id: entry.id.clone(),
                datestamp: entry.datestamp.max(d.announce_day),
                submitted: Some(entry.submitted),
                submitted_is_fallback: false,
                latest_version: entry
                    .latest_version
                    .clone()
                    .or_else(|| d.item.version.clone()),
                latest_posted: Some(entry.latest_posted),
                categories: entry.categories.clone(),
                title: entry.title.clone(),
                authors: entry.authors.clone(),
                abstract_text: entry.abstract_text.clone(),
                comments: entry.comments.clone(),
                license: d.item.license.clone(),
            });
        } else {
            report.fallback += 1;
            fallback_ids.insert(id.clone());
            let fallback_submitted = match (&d.item.announce_type, d.item.version.as_deref()) {
                (Some(AnnounceType::New), _) | (Some(AnnounceType::Cross), Some("v1")) => {
                    Some(d.item.pub_date.or(d.feed_pub_date).unwrap_or(now))
                }
                _ => None,
            };
            upserts.push(PaperUpsert {
                id: d.item.id.clone(),
                datestamp: d.announce_day,
                submitted: fallback_submitted,
                submitted_is_fallback: true,
                latest_version: d.item.version.clone(),
                latest_posted: None,
                categories: d.item.categories.clone(),
                title: d.item.title.clone(),
                authors: d.item.authors.clone(),
                abstract_text: d.item.abstract_text.clone(),
                comments: None,
                license: d.item.license.clone(),
            });
        }
    }

    // Every paper is stored before any set's row says its day is done.
    if !upserts.is_empty() {
        w.upsert_papers(db, &upserts, now)?;
    }
    report.unique_papers = upserts.len();

    // Update harvests rows per set without downgrading any Final OAI-PMH row.
    for sf in &set_fetches {
        let set_fallback = sf
            .item_ids
            .iter()
            .filter(|id| fallback_ids.contains(*id))
            .count();
        let skipped_blocks = sf.skipped > 0 && !plan.accept_skipped;
        if !skipped_blocks && set_fallback == 0 {
            let as_of = sf.last_build_date.or(sf.pub_date).unwrap_or(now);
            record_rss_harvest(
                db,
                w,
                &sf.set,
                sf.announce_day,
                sf.item_ids.len(),
                sf.skipped,
                Some(as_of),
                None,
                now,
            )?;
        } else {
            let mut reasons = Vec::new();
            if skipped_blocks {
                reasons.push(format!("{} RSS items skipped", sf.skipped));
            }
            if set_fallback > 0 {
                reasons.push(format!(
                    "Atom enrichment unavailable for {set_fallback} paper(s); stored RSS metadata only"
                ));
            }
            let msg = reasons.join("; ");
            record_rss_harvest(
                db,
                w,
                &sf.set,
                sf.announce_day,
                sf.item_ids.len(),
                sf.skipped,
                None,
                Some(&msg),
                now,
            )?;
        }
    }

    report.writes = w.counts();
    Ok(report)
}

#[allow(clippy::too_many_arguments)]
fn record_rss_harvest(
    db: &Db,
    w: &mut FetchWriter,
    set: &str,
    day: NaiveDate,
    records: usize,
    skipped: usize,
    as_of: Option<DateTime<Utc>>,
    error: Option<&str>,
    now: DateTime<Utc>,
) -> Result<()> {
    let existing = db.harvest_row(set, day)?;
    if day_state(existing.as_ref(), DEFAULT_REFRESH_DAYS) == DayState::Final {
        return Ok(());
    }
    w.put_harvest(db, Slot::Set(set), day, records, skipped, as_of, error, now)
}

fn merge_rss_item(target: &mut rss::Item, other: rss::Item) {
    if target.version.is_none() {
        target.version = other.version;
    }
    if target.license.is_none() {
        target.license = other.license;
    }
    if target.pub_date.is_none() {
        target.pub_date = other.pub_date;
    }
    if !matches!(target.announce_type, Some(AnnounceType::New))
        && matches!(other.announce_type, Some(AnnounceType::New))
    {
        target.announce_type = Some(AnnounceType::New);
    } else if target.announce_type.is_none() {
        target.announce_type = other.announce_type;
    }
    for cat in other.categories {
        if !target.categories.iter().any(|c| c == &cat) {
            target.categories.push(cat);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rss_set_spec_accepts_native_and_translates_oai_colon_specs() {
        assert_eq!(rss_set_spec("cs").unwrap(), "cs");
        assert_eq!(rss_set_spec("stat").unwrap(), "stat");
        assert_eq!(rss_set_spec("cs.DC").unwrap(), "cs.DC");
        assert_eq!(rss_set_spec("cs+stat").unwrap(), "cs+stat");
        assert_eq!(rss_set_spec("cs:cs").unwrap(), "cs");
        assert_eq!(rss_set_spec("cs:cs:DC").unwrap(), "cs.DC");
        assert_eq!(rss_set_spec("physics:astro-ph").unwrap(), "astro-ph");
        assert_eq!(rss_set_spec("physics:astro-ph:CO").unwrap(), "astro-ph.CO");
        for bad in ["", "  ", "cs/dc", "cs?a=1", "cs#x", "cs:", ":cs", "a:b:c:d"] {
            assert!(rss_set_spec(bad).is_err(), "accepted {bad:?}");
        }
    }
}
