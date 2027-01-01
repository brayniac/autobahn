//! Read-only versioned JSON API (`/api/v1/*`) for `researcher serve`.
//!
//! Shares structured query, filter, sort, and pagination builders with
//! [`crate::portal`] and [`crate::papers`], keeping the standalone HTML pages
//! and the JSON API on a single data layer. Every JSON response (including
//! errors) carries `"api_version": 1`.

use anyhow::{Context, Result, bail};
use chrono::{NaiveDate, SecondsFormat, Utc};
use rusqlite::{OptionalExtension, ToSql, params, params_from_iter};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::db::{Db, SCHEMA_VERSION};
use crate::digest;
use crate::fulltext::{self, FullText};
use crate::papers::{
    self, MAX_API_PAGE_PAPERS, MAX_SEARCH, PAGE_PAPERS, PapersData, PapersOptions, PapersQuery,
};
use crate::plan::ANNOUNCE_DAYS;
use crate::portal::{
    self, ActivityData, Column, DayData, DayOptions, DayRow, DaysQuery, FeedbackEntry, FlagEntry,
    LoadedProfile, MAX_WEEKS, NoModel, Order, OutOfRange, OverviewData, OverviewOptions, PAGE_ROWS,
    Portal, ProfileInfo, TaskFilter, UnknownProject, decode, parse_day, parse_exclude_projects,
    sqlite_error_code,
};
use crate::profile;
use crate::runs::{
    self, DEFAULT_RECENT_LIMIT, MAX_RECENT_LIMIT, MirrorSummary, RunRow, RunSlot, RunsData,
};
use crate::search::{self, Hit, Matched, SearchQuery};

/// Current JSON API version included on every `/api/v1/*` response.
pub const API_VERSION: u32 = 1;

/// Capabilities advertised by `GET /api/v1/health` in this release.
pub const CAPABILITIES: &[&str] = &[
    "overview",
    "day",
    "papers",
    "runs",
    "paper_detail",
    "digest",
    "feedback",
    "paper_search",
    "paper_text",
];

/// Maximum `page_size` honoured by `GET /api/v1/overview`.
pub const MAX_OVERVIEW_PAGE_SIZE: usize = PAGE_ROWS;

/// Maximum number of recent distinct digest dates returned by `GET /api/v1/digest`.
pub const MAX_DIGEST_DATES: usize = 90;

/// Default per-profile cap on `not_relevant_reasons` returned by `GET /api/v1/feedback`.
pub const DEFAULT_REASONS_LIMIT: usize = 50;

/// Maximum per-profile cap on `not_relevant_reasons` honoured by `GET /api/v1/feedback`.
pub const MAX_REASONS_LIMIT: usize = 200;

/// `GET /api/v1/papers/search`.
#[derive(Debug, Serialize)]
pub struct SearchResponse {
    pub api_version: u32,
    pub q: String,
    pub k: usize,
    /// The FTS5 query that found the hits.
    pub fts_query: String,
    /// `all`: every term is in each hit; `any`: no paper had them all, so
    /// the hits have at least one.
    pub matched: Matched,
    /// The markers around matched terms in each snippet.
    pub highlight: [&'static str; 2],
    pub hits: Vec<Hit>,
}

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
    PaperDetail(&'a str),
    PaperSearch,
    PaperText(&'a str),
    Runs,
    Digest,
    Feedback,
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
    } else if path == "/api/v1/papers/search" {
        Some(ApiRoute::PaperSearch)
    } else if let Some(id) = path
        .strip_prefix("/api/v1/papers/")
        .and_then(|rest| rest.strip_suffix("/text"))
    {
        if !id.is_empty() {
            Some(ApiRoute::PaperText(id))
        } else {
            Some(ApiRoute::Unknown)
        }
    } else if let Some(id) = path.strip_prefix("/api/v1/papers/") {
        if !id.is_empty() {
            Some(ApiRoute::PaperDetail(id))
        } else {
            Some(ApiRoute::Unknown)
        }
    } else if path == "/api/v1/runs" {
        Some(ApiRoute::Runs)
    } else if path == "/api/v1/digest" {
        Some(ApiRoute::Digest)
    } else if path == "/api/v1/feedback" {
        Some(ApiRoute::Feedback)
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

#[derive(Debug, Serialize)]
pub struct PaperDetailMeta {
    pub id: String,
    pub datestamp: String,
    pub submitted: Option<String>,
    pub latest_version: Option<String>,
    pub latest_posted: Option<String>,
    pub primary_category: Option<String>,
    pub categories: Vec<String>,
    pub title: Option<String>,
    pub authors: Option<String>,
    pub abstract_text: Option<String>,
    pub comments: Option<String>,
    pub license: Option<String>,
    pub deleted: bool,
    pub harvested_at: String,
}

#[derive(Debug, Serialize)]
pub struct PaperMirrorVersion {
    pub version: i64,
    pub size: i64,
    pub fetched_at: String,
}

#[derive(Debug, Serialize)]
pub struct PaperMirrorStatus {
    pub versions: Vec<PaperMirrorVersion>,
    pub text_status: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct PaperDetailVerdict {
    pub profile: String,
    pub project: Option<String>,
    pub model: String,
    pub prompt: String,
    pub is_current_prompt: bool,
    pub verdict: String,
    pub matches: Vec<String>,
    pub mechanism: Option<String>,
    pub reason: String,
    pub secs: f64,
    pub judged_at: String,
}

#[derive(Debug, Serialize)]
pub struct PaperPostedRow {
    pub profile: String,
    pub project: Option<String>,
    pub task_ref: Option<String>,
    pub kind: String,
    pub verdict: String,
    pub prompt: String,
    pub posted_at: String,
}

#[derive(Debug, Serialize)]
pub struct PaperFeedbackRow {
    pub profile: String,
    pub project: Option<String>,
    pub source: String,
    pub answer: String,
    pub reason: Option<String>,
    pub task_ref: Option<String>,
    pub answered_at: String,
}

#[derive(Debug, Serialize)]
pub struct PaperDetailResponse {
    pub api_version: u32,
    pub model: String,
    pub paper: PaperDetailMeta,
    pub mirror: PaperMirrorStatus,
    pub verdicts: Vec<PaperDetailVerdict>,
    pub posted: Vec<PaperPostedRow>,
    pub feedback: Vec<PaperFeedbackRow>,
}

#[derive(Debug, Serialize)]
pub struct DigestItem {
    pub paper_id: String,
    pub title: String,
    pub authors: String,
    pub submitted_day: String,
    pub primary_category: String,
    pub profile: String,
    pub project: Option<String>,
    pub verdict: String,
    pub current_prompt: bool,
    pub matches: Vec<String>,
    pub mechanism: Option<String>,
    pub reason: String,
    pub digest_date: Option<String>,
    pub task_ref: Option<String>,
    pub feedback: Option<FeedbackSummary>,
}

#[derive(Debug, Serialize)]
pub struct DigestResponse {
    pub api_version: u32,
    pub model: String,
    pub mode: &'static str,
    pub date: Option<String>,
    pub available_dates: Vec<String>,
    pub profiles: Vec<ProfileSummary>,
    pub items: Vec<DigestItem>,
}

#[derive(Debug, Default, Serialize)]
pub struct FeedbackStats {
    pub posted_flags: i64,
    pub answered_relevant: i64,
    pub answered_not_relevant: i64,
    pub answered_none: i64,
    pub awaiting_feedback: i64,
    pub strong_relevant: i64,
    pub strong_not_relevant: i64,
    pub strong_precision: Option<f64>,
    pub weak_relevant: i64,
    pub weak_not_relevant: i64,
    pub weak_precision: Option<f64>,
    pub overall_precision: Option<f64>,
    pub recall_samples_posted: i64,
    pub recall_samples_relevant: i64,
    pub recall_samples_not_relevant: i64,
}

#[derive(Debug, Serialize)]
pub struct ProfileFeedbackStats {
    pub profile: String,
    pub project: Option<String>,
    #[serde(flatten)]
    pub stats: FeedbackStats,
}

#[derive(Debug, Serialize)]
pub struct NotRelevantReasonItem {
    pub paper_id: String,
    pub title: String,
    pub verdict: String,
    pub reason: Option<String>,
    pub source: String,
    pub task_ref: Option<String>,
    pub answered_at: String,
}

#[derive(Debug, Serialize)]
pub struct NotRelevantReasonsGroup {
    pub profile: String,
    pub project: Option<String>,
    pub total: usize,
    pub items: Vec<NotRelevantReasonItem>,
}

#[derive(Debug, Serialize)]
pub struct FeedbackResponse {
    pub api_version: u32,
    pub model: Option<String>,
    pub by_profile: Vec<ProfileFeedbackStats>,
    pub totals: FeedbackStats,
    pub not_relevant_reasons: Vec<NotRelevantReasonsGroup>,
}

#[derive(Debug, Serialize)]
pub struct RunRowResponse {
    pub id: i64,
    pub kind: String,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub updated_at: String,
    pub done: Option<i64>,
    pub total: Option<i64>,
    pub url: Option<String>,
    pub status: String,
}

impl From<RunRow> for RunRowResponse {
    fn from(r: RunRow) -> Self {
        Self {
            id: r.id,
            kind: r.kind,
            started_at: r.started_at,
            finished_at: r.finished_at,
            updated_at: r.updated_at,
            done: r.done,
            total: r.total,
            url: r.url,
            status: r.status,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct RunSlotResponse {
    pub current: Option<RunRowResponse>,
    pub last: Option<RunRowResponse>,
}

impl From<RunSlot> for RunSlotResponse {
    fn from(s: RunSlot) -> Self {
        Self {
            current: s.current.map(Into::into),
            last: s.last.map(Into::into),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct MirrorSummaryResponse {
    pub pdfs_stored: i64,
    pub pdfs_bytes: i64,
    pub texts_ok: i64,
    pub texts_empty: i64,
    pub texts_failed: i64,
    pub last_target_wanted: Option<i64>,
    pub last_run_at: Option<String>,
}

impl From<MirrorSummary> for MirrorSummaryResponse {
    fn from(m: MirrorSummary) -> Self {
        Self {
            pdfs_stored: m.pdfs_stored,
            pdfs_bytes: m.pdfs_bytes,
            texts_ok: m.texts_ok,
            texts_empty: m.texts_empty,
            texts_failed: m.texts_failed,
            last_target_wanted: m.last_target_wanted,
            last_run_at: m.last_run_at,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct RunsResponse {
    pub api_version: u32,
    pub judge: RunSlotResponse,
    pub daily: RunSlotResponse,
    pub recent: Vec<RunRowResponse>,
    pub mirror: Option<MirrorSummaryResponse>,
}

impl From<RunsData> for RunsResponse {
    fn from(d: RunsData) -> Self {
        Self {
            api_version: API_VERSION,
            judge: d.judge.into(),
            daily: d.daily.into(),
            recent: d.recent.into_iter().map(Into::into).collect(),
            mirror: d.mirror.map(Into::into),
        }
    }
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

/// `401 unauthorized`, for a request without the serve's bearer token. The
/// message names neither the token nor what was sent.
pub(crate) fn unauthorized() -> JsonResponse {
    error_response(
        401,
        "unauthorized",
        "this API requires Authorization: Bearer <token>",
        None,
    )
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
    text: Option<&FullText>,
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
        ApiRoute::PaperDetail(raw_id) => match parse_paper_detail_request(raw_id, query) {
            Err(e) => from_error(400, e),
            Ok((id, exclude_projects)) => match paper_detail(db, portal, id, &exclude_projects) {
                Ok(Some(resp)) => json_ok(&resp),
                Ok(None) => not_found(format!("paper {id:?} not found")),
                Err(e) => from_error(500, e),
            },
        },
        ApiRoute::PaperSearch => match parse_search_query(query) {
            Err(e) => from_error(400, e),
            Ok(q) => match search::search(db, &q) {
                Ok(found) => json_ok(&SearchResponse {
                    api_version: API_VERSION,
                    q: q.q,
                    k: q.k,
                    fts_query: found.fts_query,
                    matched: found.matched,
                    highlight: [search::HIGHLIGHT.0, search::HIGHLIGHT.1],
                    hits: found.hits,
                }),
                Err(e) => from_error(500, e),
            },
        },
        ApiRoute::PaperText(raw_id) => match parse_paper_text_request(raw_id, query) {
            Err(e) => from_error(400, e),
            Ok(id) => fulltext::handle(db, text, id),
        },
        ApiRoute::Runs => match parse_runs_query(query) {
            Err(e) => from_error(400, e),
            Ok(q) => match runs::load_runs_data(db, q.kind.as_deref(), q.limit, now) {
                Ok(data) => json_ok(&RunsResponse::from(data)),
                Err(e) => from_error(500, e),
            },
        },
        ApiRoute::Digest => match parse_digest_query(query) {
            Err(e) => from_error(400, e),
            Ok(q) => match digest_data(db, portal, &q) {
                Ok(resp) => json_ok(&resp),
                Err(e) => from_error(500, e),
            },
        },
        ApiRoute::Feedback => match parse_feedback_query(query) {
            Err(e) => from_error(400, e),
            Ok(q) => match feedback_data(db, portal, &q) {
                Ok(resp) => json_ok(&resp),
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

fn parse_day_request(raw_day: &str, query: &str) -> Result<(NaiveDate, BTreeSet<String>)> {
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

fn parse_paper_detail_request<'a>(
    raw_id: &'a str,
    query: &str,
) -> Result<(&'a str, BTreeSet<String>)> {
    if !profile::is_unversioned_arxiv_id(raw_id) {
        bail!("invalid arXiv id: {raw_id:?}");
    }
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
    Ok((raw_id, exclude_projects))
}

fn parse_paper_text_request<'a>(raw_id: &'a str, query: &str) -> Result<&'a str> {
    if !profile::is_unversioned_arxiv_id(raw_id) {
        bail!("invalid arXiv id: {raw_id:?}");
    }
    if let Some(pair) = query.split('&').find(|p| !p.is_empty()) {
        let (k, _) = pair.split_once('=').unwrap_or((pair, ""));
        bail!("unknown parameter {:?}", decode(k)?);
    }
    Ok(raw_id)
}

/// Parse `GET /api/v1/papers/search`: `q` (required), `k` (1 to
/// [`search::MAX_K`], default [`search::DEFAULT_K`]), `category`, `since`
/// and `until` (`YYYY-MM-DD`, v1 submission day, inclusive).
fn parse_search_query(query: &str) -> Result<SearchQuery> {
    let mut q = None;
    let mut k = search::DEFAULT_K;
    let mut category = None;
    let mut since = None;
    let mut until = None;
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (key, v) = pair.split_once('=').unwrap_or((pair, ""));
        let key = decode(key)?;
        let v = decode(v)?;
        let trimmed = v.trim();
        let set = (!trimmed.is_empty()).then_some(trimmed);
        match key.as_str() {
            "q" => {
                if trimmed.len() > search::MAX_QUERY_BYTES {
                    bail!("q must be at most {} bytes", search::MAX_QUERY_BYTES);
                }
                q = set.map(str::to_string);
            }
            "k" => {
                k = trimmed
                    .parse()
                    .ok()
                    .filter(|n| (1..=search::MAX_K).contains(n))
                    .with_context(|| {
                        format!(
                            "k must be a whole number from 1 to {}: {trimmed:?}",
                            search::MAX_K
                        )
                    })?;
            }
            "category" => {
                if trimmed.len() > 64 {
                    bail!("category must be at most 64 bytes");
                }
                category = set.map(str::to_string);
            }
            "since" => since = set.map(parse_day).transpose()?,
            "until" => until = set.map(parse_day).transpose()?,
            _ => bail!("unknown parameter {key:?}"),
        }
    }
    let q = q.context("q is required: the words to search titles and abstracts for")?;
    if search::fts_queries(&q).is_none() {
        bail!("q has no word to search for: {q:?}");
    }
    Ok(SearchQuery {
        q,
        k,
        category,
        since,
        until,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DigestMode {
    Date,
    Pending,
}

impl DigestMode {
    fn as_str(self) -> &'static str {
        match self {
            DigestMode::Date => "date",
            DigestMode::Pending => "pending",
        }
    }
}

#[derive(Debug, Clone)]
struct DigestQuery {
    mode: DigestMode,
    date: Option<NaiveDate>,
    project: Option<String>,
    exclude_projects: BTreeSet<String>,
}

fn parse_digest_query(query: &str) -> Result<DigestQuery> {
    let mut mode = DigestMode::Date;
    let mut date = None;
    let mut project = None;
    let mut exclude_projects = BTreeSet::new();
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let k = decode(k)?;
        let v = decode(v)?;
        let trimmed = v.trim();
        let set = (!trimmed.is_empty()).then_some(trimmed);
        match k.as_str() {
            "mode" => {
                if let Some(m) = set {
                    mode = match m {
                        "date" => DigestMode::Date,
                        "pending" => DigestMode::Pending,
                        _ => bail!("mode must be date or pending: {m:?}"),
                    };
                }
            }
            "date" => date = set.map(parse_day).transpose()?,
            "project" => project = set.map(str::to_string),
            "exclude_projects" => parse_exclude_projects(&v, &mut exclude_projects),
            _ => bail!("unknown parameter {k:?}"),
        }
    }
    if mode == DigestMode::Pending && date.is_some() {
        bail!("date cannot be used with mode=pending");
    }
    Ok(DigestQuery {
        mode,
        date,
        project,
        exclude_projects,
    })
}

#[derive(Debug, Clone)]
struct FeedbackQuery {
    since: Option<NaiveDate>,
    until: Option<NaiveDate>,
    project: Option<String>,
    reasons_limit: usize,
    exclude_projects: BTreeSet<String>,
}

fn parse_feedback_query(query: &str) -> Result<FeedbackQuery> {
    let mut since = None;
    let mut until = None;
    let mut project = None;
    let mut reasons_limit = DEFAULT_REASONS_LIMIT;
    let mut exclude_projects = BTreeSet::new();
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let k = decode(k)?;
        let v = decode(v)?;
        let trimmed = v.trim();
        let set = (!trimmed.is_empty()).then_some(trimmed);
        match k.as_str() {
            "since" => since = set.map(parse_day).transpose()?,
            "until" => until = set.map(parse_day).transpose()?,
            "project" => project = set.map(str::to_string),
            "reasons_limit" => {
                reasons_limit = trimmed
                    .parse()
                    .ok()
                    .filter(|n| (1..=MAX_REASONS_LIMIT).contains(n))
                    .with_context(|| {
                        format!(
                            "reasons_limit must be a whole number from 1 to {MAX_REASONS_LIMIT}: {trimmed:?}"
                        )
                    })?;
            }
            "exclude_projects" => parse_exclude_projects(&v, &mut exclude_projects),
            _ => bail!("unknown parameter {k:?}"),
        }
    }
    Ok(FeedbackQuery {
        since,
        until,
        project,
        reasons_limit,
        exclude_projects,
    })
}

#[derive(Debug, Clone)]
struct RunsQuery {
    limit: usize,
    kind: Option<String>,
}

fn parse_runs_query(query: &str) -> Result<RunsQuery> {
    let mut limit = DEFAULT_RECENT_LIMIT;
    let mut kind = None;
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let k = decode(k)?;
        let v = decode(v)?;
        let trimmed = v.trim();
        let set = (!trimmed.is_empty()).then_some(trimmed);
        match k.as_str() {
            "limit" => {
                limit = trimmed
                    .parse()
                    .ok()
                    .filter(|n| (1..=MAX_RECENT_LIMIT).contains(n))
                    .with_context(|| {
                        format!(
                            "limit must be a whole number from 1 to {MAX_RECENT_LIMIT}: {trimmed:?}"
                        )
                    })?;
            }
            "kind" => {
                if let Some(val) = set {
                    match val {
                        "judge" | "daily" | "mirror" => kind = Some(val.to_string()),
                        _ => bail!("kind must be judge, daily or mirror: {val:?}"),
                    }
                }
            }
            _ => bail!("unknown parameter {k:?}"),
        }
    }
    Ok(RunsQuery { limit, kind })
}

fn select_target_profiles<'a>(
    profiles: &'a [LoadedProfile],
    project: Option<&str>,
) -> Result<Vec<&'a LoadedProfile>> {
    match project {
        None => Ok(profiles.iter().collect()),
        Some(p) => {
            let matched: Vec<&'a LoadedProfile> = profiles
                .iter()
                .filter(|x| x.prompt.profile == p || x.project.as_deref() == Some(p))
                .collect();
            if matched.is_empty() {
                return Err(UnknownProject(p.to_string()).into());
            }
            Ok(matched)
        }
    }
}

fn verdict_rank(verdict: &str) -> u8 {
    match verdict {
        "strong" => 0,
        "weak" => 1,
        "none" => 2,
        _ => 3,
    }
}

fn precision(relevant: i64, not_relevant: i64) -> Option<f64> {
    let denom = relevant + not_relevant;
    (denom > 0).then_some(relevant as f64 / denom as f64)
}

fn paper_detail(
    db: &Db,
    portal: &Portal,
    id: &str,
    exclude_projects: &BTreeSet<String>,
) -> Result<Option<PaperDetailResponse>> {
    let ctx = portal::context(portal, exclude_projects)?;
    let paper_row = db
        .conn
        .query_row(
            "SELECT id, datestamp, submitted, latest_version, latest_posted,
                    primary_category, title, authors, abstract, comments, license,
                    deleted, harvested_at
             FROM papers
             WHERE id = ?1",
            params![id],
            |r| {
                Ok(PaperDetailMeta {
                    id: r.get(0)?,
                    datestamp: r.get(1)?,
                    submitted: r.get(2)?,
                    latest_version: r.get(3)?,
                    latest_posted: r.get(4)?,
                    primary_category: r.get(5)?,
                    categories: Vec::new(),
                    title: r.get(6)?,
                    authors: r.get(7)?,
                    abstract_text: r.get(8)?,
                    comments: r.get(9)?,
                    license: r.get(10)?,
                    deleted: r.get::<_, i64>(11)? != 0,
                    harvested_at: r.get(12)?,
                })
            },
        )
        .optional()?;
    let Some(mut paper) = paper_row else {
        return Ok(None);
    };
    {
        let mut stmt = db.conn.prepare_cached(
            "SELECT category FROM paper_categories
             WHERE paper_id = ?1
             ORDER BY is_primary DESC, category ASC",
        )?;
        paper.categories = stmt
            .query_map(params![id], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
    }
    let versions = {
        let mut stmt = db.conn.prepare_cached(
            "SELECT version, size, fetched_at FROM pdfs
             WHERE paper_id = ?1
             ORDER BY version ASC",
        )?;
        stmt.query_map(params![id], |r| {
            Ok(PaperMirrorVersion {
                version: r.get(0)?,
                size: r.get(1)?,
                fetched_at: r.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let text_status: Option<String> = db
        .conn
        .query_row(
            "SELECT status FROM texts
             WHERE paper_id = ?1
             ORDER BY version DESC
             LIMIT 1",
            params![id],
            |r| r.get(0),
        )
        .optional()?;

    let mut verdicts = Vec::new();
    let mut posted = Vec::new();
    let mut feedback = Vec::new();

    if !ctx.profiles.is_empty() {
        let current = portal::current_prompts(&ctx.profiles);
        let projects = ctx.projects_map();
        let placeholders = (0..ctx.profiles.len())
            .map(|i| format!("?{}", i + 2))
            .collect::<Vec<_>>()
            .join(", ");
        let make_args = || {
            let mut args: Vec<Box<dyn ToSql>> = Vec::with_capacity(ctx.profiles.len() + 1);
            args.push(Box::new(id.to_string()));
            for p in &ctx.profiles {
                args.push(Box::new(p.prompt.profile.clone()));
            }
            args
        };

        // Verdicts (current prompt + historical prompts/models), scoped to visible profiles.
        {
            let sql = format!(
                "SELECT profile, model, prompt, verdict, matches, mechanism, reason, secs, judged_at
                 FROM judgements
                 WHERE paper_id = ?1 AND profile IN ({placeholders})"
            );
            let mut stmt = db.conn.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(make_args()), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, f64>(7)?,
                    r.get::<_, String>(8)?,
                ))
            })?;
            for row in rows {
                let (
                    profile_name,
                    model,
                    prompt,
                    verdict,
                    matches_raw,
                    mechanism,
                    reason,
                    secs,
                    judged_at,
                ) = row?;
                let matches: Vec<String> = serde_json::from_str(&matches_raw)
                    .with_context(|| format!("matches of {id} {profile_name}: {matches_raw}"))?;
                let is_current_prompt = model == ctx.model
                    && current.get(profile_name.as_str()) == Some(&prompt.as_str());
                let project = projects.get(&profile_name).cloned();
                verdicts.push(PaperDetailVerdict {
                    profile: profile_name,
                    project,
                    model,
                    prompt,
                    is_current_prompt,
                    verdict,
                    matches,
                    mechanism,
                    reason,
                    secs,
                    judged_at,
                });
            }
            verdicts.sort_by(|a, b| {
                b.is_current_prompt.cmp(&a.is_current_prompt).then_with(|| {
                    if a.is_current_prompt {
                        verdict_rank(&a.verdict)
                            .cmp(&verdict_rank(&b.verdict))
                            .then_with(|| a.profile.cmp(&b.profile))
                    } else {
                        b.judged_at
                            .cmp(&a.judged_at)
                            .then_with(|| a.profile.cmp(&b.profile))
                            .then_with(|| a.model.cmp(&b.model))
                            .then_with(|| a.prompt.cmp(&b.prompt))
                    }
                })
            });
        }

        // Posted rows, scoped to visible profiles.
        {
            let sql = format!(
                "SELECT profile, task_ref, kind, verdict, prompt, posted_at
                 FROM posted
                 WHERE paper_id = ?1 AND profile IN ({placeholders})
                 ORDER BY posted_at DESC, profile ASC"
            );
            let mut stmt = db.conn.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(make_args()), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                ))
            })?;
            for row in rows {
                let (profile_name, task_ref, kind, verdict, prompt, posted_at) = row?;
                let project = projects.get(&profile_name).cloned();
                posted.push(PaperPostedRow {
                    profile: profile_name,
                    project,
                    task_ref,
                    kind,
                    verdict,
                    prompt,
                    posted_at,
                });
            }
        }

        // Feedback rows (omitting `client`), scoped to visible profiles.
        {
            let sql = format!(
                "SELECT profile, source, answer, reason, task_ref, answered_at
                 FROM feedback
                 WHERE paper_id = ?1 AND profile IN ({placeholders})
                 ORDER BY answered_at DESC, rowid DESC"
            );
            let mut stmt = db.conn.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(make_args()), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, String>(5)?,
                ))
            })?;
            for row in rows {
                let (profile_name, source, answer, reason, task_ref, answered_at) = row?;
                let project = projects.get(&profile_name).cloned();
                feedback.push(PaperFeedbackRow {
                    profile: profile_name,
                    project,
                    source,
                    answer,
                    reason,
                    task_ref,
                    answered_at,
                });
            }
        }
    }

    Ok(Some(PaperDetailResponse {
        api_version: API_VERSION,
        model: ctx.model.to_string(),
        paper,
        mirror: PaperMirrorStatus {
            versions,
            text_status,
        },
        verdicts,
        posted,
        feedback,
    }))
}

struct DigestJudgement {
    model: String,
    prompt: String,
    verdict: String,
    matches: Vec<String>,
    mechanism: Option<String>,
    reason: String,
    judged_at: String,
}

fn digest_judgement_rank(
    j: &DigestJudgement,
    model: &str,
    current_prompt: Option<&str>,
    digested_verdict: &str,
) -> u8 {
    let same_model = j.model == model;
    let is_current = same_model && current_prompt == Some(j.prompt.as_str());
    let same_verdict = j.verdict == digested_verdict;
    match (same_model, is_current, same_verdict) {
        (true, true, true) => 0,
        (true, false, true) => 1,
        (true, true, false) => 2,
        (true, false, false) => 3,
        (false, _, true) => 4,
        (false, _, false) => 5,
    }
}

fn posted_task_refs_for_pairs(
    db: &Db,
    pairs: &[(String, String)],
) -> Result<HashMap<(String, String), String>> {
    if pairs.is_empty() {
        return Ok(HashMap::new());
    }
    let mut paper_ids: Vec<&str> = pairs.iter().map(|(p, _)| p.as_str()).collect();
    paper_ids.sort_unstable();
    paper_ids.dedup();
    let mut out = HashMap::new();
    for chunk in paper_ids.chunks(500) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT paper_id, profile, task_ref
             FROM posted
             WHERE paper_id IN ({placeholders}) AND task_ref IS NOT NULL"
        );
        let mut stmt = db.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(chunk.iter().copied()), |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (paper_id, profile, task_ref) = row?;
            out.insert((paper_id, profile), task_ref);
        }
    }
    Ok(out)
}

fn digest_feedback_bucket(feedback: Option<&FeedbackSummary>) -> u8 {
    match feedback.map(|f| f.answer.as_str()) {
        Some("relevant") => 0,
        Some("not-relevant") => 2,
        _ => 1,
    }
}

fn digest_data(db: &Db, portal: &Portal, q: &DigestQuery) -> Result<DigestResponse> {
    let ctx = portal::context(portal, &q.exclude_projects)?;
    let targets = select_target_profiles(&ctx.profiles, q.project.as_deref())?;
    let target_names: Vec<&str> = targets.iter().map(|p| p.prompt.profile.as_str()).collect();
    let current = portal::current_prompts(&ctx.profiles);
    let projects = ctx.projects_map();

    let available_dates: Vec<String> = if ctx.profiles.is_empty() {
        Vec::new()
    } else {
        let placeholders = (0..ctx.profiles.len())
            .map(|i| format!("?{}", i + 1))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT DISTINCT digest FROM digested
             WHERE profile IN ({placeholders})
             ORDER BY digest DESC
             LIMIT {MAX_DIGEST_DATES}"
        );
        let mut stmt = db.conn.prepare(&sql)?;
        let args: Vec<&str> = ctx
            .profiles
            .iter()
            .map(|p| p.prompt.profile.as_str())
            .collect();
        stmt.query_map(params_from_iter(args), |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?
    };

    struct SortableDigestItem {
        submitted: String,
        item: DigestItem,
    }

    let (selected_date, mut rows): (Option<String>, Vec<SortableDigestItem>) = match q.mode {
        DigestMode::Pending => {
            let flags = digest::pending_for_profiles(db, ctx.model, Some(&target_names))?;
            let items = flags
                .into_iter()
                .map(|f| {
                    let submitted_day = f.submitted.get(..10).unwrap_or(&f.submitted).to_string();
                    let current_prompt =
                        current.get(f.profile.as_str()) == Some(&f.prompt.as_str());
                    let project = projects.get(&f.profile).cloned();
                    SortableDigestItem {
                        submitted: f.submitted,
                        item: DigestItem {
                            paper_id: f.paper_id,
                            title: f.title,
                            authors: f.authors,
                            submitted_day,
                            primary_category: f.category,
                            profile: f.profile,
                            project,
                            verdict: f.verdict,
                            current_prompt,
                            matches: f.matches,
                            mechanism: f.mechanism,
                            reason: f.reason,
                            digest_date: None,
                            task_ref: None,
                            feedback: None,
                        },
                    }
                })
                .collect();
            (None, items)
        }
        DigestMode::Date => {
            let selected = q
                .date
                .map(|d| d.to_string())
                .or_else(|| available_dates.first().cloned());
            let mut items = Vec::new();
            if let Some(date_str) = &selected
                && !target_names.is_empty()
            {
                let placeholders = (0..target_names.len())
                    .map(|i| format!("?{}", i + 2))
                    .collect::<Vec<_>>()
                    .join(", ");
                let sql = format!(
                    "SELECT d.paper_id, d.profile, d.verdict,
                            coalesce(p.title, ''), coalesce(p.authors, ''),
                            coalesce(p.submitted, ''), coalesce(p.primary_category, '')
                     FROM digested d JOIN papers p ON p.id = d.paper_id
                     WHERE d.digest = ?1 AND p.deleted = 0 AND d.profile IN ({placeholders})"
                );
                let mut args: Vec<Box<dyn ToSql>> = Vec::with_capacity(target_names.len() + 1);
                args.push(Box::new(date_str.clone()));
                for &name in &target_names {
                    args.push(Box::new(name.to_string()));
                }
                let mut stmt = db.conn.prepare(&sql)?;
                let raw_digested: Vec<(String, String, String, String, String, String, String)> =
                    stmt.query_map(params_from_iter(args), |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<_>>()?;

                // Batch-load judgements for the digested papers, scoped to target profiles.
                let mut paper_ids: Vec<&str> =
                    raw_digested.iter().map(|(pid, ..)| pid.as_str()).collect();
                paper_ids.sort_unstable();
                paper_ids.dedup();
                let mut judgements_by_pair: HashMap<(String, String), Vec<DigestJudgement>> =
                    HashMap::new();
                for chunk in paper_ids.chunks(400) {
                    let p_ph = (0..chunk.len())
                        .map(|i| format!("?{}", i + 1))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let pr_ph = (0..target_names.len())
                        .map(|i| format!("?{}", chunk.len() + i + 1))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let j_sql = format!(
                        "SELECT paper_id, profile, model, prompt, verdict, matches, mechanism,
                                reason, judged_at
                         FROM judgements
                         WHERE paper_id IN ({p_ph}) AND profile IN ({pr_ph})"
                    );
                    let mut j_args: Vec<&str> =
                        Vec::with_capacity(chunk.len() + target_names.len());
                    j_args.extend_from_slice(chunk);
                    j_args.extend_from_slice(&target_names);
                    let mut j_stmt = db.conn.prepare(&j_sql)?;
                    let j_rows = j_stmt.query_map(params_from_iter(j_args), |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, String>(5)?,
                            r.get::<_, Option<String>>(6)?,
                            r.get::<_, String>(7)?,
                            r.get::<_, String>(8)?,
                        ))
                    })?;
                    for j_row in j_rows {
                        let (
                            paper_id,
                            profile_name,
                            model,
                            prompt,
                            verdict,
                            matches_raw,
                            mechanism,
                            reason,
                            judged_at,
                        ) = j_row?;
                        let matches: Vec<String> = serde_json::from_str(&matches_raw)
                            .with_context(|| {
                                format!("matches of {paper_id} {profile_name}: {matches_raw}")
                            })?;
                        judgements_by_pair
                            .entry((paper_id, profile_name))
                            .or_default()
                            .push(DigestJudgement {
                                model,
                                prompt,
                                verdict,
                                matches,
                                mechanism,
                                reason,
                                judged_at,
                            });
                    }
                }

                for (
                    paper_id,
                    profile_name,
                    verdict,
                    title,
                    authors,
                    submitted,
                    primary_category,
                ) in raw_digested
                {
                    let submitted_day = submitted.get(..10).unwrap_or(&submitted).to_string();
                    let cur_hash = current.get(profile_name.as_str()).copied();
                    let best = judgements_by_pair
                        .get(&(paper_id.clone(), profile_name.clone()))
                        .and_then(|list| {
                            list.iter().min_by(|a, b| {
                                digest_judgement_rank(a, ctx.model, cur_hash, &verdict)
                                    .cmp(&digest_judgement_rank(b, ctx.model, cur_hash, &verdict))
                                    .then_with(|| b.judged_at.cmp(&a.judged_at))
                                    .then_with(|| a.prompt.cmp(&b.prompt))
                            })
                        });
                    let (current_prompt, matches, mechanism, reason) = match best {
                        Some(j) => (
                            j.model == ctx.model && cur_hash == Some(j.prompt.as_str()),
                            j.matches.clone(),
                            j.mechanism.clone(),
                            j.reason.clone(),
                        ),
                        None => (false, Vec::new(), None, String::new()),
                    };
                    let project = projects.get(&profile_name).cloned();
                    items.push(SortableDigestItem {
                        submitted,
                        item: DigestItem {
                            paper_id,
                            title,
                            authors,
                            submitted_day,
                            primary_category,
                            profile: profile_name,
                            project,
                            verdict,
                            current_prompt,
                            matches,
                            mechanism,
                            reason,
                            digest_date: Some(date_str.clone()),
                            task_ref: None,
                            feedback: None,
                        },
                    });
                }
            }
            (selected, items)
        }
    };

    if !rows.is_empty() {
        let pairs: Vec<(String, String)> = rows
            .iter()
            .map(|r| (r.item.paper_id.clone(), r.item.profile.clone()))
            .collect();
        let task_refs = posted_task_refs_for_pairs(db, &pairs)?;
        let fb_map = portal::latest_feedback(db, &pairs)?;
        for r in &mut rows {
            let key = (r.item.paper_id.clone(), r.item.profile.clone());
            r.item.task_ref = task_refs.get(&key).cloned();
            r.item.feedback = fb_map.get(&key).cloned().map(FeedbackSummary::from);
        }
        rows.sort_by(|a, b| {
            digest_feedback_bucket(a.item.feedback.as_ref())
                .cmp(&digest_feedback_bucket(b.item.feedback.as_ref()))
                .then_with(|| verdict_rank(&a.item.verdict).cmp(&verdict_rank(&b.item.verdict)))
                .then_with(|| b.submitted.cmp(&a.submitted))
                .then_with(|| a.item.paper_id.cmp(&b.item.paper_id))
                .then_with(|| a.item.profile.cmp(&b.item.profile))
        });
    }

    Ok(DigestResponse {
        api_version: API_VERSION,
        model: ctx.model.to_string(),
        mode: q.mode.as_str(),
        date: selected_date,
        available_dates,
        profiles: ctx
            .profile_infos()
            .into_iter()
            .map(ProfileSummary::from)
            .collect(),
        items: rows.into_iter().map(|r| r.item).collect(),
    })
}

fn feedback_data(db: &Db, portal: &Portal, q: &FeedbackQuery) -> Result<FeedbackResponse> {
    let visible = portal::visible_profiles(portal, &q.exclude_projects)?;
    let targets = select_target_profiles(&visible, q.project.as_deref())?;
    let target_names: Vec<&str> = targets.iter().map(|p| p.prompt.profile.as_str()).collect();

    let mut stats_by_profile: BTreeMap<String, ProfileFeedbackStats> = targets
        .iter()
        .map(|p| {
            (
                p.prompt.profile.clone(),
                ProfileFeedbackStats {
                    profile: p.prompt.profile.clone(),
                    project: p.project.clone(),
                    stats: FeedbackStats::default(),
                },
            )
        })
        .collect();
    let mut reasons_by_profile: BTreeMap<String, NotRelevantReasonsGroup> = targets
        .iter()
        .map(|p| {
            (
                p.prompt.profile.clone(),
                NotRelevantReasonsGroup {
                    profile: p.prompt.profile.clone(),
                    project: p.project.clone(),
                    total: 0,
                    items: Vec::new(),
                },
            )
        })
        .collect();

    if !target_names.is_empty() {
        let since_str = q.since.map(|d| d.to_string());
        // '~' sorts after 'T' in RFC 3339 timestamps and stays valid on 9999-12-31.
        let before_str = q.until.map(|d| format!("{d}~"));

        // 1. Posted flag and recall sample counts + awaiting_feedback, scoped to visible target profiles.
        {
            let mut args: Vec<Box<dyn ToSql>> = Vec::with_capacity(target_names.len() + 2);
            let placeholders = (0..target_names.len())
                .map(|i| format!("?{}", i + 1))
                .collect::<Vec<_>>()
                .join(", ");
            for &name in &target_names {
                args.push(Box::new(name.to_string()));
            }
            let mut sql = format!(
                "SELECT x.profile,
                        count(*) FILTER (WHERE x.kind = 'flag'),
                        count(*) FILTER (WHERE x.kind = 'flag'
                                         AND NOT EXISTS (
                                             SELECT 1 FROM feedback f
                                             WHERE f.paper_id = x.paper_id AND f.profile = x.profile
                                         )),
                        count(*) FILTER (WHERE x.kind = 'sample')
                 FROM posted x
                 WHERE x.profile IN ({placeholders}) AND x.task_ref IS NOT NULL"
            );
            if let Some(s) = &since_str {
                args.push(Box::new(s.clone()));
                sql.push_str(&format!(" AND x.posted_at >= ?{}", args.len()));
            }
            if let Some(b) = &before_str {
                args.push(Box::new(b.clone()));
                sql.push_str(&format!(" AND x.posted_at < ?{}", args.len()));
            }
            sql.push_str(" GROUP BY x.profile");
            let mut stmt = db.conn.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(args), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?;
            for row in rows {
                let (profile_name, posted_flags, awaiting_feedback, recall_samples_posted) = row?;
                if let Some(entry) = stats_by_profile.get_mut(&profile_name) {
                    entry.stats.posted_flags = posted_flags;
                    entry.stats.awaiting_feedback = awaiting_feedback;
                    entry.stats.recall_samples_posted = recall_samples_posted;
                }
            }
        }

        // 2. Deduplicated per-pair feedback joined to posted (latest non-`none` wins,
        //    matching `match labels --from-feedback`), scoped to visible target profiles.
        {
            let mut args: Vec<Box<dyn ToSql>> = Vec::with_capacity(target_names.len() + 2);
            let placeholders = (0..target_names.len())
                .map(|i| format!("?{}", i + 1))
                .collect::<Vec<_>>()
                .join(", ");
            for &name in &target_names {
                args.push(Box::new(name.to_string()));
            }
            let mut date_conds = String::new();
            if let Some(s) = &since_str {
                args.push(Box::new(s.clone()));
                date_conds.push_str(&format!(" AND answered_at >= ?{}", args.len()));
            }
            if let Some(b) = &before_str {
                args.push(Box::new(b.clone()));
                date_conds.push_str(&format!(" AND answered_at < ?{}", args.len()));
            }
            let sql = format!(
                "SELECT f.paper_id, f.profile, f.source, f.answer, f.reason, f.task_ref,
                        f.answered_at, x.kind, x.verdict, coalesce(p.title, '')
                 FROM (
                     SELECT paper_id, profile, source, answer, reason, task_ref, answered_at, rowid,
                            row_number() OVER (
                                PARTITION BY paper_id, profile
                                ORDER BY CASE WHEN answer <> 'none' THEN 0 ELSE 1 END,
                                         answered_at DESC,
                                         rowid DESC
                            ) AS rn
                     FROM feedback
                     WHERE profile IN ({placeholders}){date_conds}
                 ) f
                 JOIN posted x
                   ON x.paper_id = f.paper_id AND x.profile = f.profile AND x.task_ref IS NOT NULL
                 LEFT JOIN papers p ON p.id = f.paper_id
                 WHERE f.rn = 1
                 ORDER BY f.answered_at DESC, f.rowid DESC"
            );
            let mut stmt = db.conn.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(args), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, String>(8)?,
                    r.get::<_, String>(9)?,
                ))
            })?;
            for row in rows {
                let (
                    paper_id,
                    profile_name,
                    source,
                    answer,
                    reason,
                    task_ref,
                    answered_at,
                    kind,
                    verdict,
                    title,
                ) = row?;
                let Some(entry) = stats_by_profile.get_mut(&profile_name) else {
                    continue;
                };
                match kind.as_str() {
                    "flag" => match answer.as_str() {
                        "relevant" => {
                            entry.stats.answered_relevant += 1;
                            if verdict == "strong" {
                                entry.stats.strong_relevant += 1;
                            } else if verdict == "weak" {
                                entry.stats.weak_relevant += 1;
                            }
                        }
                        "not-relevant" => {
                            entry.stats.answered_not_relevant += 1;
                            if verdict == "strong" {
                                entry.stats.strong_not_relevant += 1;
                            } else if verdict == "weak" {
                                entry.stats.weak_not_relevant += 1;
                            }
                            if let Some(group) = reasons_by_profile.get_mut(&profile_name) {
                                group.total += 1;
                                if group.items.len() < q.reasons_limit {
                                    group.items.push(NotRelevantReasonItem {
                                        paper_id,
                                        title,
                                        verdict,
                                        reason,
                                        source,
                                        task_ref,
                                        answered_at,
                                    });
                                }
                            }
                        }
                        "none" => {
                            entry.stats.answered_none += 1;
                        }
                        _ => {}
                    },
                    "sample" => match answer.as_str() {
                        "relevant" => entry.stats.recall_samples_relevant += 1,
                        "not-relevant" => entry.stats.recall_samples_not_relevant += 1,
                        _ => {}
                    },
                    _ => {}
                }
            }
        }
    }

    let mut totals = FeedbackStats::default();
    let mut by_profile = Vec::with_capacity(stats_by_profile.len());
    for (_, mut entry) in stats_by_profile {
        entry.stats.strong_precision =
            precision(entry.stats.strong_relevant, entry.stats.strong_not_relevant);
        entry.stats.weak_precision =
            precision(entry.stats.weak_relevant, entry.stats.weak_not_relevant);
        entry.stats.overall_precision = precision(
            entry.stats.answered_relevant,
            entry.stats.answered_not_relevant,
        );

        totals.posted_flags += entry.stats.posted_flags;
        totals.answered_relevant += entry.stats.answered_relevant;
        totals.answered_not_relevant += entry.stats.answered_not_relevant;
        totals.answered_none += entry.stats.answered_none;
        totals.awaiting_feedback += entry.stats.awaiting_feedback;
        totals.strong_relevant += entry.stats.strong_relevant;
        totals.strong_not_relevant += entry.stats.strong_not_relevant;
        totals.weak_relevant += entry.stats.weak_relevant;
        totals.weak_not_relevant += entry.stats.weak_not_relevant;
        totals.recall_samples_posted += entry.stats.recall_samples_posted;
        totals.recall_samples_relevant += entry.stats.recall_samples_relevant;
        totals.recall_samples_not_relevant += entry.stats.recall_samples_not_relevant;

        by_profile.push(entry);
    }
    totals.strong_precision = precision(totals.strong_relevant, totals.strong_not_relevant);
    totals.weak_precision = precision(totals.weak_relevant, totals.weak_not_relevant);
    totals.overall_precision = precision(totals.answered_relevant, totals.answered_not_relevant);

    let not_relevant_reasons: Vec<NotRelevantReasonsGroup> = reasons_by_profile
        .into_values()
        .filter(|g| g.total > 0)
        .collect();

    Ok(FeedbackResponse {
        api_version: API_VERSION,
        model: portal.model.clone(),
        by_profile,
        totals,
        not_relevant_reasons,
    })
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
            classify("/api/v1/papers/2612.00001"),
            Some(ApiRoute::PaperDetail("2612.00001"))
        );
        assert_eq!(
            classify("/api/v1/papers/cs/0701001"),
            Some(ApiRoute::PaperDetail("cs/0701001"))
        );
        assert_eq!(
            classify("/api/v1/papers/cs.DC/0701001"),
            Some(ApiRoute::PaperDetail("cs.DC/0701001"))
        );
        assert_eq!(
            classify("/api/v1/papers/search"),
            Some(ApiRoute::PaperSearch)
        );
        assert_eq!(
            classify("/api/v1/papers/2612.00001/text"),
            Some(ApiRoute::PaperText("2612.00001"))
        );
        assert_eq!(
            classify("/api/v1/papers/cs/0701001/text"),
            Some(ApiRoute::PaperText("cs/0701001"))
        );
        assert_eq!(classify("/api/v1/papers//text"), Some(ApiRoute::Unknown));
        assert_eq!(classify("/api/v1/runs"), Some(ApiRoute::Runs));
        assert_eq!(classify("/api/v1/digest"), Some(ApiRoute::Digest));
        assert_eq!(classify("/api/v1/feedback"), Some(ApiRoute::Feedback));
        assert_eq!(
            classify("/api/v1/day/2026-12-16"),
            Some(ApiRoute::Day("2026-12-16"))
        );
        for unknown in [
            "/api/v1",
            "/api/v1/",
            "/api/v1/day/",
            "/api/v1/day/2026-12-16/extra",
            "/api/v1/papers/",
            "/api/v1/runs/extra",
            "/api/v1/does-not-exist",
        ] {
            assert_eq!(classify(unknown), Some(ApiRoute::Unknown), "{unknown}");
        }
    }

    #[test]
    fn paper_detail_digest_and_feedback_queries_validate_parameters() {
        let (id, ex) =
            parse_paper_detail_request("cs.DC/0701001", "exclude_projects=sec, other").unwrap();
        assert_eq!(id, "cs.DC/0701001");
        assert_eq!(ex, BTreeSet::from(["OTHER".to_string(), "SEC".to_string()]));
        for bad_id in [
            "2612.00001v1",
            "cs/0701001v2",
            "..",
            "../2612.00001",
            "cs%2F0701001",
            "2612.00001/extra",
            "not-an-id",
        ] {
            assert!(parse_paper_detail_request(bad_id, "").is_err(), "{bad_id}");
        }
        assert!(parse_paper_detail_request("2612.00001", "foo=1").is_err());

        let dq =
            parse_digest_query("mode=date&date=2026-12-16&project=NET&exclude_projects=secret")
                .unwrap();
        assert_eq!(dq.mode, DigestMode::Date);
        assert_eq!(dq.date, NaiveDate::from_ymd_opt(2026, 12, 16));
        assert_eq!(dq.project.as_deref(), Some("NET"));
        assert_eq!(dq.exclude_projects, BTreeSet::from(["SECRET".to_string()]));

        let dp = parse_digest_query("mode=pending&date=").unwrap();
        assert_eq!(dp.mode, DigestMode::Pending);
        assert_eq!(dp.date, None);

        for bad in [
            "mode=other",
            "mode=pending&date=2026-12-16",
            "date=not-a-date",
            "date=0999-12-31",
            "extra=1",
        ] {
            assert!(parse_digest_query(bad).is_err(), "{bad}");
        }

        let fq = parse_feedback_query(
            "since=2026-12-01&until=2026-12-16&project=NET&reasons_limit=200&exclude_projects=sec",
        )
        .unwrap();
        assert_eq!(fq.since, NaiveDate::from_ymd_opt(2026, 12, 1));
        assert_eq!(fq.until, NaiveDate::from_ymd_opt(2026, 12, 16));
        assert_eq!(fq.project.as_deref(), Some("NET"));
        assert_eq!(fq.reasons_limit, 200);
        assert_eq!(fq.exclude_projects, BTreeSet::from(["SEC".to_string()]));

        let fq_default = parse_feedback_query("").unwrap();
        assert_eq!(fq_default.reasons_limit, DEFAULT_REASONS_LIMIT);

        for bad in [
            "since=bad",
            "until=0999-12-31",
            "reasons_limit=0",
            "reasons_limit=201",
            "reasons_limit=",
            "reasons_limit=abc",
            "extra=1",
        ] {
            assert!(parse_feedback_query(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn precision_helper_excludes_zero_denominator() {
        assert_eq!(precision(0, 0), None);
        assert_eq!(precision(3, 1), Some(0.75));
        assert_eq!(precision(0, 4), Some(0.0));
        assert_eq!(precision(4, 0), Some(1.0));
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
