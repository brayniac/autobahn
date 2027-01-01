//! HTTP client for `researcher serve`'s read-only JSON API (`/api/v1/*`)
//! and startup URL/SSRF validation for `--researcher-url`.
//!
//! Wire types here are local to `autobahn-server` (not shared via
//! `autobahn-types`) because `researcher` and `autobahn-server` release on
//! independent schedules (`docs/research-portal.md` Section 2.1). All optional
//! and added fields carry `#[serde(default)]`, `deny_unknown_fields` is never
//! used, and open string vocabularies (`verdict`, `harvest_state`,
//! `task_status`, `answer`, `sort`, `order`) deserialize as `String`.

use std::net::{Ipv4Addr, Ipv6Addr};
use std::time::Duration;

use axum::http::StatusCode;
use chrono::{Datelike, NaiveDate};
use reqwest::Url;
use serde::Deserialize;
use serde::de::DeserializeOwned;

/// TCP/TLS connection timeout to `researcher serve`.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// Overall request timeout for heavy endpoints (`/api/v1/overview`, `/api/v1/papers`).
pub const OVERVIEW_TIMEOUT: Duration = Duration::from_secs(10);
/// Overall request timeout for lighter endpoints (`/api/v1/day/{date}`, `/api/v1/health`, etc.).
pub const SHORT_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum accepted response body size from `researcher serve` (16 MiB).
pub const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
/// Maximum bytes read from an error response body when parsing an error envelope.
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
/// Minimum and maximum calendar years accepted for research dates.
pub const MIN_YEAR: i32 = 1000;
pub const MAX_YEAR: i32 = 9999;

/// Result of validating `--researcher-url` / `AUTOBAHN_RESEARCHER_URL`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedResearcherUrl {
    /// Normalized base URL with no trailing `/`.
    pub base: String,
    /// True when the scheme is `http` and the host is not loopback
    /// (`localhost`, `127.0.0.1`, `::1`).
    pub warn_non_loopback_http: bool,
}

fn is_forbidden_ipv4(ip: Ipv4Addr) -> bool {
    ip.is_link_local() || ip.is_unspecified()
}

fn is_forbidden_ipv6(ip: Ipv6Addr) -> bool {
    // Unspecified `::`, link-local `fe80::/10`, AWS IMDSv2 `fd00:ec2::254`,
    // and IPv4-mapped (and IPv4-compatible) equivalents of forbidden IPv4s.
    let link_local = (ip.segments()[0] & 0xffc0) == 0xfe80;
    let aws_imds_v6 = ip == Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254);
    let mapped_forbidden = ip.to_ipv4_mapped().is_some_and(is_forbidden_ipv4);
    let compat_forbidden = ip.to_ipv4().is_some_and(is_forbidden_ipv4);
    ip.is_unspecified() || link_local || aws_imds_v6 || mapped_forbidden || compat_forbidden
}

/// Validate and normalize `--researcher-url` / `AUTOBAHN_RESEARCHER_URL`
/// according to `docs/research-portal.md` Section 4.2.
pub fn validate_researcher_url(raw: &str) -> Result<ValidatedResearcherUrl, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("researcher URL must not be empty".into());
    }
    if trimmed.contains('?') {
        return Err(format!("researcher URL must not contain a query: {raw:?}"));
    }
    if trimmed.contains('#') {
        return Err(format!(
            "researcher URL must not contain a fragment: {raw:?}"
        ));
    }
    if trimmed.contains('@') {
        return Err(format!("researcher URL must not contain userinfo: {raw:?}"));
    }
    let url = Url::parse(trimmed).map_err(|e| format!("invalid researcher URL {raw:?}: {e}"))?;
    match url.scheme() {
        "http" | "https" => {}
        other => {
            return Err(format!(
                "researcher URL scheme must be http or https, got {other:?}: {raw:?}"
            ));
        }
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(format!("researcher URL must not contain userinfo: {raw:?}"));
    }
    if url.query().is_some() {
        return Err(format!("researcher URL must not contain a query: {raw:?}"));
    }
    if url.fragment().is_some() {
        return Err(format!(
            "researcher URL must not contain a fragment: {raw:?}"
        ));
    }
    if !matches!(url.path(), "" | "/") {
        return Err(format!(
            "researcher URL path must be empty or '/', got {:?}: {raw:?}",
            url.path()
        ));
    }
    let Some(host_str) = url.host_str() else {
        return Err(format!("researcher URL must include a host: {raw:?}"));
    };
    if host_str.is_empty() {
        return Err(format!("researcher URL must include a host: {raw:?}"));
    }
    let is_loopback = if let Some(inner) =
        host_str.strip_prefix('[').and_then(|s| s.strip_suffix(']'))
    {
        let v6: Ipv6Addr = inner
            .parse()
            .map_err(|_| format!("invalid IPv6 host in researcher URL: {raw:?}"))?;
        if is_forbidden_ipv6(v6) {
            return Err(format!(
                "researcher URL host [{v6}] is a forbidden link-local, metadata, or unspecified address"
            ));
        }
        v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
    } else if let Ok(v4) = host_str.parse::<Ipv4Addr>() {
        if is_forbidden_ipv4(v4) {
            return Err(format!(
                "researcher URL host {v4} is a forbidden link-local or unspecified address"
            ));
        }
        v4.is_loopback()
    } else {
        host_str.eq_ignore_ascii_case("localhost")
    };
    let warn_non_loopback_http = url.scheme() == "http" && !is_loopback;
    let base = url.as_str().trim_end_matches('/').to_string();
    Ok(ValidatedResearcherUrl {
        base,
        warn_non_loopback_http,
    })
}

/// Strictly validate an unversioned arXiv identifier (`YYMM.NNNN[N]` or
/// `<archive>[.<SUB>]/NNNNNNN`), matching `docs/research-portal.md` Section 4.2
/// and `researcher::profile::is_arxiv_id` without any `vN` suffix.
pub fn validate_arxiv_id(id: &str) -> Result<(), String> {
    if id.is_empty()
        || id.contains("..")
        || id.starts_with('/')
        || id.ends_with('/')
        || id.bytes().any(|b| {
            b.is_ascii_control()
                || b.is_ascii_whitespace()
                || matches!(b, b'%' | b'?' | b'#' | b'\\')
        })
    {
        return Err(format!("invalid arXiv id: {id:?}"));
    }
    if let Some((cat, num)) = id.split_once('/') {
        let (archive, sub) = match cat.split_once('.') {
            Some((a, b)) => (a, Some(b)),
            None => (cat, None),
        };
        let archive_ok =
            !archive.is_empty() && archive.bytes().all(|b| b.is_ascii_lowercase() || b == b'-');
        let sub_ok = sub.is_none_or(|b| {
            !b.is_empty() && b.bytes().all(|c| c.is_ascii_alphabetic() || c == b'-')
        });
        let num_ok = num.len() == 7 && num.bytes().all(|b| b.is_ascii_digit());
        if archive_ok && sub_ok && num_ok {
            return Ok(());
        }
        return Err(format!("invalid arXiv id: {id:?}"));
    }
    if let Some((ym, num)) = id.split_once('.')
        && ym.len() == 4
        && ym.bytes().all(|b| b.is_ascii_digit())
        && (num.len() == 4 || num.len() == 5)
        && num.bytes().all(|b| b.is_ascii_digit())
    {
        return Ok(());
    }
    Err(format!("invalid arXiv id: {id:?}"))
}

/// Construct an external arXiv abstract URL in Rust from a strictly validated
/// paper ID, returning `None` if the ID is malformed.
pub fn arxiv_abs_url(paper_id: &str) -> Option<String> {
    validate_arxiv_id(paper_id)
        .ok()
        .map(|()| format!("https://arxiv.org/abs/{paper_id}"))
}

/// Construct an internal `/research/papers/{id}` URL in Rust from a strictly
/// validated paper ID, returning `None` if the ID is malformed.
pub fn research_paper_url(paper_id: &str) -> Option<String> {
    validate_arxiv_id(paper_id)
        .ok()
        .map(|()| format!("/research/papers/{paper_id}"))
}

/// Strip any userinfo (`user[:pass]@`) from an upstream run URL as defense in
/// depth before rendering or re-serializing it in `/research` / `/research.json`.
pub fn strip_url_userinfo(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Ok(mut parsed) = Url::parse(trimmed)
        && parsed.has_authority()
    {
        let authority_has_at = trimmed
            .split_once("://")
            .map(|(_, rest)| {
                let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
                rest[..auth_end].contains('@')
            })
            .unwrap_or(false);
        if !parsed.username().is_empty() || parsed.password().is_some() || authority_has_at {
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            let mut out = parsed.to_string();
            if !trimmed.ends_with('/')
                && parsed.path() == "/"
                && parsed.query().is_none()
                && parsed.fragment().is_none()
                && out.ends_with('/')
            {
                out.pop();
            }
            return out;
        }
        return trimmed.to_string();
    }
    if let Some((scheme, rest)) = trimmed.split_once("://") {
        let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let auth = &rest[..auth_end];
        if let Some(at) = auth.rfind('@') {
            return format!("{scheme}://{}{}", &auth[at + 1..], &rest[auth_end..]);
        }
        return trimmed.to_string();
    }
    if let Some(rest) = trimmed.strip_prefix("//") {
        let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let auth = &rest[..auth_end];
        if let Some(at) = auth.rfind('@') {
            return format!("//{}{}", &auth[at + 1..], &rest[auth_end..]);
        }
        return trimmed.to_string();
    }
    let auth_end = trimmed.find(['/', '?', '#']).unwrap_or(trimmed.len());
    let auth = &trimmed[..auth_end];
    if let Some(at) = auth.rfind('@') {
        return format!("{}{}", &auth[at + 1..], &trimmed[auth_end..]);
    }
    trimmed.to_string()
}

/// Strictly parse a `YYYY-MM-DD` date within years `1000..=9999`.
pub fn parse_date(raw: &str) -> Result<NaiveDate, String> {
    let day = NaiveDate::parse_from_str(raw, "%Y-%m-%d")
        .map_err(|_| format!("date must be YYYY-MM-DD: {raw:?}"))?;
    if !(MIN_YEAR..=MAX_YEAR).contains(&day.year()) || day.format("%Y-%m-%d").to_string() != raw {
        return Err(format!("date must be YYYY-MM-DD: {raw:?}"));
    }
    Ok(day)
}

/// Typed errors produced by `/research*` handlers and [`ResearchClient`].
///
/// HTML routes render this via `ErrorPage` (with `research_enabled: true`);
/// `.json` routes render `{ "error": "..." }` with the same status code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResearchError {
    BadRequest(String),
    NotFound(String),
    NotImplemented(String),
    BadGateway(String),
    ServiceUnavailable(String),
    GatewayTimeout(String),
    Internal(String),
}

impl ResearchError {
    pub fn status(&self) -> StatusCode {
        match self {
            ResearchError::BadRequest(_) => StatusCode::BAD_REQUEST,
            ResearchError::NotFound(_) => StatusCode::NOT_FOUND,
            ResearchError::NotImplemented(_) => StatusCode::NOT_IMPLEMENTED,
            ResearchError::BadGateway(_) => StatusCode::BAD_GATEWAY,
            ResearchError::ServiceUnavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            ResearchError::GatewayTimeout(_) => StatusCode::GATEWAY_TIMEOUT,
            ResearchError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    pub fn message(&self) -> &str {
        match self {
            ResearchError::BadRequest(m)
            | ResearchError::NotFound(m)
            | ResearchError::NotImplemented(m)
            | ResearchError::BadGateway(m)
            | ResearchError::ServiceUnavailable(m)
            | ResearchError::GatewayTimeout(m)
            | ResearchError::Internal(m) => m,
        }
    }
}

impl std::fmt::Display for ResearchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for ResearchError {}

// ---- Wire types (deserialized from `researcher serve` /api/v1/*) -----------

#[derive(Debug, Deserialize)]
struct ErrorEnvelopeWire {
    #[serde(default)]
    #[allow(dead_code)]
    api_version: u32,
    error: ErrorDetailWire,
}

#[derive(Debug, Deserialize)]
struct ErrorDetailWire {
    #[serde(default)]
    code: String,
    #[serde(default)]
    message: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct HealthWire {
    pub api_version: u32,
    #[serde(default)]
    pub service: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub schema_version: i64,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub profiles_count: usize,
    #[serde(default)]
    pub profiles_error: Option<String>,
    #[serde(default)]
    pub posting_enabled: bool,
    #[serde(default)]
    pub post_from: Option<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ProfileSummaryWire {
    pub name: String,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub title: String,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct PostingInfoWire {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub post_from: Option<String>,
    #[serde(default)]
    pub rule: String,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct ActivityWire {
    #[serde(default)]
    pub recent_minutes: i64,
    #[serde(default)]
    pub recent_judged: i64,
    #[serde(default)]
    pub rate_per_min: f64,
    #[serde(default)]
    pub latest_judged_at: Option<String>,
    #[serde(default)]
    pub remaining_pairs_in_window: i64,
    #[serde(default)]
    pub eta_seconds: Option<i64>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct WindowTotalsWire {
    #[serde(default)]
    pub papers: i64,
    #[serde(default)]
    pub strong: i64,
    #[serde(default)]
    pub weak: i64,
    #[serde(default)]
    pub tasks: i64,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct AllTimeTotalsWire {
    #[serde(default)]
    pub papers_stored: i64,
    #[serde(default)]
    pub strong: i64,
    #[serde(default)]
    pub weak: i64,
    #[serde(default)]
    pub tasks: i64,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct OverviewTotalsWire {
    #[serde(default)]
    pub days_7: WindowTotalsWire,
    #[serde(default)]
    pub days_30: WindowTotalsWire,
    #[serde(default)]
    pub all_time: AllTimeTotalsWire,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct WindowInfoWire {
    #[serde(default)]
    pub from: String,
    #[serde(default)]
    pub until: String,
    #[serde(default)]
    pub weeks: i64,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct DaySummaryWire {
    #[serde(default)]
    pub papers: i64,
    #[serde(default)]
    pub judged_pairs: i64,
    #[serde(default)]
    pub expected_pairs: i64,
    #[serde(default)]
    pub strong: i64,
    #[serde(default)]
    pub weak: i64,
    #[serde(default)]
    pub harvest_state: String,
    #[serde(default)]
    pub harvest_final_days: i64,
    #[serde(default)]
    pub harvest_required_days: i64,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct OverviewDayWire {
    pub day: String,
    #[serde(flatten)]
    pub summary: DaySummaryWire,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct FeedbackSummaryWire {
    pub answer: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub answered_at: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct FlagRowWire {
    pub day: String,
    pub paper_id: String,
    pub title: String,
    pub profile: String,
    #[serde(default)]
    pub project: Option<String>,
    pub verdict: String,
    #[serde(default)]
    pub matches: Vec<String>,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub judged_at: String,
    #[serde(default)]
    pub task_ref: Option<String>,
    #[serde(default)]
    pub task_status: String,
    #[serde(default)]
    pub feedback: Option<FeedbackSummaryWire>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct FlagsWire {
    #[serde(default)]
    pub total_matching: usize,
    #[serde(default)]
    pub page: usize,
    #[serde(default)]
    pub page_size: usize,
    #[serde(default)]
    pub total_pages: usize,
    #[serde(default)]
    pub sort: String,
    #[serde(default)]
    pub order: String,
    #[serde(default)]
    pub items: Vec<FlagRowWire>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct OverviewWire {
    pub api_version: u32,
    #[serde(default)]
    pub generated_at: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub profiles: Vec<ProfileSummaryWire>,
    #[serde(default)]
    pub posting: PostingInfoWire,
    #[serde(default)]
    pub activity: ActivityWire,
    #[serde(default)]
    pub totals: OverviewTotalsWire,
    #[serde(default)]
    pub window: WindowInfoWire,
    #[serde(default)]
    pub days: Vec<OverviewDayWire>,
    #[serde(default)]
    pub flags: FlagsWire,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct DayGroupWire {
    pub profile: String,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub flags: Vec<FlagRowWire>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct DayWire {
    pub api_version: u32,
    pub day: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub profiles_count: usize,
    #[serde(default)]
    pub activity: ActivityWire,
    #[serde(default)]
    pub day_summary: DaySummaryWire,
    #[serde(default)]
    pub groups: Vec<DayGroupWire>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct PaperVerdictWire {
    pub profile: String,
    #[serde(default)]
    pub project: Option<String>,
    pub verdict: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub task_ref: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct PaperRowWire {
    pub id: String,
    #[serde(default)]
    pub submitted: String,
    #[serde(default)]
    pub submitted_day: String,
    pub title: String,
    #[serde(default)]
    pub authors: String,
    #[serde(default)]
    pub abstract_text: String,
    #[serde(default)]
    pub primary_category: String,
    #[serde(default)]
    pub other_categories: Vec<String>,
    #[serde(default)]
    pub verdicts: Vec<PaperVerdictWire>,
    #[serde(default)]
    pub none_profiles: Vec<String>,
    #[serde(default)]
    pub unjudged_profiles: Vec<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct PapersWire {
    pub api_version: u32,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub profiles: Vec<ProfileSummaryWire>,
    #[serde(default)]
    pub categories: Vec<String>,
    #[serde(default = "default_true")]
    pub category_matched: bool,
    #[serde(default)]
    pub page: usize,
    #[serde(default)]
    pub page_size: usize,
    #[serde(default)]
    pub has_more: bool,
    #[serde(default)]
    pub items: Vec<PaperRowWire>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct PaperDetailMetaWire {
    pub id: String,
    #[serde(default)]
    pub datestamp: String,
    #[serde(default)]
    pub submitted: Option<String>,
    #[serde(default)]
    pub latest_version: Option<String>,
    #[serde(default)]
    pub latest_posted: Option<String>,
    #[serde(default)]
    pub primary_category: Option<String>,
    #[serde(default)]
    pub categories: Vec<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub authors: Option<String>,
    #[serde(default)]
    pub abstract_text: Option<String>,
    #[serde(default)]
    pub comments: Option<String>,
    #[serde(default)]
    pub license: Option<String>,
    #[serde(default)]
    pub deleted: bool,
    #[serde(default)]
    pub harvested_at: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct PaperMirrorVersionWire {
    pub version: i64,
    #[serde(default)]
    pub size: i64,
    #[serde(default)]
    pub fetched_at: String,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct PaperMirrorStatusWire {
    #[serde(default)]
    pub versions: Vec<PaperMirrorVersionWire>,
    #[serde(default)]
    pub text_status: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct PaperDetailVerdictWire {
    pub profile: String,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub prompt: String,
    #[serde(default)]
    pub is_current_prompt: bool,
    pub verdict: String,
    #[serde(default)]
    pub matches: Vec<String>,
    #[serde(default)]
    pub mechanism: Option<String>,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub secs: f64,
    #[serde(default)]
    pub judged_at: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct PaperPostedRowWire {
    pub profile: String,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub task_ref: Option<String>,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub verdict: String,
    #[serde(default)]
    pub prompt: String,
    #[serde(default)]
    pub posted_at: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct PaperFeedbackRowWire {
    pub profile: String,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub source: String,
    pub answer: String,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub task_ref: Option<String>,
    #[serde(default)]
    pub answered_at: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct PaperDetailWire {
    pub api_version: u32,
    #[serde(default)]
    pub model: String,
    pub paper: PaperDetailMetaWire,
    #[serde(default)]
    pub mirror: PaperMirrorStatusWire,
    #[serde(default)]
    pub verdicts: Vec<PaperDetailVerdictWire>,
    #[serde(default)]
    pub posted: Vec<PaperPostedRowWire>,
    #[serde(default)]
    pub feedback: Vec<PaperFeedbackRowWire>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct DigestItemWire {
    pub paper_id: String,
    pub title: String,
    #[serde(default)]
    pub authors: String,
    #[serde(default)]
    pub submitted_day: String,
    #[serde(default)]
    pub primary_category: String,
    pub profile: String,
    #[serde(default)]
    pub project: Option<String>,
    pub verdict: String,
    #[serde(default = "default_true")]
    pub current_prompt: bool,
    #[serde(default)]
    pub matches: Vec<String>,
    #[serde(default)]
    pub mechanism: Option<String>,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub digest_date: Option<String>,
    #[serde(default)]
    pub task_ref: Option<String>,
    #[serde(default)]
    pub feedback: Option<FeedbackSummaryWire>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct DigestWire {
    pub api_version: u32,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub date: Option<String>,
    #[serde(default)]
    pub available_dates: Vec<String>,
    #[serde(default)]
    pub profiles: Vec<ProfileSummaryWire>,
    #[serde(default)]
    pub items: Vec<DigestItemWire>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct FeedbackStatsWire {
    #[serde(default)]
    pub posted_flags: i64,
    #[serde(default)]
    pub answered_relevant: i64,
    #[serde(default)]
    pub answered_not_relevant: i64,
    #[serde(default)]
    pub answered_none: i64,
    #[serde(default)]
    pub awaiting_feedback: i64,
    #[serde(default)]
    pub strong_relevant: i64,
    #[serde(default)]
    pub strong_not_relevant: i64,
    #[serde(default)]
    pub strong_precision: Option<f64>,
    #[serde(default)]
    pub weak_relevant: i64,
    #[serde(default)]
    pub weak_not_relevant: i64,
    #[serde(default)]
    pub weak_precision: Option<f64>,
    #[serde(default)]
    pub overall_precision: Option<f64>,
    #[serde(default)]
    pub recall_samples_posted: i64,
    #[serde(default)]
    pub recall_samples_relevant: i64,
    #[serde(default)]
    pub recall_samples_not_relevant: i64,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct ProfileFeedbackStatsWire {
    pub profile: String,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(flatten)]
    pub stats: FeedbackStatsWire,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct NotRelevantReasonItemWire {
    pub paper_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub verdict: String,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub task_ref: Option<String>,
    #[serde(default)]
    pub answered_at: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct NotRelevantReasonsGroupWire {
    pub profile: String,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub total: usize,
    #[serde(default)]
    pub items: Vec<NotRelevantReasonItemWire>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct FeedbackWire {
    pub api_version: u32,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub by_profile: Vec<ProfileFeedbackStatsWire>,
    #[serde(default)]
    pub totals: FeedbackStatsWire,
    #[serde(default)]
    pub not_relevant_reasons: Vec<NotRelevantReasonsGroupWire>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct RunRowWire {
    pub id: i64,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub started_at: String,
    #[serde(default)]
    pub finished_at: Option<String>,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub done: Option<i64>,
    #[serde(default)]
    pub total: Option<i64>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub status: String,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct RunSlotWire {
    #[serde(default)]
    pub current: Option<RunRowWire>,
    #[serde(default)]
    pub last: Option<RunRowWire>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct MirrorSummaryWire {
    #[serde(default)]
    pub pdfs_stored: i64,
    #[serde(default)]
    pub pdfs_bytes: i64,
    #[serde(default)]
    pub texts_ok: i64,
    #[serde(default)]
    pub texts_empty: i64,
    #[serde(default)]
    pub texts_failed: i64,
    #[serde(default)]
    pub last_target_wanted: Option<i64>,
    #[serde(default)]
    pub last_run_at: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct RunsWire {
    pub api_version: u32,
    #[serde(default)]
    pub judge: RunSlotWire,
    #[serde(default)]
    pub daily: RunSlotWire,
    #[serde(default)]
    pub recent: Vec<RunRowWire>,
    #[serde(default)]
    pub mirror: Option<MirrorSummaryWire>,
}

// ---- Typed upstream query parameters ---------------------------------------

/// Typed, validated query parameters for `GET /api/v1/overview`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OverviewQuery {
    pub weeks: Option<i64>,
    pub until: Option<NaiveDate>,
    pub sort: Option<String>,
    pub order: Option<String>,
    pub project: Option<String>,
    pub verdict: Option<String>,
    pub task: Option<String>,
    pub q: Option<String>,
    pub page: Option<usize>,
    pub page_size: Option<usize>,
    pub exclude_projects: Vec<String>,
}

impl OverviewQuery {
    fn to_pairs(&self) -> Vec<(&'static str, String)> {
        let mut pairs = Vec::new();
        if let Some(w) = self.weeks {
            pairs.push(("weeks", w.to_string()));
        }
        if let Some(d) = self.until {
            pairs.push(("until", d.format("%Y-%m-%d").to_string()));
        }
        if let Some(s) = &self.sort {
            pairs.push(("sort", s.clone()));
        }
        if let Some(o) = &self.order {
            pairs.push(("order", o.clone()));
        }
        if let Some(p) = &self.project {
            pairs.push(("project", p.clone()));
        }
        if let Some(v) = &self.verdict {
            pairs.push(("verdict", v.clone()));
        }
        if let Some(t) = &self.task {
            pairs.push(("task", t.clone()));
        }
        if let Some(q) = &self.q {
            pairs.push(("q", q.clone()));
        }
        if let Some(p) = self.page {
            pairs.push(("page", p.to_string()));
        }
        if let Some(ps) = self.page_size {
            pairs.push(("page_size", ps.to_string()));
        }
        if !self.exclude_projects.is_empty() {
            pairs.push(("exclude_projects", self.exclude_projects.join(",")));
        }
        pairs
    }
}

/// Typed, validated query parameters for `GET /api/v1/papers`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PapersQuery {
    pub title: Option<String>,
    pub author: Option<String>,
    pub category: Option<String>,
    pub since: Option<NaiveDate>,
    pub until: Option<NaiveDate>,
    pub page: Option<usize>,
    pub page_size: Option<usize>,
    pub include_categories: Option<bool>,
    pub exclude_projects: Vec<String>,
}

impl PapersQuery {
    fn to_pairs(&self) -> Vec<(&'static str, String)> {
        let mut pairs = Vec::new();
        if let Some(t) = &self.title {
            pairs.push(("title", t.clone()));
        }
        if let Some(a) = &self.author {
            pairs.push(("author", a.clone()));
        }
        if let Some(c) = &self.category {
            pairs.push(("category", c.clone()));
        }
        if let Some(d) = self.since {
            pairs.push(("since", d.format("%Y-%m-%d").to_string()));
        }
        if let Some(d) = self.until {
            pairs.push(("until", d.format("%Y-%m-%d").to_string()));
        }
        if let Some(p) = self.page {
            pairs.push(("page", p.to_string()));
        }
        if let Some(ps) = self.page_size {
            pairs.push(("page_size", ps.to_string()));
        }
        if let Some(ic) = self.include_categories {
            pairs.push(("include_categories", ic.to_string()));
        }
        if !self.exclude_projects.is_empty() {
            pairs.push(("exclude_projects", self.exclude_projects.join(",")));
        }
        pairs
    }
}

/// Typed, validated query parameters for `GET /api/v1/digest`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DigestQuery {
    pub mode: Option<String>,
    pub date: Option<NaiveDate>,
    pub project: Option<String>,
    pub exclude_projects: Vec<String>,
}

impl DigestQuery {
    fn to_pairs(&self) -> Vec<(&'static str, String)> {
        let mut pairs = Vec::new();
        if let Some(m) = &self.mode {
            pairs.push(("mode", m.clone()));
        }
        if let Some(d) = self.date {
            pairs.push(("date", d.format("%Y-%m-%d").to_string()));
        }
        if let Some(p) = &self.project {
            pairs.push(("project", p.clone()));
        }
        if !self.exclude_projects.is_empty() {
            pairs.push(("exclude_projects", self.exclude_projects.join(",")));
        }
        pairs
    }
}

/// Typed, validated query parameters for `GET /api/v1/feedback`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FeedbackQuery {
    pub since: Option<NaiveDate>,
    pub until: Option<NaiveDate>,
    pub project: Option<String>,
    pub reasons_limit: Option<usize>,
    pub exclude_projects: Vec<String>,
}

impl FeedbackQuery {
    fn to_pairs(&self) -> Vec<(&'static str, String)> {
        let mut pairs = Vec::new();
        if let Some(d) = self.since {
            pairs.push(("since", d.format("%Y-%m-%d").to_string()));
        }
        if let Some(d) = self.until {
            pairs.push(("until", d.format("%Y-%m-%d").to_string()));
        }
        if let Some(p) = &self.project {
            pairs.push(("project", p.clone()));
        }
        if let Some(l) = self.reasons_limit {
            pairs.push(("reasons_limit", l.to_string()));
        }
        if !self.exclude_projects.is_empty() {
            pairs.push(("exclude_projects", self.exclude_projects.join(",")));
        }
        pairs
    }
}

/// Typed, validated query parameters for `GET /api/v1/runs`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunsQuery {
    pub limit: Option<usize>,
    pub kind: Option<String>,
}

impl RunsQuery {
    fn to_pairs(&self) -> Vec<(&'static str, String)> {
        let mut pairs = Vec::new();
        if let Some(l) = self.limit {
            pairs.push(("limit", l.to_string()));
        }
        if let Some(k) = &self.kind {
            pairs.push(("kind", k.clone()));
        }
        pairs
    }
}

// ---- Paper corpus (`search_papers`, `get_paper`) ----------------------------

/// Overall request timeout for `GET /api/v1/papers/search`. A very common
/// term took 3 to 5.5 s on a synthetic corpus of a million papers
/// (`docs/journal/2026-12-31-researcher-paper-search-and-text.md`).
pub const PAPER_SEARCH_TIMEOUT: Duration = Duration::from_secs(20);
/// Overall request timeout for `GET /api/v1/papers/<id>/text`. The first
/// request for a paper downloads its PDF and runs pdftotext on it, which
/// `researcher serve` allows 60 s.
pub const PAPER_TEXT_TIMEOUT: Duration = Duration::from_secs(150);

/// Why a call to the paper corpus failed, with the researcher's error code
/// kept so the MCP tools can name the cause. Messages from the researcher
/// are kept for the server log only: they can name its paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CorpusError {
    /// No connection could be made.
    Unreachable,
    /// The request ran past its timeout.
    Timeout,
    /// A non-200 answer: its status and the envelope's code and message
    /// (empty when the body was not an error envelope).
    Status {
        status: u16,
        code: String,
        message: String,
    },
    /// A 200 answer that was not the JSON expected, or was too large.
    Invalid,
}

/// `GET /api/v1/papers/search` parameters.
#[derive(Debug, Clone, Default)]
pub struct PaperSearchQuery {
    pub q: String,
    pub k: usize,
    pub category: Option<String>,
    pub since: Option<NaiveDate>,
}

impl PaperSearchQuery {
    fn to_pairs(&self) -> Vec<(&'static str, String)> {
        let mut pairs = vec![("q", self.q.clone()), ("k", self.k.to_string())];
        if let Some(c) = &self.category {
            pairs.push(("category", c.clone()));
        }
        if let Some(d) = self.since {
            pairs.push(("since", d.format("%Y-%m-%d").to_string()));
        }
        pairs
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct PaperHitWire {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub snippet: String,
    #[serde(default)]
    pub categories: Vec<String>,
    #[serde(default)]
    pub submitted: Option<String>,
    #[serde(default)]
    pub link: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct PaperSearchWire {
    /// `all` or `any`.
    #[serde(default)]
    pub matched: String,
    #[serde(default)]
    pub hits: Vec<PaperHitWire>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct PaperTextWire {
    pub id: String,
    #[serde(default)]
    pub version: u32,
    /// `ok`, or `empty` for a PDF with little text layer.
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub pages: Vec<String>,
    #[serde(default)]
    pub link: String,
}

// ---- HTTP client -----------------------------------------------------------

/// Reusable read-only HTTP client for `researcher serve`'s `/api/v1/*` API.
#[derive(Clone)]
pub struct ResearchClient {
    base: String,
    http: reqwest::Client,
    /// Sent as `Authorization: Bearer <token>` with every request when set.
    /// Never logged, and no error carries it.
    token: Option<String>,
    overview_timeout: Duration,
    short_timeout: Duration,
    max_body_bytes: usize,
    paper_search_timeout: Duration,
    paper_text_timeout: Duration,
}

impl ResearchClient {
    /// Build a client from a `--researcher-url` value, enforcing Section 4.2's
    /// URL/SSRF validation, disabling redirects, and setting the 2 s connect
    /// timeout.
    pub fn new(raw_url: &str) -> Result<Self, String> {
        let validated = validate_researcher_url(raw_url)?;
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .map_err(|e| format!("building researcher HTTP client: {e}"))?;
        Ok(Self {
            base: validated.base,
            http,
            token: None,
            overview_timeout: OVERVIEW_TIMEOUT,
            short_timeout: SHORT_TIMEOUT,
            max_body_bytes: MAX_BODY_BYTES,
            paper_search_timeout: PAPER_SEARCH_TIMEOUT,
            paper_text_timeout: PAPER_TEXT_TIMEOUT,
        })
    }

    /// Send `token` as a bearer token with every request, for a researcher
    /// started with `serve --token-file`.
    pub fn with_token(mut self, token: Option<String>) -> Self {
        self.token = token;
        self
    }

    /// A GET of `url`, with the bearer token when one is set.
    fn request(&self, url: &str) -> reqwest::RequestBuilder {
        let req = self.http.get(url);
        match &self.token {
            Some(t) => req.bearer_auth(t),
            None => req,
        }
    }

    /// Override the paper corpus timeouts (for tests).
    #[doc(hidden)]
    pub fn with_paper_timeouts(mut self, search: Duration, text: Duration) -> Self {
        self.paper_search_timeout = search;
        self.paper_text_timeout = text;
        self
    }

    /// Override request timeouts (for tests).
    #[doc(hidden)]
    pub fn with_timeouts(mut self, overview_timeout: Duration, short_timeout: Duration) -> Self {
        self.overview_timeout = overview_timeout;
        self.short_timeout = short_timeout;
        self
    }

    /// Override response body cap in bytes (for tests).
    #[doc(hidden)]
    pub fn with_max_body_bytes(mut self, max_body_bytes: usize) -> Self {
        self.max_body_bytes = max_body_bytes;
        self
    }

    pub fn base_url(&self) -> &str {
        &self.base
    }

    pub async fn health(&self) -> Result<HealthWire, ResearchError> {
        let url = format!("{}/api/v1/health", self.base);
        self.get_json(&url, &[], self.short_timeout).await
    }

    pub async fn overview(&self, query: &OverviewQuery) -> Result<OverviewWire, ResearchError> {
        let url = format!("{}/api/v1/overview", self.base);
        let pairs = query.to_pairs();
        self.get_json(&url, &pairs, self.overview_timeout).await
    }

    pub async fn day(
        &self,
        day: NaiveDate,
        exclude_projects: &[String],
    ) -> Result<DayWire, ResearchError> {
        let formatted = day.format("%Y-%m-%d");
        let url = format!("{}/api/v1/day/{formatted}", self.base);
        let mut pairs = Vec::new();
        if !exclude_projects.is_empty() {
            pairs.push(("exclude_projects", exclude_projects.join(",")));
        }
        self.get_json(&url, &pairs, self.short_timeout).await
    }

    pub async fn papers(&self, query: &PapersQuery) -> Result<PapersWire, ResearchError> {
        let url = format!("{}/api/v1/papers", self.base);
        let pairs = query.to_pairs();
        self.get_json(&url, &pairs, self.overview_timeout).await
    }

    pub async fn paper_detail(
        &self,
        paper_id: &str,
        exclude_projects: &[String],
    ) -> Result<PaperDetailWire, ResearchError> {
        validate_arxiv_id(paper_id).map_err(ResearchError::BadRequest)?;
        let url = format!("{}/api/v1/papers/{paper_id}", self.base);
        let mut pairs = Vec::new();
        if !exclude_projects.is_empty() {
            pairs.push(("exclude_projects", exclude_projects.join(",")));
        }
        self.get_json(&url, &pairs, self.short_timeout).await
    }

    pub async fn digest(&self, query: &DigestQuery) -> Result<DigestWire, ResearchError> {
        let url = format!("{}/api/v1/digest", self.base);
        let pairs = query.to_pairs();
        self.get_json(&url, &pairs, self.short_timeout).await
    }

    pub async fn feedback(&self, query: &FeedbackQuery) -> Result<FeedbackWire, ResearchError> {
        let url = format!("{}/api/v1/feedback", self.base);
        let pairs = query.to_pairs();
        self.get_json(&url, &pairs, self.short_timeout).await
    }

    pub async fn runs(&self, query: &RunsQuery) -> Result<RunsWire, ResearchError> {
        let url = format!("{}/api/v1/runs", self.base);
        let pairs = query.to_pairs();
        self.get_json(&url, &pairs, self.short_timeout).await
    }

    /// Call an arbitrary `/api/v1/<suffix>` path (used in tests for `not_found`
    /// vs `unknown_route` mapping without exposing raw passthrough to handlers).
    #[doc(hidden)]
    pub async fn get_raw_v1_for_test<T: DeserializeOwned>(
        &self,
        suffix: &str,
    ) -> Result<T, ResearchError> {
        let url = format!("{}/api/v1/{}", self.base, suffix.trim_start_matches('/'));
        self.get_json(&url, &[], self.short_timeout).await
    }

    /// Full-text search of the corpus's titles and abstracts.
    pub async fn paper_search(
        &self,
        query: &PaperSearchQuery,
    ) -> Result<PaperSearchWire, CorpusError> {
        let url = format!("{}/api/v1/papers/search", self.base);
        let pairs = query.to_pairs();
        self.get_corpus(&url, &pairs, self.paper_search_timeout)
            .await
    }

    /// A paper's extracted text, page by page. The researcher mirrors and
    /// extracts the PDF the first time a paper is asked for.
    pub async fn paper_text(&self, paper_id: &str) -> Result<PaperTextWire, CorpusError> {
        validate_arxiv_id(paper_id).map_err(|message| CorpusError::Status {
            status: 400,
            code: "bad_request".into(),
            message,
        })?;
        let url = format!("{}/api/v1/papers/{paper_id}/text", self.base);
        self.get_corpus(&url, &[], self.paper_text_timeout).await
    }

    async fn get_corpus<T: DeserializeOwned>(
        &self,
        url: &str,
        query: &[(&'static str, String)],
        timeout: Duration,
    ) -> Result<T, CorpusError> {
        let req = self.request(url).timeout(timeout).query(query);
        let resp = req
            .send()
            .await
            .map_err(|e| corpus_transport_error(url, e))?;
        let status = resp.status();
        if status == StatusCode::OK {
            let bytes =
                read_bounded(resp, self.max_body_bytes, url)
                    .await
                    .map_err(|e| match e {
                        ResearchError::GatewayTimeout(_) => CorpusError::Timeout,
                        ResearchError::ServiceUnavailable(_) => CorpusError::Unreachable,
                        _ => CorpusError::Invalid,
                    })?;
            return serde_json::from_slice::<T>(&bytes).map_err(|e| {
                tracing::warn!(url, error = %e, "invalid JSON from researcher serve");
                CorpusError::Invalid
            });
        }
        let body = read_error_body(resp).await;
        let (code, message) = match serde_json::from_slice::<ErrorEnvelopeWire>(&body) {
            Ok(env) => (env.error.code, env.error.message),
            Err(_) => (String::new(), String::new()),
        };
        tracing::warn!(
            url,
            status = status.as_u16(),
            code,
            message,
            "researcher serve refused a corpus request"
        );
        Err(CorpusError::Status {
            status: status.as_u16(),
            code,
            message,
        })
    }

    async fn get_json<T: DeserializeOwned>(
        &self,
        url: &str,
        query: &[(&'static str, String)],
        timeout: Duration,
    ) -> Result<T, ResearchError> {
        let req = self.request(url).timeout(timeout).query(query);
        let resp = req.send().await.map_err(|e| map_transport_error(url, e))?;
        let status = resp.status();
        if status == StatusCode::OK {
            let bytes = read_bounded(resp, self.max_body_bytes, url).await?;
            return serde_json::from_slice::<T>(&bytes).map_err(|e| {
                tracing::warn!(url, error = %e, "invalid JSON from researcher serve");
                ResearchError::BadGateway("Research service returned an invalid response.".into())
            });
        }
        Err(map_error_response(url, status, resp).await)
    }
}

fn map_transport_error(url: &str, err: reqwest::Error) -> ResearchError {
    if err.is_timeout() {
        tracing::warn!(url, error = %err, "researcher request timed out");
        ResearchError::GatewayTimeout(
            "Research service timed out; try a narrower filter or date range.".into(),
        )
    } else {
        tracing::warn!(url, error = %err, "researcher request failed");
        ResearchError::ServiceUnavailable("Research service is unavailable.".into())
    }
}

fn corpus_transport_error(url: &str, err: reqwest::Error) -> CorpusError {
    tracing::warn!(url, error = %err, "researcher corpus request failed");
    if err.is_timeout() {
        CorpusError::Timeout
    } else {
        CorpusError::Unreachable
    }
}

async fn read_bounded(
    mut resp: reqwest::Response,
    limit: usize,
    url: &str,
) -> Result<Vec<u8>, ResearchError> {
    if let Some(len) = resp.content_length()
        && len > limit as u64
    {
        tracing::warn!(
            url,
            content_length = len,
            limit,
            "researcher response exceeded body cap"
        );
        return Err(ResearchError::BadGateway(
            "Research service returned an oversized response.".into(),
        ));
    }
    let cap = resp
        .content_length()
        .and_then(|n| usize::try_from(n).ok())
        .map(|n| n.min(limit))
        .unwrap_or(0);
    let mut buf = Vec::with_capacity(cap);
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| map_transport_error(url, e))?
    {
        if buf.len().saturating_add(chunk.len()) > limit {
            tracing::warn!(
                url,
                bytes = buf.len().saturating_add(chunk.len()),
                limit,
                "researcher response stream exceeded body cap"
            );
            return Err(ResearchError::BadGateway(
                "Research service returned an oversized response.".into(),
            ));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

async fn read_error_body(mut resp: reqwest::Response) -> Vec<u8> {
    let mut buf = Vec::new();
    while let Ok(Some(chunk)) = resp.chunk().await {
        let take = chunk
            .len()
            .min(MAX_ERROR_BODY_BYTES.saturating_sub(buf.len()));
        buf.extend_from_slice(&chunk[..take]);
        if buf.len() >= MAX_ERROR_BODY_BYTES {
            break;
        }
    }
    buf
}

async fn map_error_response(
    url: &str,
    status: StatusCode,
    resp: reqwest::Response,
) -> ResearchError {
    let body = read_error_body(resp).await;
    let envelope = serde_json::from_slice::<ErrorEnvelopeWire>(&body).ok();
    match status.as_u16() {
        400 => {
            let msg = envelope
                .map(|e| e.error.message)
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| "Invalid request parameters.".into());
            ResearchError::BadRequest(msg)
        }
        404 => match envelope {
            Some(env) if env.error.code == "not_found" => {
                let msg = if env.error.message.is_empty() {
                    "Not found.".into()
                } else {
                    env.error.message
                };
                ResearchError::NotFound(msg)
            }
            _ => {
                ResearchError::NotImplemented("This view requires a newer researcher serve.".into())
            }
        },
        503 => {
            let msg = envelope
                .map(|e| e.error.message)
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| "Research service is temporarily unavailable.".into());
            ResearchError::ServiceUnavailable(msg)
        }
        401 => {
            tracing::warn!(
                url,
                "researcher serve refused this server's token; check --researcher-token-file"
            );
            ResearchError::BadGateway("Research service refused this server's credentials.".into())
        }
        504 => ResearchError::GatewayTimeout(
            "Research service timed out; try a narrower filter or date range.".into(),
        ),
        code => {
            tracing::warn!(
                url,
                status = code,
                "unexpected HTTP status from researcher serve"
            );
            ResearchError::BadGateway("Research service returned an invalid response.".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_validation_accepts_safe_urls_and_normalizes_trailing_slash() {
        let u = validate_researcher_url("http://127.0.0.1:8095/").unwrap();
        assert_eq!(u.base, "http://127.0.0.1:8095");
        assert!(!u.warn_non_loopback_http);

        let u = validate_researcher_url("http://localhost:8095").unwrap();
        assert_eq!(u.base, "http://localhost:8095");
        assert!(!u.warn_non_loopback_http);

        let u = validate_researcher_url("http://[::1]:8095/").unwrap();
        assert_eq!(u.base, "http://[::1]:8095");
        assert!(!u.warn_non_loopback_http);

        let u = validate_researcher_url("https://research.internal:8443/").unwrap();
        assert_eq!(u.base, "https://research.internal:8443");
        assert!(!u.warn_non_loopback_http);

        // Non-loopback http is accepted with a startup warning flag.
        let u = validate_researcher_url("http://research.internal:8095").unwrap();
        assert_eq!(u.base, "http://research.internal:8095");
        assert!(u.warn_non_loopback_http);

        let u = validate_researcher_url("http://10.0.0.5:8095").unwrap();
        assert_eq!(u.base, "http://10.0.0.5:8095");
        assert!(u.warn_non_loopback_http);
    }

    #[test]
    fn url_validation_rejects_bad_schemes_parts_and_ssrf_targets() {
        let bad = [
            "",
            "   ",
            "ftp://127.0.0.1:8095",
            "file:///etc/passwd",
            "gopher://127.0.0.1:8095",
            "127.0.0.1:8095",
            "http://user:pass@127.0.0.1:8095",
            "http://user@127.0.0.1:8095",
            "http://@127.0.0.1:8095",
            "http://127.0.0.1:8095?foo=1",
            "http://127.0.0.1:8095?",
            "http://127.0.0.1:8095#frag",
            "http://127.0.0.1:8095#",
            "http://127.0.0.1:8095/api",
            "http://127.0.0.1:8095/api/v1",
            "http://127.0.0.1:8095//",
            // Link-local / cloud metadata / unspecified
            "http://169.254.169.254",
            "http://169.254.0.1:8095",
            "http://0.0.0.0:8095",
            "http://[::]:8095",
            "http://[fe80::1]:8095",
            "http://[febf::1]:8095",
            "http://[fd00:ec2::254]:8095",
            "http://[::ffff:169.254.169.254]:8095",
            "http://[::ffff:169.254.0.1]:8095",
            "http://[::ffff:0.0.0.0]:8095",
            "http://[0:0:0:0:0:ffff:a9fe:a9fe]:8095",
        ];
        for raw in bad {
            assert!(
                validate_researcher_url(raw).is_err(),
                "expected rejection for {raw:?}"
            );
        }
    }

    #[test]
    fn arxiv_id_validation_matches_unversioned_syntax() {
        for ok in [
            "2612.00001",
            "0704.0001",
            "cs/0701001",
            "astro-ph.CO/0701001",
            "quant-ph/0101001",
        ] {
            assert!(validate_arxiv_id(ok).is_ok(), "expected ok for {ok:?}");
            assert_eq!(
                arxiv_abs_url(ok).as_deref(),
                Some(format!("https://arxiv.org/abs/{ok}").as_str())
            );
            assert_eq!(
                research_paper_url(ok).as_deref(),
                Some(format!("/research/papers/{ok}").as_str())
            );
        }
        for bad in [
            "",
            "2612.00001v1",
            "../etc/passwd",
            "cs/0701001?x=1",
            "cs/0701001#f",
            "2612.001",
            "2612.000001",
            "CS/0701001",
            "cs/070100",
            "cs/0701001/extra",
            "javascript:alert(1)",
            "/2612.00001",
            "2612.00001/",
            "2612.00001%2f",
            "2612.00001\n",
        ] {
            assert!(validate_arxiv_id(bad).is_err(), "expected err for {bad:?}");
            assert!(arxiv_abs_url(bad).is_none());
            assert!(research_paper_url(bad).is_none());
        }
    }

    #[test]
    fn parse_date_requires_canonical_yyyy_mm_dd_within_bounds() {
        assert_eq!(
            parse_date("2026-12-16").unwrap(),
            NaiveDate::from_ymd_opt(2026, 12, 16).unwrap()
        );
        for bad in [
            "",
            "2026-1-5",
            "2026-13-01",
            "2026-02-29",
            "0999-12-31",
            "10000-01-01",
            "+2026-12-16",
            "2026-12-16T00:00:00Z",
        ] {
            assert!(parse_date(bad).is_err(), "expected err for {bad:?}");
        }
    }

    #[test]
    fn strip_url_userinfo_handles_schemeless_protocol_relative_ipv6_and_query_at() {
        assert_eq!(
            strip_url_userinfo("http://alice:hunter2@127.0.0.1:8090/v1"),
            "http://127.0.0.1:8090/v1"
        );
        assert_eq!(
            strip_url_userinfo("alice:hunter2@127.0.0.1:8090/v1"),
            "127.0.0.1:8090/v1"
        );
        assert_eq!(
            strip_url_userinfo("//alice:hunter2@127.0.0.1:8090/v1"),
            "//127.0.0.1:8090/v1"
        );
        assert_eq!(
            strip_url_userinfo("http://user:pass@[::1]:8080/v1"),
            "http://[::1]:8080/v1"
        );
        assert_eq!(
            strip_url_userinfo("http://example.com/v1?email=a@b.com#c@d"),
            "http://example.com/v1?email=a@b.com#c@d"
        );
    }
}
