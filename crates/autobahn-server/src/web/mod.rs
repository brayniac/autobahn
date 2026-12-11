//! Read-only web UI: server-rendered status pages (design milestone 2).
//!
//! The pages are served outside the bearer-token layer, like `/metrics`, and
//! only to requests whose `Host` passes [`crate::api::host_allowed`]. There
//! is no login: every read runs as [`viewer`], a fixed admin actor that is
//! not stored in the database. The Host check blocks DNS rebinding from a
//! browser; it does not limit which clients can read. Any client that can
//! connect to the listen address sees every customer's projects except the
//! ones in `exclude` (for example by sending the server's IP as Host). Only GET (and the
//! HEAD axum answers with it) is routed; every write stays in MCP.

mod app;
mod markdown;
mod usage;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use askama::Template;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Router};
use serde::Deserialize;

use crate::error::Error;
use crate::model::{
    Actor, Attempt, DocSummary, Event, INTAKE_TRUSTED, Project, Task, Workstream, ts,
};
use crate::service::accounting::TaskUsage;
use crate::service::{CatchUpEvent, CatchUpQuery, DocScope, Service, TaskFilter};

/// The Content-Security-Policy on every page. Every page links the theme
/// stylesheet under `/assets/` ([`THEME_CSS_PATH`]), and the Svelte pages
/// their own, hence `style-src 'self'`. No page has an inline `<style>`
/// since AB-172; `'unsafe-inline'` stays until the last askama page is
/// ported (docs/journal/2026-12-10-web-ui-theme.md). Scripts come only
/// from this server (the vendored Chart.js, `static/charts.js` and the
/// app's `/assets/`); no inline script, no fetch, no images, frames or
/// forms. A Svelte page's data is a `<script type="application/json">`
/// data block, which the browser does not run, so `script-src` does not
/// apply to it.
pub const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
    base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

pub use app::THEME_CSS_PATH;
pub use usage::{CHART_JS_PATH, CHARTS_JS_PATH};

/// Body excerpt length on the inbox, in characters.
const EXCERPT_CHARS: usize = 300;
/// Length of an event's data shown in a feed, in characters.
const EVENT_DATA_CHARS: usize = 200;
/// Activity window when the request gives none, and the largest allowed.
const DEFAULT_ACTIVITY_HOURS: i64 = 24;
const MAX_ACTIVITY_HOURS: i64 = 24 * 30;
/// Events the activity page shows at most: the newest ones it read.
const ACTIVITY_LIMIT: usize = 1000;
/// catch_up pages the activity page reads at most, and their size. catch_up
/// pages oldest first, so a window with more than
/// `ACTIVITY_PAGES * ACTIVITY_PAGE_SIZE` events is shown only up to the last
/// event read, and the page says so.
const ACTIVITY_PAGES: usize = 20;
const ACTIVITY_PAGE_SIZE: i64 = 1000;

/// The board's columns, in order.
const BOARD_STATES: [(&str, &str); 5] = [
    ("backlog", "Backlog"),
    ("ready", "Ready"),
    ("in_progress", "In progress"),
    ("review", "Review"),
    ("blocked", "Blocked"),
];

/// The fixed workstream palette: ten colours, the CSS classes `.ws0` to
/// `.ws9` and the variables `--ws0` to `--ws9` in web/src/theme.css.
const WS_PALETTE: usize = 10;

/// Palette index per workstream slug for one project. Workstreams are sorted
/// by `created_at`, then slug, and take the palette in that order (position
/// mod the palette size), so the first ten workstreams of a project never
/// share a colour. Workstreams are never deleted, so an index is stable. The
/// legend, the cards and the task page all use one map per request.
fn workstream_colors(workstreams: &[Workstream]) -> HashMap<String, usize> {
    let mut order: Vec<&Workstream> = workstreams.iter().collect();
    order.sort_by(|a, b| (a.created_at, &a.slug).cmp(&(b.created_at, &b.slug)));
    order
        .into_iter()
        .enumerate()
        .map(|(i, w)| (w.slug.clone(), i % WS_PALETTE))
        .collect()
}

/// The workstream label a board card or the task page shows: the
/// workstream's name, its slug for the `?ws=` filter link, and its palette
/// colour.
struct WsTag {
    name: String,
    slug: String,
    /// Palette index, rendered as the CSS class `ws<color>`.
    color: usize,
}

/// One row of the project page's workstream legend, with its palette colour.
struct WsRow {
    name: String,
    slug: String,
    goal: String,
    state: String,
    open_tasks: i64,
    done_tasks: i64,
    color: usize,
}

/// The query string of `/p/KEY`. `?ws=<slug>` narrows the board to one
/// workstream; `?ws=-` to the tasks with no workstream (`-` cannot be a
/// slug, which starts with a letter or digit, so it cannot clash with a
/// workstream whose slug is `none`); a slug that names no workstream in the
/// project leaves the board empty with a note.
#[derive(Deserialize, Default)]
struct ProjectQuery {
    ws: Option<String>,
    /// The usage section's period in days (default 30); see
    /// [`usage::lenient_days`].
    #[serde(default, deserialize_with = "usage::lenient_days")]
    days: Option<i64>,
}

struct Ui {
    /// Project keys the UI leaves out, as configured (upper-case).
    exclude: Vec<String>,
}

/// The actor every UI read runs as. An admin, so the service's visibility
/// checks pass for every customer; it exists only in memory, and the UI
/// calls no service method that records it.
fn viewer() -> Actor {
    Actor {
        id: "web-ui-viewer".into(),
        user_id: "web-ui-viewer".into(),
        handle: "web-ui".into(),
        kind: "human".into(),
        display: "web-ui".into(),
        is_admin: true,
        intake: INTAKE_TRUSTED.into(),
        can_accept: false,
        can_claim: false,
    }
}

/// The UI routes, for [`crate::api::router`] to merge outside its
/// authentication layer. `hosts` are the names `host_allowed` accepts.
pub fn router(hosts: Arc<Vec<String>>, exclude: Vec<String>) -> Router<Service> {
    Router::new()
        .route("/", get(overview))
        .route("/heatmaps.json", get(usage::heatmaps_json))
        .route("/usage", get(usage::usage_page))
        .route("/usage.json", get(usage::usage_json))
        .route("/p/{key}/usage.json", get(usage::project_usage_json))
        .route(CHART_JS_PATH, get(usage::chart_js))
        .route(CHARTS_JS_PATH, get(usage::charts_js))
        .route("/assets/{*file}", get(app::assets))
        .route("/inbox", get(inbox))
        .route("/inbox.json", get(inbox_json))
        .route("/activity", get(activity))
        .route("/activity.json", get(activity_json))
        .route("/p/{key}", get(project))
        .route("/p/{key}/about", get(about))
        .route("/p/{key}/about.json", get(about_json))
        .route("/t/{reference}", get(task))
        .route("/d/{project}/{*path}", get(doc))
        // Not `/d/.../path.json`: a doc path may end in `.json`.
        .route("/d.json/{project}/{*path}", get(doc_json))
        .layer(Extension(Arc::new(Ui { exclude })))
        .layer(middleware::from_fn(move |req: Request, next: Next| {
            let hosts = hosts.clone();
            async move {
                if !crate::api::host_allowed(req.headers(), &hosts) {
                    return StatusCode::FORBIDDEN.into_response();
                }
                let mut resp = next.run(req).await;
                let h = resp.headers_mut();
                h.insert(
                    header::CONTENT_SECURITY_POLICY,
                    HeaderValue::from_static(CSP),
                );
                h.insert(
                    header::X_CONTENT_TYPE_OPTIONS,
                    HeaderValue::from_static("nosniff"),
                );
                h.insert(
                    header::REFERRER_POLICY,
                    HeaderValue::from_static("no-referrer"),
                );
                resp
            }
        }))
}

/// A page handler's error: a service error or a template failure.
enum WebError {
    Service(Error),
    Render(askama::Error),
    /// A Svelte page's shell is missing from the build or has no data marker.
    Shell(app::ShellError),
}

impl From<app::ShellError> for WebError {
    fn from(e: app::ShellError) -> Self {
        WebError::Shell(e)
    }
}

impl From<Error> for WebError {
    fn from(e: Error) -> Self {
        WebError::Service(e)
    }
}

impl From<askama::Error> for WebError {
    fn from(e: askama::Error) -> Self {
        WebError::Render(e)
    }
}

#[derive(Template)]
#[template(path = "web/error.html")]
struct ErrorPage {
    title: String,
    message: String,
}

impl IntoResponse for WebError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            WebError::Service(e) => {
                let status = e.status();
                if status.is_server_error() {
                    tracing::error!(error = %e, "web ui");
                    (status, "The server could not read this page.".to_string())
                } else {
                    (status, e.to_string())
                }
            }
            WebError::Shell(e) => {
                tracing::error!(error = %e, "web ui shell");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "The page could not be rendered.".to_string(),
                )
            }
            WebError::Render(e) => {
                tracing::error!(error = %e, "web ui template");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "The page could not be rendered.".to_string(),
                )
            }
        };
        let page = ErrorPage {
            title: status.canonical_reason().unwrap_or("Error").to_string(),
            message,
        };
        match page.render() {
            Ok(body) => (status, Html(body)).into_response(),
            Err(_) => status.into_response(),
        }
    }
}

type Page = std::result::Result<Html<String>, WebError>;

/// Current keys of the projects the UI hides. Each configured key may be a
/// project's current key or a former one; both are hidden, along with the
/// project's current key, so an exclusion survives `project-rename`.
struct Hidden(HashSet<String>);

impl Hidden {
    async fn load(svc: &Service, v: &Actor, ui: &Ui) -> Result<Self, Error> {
        let mut keys = HashSet::new();
        for k in &ui.exclude {
            keys.insert(k.clone());
            match svc.get_project(v, k).await {
                Ok(p) => {
                    keys.insert(p.key);
                }
                Err(Error::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(Hidden(keys))
    }

    fn has(&self, key: &str) -> bool {
        self.0.contains(key)
    }

    fn has_opt(&self, key: Option<&str>) -> bool {
        key.is_some_and(|k| self.has(k))
    }

    /// The project `key` names, or, if it is hidden, the same not-found
    /// error as for a key that names nothing. `resolve_project` upper-cases
    /// the key in its message, so this does too: otherwise `/p/secret` and
    /// `/p/nope` would differ in case and show which key exists.
    async fn project(&self, svc: &Service, v: &Actor, key: &str) -> Result<Project, Error> {
        let p = svc.get_project(v, key).await?;
        if self.has(&p.key) {
            return Err(Error::NotFound(format!(
                "project {:?}",
                key.to_ascii_uppercase()
            )));
        }
        Ok(p)
    }
}

fn clip(s: &str, n: usize) -> String {
    let mut out: String = s.chars().take(n).collect();
    if s.chars().nth(n).is_some() {
        out.push('…');
    }
    out
}

fn data_text(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::Null => String::new(),
        serde_json::Value::Object(m) if m.is_empty() => String::new(),
        _ => clip(&v.to_string(), EVENT_DATA_CHARS),
    }
}

/// One line of a project's recent activity or a task's history.
struct EventView {
    at: String,
    actor: String,
    kind: String,
    task: Option<String>,
    /// (project key, path) of the doc the event is about.
    doc: Option<(String, String)>,
    data: String,
}

impl From<Event> for EventView {
    fn from(e: Event) -> Self {
        EventView {
            at: ts::fmt(e.at),
            actor: e.actor.unwrap_or_else(|| "server".into()),
            kind: e.kind,
            task: e.task,
            doc: e.project.zip(e.doc),
            data: data_text(&e.data),
        }
    }
}

// ---- Projects overview ----------------------------------------------------

const MINUTE_MS: i64 = 60_000;
const HOUR_MS: i64 = 60 * MINUTE_MS;
/// A day, for "N d ago" and as the basis of a month.
const DAY_MS: i64 = 24 * HOUR_MS;
/// A month, for "N mo ago": 30 days.
const MONTH_MS: i64 = 30 * DAY_MS;

/// How long ago `at_ms` was, measured at `now_ms`: "just now" under a
/// minute, "N min ago" under an hour, "N h ago" up to 48 hours, "N d ago"
/// up to 60 days and "N mo ago" after that. An age at or before zero (a
/// clock that went backwards, or a manual clock) reads as "just now".
///
/// The unit is never pluralised: "2 min ago", not "2 mins ago", so a table
/// of rows reads the same whatever the count.
///
/// The overview is the only caller; another page that shows a relative time
/// should call this rather than repeat the thresholds.
pub fn rel_age(now_ms: i64, at_ms: i64) -> String {
    // A negative age — a clock that jumped backwards — reads as "just now"
    // through the first branch below.
    let age = now_ms - at_ms;
    let (span, unit) = if age < MINUTE_MS {
        return "just now".to_string();
    } else if age < HOUR_MS {
        (age / MINUTE_MS, "min")
    } else if age < 48 * HOUR_MS {
        (age / HOUR_MS, "h")
    } else if age < 60 * DAY_MS {
        (age / DAY_MS, "d")
    } else {
        (age / MONTH_MS, "mo")
    };
    format!("{span} {unit} ago")
}

/// The attention kinds that make a project read "Needs you", in the order
/// the badge's reason lists them: what the owner has to decide. `blocked` is
/// not one of them: a blocked task waits on something outside the project,
/// so it reads as "Waiting".
const NEEDS_YOU_KINDS: [&str; 2] = ["open_questions", "proposed"];

/// The attention kinds that make a project read "With lead": work queued for
/// the lead session or an agent, with nothing for the owner to decide.
const WITH_LEAD_KINDS: [&str; 4] = ["review", REVIEW_QUESTION, "failed_attempt", "lease_expired"];

/// The overview's own kind for an `open_questions` item whose task is in
/// review. The lead answers it while reviewing the attempt, so it counts
/// toward "With lead". The attention service does not produce this kind.
const REVIEW_QUESTION: &str = "open_question_in_review";

/// What the reason of a badge calls each attention kind: the phrase for a
/// count of 1, then the phrase for any other count.
const KIND_PHRASES: [(&str, &str, &str); 7] = [
    ("review", "in review", "in review"),
    (
        REVIEW_QUESTION,
        "open question in review",
        "open questions in review",
    ),
    ("failed_attempt", "failed attempt", "failed attempts"),
    ("open_questions", "open question", "open questions"),
    ("lease_expired", "expired lease", "expired leases"),
    ("proposed", "proposed", "proposed"),
    ("blocked", "blocked", "blocked"),
];

/// A project's status badge: the text it shows, its CSS class and the reason
/// for its `title`. It always carries the text, so it reads without colour.
struct Badge {
    label: String,
    class: &'static str,
    reason: String,
}

/// Which badge a project gets, as the first rule that matches:
///
/// 1. the project's own status, when it is not active;
/// 2. "Needs you", when it has attention items of a kind the owner decides
///    (see [`NEEDS_YOU_KINDS`]);
/// 3. "With lead", when it has attention items of a kind the lead session
///    handles (see [`WITH_LEAD_KINDS`]);
/// 4. "Moving", when a task is in progress;
/// 5. "Waiting", when a task is blocked;
/// 6. "Ready", when a task is ready and nobody is on it;
/// 7. "Quiet".
fn status_badge(
    status: &str,
    attention: &std::collections::HashMap<String, usize>,
    counts: &std::collections::BTreeMap<String, i64>,
) -> Badge {
    let n = |s: &str| counts.get(s).copied().unwrap_or(0);
    let kinds = |ks: &[&str]| -> Vec<String> {
        ks.iter()
            .filter_map(|k| {
                let c = attention.get(*k).copied().unwrap_or(0);
                (c > 0).then(|| {
                    let phrase = KIND_PHRASES
                        .iter()
                        .find(|(name, _, _)| name == k)
                        .map(|(_, one, many)| if c == 1 { *one } else { *many })
                        .unwrap_or(k);
                    format!("{c} {phrase}")
                })
            })
            .collect()
    };
    if status != "active" {
        return Badge {
            label: status.to_string(),
            class: "quiet",
            reason: format!("the project is {status}"),
        };
    }
    let needs = kinds(&NEEDS_YOU_KINDS);
    if !needs.is_empty() {
        return Badge {
            label: "Needs you".into(),
            class: "needs-you",
            reason: needs.join(", "),
        };
    }
    let lead = kinds(&WITH_LEAD_KINDS);
    if !lead.is_empty() {
        return Badge {
            label: "With lead".into(),
            class: "with-lead",
            reason: lead.join(", "),
        };
    }
    if n("in_progress") > 0 {
        return Badge {
            label: "Moving".into(),
            class: "moving",
            reason: format!("{} in progress", n("in_progress")),
        };
    }
    if n("blocked") > 0 {
        return Badge {
            label: "Waiting".into(),
            class: "waiting",
            reason: format!("{} blocked", n("blocked")),
        };
    }
    if n("ready") > 0 {
        return Badge {
            label: "Ready".into(),
            class: "ready",
            reason: format!("{} ready", n("ready")),
        };
    }
    let backlog = n("backlog");
    let open: i64 = counts
        .iter()
        .filter(|(s, _)| s.as_str() != "done" && s.as_str() != "canceled")
        .map(|(_, c)| *c)
        .sum();
    let reason = if open > 0 {
        format!("{backlog} in backlog, nothing started")
    } else {
        "no open tasks".to_string()
    };
    Badge {
        label: "Quiet".into(),
        class: "quiet",
        reason,
    }
}

struct ProjectRow {
    key: String,
    name: String,
    /// The customer's slug, in the project link's `title`.
    customer: String,
    badge: Badge,
    /// The project is paused or done; such rows sort after the active ones.
    inactive: bool,
    backlog: i64,
    ready: i64,
    in_progress: i64,
    review: i64,
    blocked: i64,
    proposed: usize,
    attention: usize,
    /// "just now", "N min ago", ... or "never".
    last_activity: String,
    /// The exact UTC time of the last event, in the cell's `title`; empty
    /// when there are no events.
    last_activity_at: String,
    /// Notional cost over the overview's period, to the cent.
    spend: String,
}

#[derive(Template)]
#[template(path = "web/overview.html")]
struct OverviewPage {
    title: String,
    rows: Vec<ProjectRow>,
    /// The period of the spend column.
    period: usage::Period,
    periods: Vec<usage::PeriodLink>,
    /// The heatmaps' data across visible projects, as JSON.
    heat_json: String,
    note: &'static str,
    not_covered: &'static str,
}

async fn overview(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    Query(q): Query<usage::DaysQuery>,
) -> Page {
    let v = viewer();
    let hidden = Hidden::load(&svc, &v, &ui).await?;
    let period = usage::Period::ending(svc.clock().now(), q.days);
    // Attention items by kind, per project. Needs you and With lead count
    // these; the other badge rules use the task counts from `project_brief`.
    // The badge adds no query.
    let mut attention: HashMap<String, HashMap<String, usize>> = HashMap::new();
    let mut attention_total: HashMap<String, usize> = HashMap::new();
    let items = svc.attention(&v, None).await?;
    // Every task in state `review` has a `review` item, so the tasks with
    // that item are the tasks in review.
    let in_review: std::collections::HashSet<(&str, &str)> = items
        .iter()
        .filter(|i| i.kind == "review")
        .map(|i| (i.project.as_str(), i.task.as_str()))
        .collect();
    let reclassified: Vec<bool> = items
        .iter()
        .map(|i| {
            i.kind == "open_questions" && in_review.contains(&(i.project.as_str(), i.task.as_str()))
        })
        .collect();
    for (mut item, in_rev) in items.into_iter().zip(reclassified) {
        if in_rev {
            item.kind = REVIEW_QUESTION.to_string();
        }
        let project = item.project.clone();
        if hidden.has(&project) {
            continue;
        }
        let total = attention_total.entry(project.clone()).or_default();
        *total += 1;
        *attention
            .entry(project)
            .or_default()
            .entry(item.kind)
            .or_default() += 1;
    }
    let now = svc.clock().now();
    let mut rows = Vec::new();
    // Every project, not only the active ones: a paused or done project
    // shows its status as its badge.
    for p in svc.list_projects(&v, None, true).await? {
        if hidden.has(&p.key) {
            continue;
        }
        let brief = svc.project_brief(&v, &p.key).await?;
        let spend = svc
            .usage_in_period(&v, &p.key, Some(&period.from))
            .await?
            .total
            .cost_usd;
        let n = |s: &str| brief.counts.get(s).copied().unwrap_or(0);
        let kinds = attention.get(&p.key).cloned().unwrap_or_default();
        let (attn, proposed) = if let Some(t) = attention_total.get(&p.key) {
            (*t, kinds.get("proposed").copied().unwrap_or(0))
        } else {
            (0, 0)
        };
        rows.push(ProjectRow {
            backlog: n("backlog"),
            ready: n("ready"),
            in_progress: n("in_progress"),
            review: n("review"),
            blocked: n("blocked"),
            proposed,
            attention: attn,
            last_activity: match brief.recent_events.first() {
                Some(e) => rel_age(now, e.at),
                None => "never".to_string(),
            },
            last_activity_at: brief
                .recent_events
                .first()
                .map(|e| ts::fmt(e.at))
                .unwrap_or_default(),
            spend: format!("{spend:.2}"),
            key: p.key,
            name: p.name,
            customer: p.customer,
            inactive: p.status != "active",
            badge: status_badge(&p.status, &kinds, &brief.counts),
        });
    }
    // Active projects first, then paused and done ones, each group by key.
    rows.sort_by(|a, b| (a.inactive, &a.key).cmp(&(b.inactive, &b.key)));
    let visible = usage::visible_projects(&svc, &v, &hidden).await?;
    let heat = usage::heatmaps(&svc, &v, &visible, now).await?;
    Ok(Html(
        OverviewPage {
            title: "Projects".into(),
            rows,
            periods: usage::period_links("/", "", period.days),
            period,
            heat_json: usage::safe_json(&heat),
            note: crate::service::accounting::COST_NOTE,
            not_covered: usage::NOT_COVERED,
        }
        .render()?,
    ))
}

// ---- Project page ---------------------------------------------------------

struct Card {
    reference: String,
    title: String,
    priority: i64,
    labels: Vec<String>,
    /// The workstream label, when the task has a workstream.
    ws: Option<WsTag>,
    /// "assignee: x" or "lease: y".
    who: Option<String>,
    proposed: bool,
    /// The creator, when that actor's intake is held.
    held_creator: Option<String>,
}

impl Card {
    fn new(
        t: Task,
        held: &HashSet<String>,
        ws_names: &HashMap<String, String>,
        colors: &HashMap<String, usize>,
    ) -> Self {
        let who = match (&t.assignee, &t.lease_holder) {
            (Some(a), _) => Some(format!("assignee: {a}")),
            (None, Some(l)) => Some(format!("lease: {l}")),
            _ => None,
        };
        // A task's workstream slug always names a workstream of its project
        // (the foreign key), so the name is found; the slug is the fallback.
        let ws = t.workstream.as_deref().map(|slug| WsTag {
            name: ws_names
                .get(slug)
                .cloned()
                .unwrap_or_else(|| slug.to_string()),
            slug: slug.to_string(),
            color: colors.get(slug).copied().unwrap_or(0),
        });
        Card {
            held_creator: held.contains(&t.created_by).then_some(t.created_by),
            reference: t.reference,
            title: t.title,
            priority: t.priority,
            labels: t.labels,
            ws,
            who,
            proposed: t.proposed,
        }
    }
}

struct Column {
    title: &'static str,
    /// Tasks in this state, which may exceed `cards.len()` when the brief's
    /// open-task list is truncated.
    count: i64,
    cards: Vec<Card>,
}

#[derive(Template)]
#[template(path = "web/project.html")]
struct ProjectPage {
    title: String,
    project: Project,
    columns: Vec<Column>,
    /// Open tasks the board leaves out (the brief returns at most 100).
    missing: i64,
    /// The workstream legend: each workstream with its palette colour and
    /// open and done counts.
    workstreams: Vec<WsRow>,
    /// The workstream the board is filtered by, for the heading above the
    /// board: a workstream's name, "(none)" or an unknown slug. `None`
    /// when the board is unfiltered.
    ws_filter: Option<String>,
    /// A note when `?ws=` names no workstream in the project; the board
    /// is empty in that case.
    ws_note: Option<String>,
    events: Vec<EventView>,
    docs: Vec<DocSummary>,
    /// The usage section: spend over the period and the heatmaps.
    usage: usage::ProjectUsageData,
    /// `usage.usage` as JSON, for the charts.
    usage_json: String,
    /// `usage.heatmaps` as JSON.
    heat_json: String,
    periods: Vec<usage::PeriodLink>,
}

async fn held_set(svc: &Service) -> Result<HashSet<String>, Error> {
    Ok(svc.held_actor_names().await?.into_iter().collect())
}

async fn project(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    Path(key): Path<String>,
    Query(q): Query<ProjectQuery>,
) -> Page {
    let v = viewer();
    let hidden = Hidden::load(&svc, &v, &ui).await?;
    let p = hidden.project(&svc, &v, &key).await?;
    let brief = svc.project_brief(&v, &p.key).await?;
    let held = held_set(&svc).await?;
    let workstreams = svc.list_workstreams(&v, &p.key, None).await?;
    let ws_names: HashMap<String, String> = workstreams
        .iter()
        .map(|w| (w.slug.clone(), w.name.clone()))
        .collect();
    let colors = workstream_colors(&workstreams);

    // ?ws=<slug> narrows the board to one workstream, ?ws=- to the tasks
    // with no workstream. The filter goes through search_tasks, the same
    // call MCP uses, so no new query is needed. A slug that names no
    // workstream in the project leaves the board empty with a note, not an
    // error; the slug is checked against the project's workstreams first so
    // an invalid slug never reaches the service's validation.
    let ws_sel: Option<String> =
        q.ws.as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
    let ws_known = ws_sel
        .as_deref()
        .is_some_and(|s| s == "-" || workstreams.iter().any(|w| w.slug == s));
    let open_tasks = match ws_sel.as_deref() {
        None => brief.open_tasks,
        Some(s) if ws_known => {
            let workstream = Some(if s == "-" {
                String::new()
            } else {
                s.to_string()
            });
            svc.search_tasks(
                &v,
                &TaskFilter {
                    project: Some(p.key.clone()),
                    open_only: true,
                    workstream,
                    limit: Some(100),
                    ..TaskFilter::default()
                },
            )
            .await?
        }
        Some(_) => Vec::new(),
    };
    let mut by_state: BTreeMap<String, Vec<Card>> = BTreeMap::new();
    let shown = open_tasks.len() as i64;
    for t in open_tasks {
        by_state
            .entry(t.state.clone())
            .or_default()
            .push(Card::new(t, &held, &ws_names, &colors));
    }
    let columns: Vec<Column> = BOARD_STATES
        .iter()
        .map(|(state, title)| Column {
            title,
            // A filtered board counts only its own cards; an unfiltered one
            // uses the brief's per-state counts, so a truncated board can
            // say how many tasks are missing.
            count: if ws_sel.is_some() {
                by_state.get(*state).map_or(0, Vec::len) as i64
            } else {
                brief.counts.get(*state).copied().unwrap_or(0)
            },
            cards: by_state.remove(*state).unwrap_or_default(),
        })
        .collect();
    let missing = if let Some(s) = ws_sel.as_deref() {
        // A known workstream warns past the search limit like the
        // unfiltered board; the no-workstream group has no count to compare.
        workstreams
            .iter()
            .find(|w| w.slug == s)
            .map_or(0, |w| (w.open_tasks - shown).max(0))
    } else {
        let open: i64 = brief
            .counts
            .iter()
            .filter(|(s, _)| s.as_str() != "done" && s.as_str() != "canceled")
            .map(|(_, n)| n)
            .sum();
        (open - shown).max(0)
    };
    let ws_note = ws_sel
        .as_deref()
        .filter(|_| !ws_known)
        .map(|s| format!("no workstream {s:?} in this project"));
    // The period links keep a known ?ws= so changing the period does not
    // drop the board's filter. A known slug is letters, digits and '-', so
    // it needs no encoding.
    let ws_param = match ws_sel.as_deref() {
        Some(s) if ws_known => format!("ws={s}&"),
        _ => String::new(),
    };
    let usage_data = usage::project_usage_data(&svc, &v, &p.key, &p.name, q.days).await?;
    let periods = usage::period_links(
        &format!("/p/{}", p.key),
        &ws_param,
        usage_data.usage.period.days,
    );
    let ws_filter = ws_sel.map(|s| {
        if s == "-" {
            "(none)".to_string()
        } else {
            workstreams
                .iter()
                .find(|w| w.slug == s)
                .map(|w| w.name.clone())
                .unwrap_or_else(|| s.clone())
        }
    });
    Ok(Html(
        ProjectPage {
            title: format!("{} · {}", p.key, p.name),
            columns,
            missing,
            workstreams: workstreams
                .into_iter()
                .map(|w| {
                    let color = colors.get(&w.slug).copied().unwrap_or(0);
                    WsRow {
                        name: w.name,
                        slug: w.slug,
                        goal: w.goal,
                        state: w.state,
                        open_tasks: w.open_tasks,
                        done_tasks: w.done_tasks,
                        color,
                    }
                })
                .collect(),
            ws_filter,
            ws_note,
            events: brief.recent_events.into_iter().map(Into::into).collect(),
            docs: brief.docs,
            project: brief.project,
            usage_json: usage::safe_json(&usage_data.usage),
            heat_json: usage::safe_json(&usage_data.heatmaps),
            usage: usage_data,
            periods,
        }
        .render()?,
    ))
}

// ---- Project about page -------------------------------------------------

/// The project's summary, on its own page and rendered as markdown.
async fn about_data(svc: &Service, ui: &Ui, key: &str) -> Result<app::AboutData, Error> {
    let v = viewer();
    let hidden = Hidden::load(svc, &v, ui).await?;
    let p = hidden.project(svc, &v, key).await?;
    let summary = p.summary.trim();
    Ok(app::AboutData {
        summary_html: (!summary.is_empty()).then(|| markdown::render(summary)),
        key: p.key,
        name: p.name,
    })
}

async fn about(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    Path(key): Path<String>,
) -> Page {
    Ok(app::shell(
        "about.html",
        &about_data(&svc, &ui, &key).await?,
    )?)
}

async fn about_json(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    Path(key): Path<String>,
) -> Result<Response, WebError> {
    Ok(usage::json_response(&about_data(&svc, &ui, &key).await?))
}

// ---- Inbox ----------------------------------------------------------------
//
// The first page served by the Svelte app (AB-165): `web/src/pages/Inbox.svelte`
// renders `app::InboxData`.

/// The inbox's data: the proposed tasks of every project the UI shows,
/// newest first.
async fn inbox_data(svc: &Service, ui: &Ui) -> Result<app::InboxData, Error> {
    let v = viewer();
    let hidden = Hidden::load(svc, &v, ui).await?;
    let mut tasks = Vec::new();
    for item in svc.attention(&v, None).await? {
        if item.kind != "proposed" || hidden.has(&item.project) {
            continue;
        }
        tasks.push(svc.resolve_task(&v, &item.task).await?);
    }
    tasks.sort_by(|a, b| (b.created_at, &b.reference).cmp(&(a.created_at, &a.reference)));
    let items = tasks
        .into_iter()
        .map(|t| app::InboxItem {
            excerpt: clip(t.body.trim(), EXCERPT_CHARS),
            created: ts::fmt(t.created_at),
            reference: t.reference,
            project: t.project,
            title: t.title,
            creator: t.created_by,
        })
        .collect();
    Ok(app::InboxData { items })
}

async fn inbox(State(svc): State<Service>, Extension(ui): Extension<Arc<Ui>>) -> Page {
    Ok(app::shell("inbox.html", &inbox_data(&svc, &ui).await?)?)
}

async fn inbox_json(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
) -> Result<Response, WebError> {
    Ok(usage::json_response(&inbox_data(&svc, &ui).await?))
}

// ---- Task page ------------------------------------------------------------

struct HandoffView {
    author: String,
    created_at: String,
    agent: Option<String>,
    code: Option<String>,
    body_html: String,
}

struct ReviewView {
    reviewer: String,
    verdict: &'static str,
    created_at: String,
    findings: Vec<String>,
}

struct AttemptView {
    id: String,
    created_at: String,
    worker: String,
    agent: String,
    outcome: &'static str,
    error: Option<String>,
    duration: Option<String>,
    reviews: Vec<ReviewView>,
    /// The attempt's tokens (all four kinds) and notional cost, from
    /// `task_usage`; `None` when it was recorded without usage.
    spend: Option<(i64, String)>,
}

impl From<Attempt> for AttemptView {
    fn from(a: Attempt) -> Self {
        AttemptView {
            id: a.id,
            created_at: a.created_at,
            worker: a.worker.unwrap_or_else(|| "-".into()),
            agent: match a.agent.model {
                Some(m) => format!("{} ({m})", a.agent.agent),
                None => a.agent.agent,
            },
            outcome: a.outcome.as_str(),
            error: a.error,
            duration: a.duration_ms.map(|ms| format!("{}s", ms / 1000)),
            spend: None,
            reviews: a
                .reviews
                .into_iter()
                .map(|r| ReviewView {
                    reviewer: r.reviewer,
                    verdict: r.verdict.as_str(),
                    created_at: r.created_at,
                    findings: r.findings,
                })
                .collect(),
        }
    }
}

#[derive(Template)]
#[template(path = "web/task.html")]
struct TaskPage {
    title: String,
    task: Task,
    /// The workstream label next to state and priority, when the task has
    /// a workstream.
    ws: Option<WsTag>,
    held_creator: bool,
    created: String,
    updated: String,
    lease_expires: Option<String>,
    body_html: String,
    acceptance_html: String,
    history: Vec<EventView>,
    handoffs: Vec<HandoffView>,
    attempts: Vec<AttemptView>,
    usage: TaskUsage,
    usage_rows: Vec<UsageRow>,
}

/// One row of the task page's usage table.
struct UsageRow {
    label: &'static str,
    totals: crate::service::accounting::UsageTotals,
    cost: String,
}

impl UsageRow {
    fn new(label: &'static str, totals: &crate::service::accounting::UsageTotals) -> Self {
        Self {
            label,
            cost: format!("{:.2}", totals.cost_usd),
            totals: totals.clone(),
        }
    }
}

async fn task(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    Path(reference): Path<String>,
) -> Page {
    let v = viewer();
    let hidden = Hidden::load(&svc, &v, &ui).await?;
    let detail = svc.get_task(&v, &reference).await?;
    if hidden.has(&detail.task.project) {
        return Err(Error::NotFound(format!("task {reference:?}")).into());
    }
    let t = detail.task;
    // The label next to state and priority: the workstream's name, found in
    // the project's workstream list. The slug always names a workstream of
    // the task's project (the foreign key), so the slug is the fallback.
    let ws = match t.workstream.as_deref() {
        None => None,
        Some(slug) => {
            let all = svc.list_workstreams(&v, &t.project, None).await?;
            let color = workstream_colors(&all).get(slug).copied().unwrap_or(0);
            let name = all
                .into_iter()
                .find(|w| w.slug == slug)
                .map(|w| w.name)
                .unwrap_or_else(|| slug.to_string());
            Some(WsTag {
                name,
                slug: slug.to_string(),
                color,
            })
        }
    };
    let handoffs = svc
        .list_handoffs(&v, &t.reference, 50)
        .await?
        .into_iter()
        .map(|h| HandoffView {
            author: h.author,
            created_at: h.created_at,
            agent: h.agent.map(|a| match a.model {
                Some(m) => format!("{} ({m})", a.agent),
                None => a.agent,
            }),
            code: h.code.map(|c| match c.branch {
                Some(b) => format!("{} {b} @ {}", c.repo, c.commit),
                None => format!("{} @ {}", c.repo, c.commit),
            }),
            body_html: markdown::render(&h.body),
        })
        .collect();
    let usage = svc.task_usage(&v, &t.reference).await?;
    let attempts = svc
        .list_attempts(&v, &t.reference)
        .await?
        .into_iter()
        .map(|a| {
            let mut view = AttemptView::from(a);
            view.spend = usage
                .attempts
                .iter()
                .find(|l| l.id == view.id)
                .and_then(|l| l.usage.as_ref())
                .map(|u| {
                    let tokens = [
                        u.input_tokens,
                        u.output_tokens,
                        u.cache_read_tokens,
                        u.cache_write_tokens,
                    ]
                    .into_iter()
                    .flatten()
                    .fold(0i64, i64::saturating_add);
                    (
                        tokens,
                        u.cost_usd
                            .map_or_else(|| "unknown".to_string(), |c| format!("{c:.2}")),
                    )
                });
            view
        })
        .collect();
    let held = held_set(&svc).await?;
    Ok(Html(
        TaskPage {
            title: format!("{} · {}", t.reference, t.title),
            ws,
            held_creator: held.contains(&t.created_by),
            created: ts::fmt(t.created_at),
            updated: ts::fmt(t.updated_at),
            lease_expires: t.lease_expires_at.map(ts::fmt),
            body_html: markdown::render(&t.body),
            acceptance_html: markdown::render(&t.acceptance),
            history: detail.history.into_iter().map(Into::into).collect(),
            handoffs,
            attempts,
            usage_rows: vec![
                UsageRow::new("Attempts", &usage.attempt_totals),
                UsageRow::new("Reviews", &usage.review_totals),
                UsageRow::new("Lead (attributed)", &usage.lead_totals),
                UsageRow::new("Total", &usage.total),
            ],
            usage,
            task: t,
        }
        .render()?,
    ))
}

// ---- Doc page -------------------------------------------------------------

async fn doc_data(
    svc: &Service,
    ui: &Ui,
    project: &str,
    path: &str,
) -> Result<app::DocData, Error> {
    let v = viewer();
    let hidden = Hidden::load(svc, &v, ui).await?;
    let p = hidden.project(svc, &v, project).await?;
    let scope = DocScope {
        customer: None,
        project: Some(p.key.clone()),
    };
    let d = svc.read_doc(&v, &scope, path, None).await?;
    Ok(app::DocData {
        title: d.summary.title.clone(),
        project: p.key,
        path: d.summary.path,
        version: d.summary.version,
        updated_by: d.summary.updated_by,
        updated_at: ts::fmt(d.summary.updated_at),
        html: markdown::render(&d.body),
    })
}

async fn doc(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    Path((project, path)): Path<(String, String)>,
) -> Page {
    Ok(app::shell(
        "doc.html",
        &doc_data(&svc, &ui, &project, &path).await?,
    )?)
}

async fn doc_json(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    Path((project, path)): Path<(String, String)>,
) -> Result<Response, WebError> {
    Ok(usage::json_response(
        &doc_data(&svc, &ui, &project, &path).await?,
    ))
}

// ---- Activity -------------------------------------------------------------

fn feed_item(e: CatchUpEvent) -> app::ActivityItem {
    let (handoff_title, left_to_do) = match e.handoff {
        Some(h) => (Some(h.title), h.left_to_do),
        None => (None, None),
    };
    app::ActivityItem {
        at: ts::fmt(e.at),
        actor: e.actor.unwrap_or_else(|| "server".into()),
        kind: e.kind,
        project: e.project,
        task: e.task,
        task_title: e.task_title,
        data: data_text(&e.data),
        handoff_title,
        left_to_do,
    }
}

#[derive(Deserialize)]
struct ActivityQ {
    hours: Option<i64>,
}

/// The catch-up feed for the last `hours` (default 24, at most 30 days),
/// newest first, over every project the UI shows. It passes an explicit
/// start time, so the call never reads or moves a catch-up mark.
async fn activity_data(
    svc: &Service,
    ui: &Ui,
    hours: Option<i64>,
) -> Result<app::ActivityData, Error> {
    let v = viewer();
    let hidden = Hidden::load(svc, &v, ui).await?;
    let hours = hours
        .unwrap_or(DEFAULT_ACTIVITY_HOURS)
        .clamp(1, MAX_ACTIVITY_HOURS);
    let projects: Vec<String> = svc
        .list_projects(&v, None, true)
        .await?
        .into_iter()
        .map(|p| p.key)
        .filter(|k| !hidden.has(k))
        .collect();
    // An empty project list means every project to catch_up, so with every
    // project hidden there is nothing to ask for.
    let since = svc.clock().now() - hours * 60 * 60 * 1000;
    let mut events: Vec<CatchUpEvent> = Vec::new();
    let mut dropped_older = false;
    let mut stopped_at = None;
    // catch_up pages oldest first, so read up to ACTIVITY_PAGES pages to
    // reach the newest events and keep the last ACTIVITY_LIMIT of them.
    if !projects.is_empty() {
        let mut after_event = None;
        let mut complete = false;
        for _ in 0..ACTIVITY_PAGES {
            let c = svc
                .catch_up(
                    &v,
                    &CatchUpQuery {
                        since: Some(since),
                        after_event,
                        projects: projects.clone(),
                        limit: Some(ACTIVITY_PAGE_SIZE),
                    },
                )
                .await?;
            after_event = c.events.last().map(|e| e.id);
            events.extend(c.events);
            if events.len() > ACTIVITY_LIMIT {
                events.drain(..events.len() - ACTIVITY_LIMIT);
                dropped_older = true;
            }
            if !c.truncated || after_event.is_none() {
                complete = true;
                break;
            }
        }
        if !complete {
            stopped_at = events.last().map(|e| ts::fmt(e.at));
        }
    }
    let items = events
        .into_iter()
        .rev()
        // Defence in depth: catch_up already scopes events to `projects`.
        .filter(|e| !hidden.has_opt(e.project.as_deref()))
        .map(feed_item)
        .collect();
    Ok(app::ActivityData {
        hours,
        dropped_older,
        stopped_at,
        events_read_max: ACTIVITY_PAGES * ACTIVITY_PAGE_SIZE as usize,
        limit: ACTIVITY_LIMIT,
        items,
    })
}

async fn activity(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    Query(q): Query<ActivityQ>,
) -> Page {
    Ok(app::shell(
        "activity.html",
        &activity_data(&svc, &ui, q.hours).await?,
    )?)
}

async fn activity_json(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    Query(q): Query<ActivityQ>,
) -> Result<Response, WebError> {
    Ok(usage::json_response(
        &activity_data(&svc, &ui, q.hours).await?,
    ))
}

#[cfg(test)]
mod rel_age_tests {
    use super::rel_age;

    const MINUTE: i64 = 60_000;
    const HOUR: i64 = 60 * MINUTE;
    const DAY: i64 = 24 * HOUR;
    /// A fixed "now", so the tests read as ages.
    const NOW: i64 = 1_700_000_000_000;

    fn ago(ms: i64) -> String {
        rel_age(NOW, NOW - ms)
    }

    #[test]
    fn just_now_under_a_minute() {
        assert_eq!(ago(0), "just now");
        assert_eq!(ago(MINUTE - 1), "just now");
    }

    #[test]
    fn minutes_up_to_an_hour() {
        assert_eq!(ago(MINUTE), "1 min ago");
        assert_eq!(ago(59 * MINUTE), "59 min ago");
        // The hour boundary is a minute, not a rounding up.
        assert_eq!(ago(HOUR - 1), "59 min ago");
    }

    #[test]
    fn hours_up_to_48_hours() {
        assert_eq!(ago(HOUR), "1 h ago");
        assert_eq!(ago(47 * HOUR), "47 h ago");
        // 48 hours is already days.
        assert_eq!(ago(48 * HOUR - 1), "47 h ago");
    }

    #[test]
    fn days_from_48_hours_to_60_days() {
        assert_eq!(ago(48 * HOUR), "2 d ago");
        assert_eq!(ago(48 * HOUR + 1), "2 d ago");
        assert_eq!(ago(60 * DAY - 1), "59 d ago");
    }

    #[test]
    fn months_past_60_days() {
        assert_eq!(ago(60 * DAY), "2 mo ago");
        assert_eq!(ago(90 * DAY), "3 mo ago");
        assert_eq!(ago(365 * DAY), "12 mo ago");
    }

    #[test]
    fn a_time_in_the_future_reads_as_just_now() {
        assert_eq!(rel_age(NOW, NOW + 1), "just now");
        assert_eq!(rel_age(NOW, NOW + 366 * DAY), "just now");
        // A clock that jumped backwards reads as "just now", not as a
        // negative age.
        assert_eq!(rel_age(NOW - HOUR, NOW), "just now");
    }
}
