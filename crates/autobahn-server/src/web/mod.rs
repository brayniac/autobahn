//! Read-only web UI: server-rendered status pages (design milestone 2).
//!
//! The pages are served outside the bearer-token layer, like `/metrics`, and
//! only to requests whose `Host` passes [`crate::api::host_allowed`]. Every
//! read runs as [`viewer`], a fixed admin actor that is not stored in the
//! database. The Host check blocks DNS rebinding from a browser; it does not
//! limit which clients can read. Any client that can connect to the listen
//! address sees every customer's projects except the ones in `exclude` (for
//! example by sending the server's IP as Host). Only GET (and the HEAD axum
//! answers with it) is routed; every write stays in MCP — except, with web
//! sign-in configured (AB-3948), the sign-in routes [`login`] mounts here:
//! `GET /api/oidc/login` and `/api/oidc/callback` write only the session
//! store, and `POST /api/logout` ends a session.

mod app;
mod login;
mod markdown;
mod research;
pub mod research_client;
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
use crate::event_summary::event_summary;
use crate::model::{
    Actor, Attempt, Event, INTAKE_TRUSTED, Project, Task, TaskState, Workstream, ts,
};
use crate::service::accounting::TaskUsage;
use crate::service::clients::{CLIENT_ALIVE_MINUTES, CLIENT_RETENTION_DAYS};
use crate::service::lead_demand::LeadDemandQuery;
use crate::service::leads::{LEAD_LEASE_MINUTES, LEAD_RESERVATION_MINUTES, LeadLease};
use crate::service::questions::KIND_ACTION;
use crate::service::stage::{QuestionSignal, Stage, question_detail};
use crate::service::{CatchUpEvent, CatchUpQuery, DocScope, Service, TaskFilter};

/// The Content-Security-Policy on every page. Every page links the theme
/// stylesheet under `/assets/` ([`THEME_CSS_PATH`]), and the Svelte pages
/// their own, hence `style-src 'self'`. No page has an inline `<style>`
/// since AB-172; `'unsafe-inline'` stays until the last askama page is
/// ported (docs/journal/2026-12-10-web-ui-theme.md). Scripts come only
/// from this server (the app's `/assets/`), and same-origin `fetch` is
/// allowed (`connect-src 'self'`) so the overview `/` can poll
/// `/overview.json` without a reload (AB-177). Because the middleware sets
/// this header on every UI response, `connect-src 'self'` applies to every
/// page. No inline script, no cross-origin requests, no images, frames or
/// forms. A Svelte page's data is a `<script type="application/json">` data
/// block, which the browser does not run, so `script-src` does not apply
/// to it.
pub const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
    connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

pub use app::{TASK_INTAKE_JS_PATH, THEME_CSS_PATH};

/// How far back the inbox lists failed push notifications.
pub(super) const FAILED_NOTIFICATION_DAYS: i64 = 7;
/// Most failed push notifications the inbox lists.
const FAILED_NOTIFICATION_LIMIT: i64 = 50;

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
/// The windows `/activity` offers as links, in hours, with their labels.
const ACTIVITY_WINDOWS: [(i64, &str); 5] = [
    (6, "6 h"),
    (24, "24 h"),
    (72, "3 d"),
    (168, "7 d"),
    (720, "30 d"),
];
/// Events the project page lists; `/activity?project=KEY` has the rest.
const PROJECT_EVENTS: usize = 5;

/// The board's columns, in order.
const BOARD_STATES: [(TaskState, &str); 5] = [
    (TaskState::Backlog, "Backlog"),
    (TaskState::Ready, "Ready"),
    (TaskState::InProgress, "In progress"),
    (TaskState::Review, "Review"),
    (TaskState::Blocked, "Blocked"),
];

/// The pipeline view's strip, in SDLC order (docs/pipeline.md section 4).
/// `done` follows as a count; `canceled` is not shown.
const PIPELINE_STRIP: [(Stage, &str); 8] = [
    (Stage::Inbox, "Inbox"),
    (Stage::Backlog, "Backlog"),
    (Stage::Research, "Research"),
    (Stage::Ready, "Ready"),
    (Stage::Development, "Development"),
    (Stage::Measuring, "Measuring"),
    (Stage::Review, "Review"),
    (Stage::Merge, "Merge"),
];

/// The pipeline view's Waiting band, above the strip: the interruptions of
/// the flow, the one the owner acts on first.
const PIPELINE_WAITING: [(Stage, &str); 2] =
    [(Stage::NeedsYou, "Needs you"), (Stage::Blocked, "Blocked")];

/// Cards a board column shows before it links to the rest; also the rows a
/// pipeline stage shows.
const BOARD_CARDS: i64 = 20;
/// Cards `?state=` shows at most: the upper clamp of `search_tasks`' limit.
const BOARD_STATE_CARDS: i64 = 500;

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

/// The query string of `/p/KEY`. `?ws=<slug>` narrows the board to one
/// workstream; `?ws=-` to the tasks with no workstream (`-` cannot be a
/// slug, which starts with a letter or digit, so it cannot clash with a
/// workstream whose slug is `none`); a slug that names no workstream in the
/// project leaves the board empty with a note. `?state=<state>` narrows the
/// board to one column and lists up to [`BOARD_STATE_CARDS`] of its tasks; a
/// value that names no column leaves the board empty with a note. The two
/// combine. `?proposed=true` shows only the Inbox column (the open proposed
/// tasks) and up to [`BOARD_STATE_CARDS`] of its tasks; `?proposed=false`
/// leaves the Inbox column out; another value leaves the board empty with a
/// note. The Inbox column is shown only with neither `?ws=` nor `?state=`,
/// so its count and its cards cover the same tasks.
///
/// `?view=pipeline` (the default) shows the pipeline, `?view=board` the
/// board; another value shows neither, with a note. Without `?view=`, a
/// `?state=` or `?proposed=` opens the board, so the links that predate the
/// pipeline view (the overview's counts, the inbox's research flags, the
/// board's own "+N more") still open it. `?stage=<stage>` narrows the
/// pipeline to one stage and lists up to [`BOARD_STATE_CARDS`] of its tasks;
/// a value that names no stage it lists leaves it empty with a note. `?ws=`
/// narrows the pipeline as it does the board.
#[derive(Deserialize, Default)]
struct ProjectQuery {
    ws: Option<String>,
    state: Option<String>,
    proposed: Option<String>,
    view: Option<String>,
    stage: Option<String>,
    /// The usage line's period in days (default 30), which is also the
    /// pipeline's done window; see [`usage::lenient_days`].
    #[serde(default, deserialize_with = "usage::lenient_days")]
    days: Option<i64>,
}

struct Ui {
    /// Project keys the UI leaves out, as configured (upper-case).
    exclude: Vec<String>,
    /// Optional client to `researcher serve`. When `Some`, `/research*`
    /// routes are mounted and the `Research` nav tab is shown.
    research: Option<Arc<research_client::ResearchClient>>,
    /// Web sign-in (AB-3948). When `Some`, the sign-in routes are mounted
    /// and the inbox pages show the signed-in state.
    auth: Option<Arc<crate::signin::WebAuth>>,
}

impl Ui {
    fn research_enabled(&self) -> bool {
        self.research.is_some()
    }

    fn fail<E: Into<WebErrorKind>>(&self, e: E) -> WebError {
        WebError {
            kind: e.into(),
            research_enabled: self.research_enabled(),
        }
    }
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
        role: None,
        job: None,
        token_id: None,
        answer_only: false,
        web_session: false,
    }
}

/// The UI routes, for [`crate::api::router`] to merge outside its
/// authentication layer. `hosts` are the names `host_allowed` accepts.
/// When `researcher_url` is `Some`, `/research*` routes are mounted and the
/// `Research` nav tab is enabled; when `None`, `/research*` is unmounted.
/// When `web_auth` is `Some`, the sign-in routes are mounted; when `None`,
/// they stay unrouted and answer 401 from the bearer fallback, as before
/// AB-3948.
pub fn router(
    hosts: Arc<Vec<String>>,
    exclude: Vec<String>,
    researcher_url: Option<String>,
    researcher_token: Option<String>,
    web_auth: Option<Arc<crate::signin::WebAuth>>,
) -> Router<Service> {
    let research = researcher_url.map(|u| {
        Arc::new(
            research_client::ResearchClient::new(&u)
                .unwrap_or_else(|e| panic!("invalid researcher_url {u:?}: {e}"))
                .with_token(researcher_token),
        )
    });
    let mut r = Router::new()
        .route("/", get(overview))
        .route("/overview.json", get(overview_json))
        .route("/heatmaps.json", get(usage::heatmaps_json))
        .route("/usage", get(usage::usage_page))
        .route("/usage.json", get(usage::usage_json))
        .route("/p/{key}/usage.json", get(usage::project_usage_json))
        .route("/assets/{*file}", get(app::assets))
        .route("/inbox", get(inbox))
        .route("/inbox.json", get(inbox_json))
        .route("/inbox/token", get(inbox_token))
        .route("/leads", get(leads))
        .route("/leads.json", get(leads_json))
        .route("/accounts", get(accounts))
        .route("/accounts.json", get(accounts_json))
        .route("/activity", get(activity))
        .route("/activity.json", get(activity_json))
        .route("/pipeline", get(fleet_pipeline))
        .route("/pipeline.json", get(fleet_pipeline_json))
        .route("/p/{key}", get(project))
        .route("/p/{key}/about", get(about))
        .route("/p/{key}/about.json", get(about_json))
        .route("/t/{reference}", get(task))
        .route("/d/{project}/{*path}", get(doc))
        // Not `/d/.../path.json`: a doc path may end in `.json`.
        .route("/d.json/{project}/{*path}", get(doc_json));
    if let Some(auth) = web_auth.clone() {
        r = r.merge(
            Router::new()
                .route("/api/oidc/login", get(login::oidc_login))
                .route("/api/oidc/callback", get(login::oidc_callback))
                .route("/api/logout", axum::routing::post(login::logout))
                .layer(Extension(auth)),
        );
    }
    if research.is_some() {
        r = r
            .route("/research", get(research::overview))
            .route("/research.json", get(research::overview_json))
            .route("/research/day/{date}", get(research::day))
            .route("/research/day.json/{date}", get(research::day_json))
            .route("/research/papers", get(research::papers))
            .route("/research/papers.json", get(research::papers_json))
            .route("/research/papers/{*id}", get(research::paper_detail))
            .route(
                "/research/papers.json/{*id}",
                get(research::paper_detail_json),
            )
            .route("/research/digest", get(research::digest))
            .route("/research/digest.json", get(research::digest_json))
            .route("/research/feedback", get(research::feedback))
            .route("/research/feedback.json", get(research::feedback_json));
    }
    r.layer(Extension(Arc::new(Ui {
        exclude,
        research,
        auth: web_auth,
    })))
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

/// A page handler's error: a service error or a template failure, carrying
/// `research_enabled` so [`ErrorPage`] preserves the navigation bar.
struct WebError {
    kind: WebErrorKind,
    research_enabled: bool,
}

enum WebErrorKind {
    Service(Error),
    Render(askama::Error),
    /// A Svelte page's shell is missing from the build or has no data marker.
    Shell(app::ShellError),
}

impl From<app::ShellError> for WebErrorKind {
    fn from(e: app::ShellError) -> Self {
        WebErrorKind::Shell(e)
    }
}

impl From<Error> for WebErrorKind {
    fn from(e: Error) -> Self {
        WebErrorKind::Service(e)
    }
}

impl From<askama::Error> for WebErrorKind {
    fn from(e: askama::Error) -> Self {
        WebErrorKind::Render(e)
    }
}

#[derive(Template)]
#[template(path = "web/error.html")]
struct ErrorPage {
    title: String,
    message: String,
    research_enabled: bool,
}

impl IntoResponse for WebError {
    fn into_response(self) -> Response {
        let research_enabled = self.research_enabled;
        let (status, message) = match self.kind {
            WebErrorKind::Service(e) => {
                let status = e.status();
                if status.is_server_error() {
                    tracing::error!(error = %e, "web ui");
                    (status, "The server could not read this page.".to_string())
                } else {
                    (status, e.to_string())
                }
            }
            WebErrorKind::Shell(e) => {
                tracing::error!(error = %e, "web ui shell");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "The page could not be rendered.".to_string(),
                )
            }
            WebErrorKind::Render(e) => {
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
            research_enabled,
        };
        match page.render() {
            Ok(body) => (status, Html(body)).into_response(),
            Err(_) => status.into_response(),
        }
    }
}

type Page = std::result::Result<Html<String>, WebError>;

/// All current keys and `project_key_aliases` (`merged = 0` rename and
/// `merged = 1` merge aliases) of the projects the UI hides, plus any projects
/// merged into them and any configured keys that match no project yet.
struct Hidden(HashSet<String>);

/// The keys [`Hidden`] holds for the configured `exclude` list, upper-case.
/// The web UI's accept and decline (`crate::api`) use the same set.
pub(crate) async fn hidden_keys(
    svc: &Service,
    exclude: &[String],
) -> Result<HashSet<String>, Error> {
    let mut keys: HashSet<String> = exclude.iter().map(|k| k.to_ascii_uppercase()).collect();
    if !keys.is_empty() {
        let seed: Vec<String> = keys.iter().cloned().collect();
        for k in svc.hidden_project_keys_and_aliases(&seed).await? {
            keys.insert(k.to_ascii_uppercase());
        }
    }
    Ok(keys)
}

impl Hidden {
    async fn load(svc: &Service, _v: &Actor, ui: &Ui) -> Result<Self, Error> {
        Ok(Hidden(hidden_keys(svc, &ui.exclude).await?))
    }

    fn has(&self, key: &str) -> bool {
        self.0.contains(key)
    }

    fn has_ignore_case(&self, key: &str) -> bool {
        self.0.contains(&key.to_ascii_uppercase())
    }

    fn sorted_keys(&self) -> Vec<String> {
        let mut list: Vec<String> = self.0.iter().cloned().collect();
        list.sort();
        list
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
    /// The event in words, from [`event_summary`].
    summary: String,
    data: String,
}

impl From<Event> for EventView {
    fn from(e: Event) -> Self {
        EventView {
            at: ts::fmt(e.at),
            actor: e.actor.unwrap_or_else(|| "server".into()),
            summary: event_summary(&e.kind, &e.data),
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
/// Every page that shows a relative time calls this, directly or through
/// [`stamp`], rather than repeat the thresholds.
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

/// A moment rendered per the layout language's rule L5
/// (docs/web-ui-redesign.md): the relative age as the visible text, the
/// RFC 3339 instant as the `title` attribute.
struct Stamp {
    age: String,
    at: String,
}

fn stamp(now: i64, ms: i64) -> Stamp {
    Stamp {
        age: rel_age(now, ms),
        at: ts::fmt(ms),
    }
}

/// A [`Stamp`] from the RFC 3339 string some wire types carry (attempts,
/// handoffs, reviews). A string that does not parse renders as itself, so a
/// bad row stays readable instead of failing the page.
fn stamp_rfc(now: i64, at: &str) -> Stamp {
    match chrono::DateTime::parse_from_rfc3339(at) {
        Ok(t) => stamp(now, t.timestamp_millis()),
        Err(_) => Stamp {
            age: at.to_string(),
            at: at.to_string(),
        },
    }
}

/// A [`Stamp`] for a moment that may be ahead of now (a lease expiry):
/// "in 20 min" / "in 2 h", wording as `lease_view`'s `expires_in`; a past
/// moment reads as [`rel_age`], so the caller says "expired" for it (see
/// [`LeaseExpiry`]).
fn stamp_until(now: i64, ms: i64) -> Stamp {
    let left = ms - now;
    let age = if left <= 0 {
        rel_age(now, ms)
    } else if left < MINUTE_MS {
        "in under a minute".into()
    } else if left < HOUR_MS {
        format!("in {} min", left / MINUTE_MS)
    } else if left < 48 * HOUR_MS {
        format!("in {} h", left / HOUR_MS)
    } else {
        format!("in {} d", left / DAY_MS)
    };
    Stamp {
        age,
        at: ts::fmt(ms),
    }
}

/// When a lease ends, for the task page: `past` once the expiry has gone by
/// and the sweeper has not yet ended the lease, so the page reads "expired
/// 3 h ago" and not "expires 3 h ago".
struct LeaseExpiry {
    past: bool,
    stamp: Stamp,
}

fn lease_expiry(now: i64, ms: i64) -> LeaseExpiry {
    LeaseExpiry {
        past: ms <= now,
        stamp: stamp_until(now, ms),
    }
}

/// One row of the task page's History: the event with its time as a
/// [`Stamp`].
struct HistoryView {
    at: Stamp,
    event: EventView,
}

/// A duration as people read one: "45 s", "32 min", "2 h 05 min".
fn fmt_duration(ms: u64) -> String {
    let s = ms / 1000;
    if s < 60 {
        format!("{s} s")
    } else if s < 3600 {
        format!("{} min", s / 60)
    } else {
        format!("{} h {:02} min", s / 3600, (s % 3600) / 60)
    }
}

/// The task label the lead puts on a task whose question only the owner can
/// answer. The badge counts the owner's open questions on such tasks, not
/// the label itself (AB-3986).
pub const NEEDS_OWNER_LABEL: &str = "needs-owner";

/// The kinds that make a project read "Needs you", in the order the badge's
/// reason lists them: what the owner has to decide or do. `blocked` is not
/// one of them: a blocked task waits on something outside the project, so
/// it reads as "Waiting" — but an open owner question on it still counts,
/// since the owner is what it waits on.
const NEEDS_YOU_KINDS: [&str; 3] = [OWNER_DECISION, OWNER_ACTION, "proposed"];

/// The kinds that make a project read "With lead": work queued for the lead
/// session or an agent, with nothing for the owner to decide. An
/// `open_questions` item counts here unless its task carries
/// [`NEEDS_OWNER_LABEL`] or is blocked: most open questions are for the next
/// worker or the lead, and the lead labels the ones that are the owner's.
/// Tasks in review count too, from the task counts rather than the feed:
/// with `lead.enabled` true `attention` leaves out `review` (AB-3790), but a
/// queued review is still the lead's work, so the badge keeps saying so. The
/// two sources agree: the counts leave out open proposed tasks, and an open
/// proposed task is always in backlog. `attention` also leaves out
/// `open_questions` under `lead.enabled`, so there an open handoff question
/// no longer counts toward "With lead".
const WITH_LEAD_KINDS: [&str; 4] = [
    "failed_attempt",
    "open_questions",
    "lease_expired",
    TO_CONVERT,
];

/// The overview's own kinds, which the attention service does not produce.
/// They mirror the inbox (AB-3986): one `owner_decision` per open owner
/// question of kind decision (the inbox's question cards), one
/// `owner_action` per open question of kind action (its "Waiting on you"
/// to-dos), and one `to_convert` per open task labelled
/// [`NEEDS_OWNER_LABEL`] with no open question (its "needs conversion"
/// count — lead hygiene debt, so it reads "With lead", not "Needs you").
/// A counted question's task has no `open_questions` item, so nothing is
/// counted twice.
const OWNER_DECISION: &str = "owner_decision";
const OWNER_ACTION: &str = "owner_action";
const TO_CONVERT: &str = "to_convert";

/// What the reason of a badge calls each kind: the phrase for a count of 1,
/// then the phrase for any other count.
const KIND_PHRASES: [(&str, &str, &str); 8] = [
    (OWNER_DECISION, "owner decision", "owner decisions"),
    (OWNER_ACTION, "owner action", "owner actions"),
    ("failed_attempt", "failed attempt", "failed attempts"),
    ("open_questions", "open question", "open questions"),
    ("lease_expired", "expired lease", "expired leases"),
    (TO_CONVERT, "to convert", "to convert"),
    ("proposed", "proposed", "proposed"),
    ("blocked", "blocked", "blocked"),
];

/// Which badge a project gets, as the first rule that matches:
///
/// 1. the project's own status, when it is not active;
/// 2. "Needs you", when it has a proposed task or an open owner question —
///    a decision or an action (see [`NEEDS_YOU_KINDS`]);
/// 3. "With lead", when a task is in review (counted from `counts`, since
///    `attention` leaves review out under `lead.enabled`) or it has
///    attention items of a kind the lead session handles (see
///    [`WITH_LEAD_KINDS`]);
/// 4. "Moving", when a task is in progress;
/// 5. "Waiting", when a task is blocked;
/// 6. "Ready", when a task is ready and nobody is on it;
/// 7. "Quiet".
///
/// `counts` leave out open proposed tasks, and `attention` leaves out
/// research flags, so open flags change no rule. `flags`, the project's
/// open research flags, only adds to the Quiet reason of a project with no
/// open tasks.
fn status_badge(
    status: &str,
    attention: &std::collections::HashMap<String, usize>,
    counts: &std::collections::BTreeMap<String, i64>,
    flags: i64,
) -> app::OverviewBadge {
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
        return app::OverviewBadge {
            label: status.to_string(),
            class: "quiet",
            reason: format!("the project is {status}"),
        };
    }
    let needs = kinds(&NEEDS_YOU_KINDS);
    if !needs.is_empty() {
        return app::OverviewBadge {
            label: "Needs you".into(),
            class: "needs-you",
            reason: needs.join(", "),
        };
    }
    let review = n("review");
    let mut lead = Vec::new();
    if review > 0 {
        lead.push(format!("{review} in review"));
    }
    lead.extend(kinds(&WITH_LEAD_KINDS));
    if !lead.is_empty() {
        return app::OverviewBadge {
            label: "With lead".into(),
            class: "with-lead",
            reason: lead.join(", "),
        };
    }
    if n("in_progress") > 0 {
        return app::OverviewBadge {
            label: "Moving".into(),
            class: "moving",
            reason: format!("{} in progress", n("in_progress")),
        };
    }
    if n("blocked") > 0 {
        return app::OverviewBadge {
            label: "Waiting".into(),
            class: "waiting",
            reason: format!("{} blocked", n("blocked")),
        };
    }
    if n("ready") > 0 {
        return app::OverviewBadge {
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
    } else if flags > 0 {
        let noun = if flags == 1 { "flag" } else { "flags" };
        format!("no open tasks, {flags} research {noun}")
    } else {
        "no open tasks".to_string()
    };
    app::OverviewBadge {
        label: "Quiet".into(),
        class: "quiet",
        reason,
    }
}

async fn overview(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    Query(q): Query<usage::DaysQuery>,
) -> Page {
    let data = overview_data(&svc, &ui, q.days)
        .await
        .map_err(|e| ui.fail(e))?;
    app::shell("overview.html", &data, ui.research_enabled()).map_err(|e| ui.fail(e))
}

/// `/overview.json`: the overview's data, for any `?days=`.
async fn overview_json(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    Query(q): Query<usage::DaysQuery>,
) -> Result<Response, WebError> {
    Ok(usage::json_response(
        &overview_data(&svc, &ui, q.days)
            .await
            .map_err(|e| ui.fail(e))?,
    ))
}

async fn overview_data(
    svc: &Service,
    ui: &Ui,
    days: Option<i64>,
) -> Result<app::OverviewData, Error> {
    let v = viewer();
    let hidden = Hidden::load(svc, &v, ui).await?;
    let period = usage::Period::ending(svc.clock().now(), days);
    // Attention items by kind, per project, plus one `owner_decision` or
    // `owner_action` per open owner question and one `to_convert` per
    // labelled task without one (AB-3986). Needs you and With lead count
    // these; With lead also counts tasks in review from `project_brief`'s
    // task counts, since `attention` leaves `review` out under
    // `lead.enabled` (AB-3790), and the other badge rules use those counts
    // too. The badge adds two queries, open_questions and
    // unconverted_owner_tasks below.
    let mut attention: HashMap<String, HashMap<String, usize>> = HashMap::new();
    let mut attention_total: HashMap<String, usize> = HashMap::new();
    let mut count = |project: String, kind: String| {
        if hidden.has(&project) {
            return;
        }
        *attention_total.entry(project.clone()).or_default() += 1;
        *attention
            .entry(project)
            .or_default()
            .entry(kind)
            .or_default() += 1;
    };
    // The owner's counts mirror the inbox (AB-3986): one owner decision or
    // action per open owner question, whatever the task's state (a blocked
    // task with an open question waits on the owner); a labelled task with
    // no open question is the lead's to convert.
    let open_qs = svc.open_questions(&v).await?;
    let unconverted = svc.unconverted_owner_tasks(&v).await?;
    let owner_tasks: HashSet<&str> = open_qs
        .iter()
        .map(|q| q.task.as_str())
        .chain(unconverted.iter().map(|(t, _)| t.as_str()))
        .collect();
    let items = svc.attention(&v, None).await?;
    // A blocked task waits on something else: its handoff questions count
    // for neither badge until it is unblocked.
    let blocked: HashSet<String> = items
        .iter()
        .filter(|i| i.kind == "blocked")
        .map(|i| i.task.clone())
        .collect();
    for item in items {
        // Items about memories (proposed_memory, owner_rules_over_cap,
        // stale_owner_memories, memory_activated) stay out of the overview
        // badge and attention counts; recent activations are listed in their
        // own section below.
        if item.task.is_empty() {
            continue;
        }
        // A task counted for the owner (or for conversion) does not also
        // count its handoff's open questions.
        if item.kind == "open_questions"
            && (owner_tasks.contains(item.task.as_str()) || blocked.contains(&item.task))
        {
            continue;
        }
        count(item.project, item.kind);
    }
    for q in &open_qs {
        let project = q.task.rsplit_once('-').map_or("", |(k, _)| k).to_string();
        let kind = if q.kind == KIND_ACTION {
            OWNER_ACTION
        } else {
            OWNER_DECISION
        };
        count(project, kind.to_string());
    }
    for (_, project) in &unconverted {
        count(project.clone(), TO_CONVERT.to_string());
    }
    let now = svc.clock().now();
    let mut rows = Vec::new();
    // Every listed project, not only the active ones: a paused or done
    // project shows its status as its badge.
    for p in svc.list_projects(&v, None, true).await? {
        if hidden.has(&p.key) {
            continue;
        }
        let brief = svc.project_brief(&v, &p.key).await?;
        let spend = svc
            .usage_in_period(&v, &p.key, Some(&period.from))
            .await?
            .total;
        let n = |s: &str| brief.counts.get(s).copied().unwrap_or(0);
        let kinds = attention.get(&p.key).cloned().unwrap_or_default();
        let (attn, proposed) = if let Some(t) = attention_total.get(&p.key) {
            (*t, kinds.get("proposed").copied().unwrap_or(0))
        } else {
            (0, 0)
        };
        rows.push(app::OverviewRow {
            backlog: n("backlog"),
            ready: n("ready"),
            in_progress: n("in_progress"),
            review: n("review"),
            blocked: n("blocked"),
            proposed,
            research_flags: brief.inbox.flags,
            attention: attn,
            last_activity: match brief.recent_events.first() {
                Some(e) => rel_age(now, e.at),
                None => "never".to_string(),
            },
            last_activity_at: brief.recent_events.first().map(|e| ts::fmt(e.at)),
            spend_usd: spend.cost_usd,
            spend_records: spend.records,
            spend_with_cost: spend.with_cost,
            key: p.key,
            name: p.name,
            customer: p.customer,
            inactive: p.status != "active",
            badge: status_badge(&p.status, &kinds, &brief.counts, brief.inbox.flags),
        });
    }
    // Active projects first, then paused and done ones, each group by key.
    rows.sort_by(|a, b| (a.inactive, &a.key).cmp(&(b.inactive, &b.key)));
    let memory_activations = memory_activation_rows(svc, &v, &hidden, now).await?;
    let visible = usage::visible_projects(svc, &v, &hidden).await?;
    let heatmaps = usage::heatmaps(svc, &v, &visible, now).await?;
    Ok(app::OverviewData {
        period,
        projects: rows,
        heatmaps,
        memory_activations,
    })
}

/// The recent activations of `owner` and `user`-scoped memories (last 14
/// days), newest first, leaving out those whose every project is hidden.
/// `/` and `/activity` list them.
async fn memory_activation_rows(
    svc: &Service,
    v: &Actor,
    hidden: &Hidden,
    now: i64,
) -> Result<Vec<app::MemoryActivationRow>, Error> {
    let mut customer_has_project: HashSet<String> = HashSet::new();
    let mut customer_has_visible: HashSet<String> = HashSet::new();
    let mut repo_has_project: HashSet<(String, String)> = HashSet::new();
    let mut repo_has_visible: HashSet<(String, String)> = HashSet::new();
    // What an exclusion hides is read from every project row, merged-away
    // leftovers included: a merged source keeps its repositories on its
    // leftover row, and that row is hidden when its destination is.
    for p in svc.list_projects_with_merged(v).await? {
        let is_hidden = hidden.has(&p.key);
        customer_has_project.insert(p.customer.clone());
        if !is_hidden {
            customer_has_visible.insert(p.customer.clone());
        }
        for raw in p.repo.iter().chain(&p.repos) {
            let norm = autobahn_types::repo::normalize_project_repo(raw);
            repo_has_project.insert((p.customer.clone(), norm.clone()));
            if !is_hidden {
                repo_has_visible.insert((p.customer.clone(), norm));
            }
        }
    }
    Ok(svc
        .recent_memory_activations_for_ui()
        .await?
        .into_iter()
        .filter(|a| match a.scope.as_str() {
            "project" => !hidden.has_opt(a.project.as_deref()),
            "customer" => a.customer.as_deref().is_none_or(|c| {
                !customer_has_project.contains(c) || customer_has_visible.contains(c)
            }),
            "repository" => match (a.customer.as_deref(), a.repo.as_deref()) {
                (Some(c), Some(r)) => {
                    let key = (c.to_string(), r.to_string());
                    (!repo_has_project.contains(&key) || repo_has_visible.contains(&key))
                        && (!customer_has_project.contains(c) || customer_has_visible.contains(c))
                }
                _ => true,
            },
            _ => true,
        })
        .map(|a| {
            let target = match (a.scope.as_str(), &a.project, &a.repo, &a.customer) {
                ("project", Some(p), _, _) => format!("project {p}"),
                ("repository", _, Some(r), Some(c)) => format!("repository {r} ({c})"),
                ("customer", _, _, Some(c)) => format!("customer {c}"),
                _ => a.scope.clone(),
            };
            let count = a.memory_ids.len();
            app::MemoryActivationRow {
                at: ts::fmt(a.at),
                age: rel_age(now, a.at),
                scope: a.scope,
                target,
                project: a.project,
                actor: a.actor,
                route: a.route,
                memory_ids: a.memory_ids,
                batch_id: a.batch_id,
                count,
                description: a.description,
            }
        })
        .collect())
}

// ---- Project page ---------------------------------------------------------

impl app::BoardCard {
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
        let ws = ws_tag(t.workstream.as_deref(), ws_names, colors);
        app::BoardCard {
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

/// A task's workstream label. A task's workstream slug always names a
/// workstream of its project (the foreign key), so the name is found; the
/// slug is the fallback.
fn ws_tag(
    slug: Option<&str>,
    ws_names: &HashMap<String, String>,
    colors: &HashMap<String, usize>,
) -> Option<app::WsTag> {
    slug.map(|slug| app::WsTag {
        name: ws_names
            .get(slug)
            .cloned()
            .unwrap_or_else(|| slug.to_string()),
        slug: slug.to_string(),
        color: colors.get(slug).copied().unwrap_or(0),
    })
}

async fn held_set(svc: &Service) -> Result<HashSet<String>, Error> {
    Ok(svc.held_actor_names().await?.into_iter().collect())
}

/// `/p/KEY` with the parameters that are set. The callers pass only a known
/// workstream slug, `-`, a column's state or a stage, none of which needs
/// encoding.
fn project_href(key: &str, params: &[(&str, Option<&str>)]) -> String {
    let params: Vec<String> = params
        .iter()
        .filter_map(|(name, value)| value.map(|v| format!("{name}={v}")))
        .collect();
    if params.is_empty() {
        format!("/p/{key}")
    } else {
        format!("/p/{key}?{}", params.join("&"))
    }
}

/// The board with the parameters that are set. `view=board` is added when
/// neither `state` nor `proposed` is, since the page then opens the
/// pipeline.
fn board_href(key: &str, ws: Option<&str>, state: Option<&str>, proposed: Option<bool>) -> String {
    let proposed = proposed.map(|b| if b { "true" } else { "false" });
    let view = (state.is_none() && proposed.is_none()).then_some("board");
    project_href(
        key,
        &[
            ("view", view),
            ("ws", ws),
            ("state", state),
            ("proposed", proposed),
        ],
    )
}

/// The pipeline view with the parameters that are set.
fn pipeline_href(key: &str, ws: Option<&str>, stage: Option<&str>) -> String {
    project_href(key, &[("ws", ws), ("stage", stage)])
}

/// Which view of `/p/KEY` a request shows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ProjectView {
    Pipeline,
    Board,
    /// `?view=` names neither: the page shows neither, with a note.
    Unknown,
}

/// A query value, trimmed and lower-cased; `None` when absent or blank.
fn selection(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
}

/// What the pipeline section of `/p/KEY` reads: the project, its known
/// workstream filter (the service's value: empty for no workstream), and
/// `?stage=`.
struct PipelineScope<'a> {
    key: &'a str,
    ws: Option<&'a str>,
    /// The known `?ws=` as given in links (`-` for no workstream).
    ws_known: Option<&'a str>,
    /// `?ws=` names no workstream: the section is empty.
    ws_unknown: bool,
    stage: Option<&'a str>,
    stage_known: Option<Stage>,
    done_days: i64,
}

/// A task of the pipeline with what its rows need.
struct PipelineTask {
    task: Task,
    stage: String,
    /// The task's oldest open owner question: its id, kind and line.
    question: Option<(String, String, QuestionSignal)>,
}

/// The oldest open owner question per task of the projects `keep` accepts,
/// from the inbox's query (newest first, so the last one seen is the
/// oldest): its id, kind and line.
fn oldest_questions(
    open: Vec<crate::service::questions::OwnerQuestion>,
    keep: impl Fn(&str) -> bool,
) -> HashMap<String, (String, String, QuestionSignal)> {
    let mut questions = HashMap::new();
    for q in open {
        let project = q.task.rsplit_once('-').map_or("", |(k, _)| k);
        if !keep(project) {
            continue;
        }
        let number =
            q.id.rsplit_once("#q")
                .and_then(|(_, n)| n.parse().ok())
                .unwrap_or(0);
        let signal = QuestionSignal {
            number,
            question: q.question,
            created_at: q.created_at,
        };
        questions.insert(q.task, (q.id, q.kind, signal));
    }
    questions
}

/// Open tasks labelled `needs-owner` with no open question: counted as the
/// inbox counts them ("needs conversion"), not listed.
fn needs_conversion(
    tasks: &[Task],
    questions: &HashMap<String, (String, String, QuestionSignal)>,
) -> i64 {
    tasks
        .iter()
        .filter(|t| {
            let open = !matches!(t.state.as_str(), "done" | "canceled");
            open && t.labels.iter().any(|l| l == NEEDS_OWNER_LABEL)
                && !questions.contains_key(&t.reference)
        })
        .count() as i64
}

/// `tasks` with their stage and question (taken from `questions`), by
/// priority, then newest change first, as the board orders its cards.
fn pipeline_tasks(
    tasks: impl Iterator<Item = Task>,
    questions: &mut HashMap<String, (String, String, QuestionSignal)>,
) -> Vec<PipelineTask> {
    let mut all: Vec<PipelineTask> = tasks
        .map(|task| PipelineTask {
            stage: task.stage.clone().unwrap_or_default(),
            question: questions.remove(&task.reference),
            task,
        })
        .collect();
    all.sort_by(|a, b| {
        (a.task.priority, -a.task.updated_at, &a.task.reference).cmp(&(
            b.task.priority,
            -b.task.updated_at,
            &b.task.reference,
        ))
    });
    all
}

/// Whether `t` is listed, and counted, under `stage`: "Needs you" lists the
/// needs-you stage and every task with an open question beside its own
/// stage; the other stages list their own. `/p/KEY` and `/pipeline` both
/// count with it, so their counts agree.
fn in_stage(t: &PipelineTask, stage: Stage) -> bool {
    t.stage == stage.as_str() || (stage == Stage::NeedsYou && t.question.is_some())
}

/// How a stage's rows are drawn: at most `limit` of them, with a "+N more"
/// link when `more` is set.
struct StageRows<'a> {
    limit: i64,
    more: bool,
    now: i64,
    ws_names: &'a HashMap<String, String>,
    colors: &'a HashMap<String, usize>,
}

impl StageRows<'_> {
    /// The stage `stage` of `all` (sorted), whose full list is at `href`.
    fn column(
        &self,
        all: &[PipelineTask],
        stage: Stage,
        title: &'static str,
        href: String,
    ) -> app::StageColumn {
        let needs_you = stage == Stage::NeedsYou;
        let members: Vec<&PipelineTask> = all.iter().filter(|t| in_stage(t, stage)).collect();
        let count = members.len() as i64;
        let rows = members
            .into_iter()
            .take(self.limit as usize)
            .map(|t| {
                let question = t.question.as_ref().filter(|_| needs_you);
                let detail = match question {
                    Some((_, _, q)) if t.stage != stage.as_str() => question_detail(q, self.now),
                    _ => t.task.stage_detail.clone().unwrap_or_default(),
                };
                app::StageRow {
                    reference: t.task.reference.clone(),
                    title: t.task.title.clone(),
                    stage: t.stage.clone(),
                    detail,
                    question: question.map(|(id, kind, _)| app::QuestionLink {
                        href: format!("/inbox#{}", id.replace('#', "-")),
                        id: id.clone(),
                        kind: kind.clone(),
                    }),
                    ws: ws_tag(t.task.workstream.as_deref(), self.ws_names, self.colors),
                }
            })
            .collect::<Vec<_>>();
        let rest = count - rows.len() as i64;
        let more = (self.more && rest > 0).then(|| app::MoreLink {
            count: rest,
            href: href.clone(),
        });
        app::StageColumn {
            stage: stage.as_str(),
            title,
            count,
            href,
            rows,
            more,
        }
    }
}

/// The pipeline section (docs/pipeline.md section 4): every open task of
/// the project (or of the `?ws=` workstream) by its derived stage, and the
/// closed tasks with an open owner question.
///
/// The open tasks are read whole, 500 at a time, so the counts are not
/// capped; each stage then shows [`BOARD_CARDS`] rows, or
/// [`BOARD_STATE_CARDS`] under `?stage=`, by priority, then newest change
/// first, as the board orders its cards.
async fn pipeline_section(
    svc: &Service,
    v: &Actor,
    scope: PipelineScope<'_>,
    ws_names: &HashMap<String, String>,
    colors: &HashMap<String, usize>,
    now: i64,
) -> Result<app::Pipeline, Error> {
    let stage_note = match (scope.stage, scope.stage_known) {
        (Some(s), None) => Some(format!("no pipeline stage {s:?}")),
        _ => None,
    };
    let stage_filter = scope.stage.map(|s| {
        PIPELINE_WAITING
            .iter()
            .chain(PIPELINE_STRIP.iter())
            .find(|(st, _)| Some(*st) == scope.stage_known)
            .map_or_else(|| s.to_string(), |(_, title)| title.to_string())
    });
    let mut out = app::Pipeline {
        waiting: Vec::new(),
        needs_conversion: 0,
        strip: Vec::new(),
        done: None,
        done_days: scope.done_days,
        stage_filter,
        stage_clear_href: pipeline_href(scope.key, scope.ws_known, None),
        stage_note,
    };
    if scope.stage.is_some() && scope.stage_known.is_none() {
        return Ok(out);
    }
    let mut tasks: Vec<Task> = Vec::new();
    if !scope.ws_unknown {
        let filter = TaskFilter {
            project: Some(scope.key.to_string()),
            open_only: true,
            workstream: scope.ws.map(str::to_string),
            limit: Some(BOARD_STATE_CARDS),
            ..TaskFilter::default()
        };
        let mut cursor = String::new();
        loop {
            let (page, next) = svc.search_tasks_page(v, &filter, &cursor).await?;
            tasks.extend(page);
            if next.is_empty() {
                break;
            }
            cursor = next;
        }
    }
    // The oldest open question per task of this project, from the query the
    // inbox uses (newest first, so the last one seen is the oldest). It
    // covers closed tasks too: a question left open on a closed task shows,
    // so it can be withdrawn.
    let mut questions = if scope.ws_unknown {
        HashMap::new()
    } else {
        oldest_questions(svc.open_questions(v).await?, |project| project == scope.key)
    };
    let open: HashSet<String> = tasks.iter().map(|t| t.reference.clone()).collect();
    let mut closed: Vec<Task> = Vec::new();
    for reference in questions.keys().filter(|r| !open.contains(*r)) {
        let t = svc.resolve_task(v, reference).await?;
        // The workstream filter applies to them as to the open tasks.
        let in_ws = match scope.ws {
            None => true,
            Some("") => t.workstream.is_none(),
            Some(ws) => t.workstream.as_deref() == Some(ws),
        };
        if in_ws {
            closed.push(t);
        }
    }
    svc.fill_stages(&mut closed).await?;
    out.needs_conversion = needs_conversion(&tasks, &questions);
    let all = pipeline_tasks(tasks.into_iter().chain(closed), &mut questions);
    let limit = if scope.stage_known.is_some() {
        BOARD_STATE_CARDS
    } else {
        BOARD_CARDS
    };
    let column = |stage: Stage, title: &'static str| -> app::StageColumn {
        let href = pipeline_href(scope.key, scope.ws_known, Some(stage.as_str()));
        let rows = StageRows {
            limit,
            more: scope.stage_known.is_none(),
            now,
            ws_names,
            colors,
        };
        rows.column(&all, stage, title, href)
    };
    let wanted = |s: Stage| scope.stage_known.is_none_or(|k| k == s);
    out.waiting = PIPELINE_WAITING
        .iter()
        .filter(|(s, _)| wanted(*s))
        .map(|(s, title)| column(*s, title))
        .collect();
    out.strip = PIPELINE_STRIP
        .iter()
        .filter(|(s, _)| wanted(*s))
        .map(|(s, title)| column(*s, title))
        .collect();
    if let Some(c) = out
        .waiting
        .iter()
        .chain(out.strip.iter())
        .find(|c| c.count > BOARD_STATE_CARDS && scope.stage_known.is_some())
    {
        out.stage_note = Some(format!(
            "Only the first {BOARD_STATE_CARDS} of {} tasks are shown: \
             that is the most the pipeline lists.",
            c.count
        ));
    }
    if scope.stage_known.is_none() {
        out.done = Some(if scope.ws_unknown {
            0
        } else {
            let today = now.div_euclid(DAY_MS);
            let since = (today - (scope.done_days - 1)) * DAY_MS;
            svc.done_since(v, scope.key, scope.ws, since).await?
        });
    } else {
        out.needs_conversion = 0;
    }
    Ok(out)
}

/// The stages whose tasks `/pipeline` lists under each project, in the
/// order it lists them: the ones that need someone's attention.
const FLEET_ATTENTION: [(Stage, &str); 5] = [
    (Stage::NeedsYou, "Needs you"),
    (Stage::Measuring, "Measuring"),
    (Stage::Review, "Review"),
    (Stage::Merge, "Merge"),
    (Stage::Development, "Development"),
];

async fn fleet_pipeline(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    Query(q): Query<usage::DaysQuery>,
) -> Page {
    let data = fleet_pipeline_data(&svc, &ui, q.days)
        .await
        .map_err(|e| ui.fail(e))?;
    app::shell("pipeline.html", &data, ui.research_enabled()).map_err(|e| ui.fail(e))
}

/// `/pipeline.json`: the fleet pipeline's data, for any `?days=`.
async fn fleet_pipeline_json(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    Query(q): Query<usage::DaysQuery>,
) -> Result<Response, WebError> {
    Ok(usage::json_response(
        &fleet_pipeline_data(&svc, &ui, q.days)
            .await
            .map_err(|e| ui.fail(e))?,
    ))
}

/// `/pipeline` (docs/pipeline.md section 4): one row per project the UI
/// shows, with its stage counts as `/p/KEY` counts them, and the tasks of
/// the stages in [`FLEET_ATTENTION`]. The tasks come from one query across
/// the shown projects ([`Service::pipeline_tasks`]), the questions and the
/// done counts from one each.
async fn fleet_pipeline_data(
    svc: &Service,
    ui: &Ui,
    days: Option<i64>,
) -> Result<app::FleetPipelineData, Error> {
    let v = viewer();
    let hidden = Hidden::load(svc, &v, ui).await?;
    let now = svc.clock().now();
    let done_days = usage::Period::ending(now, days).days;
    let mut projects: Vec<Project> = svc
        .list_projects(&v, None, true)
        .await?
        .into_iter()
        .filter(|p| !hidden.has(&p.key))
        .collect();
    // Active projects first, then paused and done ones, each group by key,
    // as on `/`.
    projects.sort_by(|a, b| (a.status != "active", &a.key).cmp(&(b.status != "active", &b.key)));
    let ids: Vec<String> = projects.iter().map(|p| p.id.clone()).collect();
    let mut by_project: HashMap<String, Vec<Task>> = HashMap::new();
    for t in svc.pipeline_tasks(&v, &ids).await? {
        by_project.entry(t.project_id.clone()).or_default().push(t);
    }
    let mut questions = oldest_questions(svc.open_questions(&v).await?, |k| !hidden.has(k));
    let today = now.div_euclid(DAY_MS);
    let done = svc
        .done_since_by_project(&v, (today - (done_days - 1)) * DAY_MS)
        .await?;
    let no_names = HashMap::new();
    let no_colors = HashMap::new();
    let rows = StageRows {
        limit: BOARD_CARDS,
        more: true,
        now,
        ws_names: &no_names,
        colors: &no_colors,
    };
    let stages = PIPELINE_WAITING
        .iter()
        .chain(PIPELINE_STRIP.iter())
        .map(|(s, title)| app::FleetStage {
            stage: s.as_str(),
            title,
        })
        .collect();
    let rows = projects
        .into_iter()
        .map(|p| {
            let tasks = by_project.remove(&p.id).unwrap_or_default();
            let needs_conversion = needs_conversion(&tasks, &questions);
            let all = pipeline_tasks(tasks.into_iter(), &mut questions);
            let counts = PIPELINE_WAITING
                .iter()
                .chain(PIPELINE_STRIP.iter())
                .map(|(s, _)| app::FleetStageCount {
                    stage: s.as_str(),
                    count: all.iter().filter(|t| in_stage(t, *s)).count() as i64,
                    href: pipeline_href(&p.key, None, Some(s.as_str())),
                })
                .collect();
            let attention = FLEET_ATTENTION
                .iter()
                .map(|(s, title)| {
                    rows.column(
                        &all,
                        *s,
                        title,
                        pipeline_href(&p.key, None, Some(s.as_str())),
                    )
                })
                .filter(|c| c.count > 0)
                .collect();
            app::FleetPipelineRow {
                href: format!("/p/{}", p.key),
                inactive: p.status != "active",
                done: done.get(&p.id).copied().unwrap_or(0),
                key: p.key,
                name: p.name,
                status: p.status,
                counts,
                needs_conversion,
                attention,
            }
        })
        .collect();
    Ok(app::FleetPipelineData {
        stages,
        projects: rows,
        done_days,
        period_links: usage::period_links("/pipeline", "", done_days),
    })
}

async fn project(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    Path(key): Path<String>,
    Query(q): Query<ProjectQuery>,
) -> Page {
    let data = project_data(&svc, &ui, &key, q)
        .await
        .map_err(|e| ui.fail(e))?;
    app::shell("project.html", &data, ui.research_enabled()).map_err(|e| ui.fail(e))
}

async fn project_data(
    svc: &Service,
    ui: &Ui,
    key: &str,
    q: ProjectQuery,
) -> Result<app::ProjectData, Error> {
    let v = viewer();
    let hidden = Hidden::load(svc, &v, ui).await?;
    let p = hidden.project(svc, &v, key).await?;
    // `brief.project` is the same project; `p` is moved into the data below.
    let brief = svc.project_brief(&v, &p.key).await?;
    let held = held_set(svc).await?;
    let workstreams = svc.list_workstreams(&v, &p.key, None).await?;
    let ws_names: HashMap<String, String> = workstreams
        .iter()
        .map(|w| (w.slug.clone(), w.name.clone()))
        .collect();
    let colors = workstream_colors(&workstreams);

    // ?ws=<slug> narrows the board to one workstream, ?ws=- to the tasks
    // with no workstream. A slug that names no workstream in the project
    // leaves the board empty with a note, not an error; the slug is checked
    // against the project's workstreams first so an invalid slug never
    // reaches the service's validation.
    let ws_sel = match selection(q.ws.as_deref()) {
        Some(s) if s != "-" => Some(
            svc.resolve_workstream_slug(&p.id, key, &s)
                .await?
                .unwrap_or(s),
        ),
        other => other,
    };
    let ws_known = ws_sel
        .as_deref()
        .is_some_and(|s| s == "-" || workstreams.iter().any(|w| w.slug == s));
    // The service's filter value: empty for the no-workstream group.
    let ws_filter_value: Option<String> = ws_sel.as_deref().filter(|_| ws_known).map(|s| {
        if s == "-" {
            String::new()
        } else {
            s.to_string()
        }
    });
    let state_sel = selection(q.state.as_deref());
    // ?proposed=true: the Inbox column only; false: no Inbox column.
    let proposed_sel = selection(q.proposed.as_deref());
    let view_sel = selection(q.view.as_deref());
    let stage_sel = selection(q.stage.as_deref());
    let view = match view_sel.as_deref() {
        Some("pipeline") => ProjectView::Pipeline,
        Some("board") => ProjectView::Board,
        Some(_) => ProjectView::Unknown,
        // The links that predate the pipeline view, the overview's included,
        // name a state or proposals and no view: they open the board.
        None if state_sel.is_some() || proposed_sel.is_some() => ProjectView::Board,
        None => ProjectView::Pipeline,
    };
    let show_board = view == ProjectView::Board;
    let view_note = match (view, view_sel.as_deref()) {
        (ProjectView::Unknown, Some(v)) => Some(format!(
            "no project view {v:?}: the views are pipeline and board"
        )),
        (ProjectView::Pipeline, _) if state_sel.is_some() || proposed_sel.is_some() => {
            Some("state and proposed filter the board, not the pipeline".to_string())
        }
        (ProjectView::Board, _) if stage_sel.is_some() => {
            Some("stage filters the pipeline, not the board".to_string())
        }
        _ => None,
    };
    let state_known: Option<(TaskState, &str)> = state_sel
        .as_deref()
        .and_then(|sel| BOARD_STATES.into_iter().find(|(s, _)| s.as_str() == sel));
    let proposed_known: Option<bool> = match proposed_sel.as_deref() {
        Some("true") => Some(true),
        Some("false") => Some(false),
        _ => None,
    };
    // An unknown ?ws=, ?state= or ?proposed= selects no tasks.
    let no_tasks = (ws_sel.is_some() && !ws_known)
        || (state_sel.is_some() && state_known.is_none())
        || (proposed_sel.is_some() && proposed_known.is_none());
    let inbox_only = proposed_known == Some(true);
    let counts: BTreeMap<String, i64> = if no_tasks || !show_board {
        BTreeMap::new()
    } else {
        match ws_filter_value.as_deref() {
            None => brief.counts.clone(),
            Some(ws) => svc.workstream_state_counts(&v, &p.key, ws).await?,
        }
    };
    // The cards come from one search_tasks call per column, not from the
    // brief's open_tasks: that is one list of 100 ordered by state, so it
    // drops whole columns in a large project.
    let limit = if state_known.is_some() {
        BOARD_STATE_CARDS
    } else {
        BOARD_CARDS
    };
    let ws_known_sel = ws_sel.as_deref().filter(|_| ws_known);
    let mut columns = Vec::new();
    // The Inbox column: open proposed tasks, which are always in backlog and
    // are left out of the Backlog column. Not under ?ws= or ?state=.
    let show_inbox = show_board
        && !no_tasks
        && ws_sel.is_none()
        && state_sel.is_none()
        && proposed_known != Some(false);
    let mut proposed_note = None;
    if show_inbox {
        let count = brief.inbox.tasks;
        let tasks = if count == 0 {
            Vec::new()
        } else {
            svc.search_tasks(
                &v,
                &TaskFilter {
                    project: Some(p.key.clone()),
                    states: vec![TaskState::Backlog],
                    proposed: Some(true),
                    limit: Some(if inbox_only {
                        BOARD_STATE_CARDS
                    } else {
                        BOARD_CARDS
                    }),
                    ..TaskFilter::default()
                },
            )
            .await?
        };
        let rest = count - tasks.len() as i64;
        let more = (!inbox_only && rest > 0).then(|| app::MoreLink {
            count: rest,
            href: format!("/p/{}?proposed=true", p.key),
        });
        if inbox_only && count > BOARD_STATE_CARDS {
            proposed_note = Some(format!(
                "Only the first {BOARD_STATE_CARDS} of {count} tasks are shown: \
                 that is the most the board lists."
            ));
        }
        columns.push(app::BoardColumn {
            title: "Inbox",
            count,
            cards: tasks
                .into_iter()
                .map(|t| app::BoardCard::new(t, &held, &ws_names, &colors))
                .collect(),
            more,
        });
    }
    if let (Some(v), None, true) = (proposed_sel.as_deref(), proposed_known, show_board) {
        proposed_note = Some(format!("no board filter proposed={v:?}"));
    }
    for (state, title) in BOARD_STATES {
        if !show_board || inbox_only || state_known.is_some_and(|(s, _)| s != state) {
            continue;
        }
        let count = counts.get(state.as_str()).copied().unwrap_or(0);
        let tasks = if count == 0 {
            Vec::new()
        } else {
            svc.search_tasks(
                &v,
                &TaskFilter {
                    project: Some(p.key.clone()),
                    states: vec![state],
                    workstream: ws_filter_value.clone(),
                    proposed: Some(false),
                    limit: Some(limit),
                    ..TaskFilter::default()
                },
            )
            .await?
        };
        let rest = count - tasks.len() as i64;
        let more = (state_known.is_none() && rest > 0).then(|| app::MoreLink {
            count: rest,
            href: board_href(&p.key, ws_known_sel, Some(state.as_str()), proposed_known),
        });
        columns.push(app::BoardColumn {
            title,
            count,
            cards: tasks
                .into_iter()
                .map(|t| app::BoardCard::new(t, &held, &ws_names, &colors))
                .collect(),
            more,
        });
    }
    let state_note = match (state_sel.as_deref().filter(|_| show_board), state_known) {
        (Some(s), None) => Some(format!("no board column for state {s:?}")),
        (Some(_), Some((state, _))) => counts
            .get(state.as_str())
            .filter(|n| **n > BOARD_STATE_CARDS)
            .map(|n| {
                format!(
                    "Only the first {BOARD_STATE_CARDS} of {n} tasks are shown: \
                     that is the most the board lists."
                )
            }),
        (None, _) => None,
    };
    let ws_note = ws_sel
        .as_deref()
        .filter(|_| !ws_known)
        .map(|s| format!("no workstream {s:?} in this project"));
    // The period links keep the view and its known filters (?ws=, and
    // ?state= and ?proposed= on the board, ?stage= on the pipeline) so
    // changing the period does not drop them. A known slug is letters,
    // digits and '-', a state letters and '_', and a stage letters and '-',
    // so none needs encoding.
    let state_known_sel = state_known.map(|(s, _)| s.as_str());
    let stage_known: Option<Stage> = stage_sel.as_deref().and_then(|sel| {
        PIPELINE_WAITING
            .iter()
            .chain(PIPELINE_STRIP.iter())
            .map(|(s, _)| *s)
            .find(|s| s.as_str() == sel)
    });
    let view_href = match view {
        ProjectView::Board => board_href(&p.key, ws_known_sel, state_known_sel, proposed_known),
        _ => pipeline_href(&p.key, ws_known_sel, stage_known.map(Stage::as_str)),
    };
    let filter_params = view_href
        .split_once('?')
        .map(|(_, q)| format!("{q}&"))
        .unwrap_or_default();
    // Removing one filter keeps the others and the view.
    let ws_clear_href = match view {
        ProjectView::Board => board_href(&p.key, None, state_known_sel, proposed_known),
        _ => pipeline_href(&p.key, None, stage_known.map(Stage::as_str)),
    };
    let state_clear_href = board_href(&p.key, ws_known_sel, None, proposed_known);
    let proposed_clear_href = board_href(&p.key, ws_known_sel, state_known_sel, None);
    let state_filter = state_sel
        .as_ref()
        .map(|s| state_known.map_or_else(|| s.clone(), |(_, title)| title.to_string()));
    let usage = usage::usage_line(svc, &v, &p.key, q.days).await?;
    let periods = usage::period_links(&format!("/p/{}", p.key), &filter_params, usage.days);
    let pipeline = if view == ProjectView::Pipeline {
        let done_days = usage.days;
        Some(
            pipeline_section(
                svc,
                &v,
                PipelineScope {
                    key: &p.key,
                    ws: ws_filter_value.as_deref(),
                    ws_known: ws_known_sel,
                    ws_unknown: ws_sel.is_some() && !ws_known,
                    stage: stage_sel.as_deref(),
                    stage_known,
                    done_days,
                },
                &ws_names,
                &colors,
                svc.clock().now(),
            )
            .await?,
        )
    } else {
        None
    };
    let pipeline_view_href = pipeline_href(&p.key, ws_known_sel, None);
    let board_view_href = board_href(&p.key, ws_known_sel, None, None);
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
    let now = svc.clock().now();
    let lead = lead_row(svc, &v, &p.key, now).await?;
    let clients = svc
        .list_clients(&v, &p.key)
        .await?
        .into_iter()
        .map(|c| {
            let missing: Vec<String> = p
                .lead
                .requires
                .iter()
                .filter(|r| !c.tags.contains(r))
                .cloned()
                .collect();
            app::ClientRowView {
                capable: missing.is_empty(),
                missing,
                facts: client_facts(&c.facts),
                last_seen: ts::fmt(c.last_seen),
                last_seen_age: rel_age(now, c.last_seen),
                id: c.id,
                display: c.display,
                owner: c.owner,
                version: c.version,
                tags: c.tags,
                alive: c.alive,
            }
        })
        .collect();
    let activity_href = format!("/activity?project={}", p.key);
    Ok(app::ProjectData {
        lead,
        lead_enabled: p.lead.enabled,
        lead_requires: p.lead.requires.clone(),
        lead_allow_merge: p.lead.allow_merge,
        clients,
        key: p.key,
        name: p.name,
        customer: p.customer,
        status: p.status,
        repo: p.repo,
        has_summary: !p.summary.trim().is_empty(),
        view: match view {
            ProjectView::Pipeline => "pipeline".to_string(),
            ProjectView::Board => "board".to_string(),
            ProjectView::Unknown => view_sel.unwrap_or_default(),
        },
        pipeline_href: pipeline_view_href,
        board_href: board_view_href,
        view_note,
        pipeline,
        columns,
        workstreams: workstreams
            .into_iter()
            .map(|w| {
                let color = colors.get(&w.slug).copied().unwrap_or(0);
                app::WsRow {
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
        ws_clear_href,
        ws_note,
        state_filter,
        state_clear_href,
        state_note,
        proposed_filter: proposed_sel.map(|s| match proposed_known {
            Some(true) => "Inbox only".to_string(),
            Some(false) => "Inbox hidden".to_string(),
            None => s,
        }),
        proposed_clear_href,
        proposed_note,
        usage,
        period_links: periods,
        events: brief
            .recent_events
            .into_iter()
            .take(PROJECT_EVENTS)
            .map(|e| {
                let at_age = rel_age(now, e.at);
                let e = EventView::from(e);
                app::EventRow {
                    at: e.at,
                    at_age,
                    actor: e.actor,
                    kind: e.kind,
                    task: e.task,
                    doc: e.doc.map(|(project, path)| app::DocRef { project, path }),
                    summary: e.summary,
                    data: e.data,
                }
            })
            .collect(),
        activity_href,
        docs: brief
            .docs
            .into_iter()
            .map(|d| app::DocRow {
                path: d.path,
                title: d.title,
                version: d.version,
                updated_by: d.updated_by,
            })
            .collect(),
    })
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
    let data = about_data(&svc, &ui, &key).await.map_err(|e| ui.fail(e))?;
    app::shell("about.html", &data, ui.research_enabled()).map_err(|e| ui.fail(e))
}

async fn about_json(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    Path(key): Path<String>,
) -> Result<Response, WebError> {
    Ok(usage::json_response(
        &about_data(&svc, &ui, &key).await.map_err(|e| ui.fail(e))?,
    ))
}

// ---- Inbox ----------------------------------------------------------------
//
// The first page served by the Svelte app (AB-165): `web/src/pages/Inbox.svelte`
// renders `app::InboxData`.

/// The inbox's data: the proposed tasks of every project the UI shows,
/// newest first.
async fn inbox_data(
    svc: &Service,
    ui: &Ui,
    headers: &axum::http::HeaderMap,
) -> Result<app::InboxData, Error> {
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
    // Research flags are not in attention: one row per project, from one
    // grouped query.
    let now = svc.clock().now();
    let flags = svc
        .open_flags_by_project(&v)
        .await?
        .into_iter()
        .filter(|(key, _, _)| !hidden.has(key))
        .map(|(project, count, oldest)| app::InboxFlags {
            href: format!("/p/{project}?proposed=true"),
            project,
            count,
            oldest: ts::fmt(oldest),
            oldest_age: rel_age(now, oldest),
        })
        .collect();
    let items = tasks
        .into_iter()
        .map(|t| app::InboxItem {
            excerpt: clip(t.body.trim(), EXCERPT_CHARS),
            created: ts::fmt(t.created_at),
            created_age: rel_age(now, t.created_at),
            updated_at: ts::fmt(t.updated_at),
            research_flag: is_research_flag(&t),
            reference: t.reference,
            project: t.project,
            title: t.title,
            creator: t.created_by,
        })
        .collect();
    // One open question appears once: a decision as a question card, an
    // action as a "Waiting on you" to-do row (AB-3986).
    let mut questions = Vec::new();
    let mut waiting = Vec::new();
    for q in svc.open_questions(&v).await? {
        let project = q.task.rsplit_once('-').map_or("", |(k, _)| k).to_string();
        if hidden.has(&project) {
            continue;
        }
        let title = svc.resolve_task(&v, &q.task).await?.title;
        let options: Vec<app::InboxOption> = q
            .options
            .into_iter()
            .map(|o| app::InboxOption {
                recommended: o.id == q.recommendation,
                detail_html: o.detail.as_deref().map(markdown::render),
                id: o.id,
                label: o.label,
            })
            .collect();
        if q.kind == KIND_ACTION {
            waiting.push(app::InboxWaiting {
                anchor: q.id.replace('#', "-"),
                action: q.question,
                context_html: q.context.as_deref().map(markdown::render),
                options,
                recommendation: q.recommendation,
                allow_other: q.allow_other,
                asked_by: q.asked_by,
                asked: ts::fmt(q.created_at),
                asked_age: rel_age(now, q.created_at),
                client_applied: q.applied_by.is_some(),
                id: q.id,
                reference: q.task,
                project,
                title,
            });
        } else {
            questions.push(app::InboxQuestion {
                anchor: q.id.replace('#', "-"),
                question_html: markdown::render(&q.question),
                context_html: q.context.as_deref().map(markdown::render),
                options,
                recommendation: q.recommendation,
                allow_other: q.allow_other,
                asked_by: q.asked_by,
                asked: ts::fmt(q.created_at),
                asked_age: rel_age(now, q.created_at),
                client_applied: q.applied_by.is_some(),
                id: q.id,
                task: q.task,
                project,
                title,
            });
        }
    }
    let needs_conversion = svc
        .unconverted_owner_tasks(&v)
        .await?
        .into_iter()
        .filter(|(_, project)| !hidden.has(project))
        .count() as i64;
    let since = now - FAILED_NOTIFICATION_DAYS * 24 * 3_600_000;
    let notifications = svc
        .failed_notifications(&v, since, FAILED_NOTIFICATION_LIMIT)
        .await?
        .into_iter()
        .filter(|n| !hidden.has(&n.project))
        .map(|n| {
            let failed_at = n.failed_at.unwrap_or(n.created_at);
            let about = match &n.payload.alert {
                Some(a) => a.clone(),
                None => n
                    .payload
                    .questions
                    .iter()
                    .map(|q| q.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
            };
            app::InboxNotification {
                id: n.id,
                kind: n.kind,
                project: n.project,
                task: n.task,
                about,
                attempts: n.attempts,
                error: n.error.unwrap_or_default(),
                failed: ts::fmt(failed_at),
                failed_age: rel_age(now, failed_at),
            }
        })
        .collect();
    let leads = lead_rows(svc, &v, &hidden, now).await?;
    let alerts = svc
        .lead_alerts(&v, None, false)
        .await?
        .into_iter()
        .filter(|a| !hidden.has(&a.project))
        .map(|a| app::InboxAlert {
            href: format!("/p/{}", a.project),
            project: a.project,
            text: a.text,
            raised: ts::fmt(a.raised_at),
            raised_age: rel_age(now, a.raised_at),
        })
        .collect();
    Ok(app::InboxData {
        alerts,
        leads,
        questions,
        waiting,
        needs_conversion,
        items,
        flags,
        notifications,
        auth: auth_view(svc, ui, headers).await,
    })
}

// ---- Leads (docs/web-ui-redesign.md section 4.4) ---------------------------
//
// `web/src/pages/Leads.svelte` renders `app::LeadsData`: the lead rows,
// grouped by state, and the clients that may lead those projects.

/// A client's display-only facts as `key: value` items, e.g. "cores: 24".
fn client_facts(facts: &serde_json::Map<String, serde_json::Value>) -> Vec<String> {
    facts
        .iter()
        .map(|(k, v)| match v {
            serde_json::Value::String(s) => format!("{k}: {s}"),
            v => format!("{k}: {v}"),
        })
        .collect()
}

/// `/leads`' data: [`lead_rows`], and one row per client that lists one of
/// the UI's projects in its lead projects, built from each project's
/// `list_clients` so a hidden project's clients and requirements stay out.
async fn leads_data(svc: &Service, ui: &Ui) -> Result<app::LeadsData, Error> {
    let v = viewer();
    let hidden = Hidden::load(svc, &v, ui).await?;
    let now = svc.clock().now();
    let leads = lead_rows(svc, &v, &hidden, now).await?;
    let mut clients: BTreeMap<String, app::LeadsClient> = BTreeMap::new();
    for p in svc.list_projects(&v, None, true).await? {
        if hidden.has(&p.key) {
            continue;
        }
        for c in svc.list_clients(&v, &p.key).await? {
            let missing: Vec<String> = p
                .lead
                .requires
                .iter()
                .filter(|r| !c.tags.contains(r))
                .cloned()
                .collect();
            let row = clients
                .entry(c.id.clone())
                .or_insert_with(|| app::LeadsClient {
                    facts: client_facts(&c.facts),
                    last_seen: ts::fmt(c.last_seen),
                    last_seen_age: rel_age(now, c.last_seen),
                    id: c.id.clone(),
                    display: c.display.clone(),
                    owner: c.owner.clone(),
                    version: c.version.clone(),
                    tags: c.tags.clone(),
                    projects: Vec::new(),
                    alive: c.alive,
                });
            row.projects.push(app::LeadsClientProject {
                href: format!("/p/{}", p.key),
                project: p.key.clone(),
                missing,
            });
        }
    }
    let mut clients: Vec<app::LeadsClient> = clients.into_values().collect();
    for c in &mut clients {
        c.projects.sort_by(|a, b| a.project.cmp(&b.project));
    }
    clients.sort_by(|a, b| (&a.display, &a.id).cmp(&(&b.display, &b.id)));
    Ok(app::LeadsData {
        leads,
        clients,
        alive_minutes: CLIENT_ALIVE_MINUTES,
        retention_days: CLIENT_RETENTION_DAYS,
    })
}

async fn leads(State(svc): State<Service>, Extension(ui): Extension<Arc<Ui>>) -> Page {
    let data = leads_data(&svc, &ui).await.map_err(|e| ui.fail(e))?;
    app::shell("leads.html", &data, ui.research_enabled()).map_err(|e| ui.fail(e))
}

async fn leads_json(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
) -> Result<Response, WebError> {
    Ok(usage::json_response(
        &leads_data(&svc, &ui).await.map_err(|e| ui.fail(e))?,
    ))
}

// ---- Accounts (AB-5349) ---------------------------------------------------
//
// `web/src/pages/Accounts.svelte` renders `app::AccountsData`: each client's
// budget summary per subscription, from `list_clients`, which returns a
// summary only to the client's owner and to an admin.

/// A reading older than this reads as stale on `/accounts`: three of the
/// client's five-minute cache windows, so one missed refresh is not marked.
pub(crate) const READING_STALE_MINUTES: i64 = 15;

/// Who `/accounts` reads as: the admin viewer without web sign-in, as
/// every page; with it, the signed-in person, or `None` when nobody is.
async fn accounts_reader(svc: &Service, ui: &Ui, headers: &axum::http::HeaderMap) -> Option<Actor> {
    let Some(auth) = ui.auth.as_ref() else {
        return Some(viewer());
    };
    let handle = login::signed_in(auth, headers)?;
    svc.human_actor(&handle).await.ok()
}

/// [`rel_age`] of a time that may be ahead: "in 2 d", "in under a
/// minute"; a passed one reads as its age.
fn rel_in(now: i64, at: i64) -> String {
    if at <= now {
        return rel_age(now, at);
    }
    match rel_age(at, now).strip_suffix(" ago") {
        Some(span) => format!("in {span}"),
        None => "in under a minute".to_string(),
    }
}

fn parse_ms(t: Option<&str>) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(t?)
        .ok()
        .map(|d| d.timestamp_millis())
}

/// The words for why a usage is not read.
fn unread_words(u: autobahn_types::budget::Unread) -> &'static str {
    use autobahn_types::budget::Unread;
    match u {
        Unread::NotSignedIn => "not signed in",
        Unread::Expired => "login expired",
        Unread::Unreadable => "login unreadable",
        Unread::NoAnswer => "no answer",
        Unread::NoReader => "no usage reader",
        Unread::NotRead => "not read yet",
        Unread::Other => "unknown reason",
    }
}

fn wire_name<T: serde::Serialize>(v: &T) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default()
}

/// One subscription's row: the badge and its reason, and whether the
/// reading or the client is stale.
fn account_row(
    s: &autobahn_types::budget::SubscriptionBudget,
    alive: bool,
    hidden: &Hidden,
    now: i64,
) -> app::AccountRow {
    use autobahn_types::budget::State;
    let unread = s.unread.map(unread_words);
    let (badge, reason) = match s.state {
        State::Under => (
            "running",
            match s.phase {
                Some(autobahn_types::budget::Phase::Burn) => "burn window".to_string(),
                Some(autobahn_types::budget::Phase::Paced) => "under pace".to_string(),
                _ => "under share".to_string(),
            },
        ),
        State::OverPaced => ("paused", "ahead of pace".to_string()),
        State::OverSpent if s.automatic_share <= 0.0 => ("paused", "share is 0".to_string()),
        State::OverSpent => ("paused", "share spent".to_string()),
        State::OverBurn => ("paused", "burn allowance spent".to_string()),
        State::OverLimit => ("paused", "weekly limit reached".to_string()),
        State::Unlimited => (
            "unlimited",
            match unread {
                Some(u) => format!("usage unread: {u}"),
                None => "share 100%".to_string(),
            },
        ),
        State::Ungated => ("unlimited", "no usage reader".to_string()),
        State::Unknown => (
            "unknown",
            format!("usage unread: {}", unread.unwrap_or("unknown reason")),
        ),
        State::Other => ("unknown", "state unknown to this server".to_string()),
    };
    let resets = parse_ms(s.resets_at.as_deref());
    let read = parse_ms(s.read_at.as_deref());
    // A reading that is stale says why the client could not read a newer
    // one, when its last read failed.
    let why = |stale: String| match unread {
        Some(u) if read.is_some() => format!("{stale}: {u}"),
        _ => stale,
    };
    let stale_reason = if !alive {
        Some(format!("client not seen in {CLIENT_ALIVE_MINUTES}+ min"))
    } else if resets.is_some_and(|t| t <= now) {
        Some(why("the window reset since the reading".to_string()))
    } else if read.is_some_and(|t| now - t > READING_STALE_MINUTES * MINUTE_MS) {
        Some(why(format!(
            "reading older than {READING_STALE_MINUTES} min"
        )))
    } else {
        None
    };
    app::AccountRow {
        name: s.name.clone(),
        vendor: s.vendor.clone(),
        badge: badge.to_string(),
        reason,
        stale: stale_reason.is_some(),
        stale_reason,
        state: wire_name(&s.state),
        share_percent: (s.automatic_share * 1000.0).round() / 10.0,
        pacing: wire_name(&s.pacing),
        burn_window_hours: s.burn_window_hours,
        burn_share_percent: (s.burn_share * 1000.0).round() / 10.0,
        phase: s.phase.map(|p| wire_name(&p)),
        used_percent: s.used_percent,
        allowed_percent: s.allowed_percent,
        resets_at: resets.map(ts::fmt),
        resets_in: resets.map(|t| rel_in(now, t)),
        read_at: read.map(ts::fmt),
        read_age: read.map(|t| rel_age(now, t)),
        workers: s.workers.clone(),
        leads: s.leads,
        lead_projects: s
            .lead_projects
            .iter()
            .filter(|p| !hidden.has_ignore_case(p))
            .cloned()
            .collect(),
    }
}

/// `/accounts`' data: every client that leads one of the UI's projects
/// and whose budget summary the reader may read ([`accounts_reader`]).
async fn accounts_data(
    svc: &Service,
    ui: &Ui,
    headers: &axum::http::HeaderMap,
) -> Result<app::AccountsData, Error> {
    let hidden = Hidden::load(svc, &viewer(), ui).await?;
    let now = svc.clock().now();
    let Some(reader) = accounts_reader(svc, ui, headers).await else {
        return Ok(app::AccountsData {
            clients: Vec::new(),
            alive_minutes: CLIENT_ALIVE_MINUTES,
            reading_stale_minutes: READING_STALE_MINUTES,
            sign_in_needed: true,
        });
    };
    let mut clients: BTreeMap<String, app::AccountsClient> = BTreeMap::new();
    for p in svc.list_projects(&reader, None, true).await? {
        if hidden.has(&p.key) {
            continue;
        }
        for c in svc.list_clients(&reader, &p.key).await? {
            // A summary the server cannot read still lists the client, with
            // no rows and "budget unreadable".
            if c.budget.is_none() && !c.budget_unreadable {
                continue;
            }
            let left_out = c.budget.as_ref().and_then(|b| b.left_out);
            clients
                .entry(c.id.clone())
                .or_insert_with(|| app::AccountsClient {
                    subscriptions: c
                        .budget
                        .iter()
                        .flat_map(|b| &b.subscriptions)
                        .map(|s| account_row(s, c.alive, &hidden, now))
                        .collect(),
                    budget_unreadable: c.budget_unreadable,
                    left_out_subscriptions: left_out.map_or(0, |l| l.subscriptions),
                    left_out_routes: left_out.map_or(0, |l| l.routes),
                    last_seen: ts::fmt(c.last_seen),
                    last_seen_age: rel_age(now, c.last_seen),
                    id: c.id.clone(),
                    display: c.display.clone(),
                    owner: c.owner.clone(),
                    alive: c.alive,
                });
        }
    }
    let mut clients: Vec<app::AccountsClient> = clients.into_values().collect();
    clients.sort_by(|a, b| (&a.display, &a.id).cmp(&(&b.display, &b.id)));
    Ok(app::AccountsData {
        clients,
        alive_minutes: CLIENT_ALIVE_MINUTES,
        reading_stale_minutes: READING_STALE_MINUTES,
        sign_in_needed: false,
    })
}

async fn accounts(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    headers: axum::http::HeaderMap,
) -> Page {
    let data = accounts_data(&svc, &ui, &headers)
        .await
        .map_err(|e| ui.fail(e))?;
    app::shell("accounts.html", &data, ui.research_enabled()).map_err(|e| ui.fail(e))
}

async fn accounts_json(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    headers: axum::http::HeaderMap,
) -> Result<Response, WebError> {
    Ok(usage::json_response(
        &accounts_data(&svc, &ui, &headers)
            .await
            .map_err(|e| ui.fail(e))?,
    ))
}

// ---- Lead status (AB-2543) ------------------------------------------------
//
// Read-only: the rows come from `Service::lead_demand`, the call the
// autobahn-client leads loop makes, so the web layer has no demand SQL of
// its own. Called with no client, so nothing is recorded, and without
// `research_inbox`, `ready_aged_minutes` or `finished_experiments`: whether
// research flags and aged ready tasks count are client.toml settings the
// server does not have, and only the client reads SystemsLab, so
// `research_flag`, `ready_aged` and `experiment_returned` never show here.

/// The lead rows of `/leads` and of `/inbox.json`'s `leads`: every active
/// project the UI shows, and an inactive one that has a lease or demand;
/// sorted by [`lead_rank`].
async fn lead_rows(
    svc: &Service,
    v: &Actor,
    hidden: &Hidden,
    now: i64,
) -> Result<Vec<app::LeadRow>, Error> {
    let mut rows = Vec::new();
    for p in svc.list_projects(v, None, true).await? {
        if hidden.has(&p.key) {
            continue;
        }
        let row = lead_row(svc, v, &p.key, now).await?;
        if row.status == "quiet" && p.status != "active" {
            continue;
        }
        rows.push(row);
    }
    // Oldest demand first among the projects that need a lead; by key in
    // the other groups.
    let key = |r: &app::LeadRow| {
        let oldest = (r.status == "needed").then(|| r.oldest.clone());
        (lead_rank(&r.status), oldest, r.project.clone())
    };
    rows.sort_by_key(key);
    Ok(rows)
}

/// The order of a lead row's status on `/leads`.
fn lead_rank(status: &str) -> usize {
    ["needed", "held", "expired", "off", "quiet"]
        .iter()
        .position(|s| *s == status)
        .unwrap_or(usize::MAX)
}

/// `key`'s lead status, from `lead_demand`.
async fn lead_row(svc: &Service, v: &Actor, key: &str, now: i64) -> Result<app::LeadRow, Error> {
    let d = svc.lead_demand(v, key, &LeadDemandQuery::default()).await?;
    let mut demand: Vec<app::LeadDemandCount> = Vec::new();
    for r in &d.reasons {
        match demand.iter_mut().find(|c| c.kind == r.kind) {
            Some(c) => c.count += 1,
            None => demand.push(app::LeadDemandCount {
                kind: r.kind.clone(),
                count: 1,
                label: String::new(),
            }),
        }
    }
    for c in &mut demand {
        c.label = demand_label(&c.kind, c.count);
    }
    let status = if d.lead_lease.is_some() {
        "held"
    } else if d.needed {
        "needed"
    } else if !d.settings.enabled && !d.reasons.is_empty() {
        // `lead.enabled = false` makes `needed` false while the reasons
        // stay listed (AB-3708); without this the row would read "quiet"
        // beside nonzero demand, naming nothing (AB-3756).
        "off"
    } else if d.expired_lease.is_some() {
        "expired"
    } else {
        "quiet"
    };
    Ok(app::LeadRow {
        href: format!("/p/{}", d.project),
        project: d.project,
        status: status.into(),
        lease: d.lead_lease.as_ref().map(|l| lease_view(l, now)),
        expired_lease: d.expired_lease.as_ref().map(|l| lease_view(l, now)),
        last_end: d.last_end.map(|e| app::LeadEndView {
            kind: e.kind,
            by: e.by,
            session: e.session,
            at: ts::fmt(e.at),
            at_age: rel_age(now, e.at),
        }),
        demand_text: demand
            .iter()
            .map(|c| c.label.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        demand,
        oldest: d.oldest_since.map(ts::fmt),
        oldest_age: d.oldest_since.map(|t| rel_age(now, t)),
    })
}

fn lease_view(l: &LeadLease, now: i64) -> app::LeadLeaseView {
    let minutes = if l.reserved {
        LEAD_RESERVATION_MINUTES
    } else {
        LEAD_LEASE_MINUTES
    };
    let renewed = (l.expires_at - minutes * MINUTE_MS).max(l.since);
    app::LeadLeaseView {
        holder: l.holder.clone(),
        session: l.session.clone(),
        client: l.client.clone(),
        reserved: l.reserved,
        claimed: ts::fmt(l.since),
        claimed_age: rel_age(now, l.since),
        renewed: ts::fmt(renewed),
        renewed_age: rel_age(now, renewed),
        expires: ts::fmt(l.expires_at),
        expires_in: if l.expires_at > now {
            let left = l.expires_at - now;
            if left < MINUTE_MS {
                "in under a minute".into()
            } else if left < HOUR_MS {
                format!("in {} min", left / MINUTE_MS)
            } else {
                format!("in {} h", left / HOUR_MS)
            }
        } else {
            rel_age(now, l.expires_at)
        },
    }
}

/// "1 review", "2 ready dispatches", "1 answered question".
fn demand_label(kind: &str, n: i64) -> String {
    let (one, many) = match kind {
        "review" => ("review", "reviews"),
        "group_decision" => ("group decision", "group decisions"),
        "ready_dispatch" => ("ready dispatch", "ready dispatches"),
        "ready_aged" => ("aged ready task", "aged ready tasks"),
        "research_flag" => ("research flag", "research flags"),
        "owner_answered" => ("answered question", "answered questions"),
        "experiment_returned" => ("returned experiment", "returned experiments"),
        other => (other, other),
    };
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The signed-in state for a page, from the session cookie: `None` when
/// web sign-in is not configured, else the signed-in actor handle or
/// `None` of it (AB-3948), and whether that actor may accept and decline
/// proposed tasks (AB-5906).
async fn auth_view(
    svc: &Service,
    ui: &Ui,
    headers: &axum::http::HeaderMap,
) -> Option<app::SignedIn> {
    let auth = ui.auth.as_ref()?;
    let actor = login::signed_in(auth, headers);
    let can_accept = match &actor {
        Some(handle) => may_accept(svc, handle).await,
        None => false,
    };
    Some(app::SignedIn { actor, can_accept })
}

/// Whether `t` carries the research-flag label. The label alone decides,
/// not `OPEN_FLAG`, which stops matching a flag once someone edits it; the
/// web accept and decline refuse the same tasks
/// ([`crate::service::WebIntake`]).
fn is_research_flag(t: &crate::model::Task) -> bool {
    t.labels
        .iter()
        .any(|l| l == crate::service::RESEARCH_FLAG_LABEL)
}

/// Whether the signed-in `handle`'s human actor may accept and decline
/// proposed tasks, so a page shows it the controls: `can_accept` on, and
/// not held. `Service::accept_task` and `update_task` check the same
/// settings again on every request; this only decides what is shown.
async fn may_accept(svc: &Service, handle: &str) -> bool {
    svc.human_actor(handle)
        .await
        .is_ok_and(|a| a.can_accept && !a.is_held())
}

/// `/inbox/token`: keep an answer token in this browser. The page's script
/// stores it in `localStorage`; nothing is sent to the server but the
/// token check, `GET /api/me` with the token as a bearer header. With web
/// sign-in configured the page shows the signed-in state instead of the
/// paste form.
async fn inbox_token(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    headers: axum::http::HeaderMap,
) -> Page {
    app::shell(
        "inbox-token.html",
        &app::InboxTokenData {
            auth: auth_view(&svc, &ui, &headers).await,
        },
        ui.research_enabled(),
    )
    .map_err(|e| ui.fail(e))
}

async fn inbox(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    headers: axum::http::HeaderMap,
) -> Page {
    let data = inbox_data(&svc, &ui, &headers)
        .await
        .map_err(|e| ui.fail(e))?;
    app::shell("inbox.html", &data, ui.research_enabled()).map_err(|e| ui.fail(e))
}

async fn inbox_json(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    headers: axum::http::HeaderMap,
) -> Result<Response, WebError> {
    Ok(usage::json_response(
        &inbox_data(&svc, &ui, &headers)
            .await
            .map_err(|e| ui.fail(e))?,
    ))
}

// ---- Task page ------------------------------------------------------------

struct HandoffView {
    author: String,
    created: Stamp,
    agent: Option<String>,
    code: Option<String>,
    body_html: String,
}

struct ReviewView {
    reviewer: String,
    verdict: &'static str,
    created: Stamp,
    findings: Vec<String>,
}

struct AttemptView {
    id: String,
    created: Stamp,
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

impl AttemptView {
    fn new(a: Attempt, now: i64) -> Self {
        AttemptView {
            created: stamp_rfc(now, &a.created_at),
            id: a.id,
            worker: a.worker.unwrap_or_else(|| "-".into()),
            agent: match a.agent.model {
                Some(m) => format!("{} ({m})", a.agent.agent),
                None => a.agent.agent,
            },
            outcome: a.outcome.as_str(),
            error: a.error,
            duration: a.duration_ms.map(fmt_duration),
            spend: None,
            reviews: a
                .reviews
                .into_iter()
                .map(|r| ReviewView {
                    reviewer: r.reviewer,
                    verdict: r.verdict.as_str(),
                    created: stamp_rfc(now, &r.created_at),
                    findings: r.findings,
                })
                .collect(),
        }
    }
}

struct SlotView {
    slot: i64,
    worker: String,
    state: &'static str,
    /// The model of the slot's attempt, when it has one.
    model: Option<String>,
    attempt: Option<String>,
    outcome: Option<&'static str>,
    verdict: Option<&'static str>,
    branch: Option<String>,
    replaces: Option<String>,
}

struct TierView {
    /// 1 for the best tier.
    rank: usize,
    /// `attempt id (worker)`, one per attempt in the tier.
    attempts: Vec<String>,
}

struct SelectionView {
    chosen: Option<String>,
    tiers: Vec<TierView>,
    reason: String,
    selected_by: String,
    created: Stamp,
}

struct GroupView {
    id: String,
    state: &'static str,
    repo: String,
    base_commit: String,
    abandon_reason: Option<String>,
    slots: Vec<SlotView>,
    selection: Option<SelectionView>,
}

impl GroupView {
    fn new(
        d: crate::model::GroupDetail,
        models: &HashMap<String, Option<String>>,
        now: i64,
    ) -> Self {
        let g = d.group;
        let label = |id: &str| {
            let worker = d
                .attempts
                .iter()
                .find(|a| a.id == id)
                .and_then(|a| a.worker.as_deref())
                .unwrap_or("-");
            format!("{id} ({worker})")
        };
        let slots = g
            .slots
            .iter()
            .map(|s| {
                // The slot's newest attempt; a replaced slot's job may have
                // none, and a re-run slot has its own job.
                let a = d.attempts.iter().rev().find(|a| a.slot == Some(s.slot));
                SlotView {
                    slot: s.slot,
                    worker: s.worker.clone(),
                    state: s.state.as_str(),
                    model: a.and_then(|a| models.get(&a.id).cloned().flatten()),
                    attempt: a.map(|a| a.id.clone()),
                    outcome: a.map(|a| a.outcome.as_str()),
                    verdict: a.and_then(|a| a.verdict).map(|v| v.as_str()),
                    branch: a.and_then(|a| a.code.as_ref()).map(|c| match &c.branch {
                        Some(b) => format!("{b} @ {}", c.commit),
                        None => format!("@ {}", c.commit),
                    }),
                    replaces: s.replaces_job_id.clone(),
                }
            })
            .collect();
        let selection = d.selection.as_ref().map(|s| SelectionView {
            chosen: s.chosen.as_deref().map(label),
            tiers: s
                .ranking
                .iter()
                .enumerate()
                .map(|(i, t)| TierView {
                    rank: i + 1,
                    attempts: t.iter().map(|id| label(id)).collect(),
                })
                .collect(),
            reason: s.reason.clone(),
            selected_by: s.selected_by.clone(),
            created: stamp_rfc(now, &s.created_at),
        });
        GroupView {
            id: g.id,
            state: g.state.as_str(),
            repo: g.repo,
            base_commit: g.base_commit,
            abandon_reason: g.abandon_reason,
            slots,
            selection,
        }
    }
}

#[derive(Template)]
#[template(path = "web/task.html")]
struct TaskPage {
    group: Option<GroupView>,
    title: String,
    task: Task,
    /// The workstream label next to state and priority, when the task has
    /// a workstream.
    ws: Option<app::WsTag>,
    held_creator: bool,
    created: Stamp,
    updated: Stamp,
    lease_expires: Option<LeaseExpiry>,
    body_html: String,
    acceptance_html: String,
    history: Vec<HistoryView>,
    questions: Vec<QuestionView>,
    handoffs: Vec<HandoffView>,
    attempts: Vec<AttemptView>,
    usage: TaskUsage,
    /// The Usage section's visible line (rule L1): rounds and the total
    /// cost; the tables are in a closed `<details>`.
    usage_summary: String,
    usage_rows: Vec<UsageRow>,
    research_enabled: bool,
    /// The updated_at (RFC 3339) the Accept and Decline controls send, when
    /// the page shows them (AB-5906); `None` hides them and their script.
    intake: Option<String>,
}

/// One owner question on the task page, with its state and answer.
struct QuestionView {
    id: String,
    /// The element id, `KEY-N-qM`.
    anchor: String,
    state: String,
    asked_by: String,
    asked: Stamp,
    question_html: String,
    context_html: Option<String>,
    /// (id, label, recommended, chosen) per option.
    options: Vec<(String, String, bool, bool)>,
    /// "other" when the owner answered with a note only.
    other: bool,
    answer_note: Option<String>,
    /// Who answered, and when.
    answered: Option<(String, Stamp)>,
    applied: Option<Stamp>,
    applied_note: Option<String>,
    withdrawn: Option<(String, Stamp)>,
    withdrawn_note: Option<String>,
}

impl QuestionView {
    fn new(q: crate::service::questions::OwnerQuestion, now: i64) -> Self {
        let answer = q.answer.as_deref();
        QuestionView {
            anchor: q.id.replace('#', "-"),
            asked: stamp(now, q.created_at),
            question_html: markdown::render(&q.question),
            context_html: q.context.as_deref().map(markdown::render),
            options: q
                .options
                .iter()
                .map(|o| {
                    (
                        o.id.clone(),
                        o.label.clone(),
                        o.id == q.recommendation,
                        answer == Some(o.id.as_str()),
                    )
                })
                .collect(),
            other: answer == Some(crate::service::questions::OTHER_ANSWER),
            answered: q.answered_at.map(|at| {
                (
                    q.answered_by.as_deref().unwrap_or("?").to_string(),
                    stamp(now, at),
                )
            }),
            applied: q.applied_at.map(|at| stamp(now, at)),
            withdrawn: q.withdrawn_at.map(|at| {
                (
                    q.withdrawn_by.as_deref().unwrap_or("?").to_string(),
                    stamp(now, at),
                )
            }),
            id: q.id,
            state: q.state,
            asked_by: q.asked_by,
            answer_note: q.answer_note,
            applied_note: q.applied_note,
            withdrawn_note: q.withdrawn_note,
        }
    }
}

/// One row of the task page's usage table.
struct UsageRow {
    label: &'static str,
    totals: crate::service::accounting::UsageTotals,
    cost: String,
}

impl UsageRow {
    fn new(label: &'static str, totals: &crate::service::accounting::UsageTotals) -> Self {
        let cost = match totals.cost_usd {
            None if totals.records == 0 => "-".to_string(),
            None => "unknown".to_string(),
            Some(c) if totals.with_cost < totals.records => {
                format!("{c:.2} ({}/{})", totals.with_cost, totals.records)
            }
            Some(c) => format!("{c:.2}"),
        };
        Self {
            label,
            cost,
            totals: totals.clone(),
        }
    }
}

/// The task page's usage line: "2 rounds, accepted · $4.50 (1 of 2 records
/// costed)". A total with no cost reads "cost unknown"; no records at all
/// reads "no usage recorded".
fn usage_summary(
    rounds: usize,
    accepted: bool,
    t: &crate::service::accounting::UsageTotals,
) -> String {
    let rounds = match rounds {
        1 => "1 round".to_string(),
        n => format!("{n} rounds"),
    };
    let accepted = if accepted { ", accepted" } else { "" };
    let cost = match t.cost_usd {
        None if t.records == 0 => "no usage recorded".to_string(),
        None if t.records == 1 => "cost unknown (1 record)".to_string(),
        None => format!("cost unknown ({} records)", t.records),
        Some(c) if t.with_cost < t.records => {
            format!("${c:.2} ({} of {} records costed)", t.with_cost, t.records)
        }
        Some(c) => format!("${c:.2}"),
    };
    format!("{rounds}{accepted} · {cost}")
}

async fn task(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    Path(reference): Path<String>,
    headers: axum::http::HeaderMap,
) -> Page {
    let mut page = task_page(&svc, &ui, &reference)
        .await
        .map_err(|e| ui.fail(e))?;
    // Accept and Decline (AB-5906), for a signed-in owner whose actor may
    // accept, on a proposed task that is still open and not a research
    // flag (a lead answers those with the research skill).
    if page.task.proposed
        && !matches!(page.task.state.as_str(), "done" | "canceled")
        && !is_research_flag(&page.task)
        && let Some(handle) = ui.auth.as_ref().and_then(|a| login::signed_in(a, &headers))
        && may_accept(&svc, &handle).await
    {
        page.intake = Some(ts::fmt(page.task.updated_at));
    }
    Ok(Html(page.render().map_err(|e| ui.fail(e))?))
}

async fn task_page(svc: &Service, ui: &Ui, reference: &str) -> Result<TaskPage, Error> {
    let v = viewer();
    let hidden = Hidden::load(svc, &v, ui).await?;
    let detail = svc.get_task(&v, reference).await?;
    if hidden.has(&detail.task.project) {
        return Err(Error::NotFound(format!("task {reference:?}")));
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
            Some(app::WsTag {
                name,
                slug: slug.to_string(),
                color,
            })
        }
    };
    let now = svc.clock().now();
    let handoffs = svc
        .list_handoffs(&v, &t.reference, 50)
        .await?
        .into_iter()
        .map(|h| HandoffView {
            author: h.author,
            created: stamp_rfc(now, &h.created_at),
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
    let all_attempts = svc.list_attempts(&v, &t.reference).await?;
    let group = match detail.group {
        None => None,
        Some(g) => {
            let models = all_attempts
                .iter()
                .map(|a| (a.id.clone(), a.agent.model.clone()))
                .collect();
            Some(GroupView::new(
                svc.get_group(&v, &g.id).await?,
                &models,
                now,
            ))
        }
    };
    let attempts = all_attempts
        .into_iter()
        .map(|a| {
            let mut view = AttemptView::new(a, now);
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
    let held = held_set(svc).await?;
    Ok(TaskPage {
        group,
        title: format!("{} · {}", t.reference, t.title),
        ws,
        held_creator: held.contains(&t.created_by),
        created: stamp(now, t.created_at),
        updated: stamp(now, t.updated_at),
        lease_expires: t.lease_expires_at.map(|at| lease_expiry(now, at)),
        body_html: markdown::render(&t.body),
        acceptance_html: markdown::render(&t.acceptance),
        history: detail
            .history
            .into_iter()
            .map(|e| HistoryView {
                at: stamp(now, e.at),
                event: e.into(),
            })
            .collect(),
        questions: detail
            .questions
            .into_iter()
            .map(|q| QuestionView::new(q, now))
            .collect(),
        handoffs,
        attempts,
        usage_rows: vec![
            UsageRow::new("Attempts", &usage.attempt_totals),
            UsageRow::new("Reviews", &usage.review_totals),
            UsageRow::new("Lead (attributed)", &usage.lead_totals),
            UsageRow::new("Total", &usage.total),
        ],
        usage_summary: usage_summary(usage.rounds, usage.accepted, &usage.total),
        usage,
        task: t,
        research_enabled: ui.research_enabled(),
        intake: None,
    })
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
    // Pass the project key as typed so read_doc applies a merged key's
    // doc_prefix instead of reading the destination's own doc at `path`.
    let scope = DocScope {
        customer: None,
        project: Some(project.to_string()),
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
    let data = doc_data(&svc, &ui, &project, &path)
        .await
        .map_err(|e| ui.fail(e))?;
    app::shell("doc.html", &data, ui.research_enabled()).map_err(|e| ui.fail(e))
}

async fn doc_json(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    Path((project, path)): Path<(String, String)>,
) -> Result<Response, WebError> {
    Ok(usage::json_response(
        &doc_data(&svc, &ui, &project, &path)
            .await
            .map_err(|e| ui.fail(e))?,
    ))
}

// ---- Activity -------------------------------------------------------------

/// The day heading of an event at `at_ms`, seen at `now_ms`: `Today`,
/// `Yesterday` or the date, by UTC day as every time on the page is.
fn day_heading(now_ms: i64, at_ms: i64) -> String {
    let day = |ms: i64| chrono::DateTime::from_timestamp_millis(ms).map(|t| t.date_naive());
    match (day(now_ms), day(at_ms)) {
        (Some(today), Some(d)) if d == today => "Today".to_string(),
        (Some(today), Some(d)) if today.pred_opt() == Some(d) => "Yesterday".to_string(),
        (_, Some(d)) => d.format("%Y-%m-%d").to_string(),
        _ => String::new(),
    }
}

fn feed_item(now: i64, e: CatchUpEvent) -> app::ActivityItem {
    let (handoff_title, left_to_do) = match e.handoff {
        Some(h) => (Some(h.title), h.left_to_do),
        None => (None, None),
    };
    app::ActivityItem {
        at: ts::fmt(e.at),
        at_age: rel_age(now, e.at),
        day: day_heading(now, e.at),
        actor: e.actor.unwrap_or_else(|| "server".into()),
        summary: event_summary(&e.kind, &e.data),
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
    /// One project's key (or a former key), to narrow the feed to it.
    project: Option<String>,
}

/// The catch-up feed for the last `hours` (default 24, at most 30 days),
/// newest first, over every project the UI shows or the one `project`
/// names. It passes an explicit start time, so the call never reads or
/// moves a catch-up mark.
async fn activity_data(svc: &Service, ui: &Ui, q: &ActivityQ) -> Result<app::ActivityData, Error> {
    let v = viewer();
    let hidden = Hidden::load(svc, &v, ui).await?;
    let hours = q
        .hours
        .unwrap_or(DEFAULT_ACTIVITY_HOURS)
        .clamp(1, MAX_ACTIVITY_HOURS);
    let project_keys: Vec<String> = usage::visible_projects(svc, &v, &hidden)
        .await?
        .into_iter()
        .map(|p| p.key)
        .collect();
    let (projects, project_filter, project_note, known) =
        match usage::project_sel(svc, &v, &hidden, q.project.as_deref()).await? {
            usage::ProjectSel::All => (project_keys.clone(), None, None, None),
            usage::ProjectSel::One(p) => {
                (vec![p.key.clone()], Some(p.key.clone()), None, Some(p.key))
            }
            usage::ProjectSel::Unknown(given) => (
                Vec::new(),
                Some(given.clone()),
                Some(format!("no project with key {given:?}")),
                None,
            ),
        };
    // A key passes `validate_key` (letters and digits), so it needs no
    // escaping in a query.
    let extra = known
        .as_ref()
        .map(|k| format!("project={k}&"))
        .unwrap_or_default();
    let window_links = ACTIVITY_WINDOWS
        .iter()
        .map(|&(h, label)| app::WindowLink {
            hours: h,
            label: label.to_string(),
            href: format!("/activity?{extra}hours={h}"),
            current: h == hours,
        })
        .collect();
    let now = svc.clock().now();
    // An empty project list means every project to catch_up, so with every
    // project hidden, or an unknown `?project=`, there is nothing to ask for.
    let since = now - hours * 60 * 60 * 1000;
    // Events of proposed tasks (open or declined) are left out before the
    // limit, so a research run's flags do not push other events off.
    let proposed: HashSet<String> = svc.proposed_task_refs(&v).await?.into_iter().collect();
    let mut events: Vec<CatchUpEvent> = Vec::new();
    let mut dropped_older = false;
    let mut stopped_at = None;
    // catch_up pages oldest first, so read up to ACTIVITY_PAGES pages to
    // reach the newest events and keep the last ACTIVITY_LIMIT of them.
    if !projects.is_empty() {
        let mut after_event = None;
        let mut last_read_at = None;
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
            if let Some(e) = c.events.last() {
                last_read_at = Some(e.at);
            }
            events.extend(
                c.events
                    .into_iter()
                    .filter(|e| !e.task.as_ref().is_some_and(|t| proposed.contains(t))),
            );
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
            stopped_at = last_read_at.map(ts::fmt);
        }
    }
    let items = events
        .into_iter()
        .rev()
        // Defence in depth: catch_up already scopes events to `projects`.
        .filter(|e| !hidden.has_opt(e.project.as_deref()))
        .map(|e| feed_item(now, e))
        .collect();
    let memory_activations = memory_activation_rows(svc, &v, &hidden, now)
        .await?
        .into_iter()
        .filter(|a| match (&known, &project_note) {
            (Some(k), _) => a.project.as_deref() == Some(k.as_str()),
            (None, Some(_)) => false,
            (None, None) => true,
        })
        .collect();
    Ok(app::ActivityData {
        hours,
        window_links,
        project_filter,
        project_note,
        project_clear_href: format!("/activity?hours={hours}"),
        project_keys,
        dropped_older,
        stopped_at,
        events_read_max: ACTIVITY_PAGES * ACTIVITY_PAGE_SIZE as usize,
        limit: ACTIVITY_LIMIT,
        items,
        memory_activations,
    })
}

async fn activity(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    Query(q): Query<ActivityQ>,
) -> Page {
    let data = activity_data(&svc, &ui, &q).await.map_err(|e| ui.fail(e))?;
    app::shell("activity.html", &data, ui.research_enabled()).map_err(|e| ui.fail(e))
}

async fn activity_json(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    Query(q): Query<ActivityQ>,
) -> Result<Response, WebError> {
    Ok(usage::json_response(
        &activity_data(&svc, &ui, &q).await.map_err(|e| ui.fail(e))?,
    ))
}

#[cfg(test)]
mod day_heading_tests {
    use super::day_heading;

    const HOUR: i64 = 3_600_000;
    /// 2026-12-10T00:30:00Z, just past a UTC midnight.
    const NOW: i64 = 1_796_862_600_000;

    #[test]
    fn labels_by_utc_day() {
        assert_eq!(day_heading(NOW, NOW), "Today");
        assert_eq!(day_heading(NOW, NOW - HOUR / 4), "Today");
        // An hour ago is before midnight: yesterday, though under 24 h.
        assert_eq!(day_heading(NOW, NOW - HOUR), "Yesterday");
        assert_eq!(day_heading(NOW, NOW - 24 * HOUR), "Yesterday");
        assert_eq!(day_heading(NOW, NOW - 25 * HOUR), "2026-12-08");
        assert_eq!(day_heading(NOW, NOW - 30 * 24 * HOUR), "2026-11-10");
    }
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

#[cfg(test)]
mod stamp_tests {
    use super::{fmt_duration, lease_expiry, stamp_rfc, stamp_until, usage_summary};

    const MINUTE: i64 = 60_000;
    const HOUR: i64 = 60 * MINUTE;
    const DAY: i64 = 24 * HOUR;
    /// 2023-11-14T22:13:20Z.
    const NOW: i64 = 1_700_000_000_000;

    #[test]
    fn stamp_until_reads_ahead_and_falls_back_to_the_age() {
        let cases: [(i64, &str); 11] = [
            (-3 * HOUR, "3 h ago"),
            (-MINUTE, "1 min ago"),
            (0, "just now"),
            (1, "in under a minute"),
            (MINUTE - 1, "in under a minute"),
            (MINUTE, "in 1 min"),
            (HOUR - 1, "in 59 min"),
            (HOUR, "in 1 h"),
            (48 * HOUR - 1, "in 47 h"),
            (48 * HOUR, "in 2 d"),
            (10 * DAY + HOUR, "in 10 d"),
        ];
        for (offset, want) in cases {
            let s = stamp_until(NOW, NOW + offset);
            assert_eq!(s.age, want, "offset {offset} ms");
            assert_eq!(
                s.at,
                crate::model::ts::fmt(NOW + offset),
                "offset {offset} ms"
            );
        }
    }

    #[test]
    fn a_lease_past_its_expiry_is_past() {
        let cases: [(i64, bool); 4] = [(-HOUR, true), (0, true), (1, false), (HOUR, false)];
        for (offset, past) in cases {
            assert_eq!(
                lease_expiry(NOW, NOW + offset).past,
                past,
                "offset {offset}"
            );
        }
    }

    #[test]
    fn usage_summary_reads_rounds_and_cost() {
        use crate::service::accounting::UsageTotals;
        let none = UsageTotals::default();
        assert_eq!(
            usage_summary(0, false, &none),
            "0 rounds · no usage recorded"
        );
        let part = UsageTotals {
            records: 2,
            with_cost: 1,
            cost_usd: Some(4.5),
            ..Default::default()
        };
        assert_eq!(
            usage_summary(2, false, &part),
            "2 rounds · $4.50 (1 of 2 records costed)"
        );
        let all = UsageTotals {
            records: 1,
            with_cost: 1,
            cost_usd: Some(1.0),
            ..Default::default()
        };
        assert_eq!(usage_summary(1, true, &all), "1 round, accepted · $1.00");
        let unknown = UsageTotals {
            records: 3,
            ..Default::default()
        };
        assert_eq!(
            usage_summary(1, false, &unknown),
            "1 round · cost unknown (3 records)"
        );
        let one = UsageTotals {
            records: 1,
            ..Default::default()
        };
        assert_eq!(
            usage_summary(1, false, &one),
            "1 round · cost unknown (1 record)"
        );
    }

    #[test]
    fn stamp_rfc_parses_or_keeps_the_text() {
        let cases: [(&str, &str, &str); 4] = [
            ("2023-11-14T21:13:20Z", "1 h ago", "2023-11-14T21:13:20Z"),
            // An offset is read as the instant it names.
            (
                "2023-11-14T23:13:20+02:00",
                "1 h ago",
                "2023-11-14T21:13:20Z",
            ),
            ("2023-11-11T22:13:20Z", "3 d ago", "2023-11-11T22:13:20Z"),
            ("not a time", "not a time", "not a time"),
        ];
        for (input, age, at) in cases {
            let s = stamp_rfc(NOW, input);
            assert_eq!(
                (s.age.as_str(), s.at.as_str()),
                (age, at),
                "input {input:?}"
            );
        }
    }

    #[test]
    fn fmt_duration_humanizes() {
        let cases: [(u64, &str); 9] = [
            (0, "0 s"),
            (999, "0 s"),
            (45_000, "45 s"),
            (59_999, "59 s"),
            (60_000, "1 min"),
            (1_920_000, "32 min"),
            (3_599_999, "59 min"),
            (3_600_000, "1 h 00 min"),
            (7_500_000, "2 h 05 min"),
        ];
        for (ms, want) in cases {
            assert_eq!(fmt_duration(ms), want, "{ms} ms");
        }
    }
}

#[cfg(test)]
mod viewer_tests {
    use super::viewer;
    use crate::error::Error;
    use crate::model::{
        Detail, KnowledgeSource, MemoryScope, MemorySourceKind, MemoryStatus, MemoryType,
    };
    use crate::service::{DocScope, KnowledgeQuery, MemoryFilter, MemoryRoute, NewMemory, Service};

    /// The UI has no login, so no service method may give its actor, an
    /// admin, the text of a person's own memory.
    #[tokio::test]
    async fn the_viewer_reads_no_user_scoped_memory() {
        let svc = Service::open("sqlite::memory:").await.unwrap();
        let alice = svc.create_user("alice", "Alice", false).await.unwrap();
        svc.create_customer(None, "northwind", "Northwind")
            .await
            .unwrap();
        svc.add_member("northwind", "alice").await.unwrap();
        let write = async |scope: MemoryScope, customer: Option<&str>, description: &str| {
            let new = NewMemory {
                scope,
                customer: customer.map(String::from),
                project: None,
                repo: None,
                mem_type: MemoryType::Feedback,
                authority: None,
                description: description.into(),
                body: "quokka body".into(),
                source_kind: MemorySourceKind::Conversation,
                source_ref: "session:1".into(),
                task: None,
                expires_with_source_task: false,
                model: None,
                reverify_after_days: None,
                supersedes_id: None,
                confirm_supersede_owner: false,
                allow_similar: true,
                distinct_reason: None,
                route: MemoryRoute::Api,
            };
            svc.write_memory(&alice, new).await.unwrap().id
        };
        let own = write(MemoryScope::User, None, "private quokka").await;
        let shared = write(MemoryScope::Customer, Some("northwind"), "shared quokka").await;

        let search = async |actor, query: Option<&str>| -> Vec<String> {
            let q = KnowledgeQuery {
                query: query.map(String::from),
                scope: DocScope::default(),
                sources: vec![KnowledgeSource::Memory],
                memory: MemoryFilter {
                    status: vec![
                        MemoryStatus::Proposed,
                        MemoryStatus::Active,
                        MemoryStatus::Superseded,
                        MemoryStatus::Retracted,
                    ],
                    ..Default::default()
                },
                detail: Detail::Full,
                limit: 100,
            };
            let hits = svc.search(actor, &q).await.unwrap();
            hits.into_iter().map(|h| h.memory.unwrap().id).collect()
        };
        let v = viewer();
        for query in [None, Some("quokka")] {
            // It is an admin: it reads the customer's memory.
            assert_eq!(search(&v, query).await, std::slice::from_ref(&shared));
            assert_eq!(search(&alice, query).await.len(), 2);
        }
        assert!(svc.get_memory(&v, &shared).await.is_ok());
        let e = svc.get_memory(&v, &own).await.unwrap_err();
        assert!(matches!(e, Error::NotFound(_)), "{e}");
    }
}
