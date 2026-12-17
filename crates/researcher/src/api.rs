//! Read-only versioned JSON API (`/api/v1/*`) for `researcher serve`.
//!
//! Shares structured query, filter, sort, and pagination builders with
//! [`crate::portal`] and [`crate::papers`], keeping the standalone HTML pages
//! and the JSON API on a single data layer. Every JSON response (including
//! errors) carries `"api_version": 1`.

use anyhow::{Context, Result, bail};
use chrono::{SecondsFormat, Utc};
use serde::Serialize;
use std::collections::BTreeSet;

use crate::db::{Db, SCHEMA_VERSION};
use crate::papers::{
    self, MAX_API_PAGE_PAPERS, MAX_SEARCH, PAGE_PAPERS, PapersData, PapersOptions, PapersQuery,
};
use crate::plan::ANNOUNCE_DAYS;
use crate::portal::{
    self, ActivityData, Column, DayData, DayOptions, DayRow, DaysQuery, FeedbackEntry, FlagEntry,
    MAX_WEEKS, NoModel, Order, OutOfRange, OverviewData, OverviewOptions, PAGE_ROWS, Portal,
    ProfileInfo, TaskFilter, UnknownProject, decode, parse_day, parse_exclude_projects,
    sqlite_error_code,
};

/// Current JSON API version included on every `/api/v1/*` response.
pub const API_VERSION: u32 = 1;

/// Capabilities advertised by `GET /api/v1/health` in this release.
pub const CAPABILITIES: &[&str] = &["overview", "day", "papers"];

/// Maximum `page_size` honoured by `GET /api/v1/overview`.
pub const MAX_OVERVIEW_PAGE_SIZE: usize = PAGE_ROWS;

/// A serialized JSON HTTP response ready for `tiny_http`.
#[derive(Debug, Clone)]
pub struct JsonResponse {
    pub status: u16,
    pub body: Vec<u8>,
    /// Set on `503 busy` responses (`Retry-After: 1`).
    pub retry_after: Option<u32>,
}

/// Recognized `/api/v1/*` routes for dispatch, slot-gating, and query deadlines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ApiRoute<'a> {
    Health,
    Overview,
    Day(&'a str),
    Papers,
    Unknown,
}

/// Whether `path` falls under the `/api/v1` namespace.
pub(crate) fn is_api_v1_path(path: &str) -> bool {
    path == "/api/v1" || path.starts_with("/api/v1/")
}

/// Classify a request path inside `/api/v1`, or return `None` if it is outside
/// `/api/v1`.
pub(crate) fn classify(path: &str) -> Option<ApiRoute<'_>> {
    if !is_api_v1_path(path) {
        return None;
    }
    if path == "/api/v1/health" {
        Some(ApiRoute::Health)
    } else if path == "/api/v1/overview" {
        Some(ApiRoute::Overview)
    } else if path == "/api/v1/papers" {
        Some(ApiRoute::Papers)
    } else if let Some(day) = path.strip_prefix("/api/v1/day/") {
        if !day.is_empty() && !day.contains('/') {
            Some(ApiRoute::Day(day))
        } else {
            Some(ApiRoute::Unknown)
        }
    } else {
        Some(ApiRoute::Unknown)
    }
}

/// Standard error envelope returned for every non-2xx `/api/v1/*` response.
#[derive(Debug, Serialize)]
pub struct ErrorResponse {
    pub api_version: u32,
    pub error: ErrorDetail,
}

#[derive(Debug, Serialize)]
pub struct ErrorDetail {
    pub code: &'static str,
    pub message: String,
}

#[derive(Debug, Serialize)]
pub struct HealthResponse {
    pub api_version: u32,
    pub service: &'static str,
    pub version: &'static str,
    pub schema_version: i64,
    pub model: Option<String>,
    pub profiles_count: usize,
    pub profiles_error: Option<String>,
    pub posting_enabled: bool,
    pub post_from: Option<String>,
    pub capabilities: Vec<&'static str>,
}

#[derive(Debug, Serialize)]
pub struct ProfileSummary {
    pub name: String,
    pub project: Option<String>,
    pub title: String,
}

#[derive(Debug, Serialize)]
pub struct PostingInfo {
    pub enabled: bool,
    pub post_from: Option<String>,
    pub rule: String,
}

#[derive(Debug, Serialize)]
pub struct ActivityResponse {
    pub recent_minutes: i64,
    pub recent_judged: i64,
    pub rate_per_min: f64,
    pub latest_judged_at: Option<String>,
    pub remaining_pairs_in_window: i64,
    pub eta_seconds: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct WindowTotalsResponse {
    pub papers: i64,
    pub strong: i64,
    pub weak: i64,
    pub tasks: i64,
}

#[derive(Debug, Serialize)]
pub struct AllTimeTotalsResponse {
    pub papers_stored: i64,
    pub strong: i64,
    pub weak: i64,
    pub tasks: i64,
}

#[derive(Debug, Serialize)]
pub struct OverviewTotals {
    pub days_7: WindowTotalsResponse,
    pub days_30: WindowTotalsResponse,
    pub all_time: AllTimeTotalsResponse,
}

#[derive(Debug, Serialize)]
pub struct WindowInfo {
    pub from: String,
    pub until: String,
    pub weeks: i64,
}

#[derive(Debug, Serialize)]
pub struct DaySummaryResponse {
    pub papers: i64,
    pub judged_pairs: i64,
    pub expected_pairs: i64,
    pub strong: i64,
    pub weak: i64,
    pub harvest_state: &'static str,
    pub harvest_final_days: i64,
    pub harvest_required_days: i64,
}

#[derive(Debug, Serialize)]
pub struct OverviewDay {
    pub day: String,
    #[serde(flatten)]
    pub summary: DaySummaryResponse,
}

#[derive(Debug, Serialize)]
pub struct FeedbackSummary {
    pub answer: String,
    pub source: String,
    pub reason: Option<String>,
    pub answered_at: String,
}

#[derive(Debug, Serialize)]
pub struct FlagRow {
    pub day: String,
    pub paper_id: String,
    pub title: String,
    pub profile: String,
    pub project: Option<String>,
    pub verdict: String,
    pub matches: Vec<String>,
    pub summary: String,
    pub judged_at: String,
    pub task_ref: Option<String>,
    pub task_status: &'static str,
    pub feedback: Option<FeedbackSummary>,
}

#[derive(Debug, Serialize)]
pub struct FlagsResponse {
    pub total_matching: usize,
    pub page: usize,
    pub page_size: usize,
    pub total_pages: usize,
    pub sort: &'static str,
    pub order: &'static str,
    pub items: Vec<FlagRow>,
}

#[derive(Debug, Serialize)]
pub struct OverviewResponse {
    pub api_version: u32,
    pub generated_at: String,
    pub model: String,
    pub profiles: Vec<ProfileSummary>,
    pub posting: PostingInfo,
    pub activity: ActivityResponse,
    pub totals: OverviewTotals,
    pub window: WindowInfo,
    pub days: Vec<OverviewDay>,
    pub flags: FlagsResponse,
}

#[derive(Debug, Serialize)]
pub struct DayGroupResponse {
    pub profile: String,
    pub project: Option<String>,
    pub flags: Vec<FlagRow>,
}

#[derive(Debug, Serialize)]
pub struct DayResponse {
    pub api_version: u32,
    pub day: String,
    pub model: String,
    pub profiles_count: usize,
    pub activity: ActivityResponse,
    pub day_summary: DaySummaryResponse,
    pub groups: Vec<DayGroupResponse>,
}

#[derive(Debug, Serialize)]
pub struct PaperVerdictRow {
    pub profile: String,
    pub project: Option<String>,
    pub verdict: String,
    pub summary: String,
    pub task_ref: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct PaperRow {
    pub id: String,
    pub submitted: String,
    pub submitted_day: String,
    pub title: String,
    pub authors: String,
    pub abstract_text: String,
    pub primary_category: String,
    pub other_categories: Vec<String>,
    pub verdicts: Vec<PaperVerdictRow>,
    pub none_profiles: Vec<String>,
    pub unjudged_profiles: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct PapersResponse {
    pub api_version: u32,
    pub model: String,
    pub profiles: Vec<ProfileSummary>,
    pub categories: Vec<String>,
    pub category_matched: bool,
    pub page: usize,
    pub page_size: usize,
    pub has_more: bool,
    pub items: Vec<PaperRow>,
}

fn json_ok<T: Serialize>(value: &T) -> JsonResponse {
    match serde_json::to_vec(value) {
        Ok(body) => JsonResponse {
            status: 200,
            body,
            retry_after: None,
        },
        Err(e) => error_response(500, "internal", format!("encoding response: {e}"), None),
    }
}

pub fn error_response(
    status: u16,
    code: &'static str,
    message: impl Into<String>,
    retry_after: Option<u32>,
) -> JsonResponse {
    let payload = ErrorResponse {
        api_version: API_VERSION,
        error: ErrorDetail {
            code,
            message: message.into(),
        },
    };
    let body = serde_json::to_vec(&payload).expect("ErrorResponse serialization cannot fail");
    JsonResponse {
        status,
        body,
        retry_after,
    }
}

pub(crate) fn method_not_allowed() -> JsonResponse {
    error_response(405, "method_not_allowed", "only GET is supported", None)
}

pub(crate) fn busy(message: impl Into<String>) -> JsonResponse {
    error_response(503, "busy", message, Some(1))
}

/// Standard `404 not_found` envelope for a missing resource (distinct from
/// [`unknown_route`] for unrecognized `/api/v1/*` paths).
pub fn not_found(message: impl Into<String>) -> JsonResponse {
    error_response(404, "not_found", message, None)
}

/// Standard `404 unknown_route` envelope for an unrecognized `/api/v1/*` path.
pub fn unknown_route(path: &str) -> JsonResponse {
    error_response(
        404,
        "unknown_route",
        format!("unknown API route: {path}"),
        None,
    )
}

fn from_error(default_status: u16, err: anyhow::Error) -> JsonResponse {
    if err.downcast_ref::<NoModel>().is_some() {
        return error_response(503, "no_model", format!("{err:#}"), None);
    }
    if err.downcast_ref::<OutOfRange>().is_some() || err.downcast_ref::<UnknownProject>().is_some()
    {
        return error_response(400, "bad_request", format!("{err:#}"), None);
    }
    if let Some(code) = sqlite_error_code(&err) {
        if code == rusqlite::ErrorCode::OperationInterrupted {
            return error_response(504, "timeout", "query timed out", None);
        }
        if matches!(
            code,
            rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
        ) {
            return busy("database is busy; retry shortly");
        }
    }
    if default_status == 400 {
        error_response(400, "bad_request", format!("{err:#}"), None)
    } else {
        error_response(500, "internal", format!("{err:#}"), None)
    }
}

/// Answer a classified `GET /api/v1/*` request.
pub(crate) fn handle(
    db: &Db,
    portal: &Portal,
    route: ApiRoute<'_>,
    path: &str,
    query: &str,
) -> JsonResponse {
    let now = Utc::now();
    match route {
        ApiRoute::Health => health(portal, query),
        ApiRoute::Overview => match parse_overview_query(query) {
            Err(e) => from_error(400, e),
            Ok(opts) => match portal::overview_data(db, portal, &opts, now) {
                Ok(data) => json_ok(&OverviewResponse::from(data)),
                Err((status, e)) => from_error(status, e),
            },
        },
        ApiRoute::Day(raw_day) => match parse_day_request(raw_day, query) {
            Err(e) => from_error(400, e),
            Ok((day, exclude_projects)) => {
                let opts = DayOptions {
                    exclude_projects,
                    include_details: true,
                };
                match portal::day_data(db, portal, day, &opts, now) {
                    Ok(data) => json_ok(&DayResponse::from(data)),
                    Err(e) => from_error(500, e),
                }
            }
        },
        ApiRoute::Papers => match parse_papers_query(query) {
            Err(e) => from_error(400, e),
            Ok(opts) => match papers::papers_data(db, portal, &opts) {
                Ok(data) => json_ok(&PapersResponse::from(data)),
                Err(e) => from_error(500, e),
            },
        },
        ApiRoute::Unknown => unknown_route(path),
    }
}

fn health(portal: &Portal, query: &str) -> JsonResponse {
    if let Err(e) = parse_health_query(query) {
        return from_error(400, e);
    }
    let (profiles_count, profiles_error) = match portal::load_profiles(&portal.profiles) {
        Ok(loaded) => (loaded.len(), None),
        Err(e) => (0, Some(format!("{e:#}"))),
    };
    json_ok(&HealthResponse {
        api_version: API_VERSION,
        service: "researcher",
        version: env!("CARGO_PKG_VERSION"),
        schema_version: SCHEMA_VERSION,
        model: portal.model.clone(),
        profiles_count,
        profiles_error,
        posting_enabled: portal.post_from.is_some(),
        post_from: portal.post_from.map(|d| d.to_string()),
        capabilities: CAPABILITIES.to_vec(),
    })
}

fn parse_health_query(query: &str) -> Result<()> {
    if let Some(pair) = query.split('&').find(|p| !p.is_empty()) {
        let (k, _) = pair.split_once('=').unwrap_or((pair, ""));
        let k = decode(k)?;
        bail!("unknown parameter {k:?}");
    }
    Ok(())
}

fn parse_day_request(raw_day: &str, query: &str) -> Result<(chrono::NaiveDate, BTreeSet<String>)> {
    let day = parse_day(raw_day)?;
    let mut exclude_projects = BTreeSet::new();
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let k = decode(k)?;
        let v = decode(v)?;
        match k.as_str() {
            "exclude_projects" => parse_exclude_projects(&v, &mut exclude_projects),
            _ => bail!("unknown parameter {k:?}"),
        }
    }
    Ok((day, exclude_projects))
}

fn parse_overview_query(query: &str) -> Result<OverviewOptions> {
    let mut q = DaysQuery::default();
    let mut page_size = PAGE_ROWS;
    let mut exclude_projects = BTreeSet::new();
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let k = decode(k)?;
        let v = decode(v)?;
        let set = (!v.is_empty()).then_some(v.as_str());
        match k.as_str() {
            "weeks" => {
                q.weeks = v
                    .parse()
                    .ok()
                    .filter(|w| *w >= 1)
                    .with_context(|| format!("weeks must be a whole number from 1: {v:?}"))?;
                q.weeks_given = true;
            }
            "until" => q.until = Some(parse_day(&v)?),
            "sort" => {
                q.sort = set
                    .map(|s| {
                        Column::ALL
                            .into_iter()
                            .find(|c| c.name() == s)
                            .with_context(|| {
                                format!(
                                    "sort must be project, verdict, title, submitted or task: {s:?}"
                                )
                            })
                    })
                    .transpose()?
            }
            "order" => {
                q.order = set
                    .map(|s| match s {
                        "asc" => Ok(Order::Asc),
                        "desc" => Ok(Order::Desc),
                        _ => bail!("order must be asc or desc: {s:?}"),
                    })
                    .transpose()?
            }
            "project" => q.project = set.map(str::to_string),
            "verdict" => {
                q.verdict = set
                    .map(|s| match s {
                        "strong" | "weak" => Ok(s.to_string()),
                        _ => bail!("verdict must be strong or weak: {s:?}"),
                    })
                    .transpose()?
            }
            "task" => {
                q.task = set
                    .map(|s| match s {
                        "posted" => Ok(TaskFilter::Posted),
                        "awaiting" => Ok(TaskFilter::Awaiting),
                        "none" => Ok(TaskFilter::None),
                        _ => bail!("task must be posted, awaiting or none: {s:?}"),
                    })
                    .transpose()?
            }
            "q" => {
                if v.len() > MAX_SEARCH {
                    bail!("q must be at most {MAX_SEARCH} bytes");
                }
                q.q = set.map(str::to_string);
            }
            "page" => {
                q.page = set
                    .map(|s| {
                        s.parse()
                            .ok()
                            .filter(|p| *p >= 1)
                            .with_context(|| format!("page must be a whole number from 1: {s:?}"))
                    })
                    .transpose()?
            }
            "page_size" => {
                page_size = v
                    .parse()
                    .ok()
                    .filter(|n| (1..=MAX_OVERVIEW_PAGE_SIZE).contains(n))
                    .with_context(|| {
                        format!("page_size must be a whole number from 1 to {MAX_OVERVIEW_PAGE_SIZE}: {v:?}")
                    })?;
            }
            "exclude_projects" => parse_exclude_projects(&v, &mut exclude_projects),
            _ => bail!("unknown parameter {k:?}"),
        }
    }
    q.weeks = q.weeks.min(MAX_WEEKS);
    Ok(OverviewOptions {
        query: q,
        page_size,
        exclude_projects,
        include_feedback: true,
    })
}

fn parse_papers_query(query: &str) -> Result<PapersOptions> {
    let mut q = PapersQuery::default();
    let mut page_size = PAGE_PAPERS;
    let mut include_categories = true;
    let mut exclude_projects = BTreeSet::new();
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let k = decode(k)?;
        let v = decode(v)?;
        let trimmed = v.trim();
        let set = (!trimmed.is_empty()).then_some(trimmed);
        match k.as_str() {
            "title" | "author" => {
                if trimmed.len() > MAX_SEARCH {
                    bail!("{k} must be at most {MAX_SEARCH} bytes");
                }
                let val = set.map(str::to_string);
                if k == "title" {
                    q.title = val;
                } else {
                    q.author = val;
                }
            }
            "category" => q.category = set.map(str::to_string),
            "since" => q.since = set.map(parse_day).transpose()?,
            "until" => q.until = set.map(parse_day).transpose()?,
            "page" => {
                q.page = set
                    .map(|s| {
                        s.parse()
                            .ok()
                            .filter(|p| *p >= 1)
                            .with_context(|| format!("page must be a whole number from 1: {s:?}"))
                    })
                    .transpose()?
            }
            "page_size" => {
                page_size = trimmed
                    .parse()
                    .ok()
                    .filter(|n| (1..=MAX_API_PAGE_PAPERS).contains(n))
                    .with_context(|| {
                        format!(
                            "page_size must be a whole number from 1 to {MAX_API_PAGE_PAPERS}: {trimmed:?}"
                        )
                    })?;
            }
            "include_categories" => match trimmed {
                "true" => include_categories = true,
                "false" => include_categories = false,
                _ => bail!("include_categories must be true or false: {trimmed:?}"),
            },
            "exclude_projects" => parse_exclude_projects(&v, &mut exclude_projects),
            _ => bail!("unknown parameter {k:?}"),
        }
    }
    Ok(PapersOptions {
        query: q,
        page_size,
        include_categories,
        exclude_projects,
        include_task_refs: true,
    })
}

impl From<ProfileInfo> for ProfileSummary {
    fn from(p: ProfileInfo) -> Self {
        Self {
            name: p.name,
            project: p.project,
            title: p.title,
        }
    }
}

impl From<ActivityData> for ActivityResponse {
    fn from(a: ActivityData) -> Self {
        Self {
            recent_minutes: a.recent_minutes,
            recent_judged: a.recent_judged,
            rate_per_min: a.rate_per_min,
            latest_judged_at: a.latest_judged_at,
            remaining_pairs_in_window: a.remaining_pairs_in_window,
            eta_seconds: a.eta_seconds,
        }
    }
}

impl From<DayRow> for DaySummaryResponse {
    fn from(d: DayRow) -> Self {
        Self {
            papers: d.papers,
            judged_pairs: d.judged_pairs,
            expected_pairs: d.expected_pairs,
            strong: d.strong,
            weak: d.weak,
            harvest_state: d.harvest.state_name(),
            harvest_final_days: d.harvest.final_days(),
            harvest_required_days: ANNOUNCE_DAYS,
        }
    }
}

impl From<FeedbackEntry> for FeedbackSummary {
    fn from(f: FeedbackEntry) -> Self {
        Self {
            answer: f.answer,
            source: f.source,
            reason: f.reason,
            answered_at: f.answered_at,
        }
    }
}

impl From<FlagEntry> for FlagRow {
    fn from(f: FlagEntry) -> Self {
        Self {
            day: f.day.to_string(),
            paper_id: f.paper_id,
            title: f.title,
            profile: f.profile,
            project: f.project,
            verdict: f.verdict,
            matches: f.matches,
            summary: f.summary,
            judged_at: f.judged_at,
            task_ref: f.task_ref,
            task_status: f.task_status.as_str(),
            feedback: f.feedback.map(FeedbackSummary::from),
        }
    }
}

impl From<OverviewData> for OverviewResponse {
    fn from(d: OverviewData) -> Self {
        Self {
            api_version: API_VERSION,
            generated_at: d.generated_at.to_rfc3339_opts(SecondsFormat::Secs, true),
            model: d.model,
            profiles: d.profiles.into_iter().map(ProfileSummary::from).collect(),
            posting: PostingInfo {
                enabled: d.posting_enabled,
                post_from: d.post_from.map(|day| day.to_string()),
                rule: d.posting_rule,
            },
            activity: ActivityResponse::from(d.activity),
            totals: OverviewTotals {
                days_7: WindowTotalsResponse {
                    papers: d.totals_7d.papers,
                    strong: d.totals_7d.strong,
                    weak: d.totals_7d.weak,
                    tasks: d.totals_7d.tasks,
                },
                days_30: WindowTotalsResponse {
                    papers: d.totals_30d.papers,
                    strong: d.totals_30d.strong,
                    weak: d.totals_30d.weak,
                    tasks: d.totals_30d.tasks,
                },
                all_time: AllTimeTotalsResponse {
                    papers_stored: d.totals_all_time.papers,
                    strong: d.totals_all_time.strong,
                    weak: d.totals_all_time.weak,
                    tasks: d.totals_all_time.tasks,
                },
            },
            window: WindowInfo {
                from: d.window_from.to_string(),
                until: d.window_until.to_string(),
                weeks: d.window_weeks,
            },
            days: d
                .days
                .into_iter()
                .map(|day| OverviewDay {
                    day: day.day.to_string(),
                    summary: DaySummaryResponse::from(day),
                })
                .collect(),
            flags: FlagsResponse {
                total_matching: d.flags.total_matching,
                page: d.flags.page,
                page_size: d.flags.page_size,
                total_pages: d.flags.total_pages,
                sort: d.flags.sort.name(),
                order: d.flags.order.name(),
                items: d.flags.items.into_iter().map(FlagRow::from).collect(),
            },
        }
    }
}

impl From<DayData> for DayResponse {
    fn from(d: DayData) -> Self {
        Self {
            api_version: API_VERSION,
            day: d.day.to_string(),
            model: d.model,
            profiles_count: d.profiles_count,
            activity: ActivityResponse::from(d.activity),
            day_summary: DaySummaryResponse::from(d.day_summary),
            groups: d
                .groups
                .into_iter()
                .map(|g| DayGroupResponse {
                    profile: g.profile,
                    project: g.project,
                    flags: g.flags.into_iter().map(FlagRow::from).collect(),
                })
                .collect(),
        }
    }
}

impl From<PapersData> for PapersResponse {
    fn from(d: PapersData) -> Self {
        Self {
            api_version: API_VERSION,
            model: d.model,
            profiles: d.profiles.into_iter().map(ProfileSummary::from).collect(),
            categories: d.categories,
            category_matched: d.category_matched,
            page: d.page,
            page_size: d.page_size,
            has_more: d.has_more,
            items: d
                .items
                .into_iter()
                .map(|p| PaperRow {
                    id: p.id,
                    submitted: p.submitted,
                    submitted_day: p.submitted_day,
                    title: p.title,
                    authors: p.authors,
                    abstract_text: p.abstract_text,
                    primary_category: p.primary_category,
                    other_categories: p.other_categories,
                    verdicts: p
                        .verdicts
                        .into_iter()
                        .map(|v| PaperVerdictRow {
                            profile: v.profile,
                            project: v.project,
                            verdict: v.verdict,
                            summary: v.summary,
                            task_ref: v.task_ref,
                        })
                        .collect(),
                    none_profiles: p.none_profiles,
                    unjudged_profiles: p.unjudged_profiles,
                })
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    #[test]
    fn route_classification_separates_known_and_unknown_api_paths() {
        assert_eq!(classify("/"), None);
        assert_eq!(classify("/stream"), None);
        assert_eq!(classify("/api/v2/health"), None);
        assert_eq!(classify("/api/v1/health"), Some(ApiRoute::Health));
        assert_eq!(classify("/api/v1/overview"), Some(ApiRoute::Overview));
        assert_eq!(classify("/api/v1/papers"), Some(ApiRoute::Papers));
        assert_eq!(
            classify("/api/v1/day/2026-12-16"),
            Some(ApiRoute::Day("2026-12-16"))
        );
        for unknown in [
            "/api/v1",
            "/api/v1/",
            "/api/v1/day/",
            "/api/v1/day/2026-12-16/extra",
            "/api/v1/papers/2612.00001",
            "/api/v1/runs",
            "/api/v1/digest",
            "/api/v1/feedback",
        ] {
            assert_eq!(classify(unknown), Some(ApiRoute::Unknown), "{unknown}");
        }
    }

    #[test]
    fn overview_query_parses_all_parameters_and_enforces_bounds() {
        let opts = parse_overview_query(
            "weeks=200&until=2026-12-16&sort=task&order=desc&project=CACHE\
             &verdict=strong&task=posted&q=flash+cache&page=2&page_size=25\
             &exclude_projects=secret%2C+old_secret",
        )
        .unwrap();
        assert_eq!(opts.query.weeks, MAX_WEEKS);
        assert_eq!(opts.query.until, NaiveDate::from_ymd_opt(2026, 12, 16));
        assert_eq!(opts.query.sort, Some(Column::Task));
        assert_eq!(opts.query.order, Some(Order::Desc));
        assert_eq!(opts.query.project.as_deref(), Some("CACHE"));
        assert_eq!(opts.query.verdict.as_deref(), Some("strong"));
        assert_eq!(opts.query.task, Some(TaskFilter::Posted));
        assert_eq!(opts.query.q.as_deref(), Some("flash cache"));
        assert_eq!(opts.query.page, Some(2));
        assert_eq!(opts.page_size, 25);
        assert_eq!(
            opts.exclude_projects,
            BTreeSet::from(["OLD_SECRET".to_string(), "SECRET".to_string()])
        );

        let too_long_q = format!("q={}", "a".repeat(MAX_SEARCH + 1));
        for bad in [
            "weeks=0",
            "weeks=",
            "until=bad",
            "until=0999-12-31",
            "sort=nope",
            "order=sideways",
            "verdict=none",
            "task=other",
            "page=0",
            "page_size=0",
            "page_size=201",
            "page_size=",
            "unknown=1",
            &too_long_q,
        ] {
            assert!(parse_overview_query(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn papers_query_parses_all_parameters_and_enforces_bounds() {
        let opts = parse_papers_query(
            "title=eviction&author=smith&category=cs.OS&since=2026-12-01&until=2026-12-16\
             &page=3&page_size=100&include_categories=false&exclude_projects=sec,other",
        )
        .unwrap();
        assert_eq!(opts.query.title.as_deref(), Some("eviction"));
        assert_eq!(opts.query.author.as_deref(), Some("smith"));
        assert_eq!(opts.query.category.as_deref(), Some("cs.OS"));
        assert_eq!(opts.query.since, NaiveDate::from_ymd_opt(2026, 12, 1));
        assert_eq!(opts.query.until, NaiveDate::from_ymd_opt(2026, 12, 16));
        assert_eq!(opts.query.page, Some(3));
        assert_eq!(opts.page_size, 100);
        assert!(!opts.include_categories);
        assert_eq!(
            opts.exclude_projects,
            BTreeSet::from(["OTHER".to_string(), "SEC".to_string()])
        );

        let too_long_title = format!("title={}", "x".repeat(MAX_SEARCH + 1));
        for bad in [
            "page=0",
            "page_size=0",
            "page_size=101",
            "page_size=",
            "include_categories=yes",
            "include_categories=",
            "since=yesterday",
            "extra=1",
            &too_long_title,
        ] {
            assert!(parse_papers_query(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn day_and_health_queries_validate_parameters() {
        let (d, ex) = parse_day_request("2026-12-16", "exclude_projects=a, b").unwrap();
        assert_eq!(d, NaiveDate::from_ymd_opt(2026, 12, 16).unwrap());
        assert_eq!(ex, BTreeSet::from(["A".to_string(), "B".to_string()]));
        assert!(parse_day_request("2026-12-16", "foo=1").is_err());
        assert!(parse_day_request("0999-12-31", "").is_err());
        assert!(parse_health_query("").is_ok());
        assert!(parse_health_query("x=1").is_err());
    }

    #[test]
    fn error_envelopes_distinguish_not_found_and_unknown_route() {
        let nf = not_found("paper not found");
        assert_eq!(nf.status, 404);
        let nf_val: serde_json::Value = serde_json::from_slice(&nf.body).unwrap();
        assert_eq!(nf_val["api_version"], 1);
        assert_eq!(nf_val["error"]["code"], "not_found");

        let ur = unknown_route("/api/v1/nope");
        assert_eq!(ur.status, 404);
        let ur_val: serde_json::Value = serde_json::from_slice(&ur.body).unwrap();
        assert_eq!(ur_val["api_version"], 1);
        assert_eq!(ur_val["error"]["code"], "unknown_route");

        let b = busy("saturated");
        assert_eq!(b.status, 503);
        assert_eq!(b.retry_after, Some(1));
        let b_val: serde_json::Value = serde_json::from_slice(&b.body).unwrap();
        assert_eq!(b_val["error"]["code"], "busy");

        let mna = method_not_allowed();
        assert_eq!(mna.status, 405);
        let mna_val: serde_json::Value = serde_json::from_slice(&mna.body).unwrap();
        assert_eq!(mna_val["error"]["code"], "method_not_allowed");
    }
}
