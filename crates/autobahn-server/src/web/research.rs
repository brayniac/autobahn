//! `/research`, `/research.json`, `/research/day/{date}`,
//! `/research/day.json/{date}`, `/research/papers`, `/research/papers.json`,
//! `/research/papers/{*id}`, `/research/papers.json/{*id}`,
//! `/research/digest`, `/research/digest.json`, `/research/feedback`, and
//! `/research/feedback.json` handlers.
//!
//! Every HTML route and its `.json` sibling share one builder returning
//! `Result<Data, ResearchError>`. HTML handlers render `Err` through
//! `ErrorPage` (with `research_enabled: true`); `.json` handlers render `Err`
//! as `application/json` `{ "error": "..." }` with the same status code.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use askama::Template;
use axum::Extension;
use axum::extract::{Path, RawQuery, State};
use axum::http::header;
use axum::response::{Html, IntoResponse, Response};
use chrono::{Datelike, Duration};

use super::research_client::{
    ActivityWire, DaySummaryWire, DigestQuery, FeedbackQuery, FeedbackStatsWire,
    FeedbackSummaryWire, FlagRowWire, MAX_YEAR, MIN_YEAR, MirrorSummaryWire, OverviewQuery,
    PaperVerdictWire, PapersQuery, ResearchClient, ResearchError, RunRowWire, RunSlotWire,
    RunsQuery, RunsWire, arxiv_abs_url, parse_date, research_paper_url, strip_url_userinfo,
    validate_arxiv_id,
};
use super::{ErrorPage, Hidden, Ui, app, usage, viewer};
use crate::service::{LiveTaskStatus, LiveTaskTriage, Service};

const MAX_WEEKS: i64 = 156;
const MAX_SEARCH_BYTES: usize = 200;
const MAX_PAGE_SIZE: usize = 200;
const DEFAULT_PAPERS_PAGE_SIZE: usize = 50;
const MAX_PAPERS_PAGE_SIZE: usize = 100;
const MAX_REASONS_LIMIT: usize = 200;

/// HTML response error for `/research*` pages: renders `ErrorPage` with the
/// `Research` nav tab kept visible.
pub(super) struct ResearchHtmlError(pub ResearchError);

/// JSON response error for `/research*.json` endpoints: renders
/// `application/json` `{ "error": "..." }`.
pub(super) struct ResearchJsonError(pub ResearchError);

impl From<ResearchError> for ResearchHtmlError {
    fn from(e: ResearchError) -> Self {
        Self(e)
    }
}

impl From<ResearchError> for ResearchJsonError {
    fn from(e: ResearchError) -> Self {
        Self(e)
    }
}

impl From<app::ShellError> for ResearchHtmlError {
    fn from(e: app::ShellError) -> Self {
        tracing::error!(error = %e, "research web ui shell");
        Self(ResearchError::Internal(
            "The page could not be rendered.".into(),
        ))
    }
}

impl IntoResponse for ResearchHtmlError {
    fn into_response(self) -> Response {
        let status = self.0.status();
        let page = ErrorPage {
            title: status.canonical_reason().unwrap_or("Error").to_string(),
            message: self.0.message().to_string(),
            research_enabled: true,
        };
        match page.render() {
            Ok(body) => (status, Html(body)).into_response(),
            Err(_) => status.into_response(),
        }
    }
}

impl IntoResponse for ResearchJsonError {
    fn into_response(self) -> Response {
        let status = self.0.status();
        let payload = serde_json::json!({ "error": self.0.message() });
        (
            status,
            [(header::CONTENT_TYPE, "application/json")],
            usage::safe_json(&payload),
        )
            .into_response()
    }
}

fn map_service_err(err: crate::error::Error) -> ResearchError {
    tracing::error!(error = %err, "research web ui service");
    ResearchError::Internal("The server could not read this page.".into())
}

fn client_from(ui: &Ui) -> Result<&ResearchClient, ResearchError> {
    ui.research
        .as_deref()
        .ok_or_else(|| ResearchError::NotFound("research portal is not enabled".into()))
}

fn percent_decode(raw: &str) -> Result<String, ResearchError> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' => {
                if i + 2 >= bytes.len() {
                    return Err(ResearchError::BadRequest(
                        "invalid percent-encoding in query string".into(),
                    ));
                }
                let hi = hex_val(bytes[i + 1]);
                let lo = hex_val(bytes[i + 2]);
                match (hi, lo) {
                    (Some(h), Some(l)) => {
                        out.push((h << 4) | l);
                        i += 3;
                    }
                    _ => {
                        return Err(ResearchError::BadRequest(
                            "invalid percent-encoding in query string".into(),
                        ));
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out)
        .map_err(|_| ResearchError::BadRequest("query string is not valid UTF-8".into()))
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_overview_query(raw: Option<&str>) -> Result<OverviewQuery, ResearchError> {
    let mut q = OverviewQuery::default();
    let Some(raw) = raw else {
        return Ok(q);
    };
    for pair in raw.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let k = percent_decode(k)?;
        let v = percent_decode(v)?;
        let set = (!v.is_empty()).then_some(v.as_str());
        match k.as_str() {
            "weeks" => {
                let w: i64 = v.parse().ok().filter(|w| *w >= 1).ok_or_else(|| {
                    ResearchError::BadRequest(format!("weeks must be a whole number from 1: {v:?}"))
                })?;
                q.weeks = Some(w.min(MAX_WEEKS));
            }
            "until" => {
                q.until = set
                    .map(|s| parse_date(s).map_err(ResearchError::BadRequest))
                    .transpose()?;
            }
            "sort" => {
                q.sort = set
                    .map(|s| match s {
                        "project" | "verdict" | "title" | "submitted" | "task" => Ok(s.to_string()),
                        _ => Err(ResearchError::BadRequest(format!(
                            "sort must be project, verdict, title, submitted or task: {s:?}"
                        ))),
                    })
                    .transpose()?;
            }
            "order" => {
                q.order = set
                    .map(|s| match s {
                        "asc" | "desc" => Ok(s.to_string()),
                        _ => Err(ResearchError::BadRequest(format!(
                            "order must be asc or desc: {s:?}"
                        ))),
                    })
                    .transpose()?;
            }
            "project" => {
                q.project = set.map(str::to_string);
            }
            "verdict" => {
                q.verdict = set
                    .map(|s| match s {
                        "strong" | "weak" => Ok(s.to_string()),
                        _ => Err(ResearchError::BadRequest(format!(
                            "verdict must be strong or weak: {s:?}"
                        ))),
                    })
                    .transpose()?;
            }
            "task" => {
                q.task = set
                    .map(|s| match s {
                        "posted" | "awaiting" | "none" => Ok(s.to_string()),
                        _ => Err(ResearchError::BadRequest(format!(
                            "task must be posted, awaiting or none: {s:?}"
                        ))),
                    })
                    .transpose()?;
            }
            "q" => {
                if v.len() > MAX_SEARCH_BYTES {
                    return Err(ResearchError::BadRequest(format!(
                        "q must be at most {MAX_SEARCH_BYTES} bytes"
                    )));
                }
                q.q = set.map(str::to_string);
            }
            "page" => {
                q.page = set
                    .map(|s| {
                        s.parse::<usize>().ok().filter(|p| *p >= 1).ok_or_else(|| {
                            ResearchError::BadRequest(format!(
                                "page must be a whole number from 1: {s:?}"
                            ))
                        })
                    })
                    .transpose()?;
            }
            "page_size" => {
                q.page_size = set
                    .map(|s| {
                        s.parse::<usize>()
                            .ok()
                            .filter(|n| (1..=MAX_PAGE_SIZE).contains(n))
                            .ok_or_else(|| {
                                ResearchError::BadRequest(format!(
                                    "page_size must be a whole number from 1 to {MAX_PAGE_SIZE}: {s:?}"
                                ))
                            })
                    })
                    .transpose()?;
            }
            _ => {
                return Err(ResearchError::BadRequest(format!(
                    "unknown parameter {k:?}"
                )));
            }
        }
    }
    Ok(q)
}

fn reject_any_query(raw: Option<&str>) -> Result<(), ResearchError> {
    let Some(raw) = raw else {
        return Ok(());
    };
    if let Some(pair) = raw.split('&').find(|p| !p.is_empty()) {
        let (k, _) = pair.split_once('=').unwrap_or((pair, ""));
        let k = percent_decode(k)?;
        return Err(ResearchError::BadRequest(format!(
            "unknown parameter {k:?}"
        )));
    }
    Ok(())
}

fn parse_papers_query(raw: Option<&str>) -> Result<PapersQuery, ResearchError> {
    let mut q = PapersQuery::default();
    let Some(raw) = raw else {
        return Ok(q);
    };
    for pair in raw.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let k = percent_decode(k)?;
        let v = percent_decode(v)?;
        let trimmed = v.trim();
        let set = (!trimmed.is_empty()).then_some(trimmed);
        match k.as_str() {
            "title" | "author" => {
                if trimmed.len() > MAX_SEARCH_BYTES {
                    return Err(ResearchError::BadRequest(format!(
                        "{k} must be at most {MAX_SEARCH_BYTES} bytes"
                    )));
                }
                let val = set.map(str::to_string);
                if k == "title" {
                    q.title = val;
                } else {
                    q.author = val;
                }
            }
            "category" => {
                q.category = set.map(str::to_string);
            }
            "since" => {
                q.since = set
                    .map(|s| parse_date(s).map_err(ResearchError::BadRequest))
                    .transpose()?;
            }
            "until" => {
                q.until = set
                    .map(|s| parse_date(s).map_err(ResearchError::BadRequest))
                    .transpose()?;
            }
            "page" => {
                q.page = set
                    .map(|s| {
                        s.parse::<usize>().ok().filter(|p| *p >= 1).ok_or_else(|| {
                            ResearchError::BadRequest(format!(
                                "page must be a whole number from 1: {s:?}"
                            ))
                        })
                    })
                    .transpose()?;
            }
            "page_size" => {
                q.page_size = set
                    .map(|s| {
                        s.parse::<usize>()
                            .ok()
                            .filter(|n| (1..=MAX_PAPERS_PAGE_SIZE).contains(n))
                            .ok_or_else(|| {
                                ResearchError::BadRequest(format!(
                                    "page_size must be a whole number from 1 to {MAX_PAPERS_PAGE_SIZE}: {s:?}"
                                ))
                            })
                    })
                    .transpose()?;
            }
            "include_categories" => {
                q.include_categories = set
                    .map(|s| match s {
                        "true" => Ok(true),
                        "false" => Ok(false),
                        _ => Err(ResearchError::BadRequest(format!(
                            "include_categories must be true or false: {s:?}"
                        ))),
                    })
                    .transpose()?;
            }
            _ => {
                return Err(ResearchError::BadRequest(format!(
                    "unknown parameter {k:?}"
                )));
            }
        }
    }
    Ok(q)
}

fn parse_digest_query(raw: Option<&str>) -> Result<DigestQuery, ResearchError> {
    let mut q = DigestQuery::default();
    let Some(raw) = raw else {
        return Ok(q);
    };
    for pair in raw.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let k = percent_decode(k)?;
        let v = percent_decode(v)?;
        let trimmed = v.trim();
        let set = (!trimmed.is_empty()).then_some(trimmed);
        match k.as_str() {
            "mode" => {
                q.mode = set
                    .map(|s| match s {
                        "date" | "pending" => Ok(s.to_string()),
                        _ => Err(ResearchError::BadRequest(format!(
                            "mode must be date or pending: {s:?}"
                        ))),
                    })
                    .transpose()?;
            }
            "date" => {
                q.date = set
                    .map(|s| parse_date(s).map_err(ResearchError::BadRequest))
                    .transpose()?;
            }
            "project" => {
                q.project = set.map(str::to_string);
            }
            _ => {
                return Err(ResearchError::BadRequest(format!(
                    "unknown parameter {k:?}"
                )));
            }
        }
    }
    if q.mode.as_deref() == Some("pending") && q.date.is_some() {
        return Err(ResearchError::BadRequest(
            "date cannot be used with mode=pending".into(),
        ));
    }
    Ok(q)
}

fn parse_feedback_query(raw: Option<&str>) -> Result<FeedbackQuery, ResearchError> {
    let mut q = FeedbackQuery::default();
    let Some(raw) = raw else {
        return Ok(q);
    };
    for pair in raw.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let k = percent_decode(k)?;
        let v = percent_decode(v)?;
        let trimmed = v.trim();
        let set = (!trimmed.is_empty()).then_some(trimmed);
        match k.as_str() {
            "since" => {
                q.since = set
                    .map(|s| parse_date(s).map_err(ResearchError::BadRequest))
                    .transpose()?;
            }
            "until" => {
                q.until = set
                    .map(|s| parse_date(s).map_err(ResearchError::BadRequest))
                    .transpose()?;
            }
            "project" => {
                q.project = set.map(str::to_string);
            }
            "reasons_limit" => {
                q.reasons_limit = set
                    .map(|s| {
                        s.parse::<usize>()
                            .ok()
                            .filter(|n| (1..=MAX_REASONS_LIMIT).contains(n))
                            .ok_or_else(|| {
                                ResearchError::BadRequest(format!(
                                    "reasons_limit must be a whole number from 1 to {MAX_REASONS_LIMIT}: {s:?}"
                                ))
                            })
                    })
                    .transpose()?;
            }
            _ => {
                return Err(ResearchError::BadRequest(format!(
                    "unknown parameter {k:?}"
                )));
            }
        }
    }
    Ok(q)
}

/// Reject `?project=<hidden>` with the exact `400` status and message format
/// that `researcher serve` returns for an unknown project (`portal::UnknownProject`),
/// preventing existence probing (`docs/research-portal.md` Section 4.1).
fn unknown_project_error(raw: &str) -> ResearchError {
    ResearchError::BadRequest(format!(
        "project {raw:?} is not the autobahn key or the name of any profile"
    ))
}

fn map_activity(a: ActivityWire) -> app::ResearchActivity {
    app::ResearchActivity {
        recent_minutes: a.recent_minutes,
        recent_judged: a.recent_judged,
        rate_per_min: a.rate_per_min,
        latest_judged_at: a.latest_judged_at,
        remaining_pairs_in_window: a.remaining_pairs_in_window,
        eta_seconds: a.eta_seconds,
    }
}

fn map_day_summary(d: DaySummaryWire) -> app::ResearchDaySummary {
    app::ResearchDaySummary {
        papers: d.papers,
        judged_pairs: d.judged_pairs,
        expected_pairs: d.expected_pairs,
        strong: d.strong,
        weak: d.weak,
        harvest_state: d.harvest_state,
        harvest_final_days: d.harvest_final_days,
        harvest_required_days: d.harvest_required_days,
    }
}

fn build_live_task(
    task_ref: Option<&String>,
    live: Option<&LiveTaskStatus>,
) -> Option<app::ResearchLiveTask> {
    task_ref.map(|raw_ref| match live {
        Some(lt) => {
            let inbox_href = (lt.triage == LiveTaskTriage::Proposed)
                .then(|| format!("/p/{}?proposed=true", lt.project));
            app::ResearchLiveTask {
                status: lt.triage.as_str(),
                canonical_ref: lt.canonical_ref.clone(),
                project: Some(lt.project.clone()),
                project_status: Some(lt.project_status.clone()),
                state: Some(lt.state.as_str().to_string()),
                proposed: lt.proposed,
                href: Some(format!("/t/{}", lt.canonical_ref)),
                inbox_href,
            }
        }
        None => app::ResearchLiveTask {
            status: "missing",
            canonical_ref: raw_ref.clone(),
            project: None,
            project_status: None,
            state: None,
            proposed: false,
            href: None,
            inbox_href: None,
        },
    })
}

fn task_ref_is_hidden(
    task_ref: Option<&str>,
    live: Option<&LiveTaskStatus>,
    hidden: &Hidden,
) -> bool {
    if live.is_some_and(|lt| hidden.has_ignore_case(&lt.project)) {
        return true;
    }
    live.is_none()
        && task_ref
            .and_then(|r| r.rsplit_once('-'))
            .is_some_and(|(k, _)| hidden.has_ignore_case(k))
}

fn map_flag_row(
    f: FlagRowWire,
    live_map: &HashMap<String, LiveTaskStatus>,
    hidden: &Hidden,
) -> Option<app::ResearchFlagRow> {
    // Defense-in-depth: drop any row whose upstream project OR resolved
    // canonical project is hidden (covers stale refs after rename/merge or
    // an older researcher ignoring exclude_projects).
    if f.project
        .as_deref()
        .is_some_and(|p| hidden.has_ignore_case(p))
    {
        return None;
    }
    let live = f.task_ref.as_deref().and_then(|r| live_map.get(r));
    if task_ref_is_hidden(f.task_ref.as_deref(), live, hidden) {
        return None;
    }
    let live_task = build_live_task(f.task_ref.as_ref(), live);
    let paper_href = research_paper_url(&f.paper_id);
    let arxiv_url = arxiv_abs_url(&f.paper_id);
    Some(app::ResearchFlagRow {
        day: f.day,
        paper_id: f.paper_id,
        paper_href,
        arxiv_url,
        title: f.title,
        profile: f.profile,
        project: f.project,
        verdict: f.verdict,
        matches: f.matches,
        summary: f.summary,
        judged_at: f.judged_at,
        task_ref: f.task_ref,
        task_status: f.task_status,
        live_task,
        feedback: f.feedback.map(|fb| app::ResearchFeedback {
            answer: fb.answer,
            source: fb.source,
            reason: fb.reason,
            answered_at: fb.answered_at,
        }),
    })
}

fn map_paper_verdict(
    v: PaperVerdictWire,
    live_map: &HashMap<String, LiveTaskStatus>,
    hidden: &Hidden,
    hidden_profile_names: &HashSet<String>,
) -> Option<app::ResearchPaperVerdict> {
    if v.project
        .as_deref()
        .is_some_and(|p| hidden.has_ignore_case(p))
        || hidden_profile_names.contains(&v.profile)
    {
        return None;
    }
    let live = v.task_ref.as_deref().and_then(|r| live_map.get(r));
    if task_ref_is_hidden(v.task_ref.as_deref(), live, hidden) {
        return None;
    }
    let live_task = build_live_task(v.task_ref.as_ref(), live);
    Some(app::ResearchPaperVerdict {
        profile: v.profile,
        project: v.project,
        verdict: v.verdict,
        summary: v.summary,
        task_ref: v.task_ref,
        live_task,
    })
}

fn map_run_row(r: RunRowWire) -> app::ResearchRunRow {
    app::ResearchRunRow {
        id: r.id,
        kind: r.kind,
        started_at: r.started_at,
        finished_at: r.finished_at,
        updated_at: r.updated_at,
        done: r.done,
        total: r.total,
        url: r.url.map(|u| strip_url_userinfo(&u)),
        status: r.status,
    }
}

fn map_run_slot(s: RunSlotWire) -> app::ResearchRunSlot {
    app::ResearchRunSlot {
        current: s.current.map(map_run_row),
        last: s.last.map(map_run_row),
    }
}

fn map_mirror_summary(m: MirrorSummaryWire) -> app::ResearchMirrorSummary {
    app::ResearchMirrorSummary {
        pdfs_stored: m.pdfs_stored,
        pdfs_bytes: m.pdfs_bytes,
        texts_ok: m.texts_ok,
        texts_empty: m.texts_empty,
        texts_failed: m.texts_failed,
        last_target_wanted: m.last_target_wanted,
        last_run_at: m.last_run_at,
    }
}

fn map_runs(w: RunsWire) -> app::ResearchRunsData {
    app::ResearchRunsData {
        judge: map_run_slot(w.judge),
        daily: map_run_slot(w.daily),
        recent: w.recent.into_iter().map(map_run_row).collect(),
        mirror: w.mirror.map(map_mirror_summary),
    }
}

async fn research_overview_data(
    svc: &Service,
    ui: &Ui,
    raw_query: Option<&str>,
) -> Result<app::ResearchOverviewData, ResearchError> {
    let client = client_from(ui)?;
    let v = viewer();
    let hidden = Hidden::load(svc, &v, ui).await.map_err(map_service_err)?;
    let mut query = parse_overview_query(raw_query)?;
    if let Some(proj) = &query.project
        && hidden.has_ignore_case(proj)
    {
        return Err(unknown_project_error(proj));
    }
    query.exclude_projects = hidden.sorted_keys();

    let runs_query = RunsQuery::default();
    let (overview_res, runs_res) = tokio::join!(client.overview(&query), client.runs(&runs_query));
    let wire = overview_res?;
    let (runs, runs_note) = match runs_res {
        Ok(runs_wire) => (Some(map_runs(runs_wire)), None),
        Err(ResearchError::NotImplemented(_)) => (
            None,
            Some("Run status requires a newer researcher serve.".into()),
        ),
        Err(err) => {
            tracing::warn!(
                error = %err,
                "optional /api/v1/runs fetch failed; rendering /research without run status"
            );
            (None, Some("Run status is temporarily unavailable.".into()))
        }
    };

    let mut refs_seen = HashSet::new();
    let refs: Vec<String> = wire
        .flags
        .items
        .iter()
        .filter_map(|f| f.task_ref.as_ref())
        .filter(|r| refs_seen.insert((*r).clone()))
        .cloned()
        .collect();
    let live_map = svc
        .task_states_by_refs(&v, &refs)
        .await
        .map_err(map_service_err)?;

    let open_flags_map: HashMap<String, i64> = svc
        .open_flags_by_project(&v)
        .await
        .map_err(map_service_err)?
        .into_iter()
        .filter(|(k, _, _)| !hidden.has_ignore_case(k))
        .map(|(k, count, _)| (k, count))
        .collect();

    let profiles = wire
        .profiles
        .into_iter()
        .filter(|p| {
            !p.project
                .as_deref()
                .is_some_and(|k| hidden.has_ignore_case(k))
        })
        .map(|p| {
            let open_flags = p
                .project
                .as_deref()
                .and_then(|k| open_flags_map.get(&k.to_ascii_uppercase()).copied())
                .unwrap_or(0);
            app::ResearchProfile {
                name: p.name,
                project: p.project,
                title: p.title,
                open_flags,
            }
        })
        .collect();

    let raw_items_len = wire.flags.items.len();
    let items: Vec<app::ResearchFlagRow> = wire
        .flags
        .items
        .into_iter()
        .filter_map(|f| map_flag_row(f, &live_map, &hidden))
        .collect();
    let dropped_items = raw_items_len.saturating_sub(items.len());

    let sort = if wire.flags.sort.is_empty() {
        query
            .sort
            .clone()
            .unwrap_or_else(|| "submitted".to_string())
    } else {
        wire.flags.sort
    };
    let order = if wire.flags.order.is_empty() {
        query.order.clone().unwrap_or_else(|| {
            if sort == "submitted" {
                "desc".to_string()
            } else {
                "asc".to_string()
            }
        })
    } else {
        wire.flags.order
    };
    let page = if wire.flags.page == 0 {
        query.page.unwrap_or(1)
    } else {
        wire.flags.page
    };

    Ok(app::ResearchOverviewData {
        generated_at: wire.generated_at,
        model: wire.model,
        profiles,
        posting: app::ResearchPosting {
            enabled: wire.posting.enabled,
            post_from: wire.posting.post_from,
            rule: wire.posting.rule,
        },
        activity: map_activity(wire.activity),
        totals: app::ResearchTotals {
            days_7: app::ResearchWindowTotals {
                papers: wire.totals.days_7.papers,
                strong: wire.totals.days_7.strong,
                weak: wire.totals.days_7.weak,
                tasks: wire.totals.days_7.tasks,
            },
            days_30: app::ResearchWindowTotals {
                papers: wire.totals.days_30.papers,
                strong: wire.totals.days_30.strong,
                weak: wire.totals.days_30.weak,
                tasks: wire.totals.days_30.tasks,
            },
            all_time: app::ResearchAllTimeTotals {
                papers_stored: wire.totals.all_time.papers_stored,
                strong: wire.totals.all_time.strong,
                weak: wire.totals.all_time.weak,
                tasks: wire.totals.all_time.tasks,
            },
        },
        window: app::ResearchWindow {
            from: wire.window.from,
            until: wire.window.until,
            weeks: wire.window.weeks,
        },
        days: wire
            .days
            .into_iter()
            .map(|d| app::ResearchDayCell {
                day: d.day,
                summary: map_day_summary(d.summary),
            })
            .collect(),
        flags: app::ResearchFlags {
            total_matching: wire.flags.total_matching.saturating_sub(dropped_items),
            page,
            page_size: wire.flags.page_size,
            total_pages: wire.flags.total_pages.max(1),
            sort: sort.clone(),
            order: order.clone(),
            items,
        },
        runs,
        runs_note,
        query: app::ResearchOverviewQuery {
            weeks: query.weeks,
            until: query.until.map(|d| d.format("%Y-%m-%d").to_string()),
            project: query.project,
            verdict: query.verdict,
            task: query.task,
            q: query.q,
            sort,
            order,
            page,
            page_size: query.page_size,
        },
    })
}

async fn research_day_data(
    svc: &Service,
    ui: &Ui,
    raw_date: &str,
    raw_query: Option<&str>,
) -> Result<app::ResearchDayData, ResearchError> {
    let client = client_from(ui)?;
    reject_any_query(raw_query)?;
    let day = parse_date(raw_date).map_err(ResearchError::BadRequest)?;
    let v = viewer();
    let hidden = Hidden::load(svc, &v, ui).await.map_err(map_service_err)?;
    let exclude = hidden.sorted_keys();

    let wire = client.day(day, &exclude).await?;

    let mut refs_seen = HashSet::new();
    let refs: Vec<String> = wire
        .groups
        .iter()
        .flat_map(|g| g.flags.iter())
        .filter_map(|f| f.task_ref.as_ref())
        .filter(|r| refs_seen.insert((*r).clone()))
        .cloned()
        .collect();
    let live_map = svc
        .task_states_by_refs(&v, &refs)
        .await
        .map_err(map_service_err)?;

    let mut dropped_groups = 0usize;
    let groups = wire
        .groups
        .into_iter()
        .filter_map(|g| {
            if g.project
                .as_deref()
                .is_some_and(|k| hidden.has_ignore_case(k))
            {
                dropped_groups += 1;
                return None;
            }
            let raw_len = g.flags.len();
            let flags: Vec<app::ResearchFlagRow> = g
                .flags
                .into_iter()
                .filter_map(|f| map_flag_row(f, &live_map, &hidden))
                .collect();
            if flags.is_empty() {
                if raw_len > 0 {
                    dropped_groups += 1;
                }
                None
            } else {
                Some(app::ResearchDayGroup {
                    profile: g.profile,
                    project: g.project,
                    flags,
                })
            }
        })
        .collect();

    let prev_day = day
        .checked_sub_signed(Duration::days(1))
        .filter(|d| (MIN_YEAR..=MAX_YEAR).contains(&d.year()))
        .map(|d| d.format("%Y-%m-%d").to_string());
    let next_day = day
        .checked_add_signed(Duration::days(1))
        .filter(|d| (MIN_YEAR..=MAX_YEAR).contains(&d.year()))
        .map(|d| d.format("%Y-%m-%d").to_string());

    Ok(app::ResearchDayData {
        day: wire.day,
        prev_day,
        next_day,
        model: wire.model,
        profiles_count: wire.profiles_count.saturating_sub(dropped_groups),
        activity: map_activity(wire.activity),
        day_summary: map_day_summary(wire.day_summary),
        groups,
    })
}

async fn research_papers_data(
    svc: &Service,
    ui: &Ui,
    raw_query: Option<&str>,
) -> Result<app::ResearchPapersData, ResearchError> {
    let client = client_from(ui)?;
    let v = viewer();
    let hidden = Hidden::load(svc, &v, ui).await.map_err(map_service_err)?;
    let mut query = parse_papers_query(raw_query)?;
    query.exclude_projects = hidden.sorted_keys();

    let wire = client.papers(&query).await?;

    let mut refs_seen = HashSet::new();
    let refs: Vec<String> = wire
        .items
        .iter()
        .flat_map(|p| p.verdicts.iter())
        .filter_map(|verdict| verdict.task_ref.as_ref())
        .filter(|r| refs_seen.insert((*r).clone()))
        .cloned()
        .collect();
    let live_map = svc
        .task_states_by_refs(&v, &refs)
        .await
        .map_err(map_service_err)?;

    // Defense-in-depth: track any profile names tied to hidden projects in
    // `wire.profiles` or `wire.items[*].verdicts` so an older researcher that
    // ignored `exclude_projects` cannot leak them via `verdicts`,
    // `none_profiles`, or `unjudged_profiles`.
    let mut hidden_profile_names: HashSet<String> = wire
        .profiles
        .iter()
        .filter(|p| {
            p.project
                .as_deref()
                .is_some_and(|k| hidden.has_ignore_case(k))
        })
        .map(|p| p.name.clone())
        .collect();
    for item in &wire.items {
        for verdict in &item.verdicts {
            if verdict
                .project
                .as_deref()
                .is_some_and(|k| hidden.has_ignore_case(k))
            {
                hidden_profile_names.insert(verdict.profile.clone());
            }
        }
    }

    let profiles: Vec<app::ResearchPaperProfile> = wire
        .profiles
        .into_iter()
        .filter(|p| {
            !p.project
                .as_deref()
                .is_some_and(|k| hidden.has_ignore_case(k))
        })
        .map(|p| app::ResearchPaperProfile {
            name: p.name,
            project: p.project,
            title: p.title,
        })
        .collect();
    let visible_profile_names: HashSet<&str> = profiles.iter().map(|p| p.name.as_str()).collect();
    let keep_profile_name = |name: &String| {
        !hidden_profile_names.contains(name)
            && (visible_profile_names.contains(name.as_str()) || !hidden.has_ignore_case(name))
    };

    let items: Vec<app::ResearchPaperRow> = wire
        .items
        .into_iter()
        .map(|p| {
            let paper_href = research_paper_url(&p.id);
            let arxiv_url = arxiv_abs_url(&p.id);
            let verdicts = p
                .verdicts
                .into_iter()
                .filter_map(|verdict| {
                    map_paper_verdict(verdict, &live_map, &hidden, &hidden_profile_names)
                })
                .collect();
            let none_profiles = p
                .none_profiles
                .into_iter()
                .filter(keep_profile_name)
                .collect();
            let unjudged_profiles = p
                .unjudged_profiles
                .into_iter()
                .filter(keep_profile_name)
                .collect();
            app::ResearchPaperRow {
                id: p.id,
                paper_href,
                arxiv_url,
                submitted: p.submitted,
                submitted_day: p.submitted_day,
                title: p.title,
                authors: p.authors,
                abstract_text: p.abstract_text,
                primary_category: p.primary_category,
                other_categories: p.other_categories,
                verdicts,
                none_profiles,
                unjudged_profiles,
            }
        })
        .collect();

    let page = if wire.page == 0 {
        query.page.unwrap_or(1)
    } else {
        wire.page
    };
    let page_size = if wire.page_size == 0 {
        query.page_size.unwrap_or(DEFAULT_PAPERS_PAGE_SIZE)
    } else {
        wire.page_size
    };

    Ok(app::ResearchPapersData {
        model: wire.model,
        profiles,
        categories: wire.categories,
        category_matched: wire.category_matched,
        page,
        page_size,
        has_more: wire.has_more,
        items,
        query: app::ResearchPapersQuery {
            title: query.title,
            author: query.author,
            category: query.category,
            since: query.since.map(|d| d.format("%Y-%m-%d").to_string()),
            until: query.until.map(|d| d.format("%Y-%m-%d").to_string()),
            page,
            page_size: query.page_size,
            include_categories: query.include_categories,
        },
    })
}

fn digest_feedback_state(
    feedback: Option<&FeedbackSummaryWire>,
    live_task: Option<&app::ResearchLiveTask>,
    has_task_ref: bool,
) -> (&'static str, u8) {
    // Prefer live autobahn triage decisions over researcher.db's hourly-synced
    // (and insert-once) feedback row so reopening a declined task immediately
    // moves it to confirmed.
    match live_task.map(|lt| lt.status) {
        Some("accepted") => return ("confirmed", 0),
        Some("declined") => return ("rejected", 2),
        _ => {}
    }
    match feedback.map(|f| f.answer.as_str()) {
        Some("relevant") => ("confirmed", 0),
        Some("not-relevant") => ("rejected", 2),
        _ => {
            if has_task_ref {
                ("open", 1)
            } else {
                ("not_posted", 1)
            }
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

fn map_feedback_stats(s: FeedbackStatsWire) -> app::ResearchFeedbackStats {
    app::ResearchFeedbackStats {
        posted_flags: s.posted_flags,
        answered_relevant: s.answered_relevant,
        answered_not_relevant: s.answered_not_relevant,
        answered_none: s.answered_none,
        awaiting_feedback: s.awaiting_feedback,
        strong_relevant: s.strong_relevant,
        strong_not_relevant: s.strong_not_relevant,
        strong_precision: s.strong_precision,
        weak_relevant: s.weak_relevant,
        weak_not_relevant: s.weak_not_relevant,
        weak_precision: s.weak_precision,
        overall_precision: s.overall_precision,
        recall_samples_posted: s.recall_samples_posted,
        recall_samples_relevant: s.recall_samples_relevant,
        recall_samples_not_relevant: s.recall_samples_not_relevant,
    }
}

fn sum_feedback_stats(rows: &[app::ResearchProfileFeedbackStats]) -> app::ResearchFeedbackStats {
    let mut totals = app::ResearchFeedbackStats::default();
    for r in rows {
        totals.posted_flags += r.stats.posted_flags;
        totals.answered_relevant += r.stats.answered_relevant;
        totals.answered_not_relevant += r.stats.answered_not_relevant;
        totals.answered_none += r.stats.answered_none;
        totals.awaiting_feedback += r.stats.awaiting_feedback;
        totals.strong_relevant += r.stats.strong_relevant;
        totals.strong_not_relevant += r.stats.strong_not_relevant;
        totals.weak_relevant += r.stats.weak_relevant;
        totals.weak_not_relevant += r.stats.weak_not_relevant;
        totals.recall_samples_posted += r.stats.recall_samples_posted;
        totals.recall_samples_relevant += r.stats.recall_samples_relevant;
        totals.recall_samples_not_relevant += r.stats.recall_samples_not_relevant;
    }
    totals.strong_precision = precision(totals.strong_relevant, totals.strong_not_relevant);
    totals.weak_precision = precision(totals.weak_relevant, totals.weak_not_relevant);
    totals.overall_precision = precision(totals.answered_relevant, totals.answered_not_relevant);
    totals
}

async fn research_paper_detail_data(
    svc: &Service,
    ui: &Ui,
    raw_id: &str,
    raw_query: Option<&str>,
) -> Result<app::ResearchPaperDetailData, ResearchError> {
    let client = client_from(ui)?;
    reject_any_query(raw_query)?;
    validate_arxiv_id(raw_id).map_err(ResearchError::BadRequest)?;
    let v = viewer();
    let hidden = Hidden::load(svc, &v, ui).await.map_err(map_service_err)?;
    let exclude = hidden.sorted_keys();

    let wire = client.paper_detail(raw_id, &exclude).await?;

    let mut refs_seen = HashSet::new();
    let refs: Vec<String> = wire
        .posted
        .iter()
        .filter_map(|p| p.task_ref.as_ref())
        .chain(wire.feedback.iter().filter_map(|fb| fb.task_ref.as_ref()))
        .filter(|r| refs_seen.insert((*r).clone()))
        .cloned()
        .collect();
    let live_map = svc
        .task_states_by_refs(&v, &refs)
        .await
        .map_err(map_service_err)?;

    let mut hidden_profile_names: HashSet<String> = HashSet::new();
    for item in &wire.verdicts {
        if item
            .project
            .as_deref()
            .is_some_and(|k| hidden.has_ignore_case(k))
        {
            hidden_profile_names.insert(item.profile.clone());
        }
    }
    for item in &wire.posted {
        let live = item.task_ref.as_deref().and_then(|r| live_map.get(r));
        if item
            .project
            .as_deref()
            .is_some_and(|k| hidden.has_ignore_case(k))
            || (item.project.is_none()
                && task_ref_is_hidden(item.task_ref.as_deref(), live, &hidden))
        {
            hidden_profile_names.insert(item.profile.clone());
        }
    }
    for item in &wire.feedback {
        let live = item.task_ref.as_deref().and_then(|r| live_map.get(r));
        if item
            .project
            .as_deref()
            .is_some_and(|k| hidden.has_ignore_case(k))
            || (item.project.is_none()
                && task_ref_is_hidden(item.task_ref.as_deref(), live, &hidden))
        {
            hidden_profile_names.insert(item.profile.clone());
        }
    }

    let verdicts = wire
        .verdicts
        .into_iter()
        .filter(|verdict| {
            !verdict
                .project
                .as_deref()
                .is_some_and(|k| hidden.has_ignore_case(k))
                && !hidden_profile_names.contains(&verdict.profile)
        })
        .map(|verdict| app::ResearchPaperDetailVerdict {
            profile: verdict.profile,
            project: verdict.project,
            model: verdict.model,
            prompt: verdict.prompt,
            is_current_prompt: verdict.is_current_prompt,
            verdict: verdict.verdict,
            matches: verdict.matches,
            mechanism: verdict.mechanism,
            reason: verdict.reason,
            secs: verdict.secs,
            judged_at: verdict.judged_at,
        })
        .collect();

    let posted = wire
        .posted
        .into_iter()
        .filter_map(|row| {
            if row
                .project
                .as_deref()
                .is_some_and(|k| hidden.has_ignore_case(k))
                || hidden_profile_names.contains(&row.profile)
            {
                return None;
            }
            let live = row.task_ref.as_deref().and_then(|r| live_map.get(r));
            if task_ref_is_hidden(row.task_ref.as_deref(), live, &hidden) {
                return None;
            }
            let live_task = build_live_task(row.task_ref.as_ref(), live);
            Some(app::ResearchPaperPostedRow {
                profile: row.profile,
                project: row.project,
                task_ref: row.task_ref,
                live_task,
                kind: row.kind,
                verdict: row.verdict,
                prompt: row.prompt,
                posted_at: row.posted_at,
            })
        })
        .collect();

    let feedback = wire
        .feedback
        .into_iter()
        .filter_map(|row| {
            if row
                .project
                .as_deref()
                .is_some_and(|k| hidden.has_ignore_case(k))
                || hidden_profile_names.contains(&row.profile)
            {
                return None;
            }
            let live = row.task_ref.as_deref().and_then(|r| live_map.get(r));
            if task_ref_is_hidden(row.task_ref.as_deref(), live, &hidden) {
                return None;
            }
            let live_task = build_live_task(row.task_ref.as_ref(), live);
            Some(app::ResearchPaperFeedbackRow {
                profile: row.profile,
                project: row.project,
                source: row.source,
                answer: row.answer,
                reason: row.reason,
                task_ref: row.task_ref,
                live_task,
                answered_at: row.answered_at,
            })
        })
        .collect();

    let p = wire.paper;
    let paper_href = research_paper_url(&p.id);
    let arxiv_url = arxiv_abs_url(&p.id);
    let submitted_day = p
        .submitted
        .as_deref()
        .and_then(|s| s.get(..10))
        .filter(|d| parse_date(d).is_ok())
        .map(str::to_string);

    Ok(app::ResearchPaperDetailData {
        model: wire.model,
        paper: app::ResearchPaperDetailMeta {
            id: p.id,
            paper_href,
            arxiv_url,
            datestamp: p.datestamp,
            submitted: p.submitted,
            submitted_day,
            latest_version: p.latest_version,
            latest_posted: p.latest_posted,
            primary_category: p.primary_category,
            categories: p.categories,
            title: p.title,
            authors: p.authors,
            abstract_text: p.abstract_text,
            comments: p.comments,
            license: p.license,
            deleted: p.deleted,
            harvested_at: p.harvested_at,
        },
        mirror: app::ResearchPaperMirror {
            versions: wire
                .mirror
                .versions
                .into_iter()
                .map(|m| app::ResearchPaperMirrorVersion {
                    version: m.version,
                    size: m.size,
                    fetched_at: m.fetched_at,
                })
                .collect(),
            text_status: wire.mirror.text_status,
        },
        verdicts,
        posted,
        feedback,
    })
}

async fn research_digest_data(
    svc: &Service,
    ui: &Ui,
    raw_query: Option<&str>,
) -> Result<app::ResearchDigestData, ResearchError> {
    let client = client_from(ui)?;
    let v = viewer();
    let hidden = Hidden::load(svc, &v, ui).await.map_err(map_service_err)?;
    let mut query = parse_digest_query(raw_query)?;
    if let Some(proj) = &query.project
        && hidden.has_ignore_case(proj)
    {
        return Err(unknown_project_error(proj));
    }
    query.exclude_projects = hidden.sorted_keys();

    let wire = client.digest(&query).await?;

    let mut refs_seen = HashSet::new();
    let refs: Vec<String> = wire
        .items
        .iter()
        .filter_map(|item| item.task_ref.as_ref())
        .filter(|r| refs_seen.insert((*r).clone()))
        .cloned()
        .collect();
    let live_map = svc
        .task_states_by_refs(&v, &refs)
        .await
        .map_err(map_service_err)?;

    let mut hidden_profile_names: HashSet<String> = wire
        .profiles
        .iter()
        .filter(|p| {
            p.project
                .as_deref()
                .is_some_and(|k| hidden.has_ignore_case(k))
        })
        .map(|p| p.name.clone())
        .collect();
    for item in &wire.items {
        if item
            .project
            .as_deref()
            .is_some_and(|k| hidden.has_ignore_case(k))
        {
            hidden_profile_names.insert(item.profile.clone());
        }
    }

    let profiles = wire
        .profiles
        .into_iter()
        .filter(|p| {
            !p.project
                .as_deref()
                .is_some_and(|k| hidden.has_ignore_case(k))
        })
        .map(|p| app::ResearchPaperProfile {
            name: p.name,
            project: p.project,
            title: p.title,
        })
        .collect();

    let mut bucketed: Vec<(u8, app::ResearchDigestItem)> = wire
        .items
        .into_iter()
        .filter_map(|item| {
            if item
                .project
                .as_deref()
                .is_some_and(|k| hidden.has_ignore_case(k))
                || hidden_profile_names.contains(&item.profile)
            {
                return None;
            }
            let live = item.task_ref.as_deref().and_then(|r| live_map.get(r));
            if task_ref_is_hidden(item.task_ref.as_deref(), live, &hidden) {
                return None;
            }
            let live_task = build_live_task(item.task_ref.as_ref(), live);
            let (feedback_state, bucket) = digest_feedback_state(
                item.feedback.as_ref(),
                live_task.as_ref(),
                item.task_ref.is_some(),
            );
            let paper_href = research_paper_url(&item.paper_id);
            let arxiv_url = arxiv_abs_url(&item.paper_id);
            Some((
                bucket,
                app::ResearchDigestItem {
                    paper_id: item.paper_id,
                    paper_href,
                    arxiv_url,
                    title: item.title,
                    authors: item.authors,
                    submitted_day: item.submitted_day,
                    primary_category: item.primary_category,
                    profile: item.profile,
                    project: item.project,
                    verdict: item.verdict,
                    current_prompt: item.current_prompt,
                    matches: item.matches,
                    mechanism: item.mechanism,
                    reason: item.reason,
                    digest_date: item.digest_date,
                    task_ref: item.task_ref,
                    live_task,
                    feedback: item.feedback.map(|fb| app::ResearchFeedback {
                        answer: fb.answer,
                        source: fb.source,
                        reason: fb.reason,
                        answered_at: fb.answered_at,
                    }),
                    feedback_state,
                },
            ))
        })
        .collect();

    // Confirmed flags first (bucket 0), open/unanswered second (1), rejected last (2),
    // with strong before weak and newest submitted_day first inside each bucket
    // (stable sort preserves upstream sub-day ordering on ties).
    bucketed.sort_by(|(ab, a), (bb, b)| {
        ab.cmp(bb)
            .then_with(|| verdict_rank(&a.verdict).cmp(&verdict_rank(&b.verdict)))
            .then_with(|| b.submitted_day.cmp(&a.submitted_day))
    });
    let items = bucketed.into_iter().map(|(_, item)| item).collect();

    let mode = if wire.mode.is_empty() {
        query.mode.clone().unwrap_or_else(|| "date".to_string())
    } else {
        wire.mode
    };
    let query_mode = query.mode.unwrap_or_else(|| mode.clone());

    Ok(app::ResearchDigestData {
        model: wire.model,
        mode,
        date: wire.date,
        available_dates: wire.available_dates,
        profiles,
        items,
        query: app::ResearchDigestQuery {
            mode: query_mode,
            date: query.date.map(|d| d.format("%Y-%m-%d").to_string()),
            project: query.project,
        },
    })
}

async fn research_feedback_data(
    svc: &Service,
    ui: &Ui,
    raw_query: Option<&str>,
) -> Result<app::ResearchFeedbackData, ResearchError> {
    let client = client_from(ui)?;
    let v = viewer();
    let hidden = Hidden::load(svc, &v, ui).await.map_err(map_service_err)?;
    let mut query = parse_feedback_query(raw_query)?;
    if let Some(proj) = &query.project
        && hidden.has_ignore_case(proj)
    {
        return Err(unknown_project_error(proj));
    }
    query.exclude_projects = hidden.sorted_keys();

    let wire = client.feedback(&query).await?;

    let open_flags_map: HashMap<String, i64> = svc
        .open_flags_by_project(&v)
        .await
        .map_err(map_service_err)?
        .into_iter()
        .filter(|(k, _, _)| !hidden.has_ignore_case(k))
        .map(|(k, count, _)| (k.to_ascii_uppercase(), count))
        .collect();

    let mut refs_seen = HashSet::new();
    let refs: Vec<String> = wire
        .not_relevant_reasons
        .iter()
        .flat_map(|g| g.items.iter())
        .filter_map(|item| item.task_ref.as_ref())
        .filter(|r| refs_seen.insert((*r).clone()))
        .cloned()
        .collect();
    let live_map = svc
        .task_states_by_refs(&v, &refs)
        .await
        .map_err(map_service_err)?;

    let mut hidden_profile_names: HashSet<String> = HashSet::new();
    for row in &wire.by_profile {
        if row
            .project
            .as_deref()
            .is_some_and(|k| hidden.has_ignore_case(k))
        {
            hidden_profile_names.insert(row.profile.clone());
        }
    }
    for g in &wire.not_relevant_reasons {
        if g.project
            .as_deref()
            .is_some_and(|k| hidden.has_ignore_case(k))
            || (g.project.is_none()
                && g.items.iter().any(|item| {
                    let live = item.task_ref.as_deref().and_then(|r| live_map.get(r));
                    task_ref_is_hidden(item.task_ref.as_deref(), live, &hidden)
                }))
        {
            hidden_profile_names.insert(g.profile.clone());
        }
    }

    let raw_profiles_len = wire.by_profile.len();
    let mut seen_projects = HashSet::new();
    let mut total_open_flags = 0i64;
    let by_profile: Vec<app::ResearchProfileFeedbackStats> = wire
        .by_profile
        .into_iter()
        .filter(|row| {
            !row.project
                .as_deref()
                .is_some_and(|k| hidden.has_ignore_case(k))
                && !hidden_profile_names.contains(&row.profile)
        })
        .map(|row| {
            let open_flags = row
                .project
                .as_deref()
                .map(|k| {
                    let upper = k.to_ascii_uppercase();
                    let count = open_flags_map.get(&upper).copied().unwrap_or(0);
                    if seen_projects.insert(upper) {
                        total_open_flags += count;
                    }
                    count
                })
                .unwrap_or(0);
            let inbox_href = row
                .project
                .as_deref()
                .map(|p| format!("/p/{p}?proposed=true"));
            app::ResearchProfileFeedbackStats {
                profile: row.profile,
                project: row.project,
                open_flags,
                inbox_href,
                stats: map_feedback_stats(row.stats),
            }
        })
        .collect();

    let totals = if by_profile.len() < raw_profiles_len {
        sum_feedback_stats(&by_profile)
    } else {
        map_feedback_stats(wire.totals)
    };

    let not_relevant_reasons = wire
        .not_relevant_reasons
        .into_iter()
        .filter_map(|g| {
            if g.project
                .as_deref()
                .is_some_and(|k| hidden.has_ignore_case(k))
                || hidden_profile_names.contains(&g.profile)
            {
                return None;
            }
            let raw_items_len = g.items.len();
            let items: Vec<app::ResearchNotRelevantReasonItem> = g
                .items
                .into_iter()
                .filter_map(|item| {
                    let live = item.task_ref.as_deref().and_then(|r| live_map.get(r));
                    if task_ref_is_hidden(item.task_ref.as_deref(), live, &hidden) {
                        return None;
                    }
                    let live_task = build_live_task(item.task_ref.as_ref(), live);
                    let paper_href = research_paper_url(&item.paper_id);
                    let arxiv_url = arxiv_abs_url(&item.paper_id);
                    Some(app::ResearchNotRelevantReasonItem {
                        paper_id: item.paper_id,
                        paper_href,
                        arxiv_url,
                        title: item.title,
                        verdict: item.verdict,
                        reason: item.reason,
                        source: item.source,
                        task_ref: item.task_ref,
                        live_task,
                        answered_at: item.answered_at,
                    })
                })
                .collect();
            let dropped = raw_items_len.saturating_sub(items.len());
            let total = g.total.saturating_sub(dropped);
            if items.is_empty() && (total == 0 || raw_items_len > 0) {
                return None;
            }
            Some(app::ResearchNotRelevantReasonsGroup {
                profile: g.profile,
                project: g.project,
                total,
                items,
            })
        })
        .collect();

    Ok(app::ResearchFeedbackData {
        model: wire.model,
        by_profile,
        totals,
        total_open_flags,
        not_relevant_reasons,
        query: app::ResearchFeedbackQuery {
            since: query.since.map(|d| d.format("%Y-%m-%d").to_string()),
            until: query.until.map(|d| d.format("%Y-%m-%d").to_string()),
            project: query.project,
            reasons_limit: query.reasons_limit,
        },
    })
}

pub(super) async fn overview(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    RawQuery(raw_query): RawQuery,
) -> Result<Html<String>, ResearchHtmlError> {
    let data = research_overview_data(&svc, &ui, raw_query.as_deref()).await?;
    Ok(app::shell("research.html", &data, ui.research_enabled())?)
}

pub(super) async fn overview_json(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    RawQuery(raw_query): RawQuery,
) -> Result<Response, ResearchJsonError> {
    let data = research_overview_data(&svc, &ui, raw_query.as_deref()).await?;
    Ok(usage::json_response(&data))
}

pub(super) async fn day(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    Path(date): Path<String>,
    RawQuery(raw_query): RawQuery,
) -> Result<Html<String>, ResearchHtmlError> {
    let data = research_day_data(&svc, &ui, &date, raw_query.as_deref()).await?;
    Ok(app::shell(
        "research-day.html",
        &data,
        ui.research_enabled(),
    )?)
}

pub(super) async fn day_json(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    Path(date): Path<String>,
    RawQuery(raw_query): RawQuery,
) -> Result<Response, ResearchJsonError> {
    let data = research_day_data(&svc, &ui, &date, raw_query.as_deref()).await?;
    Ok(usage::json_response(&data))
}

pub(super) async fn papers(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    RawQuery(raw_query): RawQuery,
) -> Result<Html<String>, ResearchHtmlError> {
    let data = research_papers_data(&svc, &ui, raw_query.as_deref()).await?;
    Ok(app::shell(
        "research-papers.html",
        &data,
        ui.research_enabled(),
    )?)
}

pub(super) async fn papers_json(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    RawQuery(raw_query): RawQuery,
) -> Result<Response, ResearchJsonError> {
    let data = research_papers_data(&svc, &ui, raw_query.as_deref()).await?;
    Ok(usage::json_response(&data))
}

pub(super) async fn paper_detail(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    Path(id): Path<String>,
    RawQuery(raw_query): RawQuery,
) -> Result<Html<String>, ResearchHtmlError> {
    let data = research_paper_detail_data(&svc, &ui, &id, raw_query.as_deref()).await?;
    Ok(app::shell(
        "research-paper.html",
        &data,
        ui.research_enabled(),
    )?)
}

pub(super) async fn paper_detail_json(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    Path(id): Path<String>,
    RawQuery(raw_query): RawQuery,
) -> Result<Response, ResearchJsonError> {
    let data = research_paper_detail_data(&svc, &ui, &id, raw_query.as_deref()).await?;
    Ok(usage::json_response(&data))
}

pub(super) async fn digest(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    RawQuery(raw_query): RawQuery,
) -> Result<Html<String>, ResearchHtmlError> {
    let data = research_digest_data(&svc, &ui, raw_query.as_deref()).await?;
    Ok(app::shell(
        "research-digest.html",
        &data,
        ui.research_enabled(),
    )?)
}

pub(super) async fn digest_json(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    RawQuery(raw_query): RawQuery,
) -> Result<Response, ResearchJsonError> {
    let data = research_digest_data(&svc, &ui, raw_query.as_deref()).await?;
    Ok(usage::json_response(&data))
}

pub(super) async fn feedback(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    RawQuery(raw_query): RawQuery,
) -> Result<Html<String>, ResearchHtmlError> {
    let data = research_feedback_data(&svc, &ui, raw_query.as_deref()).await?;
    Ok(app::shell(
        "research-feedback.html",
        &data,
        ui.research_enabled(),
    )?)
}

pub(super) async fn feedback_json(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    RawQuery(raw_query): RawQuery,
) -> Result<Response, ResearchJsonError> {
    let data = research_feedback_data(&svc, &ui, raw_query.as_deref()).await?;
    Ok(usage::json_response(&data))
}
