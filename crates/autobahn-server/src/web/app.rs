//! The Svelte app's side of the web UI (AB-165): the built files embedded
//! from `web-dist/` by `build.rs`, the page shells filled with each page's
//! JSON, and the JSON shapes the app reads.
//!
//! Each ported page is one HTML shell built by Vite from `web/<page>.html`.
//! Its handler builds the page's data, then [`shell`] puts that data, as
//! JSON in a `<script type="application/json" id="autobahn-data">` element,
//! where the shell has its `<!--autobahn:data-->` comment. Where a page has a
//! `.json` endpoint, the same function serves it, so the page and the
//! endpoint cannot differ. `/p/KEY` has none. The page's status code is the
//! handler's: a hidden or missing project answers 404 before any shell is
//! served.
//!
//! The JSON shapes are the Rust structs here. `web/src/lib/types/api.ts` is
//! generated from them by ts-rs; the test `ts_bindings_are_current` fails
//! when the two differ. See docs/journal/2026-12-10-web-ui-svelte.md.

use axum::extract::Path;
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use serde::Serialize;

use super::usage::{Heatmaps, Period, PeriodLink, UsageLine, safe_json};

include!(concat!(env!("OUT_DIR"), "/web_assets.rs"));

/// The comment in each built shell that [`shell`] replaces with the data.
const DATA_MARKER: &str = "<!--autobahn:data-->";

/// The bytes of `path` (relative to `web-dist/`, `/`-separated), if the
/// build has such a file.
pub(crate) fn asset(path: &str) -> Option<&'static [u8]> {
    WEB_ASSETS
        .iter()
        .find(|(p, _)| *p == path)
        .map(|(_, bytes)| *bytes)
}

/// The content type for a built file, by extension. Vite emits scripts,
/// stylesheets and, if a page imports them, images and fonts.
fn content_type(path: &str) -> &'static str {
    match path.rsplit_once('.').map(|(_, ext)| ext) {
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("woff2") => "font/woff2",
        Some("json") => "application/json",
        _ => "application/octet-stream",
    }
}

/// `GET /assets/{*file}`: a built script or stylesheet. Vite puts a content
/// hash in every file name under `assets/`, so a changed file has a new
/// name and a year of immutable caching is safe. The page shells are not
/// served here; only their handlers serve them, filled with data.
pub(super) async fn assets(Path(file): Path<String>) -> Response {
    let path = format!("assets/{file}");
    match asset(&path) {
        Some(bytes) => (
            [
                (header::CONTENT_TYPE, content_type(&path)),
                (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
            ],
            bytes,
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Why a page shell could not be served: the build has no such page, or
/// the page has no data marker. Either means `web-dist/` does not match
/// the server; the tests catch both.
#[derive(Debug)]
pub(super) struct ShellError(String);

impl std::fmt::Display for ShellError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The built shell `page` (for example `inbox.html`) with `data` in place
/// of its marker, as JSON whose `<`, `>` and `&` are escaped, so no string
/// in it can close the element or start a tag. When `research_enabled` is
/// true, emits a second static JSON data block `#autobahn-ui` so
/// `Layout.svelte` shows the `Research` nav tab without adding unrelated
/// fields to existing `.json` endpoints.
pub(super) fn shell<T: Serialize>(
    page: &str,
    data: &T,
    research_enabled: bool,
) -> Result<Html<String>, ShellError> {
    let html = asset(page).ok_or_else(|| ShellError(format!("web-dist has no {page}")))?;
    let html = std::str::from_utf8(html).map_err(|e| ShellError(format!("{page}: {e}")))?;
    let (head, tail) = html
        .split_once(DATA_MARKER)
        .ok_or_else(|| ShellError(format!("{page} has no {DATA_MARKER}")))?;
    let ui_block = if research_enabled {
        "<script type=\"application/json\" id=\"autobahn-ui\">{\"research\":true}</script>"
    } else {
        ""
    };
    Ok(Html(format!(
        "{head}<script type=\"application/json\" id=\"autobahn-data\">{}</script>{ui_block}{tail}",
        safe_json(data)
    )))
}

// ---- Page data ------------------------------------------------------------

/// `/inbox` and `/inbox.json`: the open owner questions, newest first; the
/// tasks waiting on the owner's own action; the count of `needs-owner`
/// tasks a lead left without a question; the proposed tasks of every
/// project the UI shows, newest first, research flags left out; the open
/// research flags as one row per project; and the push notifications that
/// failed in the last week.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct InboxData {
    /// Open owner questions (ask_owner) of kind `decision`, newest first.
    pub questions: Vec<InboxQuestion>,
    /// Open owner questions of kind `action` (AB-3986), newest first: the
    /// owner's own to-dos, answered (done / not doing this) through the
    /// same path as a question.
    pub waiting: Vec<InboxWaiting>,
    /// Open tasks labelled `needs-owner` with no open question: lead
    /// hygiene debt (AB-3986), counted, not listed. A lead converts each
    /// into an `ask_owner` question or removes the label.
    pub needs_conversion: i64,
    pub items: Vec<InboxItem>,
    /// Projects with open research flags, by key.
    pub flags: Vec<InboxFlags>,
    /// Push notifications that failed their last retry in the last
    /// [`super::FAILED_NOTIFICATION_DAYS`] days, newest first.
    pub notifications: Vec<InboxNotification>,
    /// One row per project the UI shows: who holds its lead lease and what
    /// demand waits. Projects that need a lead and have none first, then
    /// held leases, then expired ones, then projects whose demand
    /// `lead.enabled = false` suppresses, then quiet projects.
    pub leads: Vec<LeadRow>,
    /// Open no-capable-client alerts (AB-2531), newest first: a project
    /// that needs a lead and has no client alive that can lead it.
    pub alerts: Vec<InboxAlert>,
    /// The signed-in state; `None` when web sign-in is not configured
    /// (AB-3948).
    pub auth: Option<SignedIn>,
}

/// The signed-in state of the browser, on the pages that answer questions,
/// when web sign-in (`serve --config`) is on.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct SignedIn {
    /// The signed-in person's actor handle, e.g. `alice`; `None` when the
    /// browser is not signed in.
    pub actor: Option<String>,
    /// Whether the signed-in actor may accept and decline proposed tasks
    /// (`can_accept`, not held), so the inbox shows it Accept and Decline
    /// (AB-5906). False when not signed in.
    pub can_accept: bool,
}

/// An open no-capable-client alert on the inbox.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct InboxAlert {
    /// The project key.
    pub project: String,
    /// The project page, `/p/KEY`.
    pub href: String,
    /// "no client can lead AB: needs os:macos; capable clients: none
    /// registered".
    pub text: String,
    /// When it was raised, formatted by `ts::fmt` (UTC).
    pub raised: String,
    /// `rel_age` of `raised`.
    pub raised_age: String,
}

/// A registered autobahn-client that may lead the project, on its page.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ClientRowView {
    /// The client's id.
    pub id: String,
    /// The machine's name.
    pub display: String,
    /// The actor that registered it, `user/agent`.
    pub owner: String,
    pub version: String,
    /// Capability tags, sorted.
    pub tags: Vec<String>,
    /// The display-only facts as `key: value` items, e.g. "cores: 24".
    pub facts: Vec<String>,
    /// Whether it has every tag the project's `lead.requires` lists.
    pub capable: bool,
    /// The required tags it lacks.
    pub missing: Vec<String>,
    /// Seen within 5 minutes.
    pub alive: bool,
    /// When it was last seen, formatted by `ts::fmt` (UTC).
    pub last_seen: String,
    /// `rel_age` of `last_seen`.
    pub last_seen_age: String,
}

/// One project's lead status (AB-2543), from `Service::lead_demand` for the
/// unscoped lead: the lease, how the last session ended, and the demand.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct LeadRow {
    /// The project key.
    pub project: String,
    /// The project page, `/p/KEY`.
    pub href: String,
    /// `needed`: demand and no live lease (highlighted). `held`: a live
    /// lease or launch reservation. `off`: demand that `lead.enabled =
    /// false` suppresses (AB-3708), so no client launches for it. `expired`:
    /// a lease past its expiry that the sweep has not cleared, and no
    /// demand. `quiet`: none of these.
    pub status: String,
    /// The live lease or launch reservation.
    pub lease: Option<LeadLeaseView>,
    /// A lease past its expiry, not yet swept: not held.
    pub expired_lease: Option<LeadLeaseView>,
    /// How the last session ended, shown when no lease is held.
    pub last_end: Option<LeadEndView>,
    /// The demand reasons counted by kind, in `lead_demand`'s kind order.
    pub demand: Vec<LeadDemandCount>,
    /// The counts as one line, e.g. "2 reviews, 1 ready dispatch"; empty
    /// without demand.
    pub demand_text: String,
    /// The oldest reason's `since`, formatted by `ts::fmt` (UTC).
    pub oldest: Option<String>,
    /// `rel_age` of `oldest`.
    pub oldest_age: Option<String>,
}

/// A lead lease on /leads and the project page.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct LeadLeaseView {
    /// The holder's actor, `user/agent`.
    pub holder: String,
    /// The lead session's id.
    pub session: String,
    /// The launching autobahn-client's id, for an automatic lead.
    pub client: Option<String>,
    /// True for a launch reservation, not yet the lease.
    pub reserved: bool,
    /// When the session claimed it, formatted by `ts::fmt` (UTC).
    pub claimed: String,
    /// `rel_age` of `claimed`.
    pub claimed_age: String,
    /// The last claim or renewal: the expiry less the lease length.
    pub renewed: String,
    /// `rel_age` of `renewed`.
    pub renewed_age: String,
    /// The expiry, formatted by `ts::fmt` (UTC).
    pub expires: String,
    /// "in 12 min", or for an expired lease "12 min ago".
    pub expires_in: String,
}

/// How the last lead session on a project ended.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct LeadEndView {
    /// `released` (a clean release) or `expired` (the session died).
    pub kind: String,
    /// The session's actor, `user/agent`.
    pub by: String,
    pub session: String,
    /// When, formatted by `ts::fmt` (UTC).
    pub at: String,
    /// `rel_age` of `at`.
    pub at_age: String,
}

/// One kind of demand reason and how many there are.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct LeadDemandCount {
    /// review, group_decision, ready_dispatch, ready_aged, research_flag,
    /// owner_answered or experiment_returned.
    pub kind: String,
    pub count: i64,
    /// "2 reviews", "1 answered question".
    pub label: String,
}

/// A push notification (owner question or lead alert) whose delivery
/// failed after its last retry.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct InboxNotification {
    /// The notification's id.
    pub id: String,
    /// `owner_question` or `lead_alert`.
    pub kind: String,
    /// The project key.
    pub project: String,
    /// The task's reference, `KEY-N`, if any.
    pub task: Option<String>,
    /// The question ids it carried, `KEY-N#qM`, or the alert's text.
    pub about: String,
    /// Delivery attempts made.
    pub attempts: i64,
    /// The last attempt's error.
    pub error: String,
    /// When it failed, formatted by `ts::fmt` (UTC).
    pub failed: String,
    /// `rel_age` of `failed`.
    pub failed_age: String,
}

/// One open owner question on the inbox, answered with the form the page
/// posts to `POST /api/questions/<id>/answer` with an answer token.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct InboxQuestion {
    /// The question's id, `KEY-N#qM`.
    pub id: String,
    /// The card's element id and URL fragment, `KEY-N-qM`.
    pub anchor: String,
    /// The task's reference, `KEY-N`.
    pub task: String,
    /// The project key.
    pub project: String,
    /// The task's title.
    pub title: String,
    /// The question, rendered from markdown by `markdown::render`, which
    /// escapes raw HTML; the page inserts it with `{@html}`.
    pub question_html: String,
    /// The context, rendered the same way, if any.
    pub context_html: Option<String>,
    pub options: Vec<InboxOption>,
    /// The recommended option's id.
    pub recommendation: String,
    /// Whether "other" with a note is accepted.
    pub allow_other: bool,
    /// The asking actor, `user/agent`.
    pub asked_by: String,
    /// When it was asked, formatted by `ts::fmt` (UTC).
    pub asked: String,
    /// `rel_age` of `asked`.
    pub asked_age: String,
    /// True when the asking client, not a lead, applies the answer.
    pub client_applied: bool,
}

/// One choice of an inbox question.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct InboxOption {
    pub id: String,
    pub label: String,
    /// The detail, rendered like `question_html`, if any.
    pub detail_html: Option<String>,
    /// Whether this is the question's recommendation.
    pub recommended: bool,
}

/// One open `action` question on the inbox's "Waiting on you" list: the
/// owner's own to-do, one line, ticked off through the same answer path as
/// a question (`POST /api/questions/<id>/answer`).
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct InboxWaiting {
    /// The question's id, `KEY-N#qM`.
    pub id: String,
    /// The row's element id and URL fragment, `KEY-N-qM`.
    pub anchor: String,
    /// The task's reference, `KEY-N`.
    pub reference: String,
    /// The project key.
    pub project: String,
    pub title: String,
    /// The one-line action, plain text (the question of the `action`).
    pub action: String,
    /// The context (the steps), rendered like `question_html`, if any.
    pub context_html: Option<String>,
    /// The answers, usually done ("Done") and wont ("Not doing this").
    pub options: Vec<InboxOption>,
    /// The recommended option's id.
    pub recommendation: String,
    /// Whether "other" with a note is accepted.
    pub allow_other: bool,
    /// The asking actor, `user/agent`.
    pub asked_by: String,
    /// When it was asked, formatted by `ts::fmt` (UTC).
    pub asked: String,
    /// `rel_age` of `asked`.
    pub asked_age: String,
    /// True when the asking client, not a lead, applies the answer.
    pub client_applied: bool,
}

/// `/inbox/token`: the page that keeps an answer token in the browser's
/// `localStorage`. With web sign-in configured it shows the signed-in
/// state instead of the paste form.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct InboxTokenData {
    /// The signed-in state; `None` when web sign-in is not configured
    /// (AB-3948).
    pub auth: Option<SignedIn>,
}

/// One project's open research flags on the inbox.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct InboxFlags {
    /// The project key.
    pub project: String,
    /// Open research flags.
    pub count: i64,
    /// The oldest flag's creation time, formatted by `ts::fmt` (UTC).
    pub oldest: String,
    /// `rel_age` of `oldest`.
    pub oldest_age: String,
    /// The project's board with only its Inbox column, `/p/KEY?proposed=true`.
    pub href: String,
}

/// One proposed task on the inbox.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct InboxItem {
    /// The task's reference, `KEY-N`.
    pub reference: String,
    /// The project key.
    pub project: String,
    pub title: String,
    /// The creating actor, `user/agent`.
    pub creator: String,
    /// Creation time, formatted by `ts::fmt` (UTC).
    pub created: String,
    /// `rel_age` of `created`.
    pub created_age: String,
    /// The task's updated_at (RFC 3339), which Accept and Decline send
    /// back so the server refuses them if the task changed since.
    pub updated_at: String,
    /// Whether the task carries the research-flag label: an open flag is
    /// not listed here, but one someone edited is. It gets no Accept and
    /// Decline; a lead answers it with the research skill (AB-5906).
    pub research_flag: bool,
    /// The body's first characters, trimmed (`EXCERPT_CHARS`).
    pub excerpt: String,
}

/// `/leads` and `/leads.json` (docs/web-ui-redesign.md section 4.4): the
/// lead status of every project the UI shows, and the registered clients
/// that may lead one of them.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct LeadsData {
    /// One row per project, as the inbox's `leads`: projects that need a
    /// lead first, then held leases, expired ones, projects whose demand
    /// `lead.enabled = false` suppresses, then quiet projects.
    pub leads: Vec<LeadRow>,
    /// Every client that lists one of those projects in its lead projects,
    /// by display.
    pub clients: Vec<LeadsClient>,
    /// A client is alive while seen within this many minutes
    /// (`CLIENT_ALIVE_MINUTES`); otherwise it reads as stale.
    pub alive_minutes: i64,
    /// A client unseen this many days is deleted
    /// (`CLIENT_RETENTION_DAYS`).
    pub retention_days: i64,
}

/// One registered client on `/leads`.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct LeadsClient {
    /// The client's id.
    pub id: String,
    /// The machine's name.
    pub display: String,
    /// The actor that registered it, `user/agent`.
    pub owner: String,
    pub version: String,
    /// Capability tags, sorted.
    pub tags: Vec<String>,
    /// The display-only facts as `key: value` items, e.g. "cores: 24".
    pub facts: Vec<String>,
    /// The projects it may lead that the UI shows, by key.
    pub projects: Vec<LeadsClientProject>,
    /// Seen within `alive_minutes`.
    pub alive: bool,
    /// When it was last seen, formatted by `ts::fmt` (UTC).
    pub last_seen: String,
    /// `rel_age` of `last_seen`.
    pub last_seen_age: String,
}

/// One project a client may lead, and the required tags it lacks there.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct LeadsClientProject {
    /// The project key.
    pub project: String,
    /// The project page, `/p/KEY`.
    pub href: String,
    /// Tags of the project's `lead.requires` the client lacks; empty when
    /// it has them all.
    pub missing: Vec<String>,
}

/// `/accounts` and `/accounts.json` (AB-5349): each client's
/// automatic-work budget per subscription, as it last registered it. Only
/// the clients whose budget the viewer may read: with web sign-in, the
/// signed-in person's own clients, or every client for an admin; without
/// sign-in the UI reads as its admin viewer, as every page does.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct AccountsData {
    /// By display.
    pub clients: Vec<AccountsClient>,
    /// A client is stale once unseen for this many minutes.
    pub alive_minutes: i64,
    /// A reading is stale once this many minutes old.
    pub reading_stale_minutes: i64,
    /// Web sign-in is configured and nobody is signed in: no budget shows.
    pub sign_in_needed: bool,
}

/// One client on `/accounts`.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct AccountsClient {
    pub id: String,
    /// The machine's name.
    pub display: String,
    /// The actor that registered it, `user/agent`.
    pub owner: String,
    /// Seen within `alive_minutes`.
    pub alive: bool,
    /// When it was last seen, formatted by `ts::fmt` (UTC).
    pub last_seen: String,
    /// `rel_age` of `last_seen`.
    pub last_seen_age: String,
    /// One per subscription, by name.
    pub subscriptions: Vec<AccountRow>,
    /// A summary is stored that this server cannot read: no rows.
    pub budget_unreadable: bool,
    /// Subscriptions the client left out of its summary (past the limit,
    /// or a name too long), and worker or project names left out of the
    /// rows' routes.
    pub left_out_subscriptions: u32,
    pub left_out_routes: u32,
}

/// One subscription of a client on `/accounts`.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct AccountRow {
    /// The client.toml `[subscriptions.<name>]` key.
    pub name: String,
    pub vendor: String,
    /// "running", "paused", "unlimited" or "unknown".
    pub badge: String,
    /// Why, in a few words: "ahead of pace", "share spent", "share is 0",
    /// "usage unread: login expired".
    pub reason: String,
    /// The reading or the client is stale; `stale_reason` says which, and
    /// why the last read failed when it did: "reading older than 15 min:
    /// login expired".
    pub stale: bool,
    pub stale_reason: Option<String>,
    /// The budget's state as the client sent it, e.g. "over_paced".
    pub state: String,
    /// `automatic_share` as a percentage.
    pub share_percent: f64,
    /// "linear" or "none".
    pub pacing: String,
    pub burn_window_hours: f64,
    /// `burn_share` as a percentage.
    pub burn_share_percent: f64,
    /// "flat", "paced" or "burn", when a reading is in.
    pub phase: Option<String>,
    pub used_percent: Option<f64>,
    pub allowed_percent: Option<f64>,
    /// When the weekly window resets (RFC 3339), and `rel_age` of it.
    pub resets_at: Option<String>,
    pub resets_in: Option<String>,
    /// When the reading was taken (RFC 3339), and `rel_age` of it.
    pub read_at: Option<String>,
    pub read_age: Option<String>,
    /// The workers whose jobs bill it.
    pub workers: Vec<String>,
    /// Whether lead launches may run under it.
    pub leads: bool,
    /// The lead projects it may serve that the UI shows.
    pub lead_projects: Vec<String>,
}

/// `/activity` and `/activity.json`: the catch-up feed for the last `hours`,
/// newest first, over every project the UI shows or the one `?project=`
/// names, then the recent memory activations.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ActivityData {
    /// The window, after `?hours=` is defaulted and clamped.
    pub hours: i64,
    /// The offered windows, keeping a known `?project=`.
    pub window_links: Vec<WindowLink>,
    /// `?project=` as shown: the project's current key, or the value as given
    /// when no visible project has it. `None` without `?project=`.
    pub project_filter: Option<String>,
    /// Set when `?project=` names no visible project; the page then lists no
    /// event.
    pub project_note: Option<String>,
    /// The page without `?project=`, keeping the window.
    pub project_clear_href: String,
    /// Every visible project's key, for the filter form's select.
    pub project_keys: Vec<String>,
    /// Older events in the window were dropped to keep the newest `limit`.
    pub dropped_older: bool,
    /// The read stopped before the end of the window: the time of the last
    /// event read, which is the newest event shown.
    pub stopped_at: Option<String>,
    /// The most events the page reads from the window.
    pub events_read_max: usize,
    /// The most events the page lists.
    pub limit: usize,
    pub items: Vec<ActivityItem>,
    /// Recent activations of `owner` and `user`-scoped memories (last 14
    /// days), newest first, as on `/`; under `?project=`, only those of
    /// that project's scope.
    pub memory_activations: Vec<MemoryActivationRow>,
}

/// One of the window links of `/activity`.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct WindowLink {
    pub hours: i64,
    /// `6 h`, `24 h`, `3 d`, `7 d` or `30 d`.
    pub label: String,
    pub href: String,
    pub current: bool,
}

/// One event of the activity feed.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ActivityItem {
    /// Event time, formatted by `ts::fmt` (UTC).
    pub at: String,
    /// `rel_age` of `at`.
    pub at_age: String,
    /// The UTC day heading the event goes under: `Today`, `Yesterday` or
    /// the date, `YYYY-MM-DD`.
    pub day: String,
    /// The actor, or `server` when the event has none.
    pub actor: String,
    pub kind: String,
    pub project: Option<String>,
    /// The task's reference, `KEY-N`.
    pub task: Option<String>,
    pub task_title: Option<String>,
    /// The event in one line of words (`event_summary`).
    pub summary: String,
    /// The event's data as JSON text, clipped; empty when it has none.
    pub data: String,
    /// Set when the event is a handoff.
    pub handoff_title: Option<String>,
    pub left_to_do: Option<String>,
}

/// `/p/KEY/about` and `/p/KEY/about.json`: a project's summary.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct AboutData {
    pub key: String,
    pub name: String,
    /// The summary through `markdown::render` (raw HTML escaped, unsafe link
    /// schemes removed), or `None` when the summary is empty. The page puts
    /// it in the DOM with `{@html}`.
    pub summary_html: Option<String>,
}

/// `/d/KEY/path` and `/d.json/KEY/path`: one project doc.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct DocData {
    pub title: String,
    pub project: String,
    pub path: String,
    pub version: i64,
    pub updated_by: String,
    /// Update time, formatted by `ts::fmt` (UTC).
    pub updated_at: String,
    /// The body through `markdown::render`, as for `AboutData::summary_html`.
    pub html: String,
}

/// `/` and `/overview.json`: every project the UI shows, with its status
/// badge and counts, recent memory activations (last 14 days), and the
/// heatmaps over those projects.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct OverviewData {
    /// The spend column's period, after `?days=` is defaulted and clamped.
    pub period: Period,
    /// Active projects first, then paused and done ones, each group by key.
    pub projects: Vec<OverviewRow>,
    pub heatmaps: Heatmaps,
    /// Recent activations of `owner` and `user`-scoped memories (last 14
    /// days), newest first. `user`-scoped activations omit their description.
    pub memory_activations: Vec<MemoryActivationRow>,
}

/// One recent activation of an `owner` or `user`-scoped memory on `/` and
/// `/activity`, shown
/// for 14 days (docs/memory.md Section 3). `description` is always `None` for
/// `user`-scoped activations.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct MemoryActivationRow {
    /// Activation time, formatted by `ts::fmt` (UTC).
    pub at: String,
    /// `rel_age` of `at`.
    pub age: String,
    /// `user`, `customer`, `project` or `repository`.
    pub scope: String,
    /// Human-readable target (`project NW`, `customer northwind`,
    /// `repository github.com/... (northwind)`, or `user`).
    pub target: String,
    /// Project key when `scope == "project"`, for linking to `/p/KEY`.
    pub project: Option<String>,
    /// Approving actor (`actor_names.display`).
    pub actor: String,
    /// Approval route (`api` or `autobahn-admin`).
    pub route: String,
    /// Activated memory id(s).
    pub memory_ids: Vec<String>,
    /// Set when activations came from an import batch.
    pub batch_id: Option<String>,
    /// Number of memories in this activation item (1 for single, N for batch).
    pub count: usize,
    /// Description of a non-`user` single activation; `None` for
    /// `user`-scoped activations and import batches.
    pub description: Option<String>,
}

/// A project's status badge: the text it shows, its CSS class and the reason
/// for its `title`. The text is always there, so the badge reads without
/// colour. `status_badge` in `web/mod.rs` picks it; the page only draws it.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct OverviewBadge {
    pub label: String,
    /// The CSS class: `needs-you`, `with-lead`, `moving`, `waiting`, `ready`
    /// or `quiet`.
    pub class: &'static str,
    pub reason: String,
}

/// One project row of the overview.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct OverviewRow {
    pub key: String,
    pub name: String,
    /// The customer's slug, in the project link's `title`.
    pub customer: String,
    pub badge: OverviewBadge,
    /// The project is paused or done; such rows sort after the active ones.
    #[serde(skip)]
    pub inactive: bool,
    pub backlog: i64,
    pub ready: i64,
    pub in_progress: i64,
    pub review: i64,
    pub blocked: i64,
    /// Open proposed tasks that are not research flags, from `attention`.
    pub proposed: usize,
    /// Open research flags, from the brief's `inbox`.
    pub research_flags: i64,
    pub attention: usize,
    /// `rel_age` of the last event: "just now", "N min ago", ... or "never".
    pub last_activity: String,
    /// The last event's time, formatted by `ts::fmt` (UTC); `None` when the
    /// project has no events.
    pub last_activity_at: Option<String>,
    /// Notional cost over the period; `None` when no record in the period had
    /// a recorded cost.
    pub spend_usd: Option<f64>,
    /// Usage records in the period and how many of them had a recorded cost.
    pub spend_records: usize,
    pub spend_with_cost: usize,
}

/// `/p/KEY`: one project's pipeline or board, workstream legend, usage
/// line, recent activity and docs. `?view=` picks the pipeline (the
/// default) or the board; `?state=` or `?proposed=` without `?view=` opens
/// the board. `?ws=` narrows the pipeline and the board only; the usage
/// line covers the whole project.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ProjectData {
    pub key: String,
    pub name: String,
    /// The customer's slug.
    pub customer: String,
    pub status: String,
    pub repo: Option<String>,
    /// The project has a summary, so the heading links to the about page.
    pub has_summary: bool,
    /// `pipeline`, `board`, or an unknown `?view=` value as given (then
    /// neither is shown, and `view_note` says so).
    pub view: String,
    /// The pipeline view, keeping a known `?ws=`.
    pub pipeline_href: String,
    /// The board, keeping a known `?ws=`.
    pub board_href: String,
    /// Set when `?view=` is unknown, or when the URL gives a parameter the
    /// shown view does not read (`?state=` or `?proposed=` on the pipeline,
    /// `?stage=` on the board).
    pub view_note: Option<String>,
    /// The pipeline section; `None` unless the pipeline is shown.
    pub pipeline: Option<Pipeline>,
    /// The heading above the board when it is filtered: a workstream's name,
    /// "(none)" or an unknown slug. `None` when the board is unfiltered.
    pub ws_filter: Option<String>,
    /// The shown view without `?ws=`: the board keeps a known `?state=` and
    /// `?proposed=`, the pipeline a known `?stage=`.
    pub ws_clear_href: String,
    /// Set when `?ws=` names no workstream in the project; the board is empty.
    pub ws_note: Option<String>,
    /// The column `?state=` narrows the board to, by title, or an unknown
    /// value as given. `None` without `?state=`.
    pub state_filter: Option<String>,
    /// The board without `?state=`, keeping a known `?ws=` and `?proposed=`.
    pub state_clear_href: String,
    /// Set when `?state=` names no column (the board is empty), or has more
    /// tasks than the board lists.
    pub state_note: Option<String>,
    /// `?proposed=` as shown above the board: "Inbox only" for `true`,
    /// "Inbox hidden" for `false`, or an unknown value as given. `None`
    /// without `?proposed=`.
    pub proposed_filter: Option<String>,
    /// The board without `?proposed=`, keeping a known `?ws=` and `?state=`.
    pub proposed_clear_href: String,
    /// Set when `?proposed=` is not `true` or `false` (the board is empty),
    /// or the inbox has more tasks than the board lists.
    pub proposed_note: Option<String>,
    /// The board's columns; empty unless the board is shown.
    pub columns: Vec<BoardColumn>,
    /// The workstream legend, in creation order.
    pub workstreams: Vec<WsRow>,
    /// The usage line over the whole project, linking to
    /// `/usage?project=KEY`.
    pub usage: UsageLine,
    /// The offered periods of the usage line and the pipeline's done count,
    /// as links that keep the shown view and its known filters: `?ws=` and
    /// `?stage=` on the pipeline; `?ws=`, `?state=` and `?proposed=` on the
    /// board, with `view=board` when neither of the last two is set. The
    /// page shows them beside the done count.
    pub period_links: Vec<PeriodLink>,
    /// The project's last 5 events, newest first.
    pub events: Vec<EventRow>,
    /// `/activity?project=KEY`, the project's full feed.
    pub activity_href: String,
    pub docs: Vec<DocRow>,
    /// The project's lead status, as on /leads.
    pub lead: LeadRow,
    /// The project's lead settings: enabled, the required tags, and
    /// whether an unattended lead may merge.
    pub lead_enabled: bool,
    pub lead_requires: Vec<String>,
    pub lead_allow_merge: bool,
    /// The clients that list the project in their lead projects, by
    /// display.
    pub clients: Vec<ClientRowView>,
}

/// The pipeline section of `/p/KEY` (docs/pipeline.md section 4): the
/// Waiting band above the strip of stages in SDLC order.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct Pipeline {
    /// The Waiting band: "Needs you" (tasks in `needs-you` and every task
    /// with an open owner question, closed ones too, beside their own
    /// stage), then "Blocked". Under `?stage=` only that stage's group, and
    /// empty for a strip stage.
    pub waiting: Vec<StageColumn>,
    /// Open tasks labelled `needs-owner` with no open question, counted as
    /// the inbox counts them ("needs conversion") and not listed: a lead
    /// converts each into a question or removes the label. 0 under
    /// `?stage=`.
    pub needs_conversion: i64,
    /// The strip: inbox, backlog, research, ready, development, measuring,
    /// review, merge. Under `?stage=` only that stage, and empty for a
    /// Waiting stage.
    pub strip: Vec<StageColumn>,
    /// Tasks done in the page's period (`?days=`, by their last change);
    /// text, not a link: no list shows exactly them. `None` under
    /// `?stage=`.
    pub done: Option<i64>,
    /// The period of `done`, in days.
    pub done_days: i64,
    /// The stage `?stage=` names, by title, or an unknown value as given.
    /// `None` without `?stage=`.
    pub stage_filter: Option<String>,
    /// The pipeline without `?stage=`, keeping a known `?ws=`.
    pub stage_clear_href: String,
    /// Set when `?stage=` names no stage the pipeline lists (the section is
    /// empty), or has more tasks than it lists.
    pub stage_note: Option<String>,
}

/// `/pipeline` and `/pipeline.json` (docs/pipeline.md section 4): one row
/// per project the UI shows (active ones first, then by key), with its
/// stage counts as `/p/KEY` counts them and the tasks of the stages that
/// need attention.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct FleetPipelineData {
    /// The count columns, in order: the Waiting band's stages, then the
    /// strip's. Each row's `counts` follows this order.
    pub stages: Vec<FleetStage>,
    pub projects: Vec<FleetPipelineRow>,
    /// The period of each row's `done`, in days (`?days=`, default 30).
    pub done_days: i64,
    /// The offered periods, as `/pipeline?days=N` links.
    pub period_links: Vec<PeriodLink>,
}

/// A count column of `/pipeline`.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct FleetStage {
    /// The stage, as `stage` on a task read.
    pub stage: &'static str,
    pub title: &'static str,
}

/// One project of `/pipeline`.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct FleetPipelineRow {
    pub key: String,
    pub name: String,
    pub status: String,
    /// The project is paused or done.
    pub inactive: bool,
    /// `/p/KEY`, the project's pipeline.
    pub href: String,
    /// One count per stage of [`FleetPipelineData::stages`], in its order.
    pub counts: Vec<FleetStageCount>,
    /// Open tasks labelled `needs-owner` with no open question, as the
    /// project pipeline counts them.
    pub needs_conversion: i64,
    /// Tasks done in the period, by their last change.
    pub done: i64,
    /// The stages needs-you, measuring, review, merge and development, in
    /// that order, each with up to 20 rows and a "+N more" link to
    /// `/p/KEY?stage=`; a stage with no task is left out.
    pub attention: Vec<StageColumn>,
}

/// One stage count of a `/pipeline` row.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct FleetStageCount {
    pub stage: &'static str,
    /// As the stage's count on `/p/KEY`: for "Needs you", with the tasks
    /// that have an open owner question in another stage, closed ones too.
    pub count: i64,
    /// `/p/KEY?stage=<stage>`.
    pub href: String,
}

/// One stage of the pipeline: a column of the strip or a group of the
/// Waiting band.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct StageColumn {
    /// The stage, as `stage` on a task read: `needs-you`, `merge`, ...
    pub stage: &'static str,
    pub title: &'static str,
    /// Tasks in the stage (for "Needs you", with the open-question tasks of
    /// other stages), which may exceed `rows.len()`.
    pub count: i64,
    /// `/p/KEY?stage=<stage>`, with `ws=` when the pipeline has one: the
    /// list of exactly what `count` counts.
    pub href: String,
    pub rows: Vec<StageRow>,
    /// The link to the tasks the stage leaves out. `None` when it shows them
    /// all, and under `?stage=`.
    pub more: Option<MoreLink>,
}

/// One task of a pipeline stage.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct StageRow {
    pub reference: String,
    pub title: String,
    /// The task's own stage. In the "Needs you" group it may differ from
    /// the group's (a question on a task under development, or on a closed
    /// one).
    pub stage: String,
    /// `stage_detail`, or for a task listed for its open question in
    /// another stage, the question ("question #q1 open 5 h: ...").
    pub detail: String,
    /// The open owner question the row is listed for, if any.
    pub question: Option<QuestionLink>,
    pub ws: Option<WsTag>,
}

/// An open owner question, linking to its card or to-do row on the inbox.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct QuestionLink {
    /// "<task ref>#q<n>".
    pub id: String,
    /// `/inbox#<ref>-q<n>`.
    pub href: String,
    /// `decision` (a card to answer) or `action` (a to-do to tick off).
    pub kind: String,
}

/// One column of the board.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct BoardColumn {
    /// The state's title, or "Inbox" for the open proposed tasks (first,
    /// on a board with neither `?ws=` nor `?state=`).
    pub title: &'static str,
    /// Tasks in this state (and in the `?ws=` workstream), which may exceed
    /// `cards.len()`. Open proposed tasks count only in the Inbox column.
    pub count: i64,
    pub cards: Vec<BoardCard>,
    /// The link to the tasks the column leaves out. `None` when it shows them
    /// all, and on a `?state=` board.
    pub more: Option<MoreLink>,
}

/// A column's "+N more" link.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct MoreLink {
    /// Tasks in the column's state that have no card.
    pub count: i64,
    /// `/p/KEY?state=<state>`, with `ws=` when the board has one; for the
    /// Inbox column, `/p/KEY?proposed=true`.
    pub href: String,
}

/// A workstream's label: its name, its slug for the `?ws=` link and its
/// palette index (`workstream_colors` in `web/mod.rs`), the CSS class
/// `ws<color>`, 0 to 9.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct WsTag {
    pub name: String,
    pub slug: String,
    pub color: usize,
}

/// One task card on the board.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct BoardCard {
    pub reference: String,
    pub title: String,
    pub priority: i64,
    pub labels: Vec<String>,
    pub ws: Option<WsTag>,
    /// "assignee: x" or "lease: y".
    pub who: Option<String>,
    pub proposed: bool,
    /// The creator, when that actor's intake is held.
    pub held_creator: Option<String>,
}

/// One row of the workstream legend.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct WsRow {
    pub name: String,
    pub slug: String,
    pub goal: String,
    pub state: String,
    pub open_tasks: i64,
    pub done_tasks: i64,
    /// Palette index, as for [`WsTag`].
    pub color: usize,
}

/// One line of the project's recent activity.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct EventRow {
    /// Event time, formatted by `ts::fmt` (UTC).
    pub at: String,
    /// `rel_age` of `at`.
    pub at_age: String,
    /// The actor, or `server` when the event has none.
    pub actor: String,
    pub kind: String,
    /// The task's reference, `KEY-N`.
    pub task: Option<String>,
    pub doc: Option<DocRef>,
    /// The event in one line of words (`event_summary`).
    pub summary: String,
    /// The event's data as JSON text, clipped; empty when it has none.
    pub data: String,
}

/// The doc an event is about.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct DocRef {
    pub project: String,
    pub path: String,
}

/// One row of the project's doc list.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct DocRow {
    pub path: String,
    pub title: String,
    pub version: i64,
    pub updated_by: String,
}

// ---- Research portal pages (/research, /research/day/{date}, /research/papers) -

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchProfile {
    pub name: String,
    pub project: Option<String>,
    pub title: String,
    /// Live open `research-flag` inbox count from `autobahn.db` when `project` is set.
    pub open_flags: i64,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchPosting {
    pub enabled: bool,
    pub post_from: Option<String>,
    pub rule: String,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchActivity {
    pub recent_minutes: i64,
    pub recent_judged: i64,
    pub rate_per_min: f64,
    pub latest_judged_at: Option<String>,
    pub remaining_pairs_in_window: i64,
    pub eta_seconds: Option<i64>,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchWindowTotals {
    pub papers: i64,
    pub strong: i64,
    pub weak: i64,
    pub tasks: i64,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchAllTimeTotals {
    pub papers_stored: i64,
    pub strong: i64,
    pub weak: i64,
    pub tasks: i64,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchTotals {
    pub days_7: ResearchWindowTotals,
    pub days_30: ResearchWindowTotals,
    pub all_time: ResearchAllTimeTotals,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchWindow {
    pub from: String,
    pub until: String,
    pub weeks: i64,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchDaySummary {
    pub papers: i64,
    pub judged_pairs: i64,
    pub expected_pairs: i64,
    pub strong: i64,
    pub weak: i64,
    pub harvest_state: String,
    pub harvest_final_days: i64,
    pub harvest_required_days: i64,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchDayCell {
    pub day: String,
    #[serde(flatten)]
    pub summary: ResearchDaySummary,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchFeedback {
    pub answer: String,
    pub source: String,
    pub reason: Option<String>,
    pub answered_at: String,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchLiveTask {
    /// "proposed", "accepted", "declined", "open", "closed", or "missing".
    pub status: &'static str,
    /// Canonical task reference (`KEY-N`) when found; raw `task_ref` when missing.
    pub canonical_ref: String,
    /// Canonical project key when found; `None` when missing.
    pub project: Option<String>,
    /// Project status (`active`, `paused`, `done`) when found.
    pub project_status: Option<String>,
    /// Live workflow state when found.
    pub state: Option<String>,
    pub proposed: bool,
    /// `/t/{canonical_ref}` when found; `None` when missing.
    pub href: Option<String>,
    /// `/p/{project}?proposed=true` when `status == "proposed"`; `None` otherwise.
    pub inbox_href: Option<String>,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchFlagRow {
    pub day: String,
    pub paper_id: String,
    /// Validated `/research/papers/{paper_id}` link constructed in Rust, or `None` if invalid.
    pub paper_href: Option<String>,
    /// Validated `https://arxiv.org/abs/{paper_id}` link constructed in Rust, or `None` if invalid.
    pub arxiv_url: Option<String>,
    pub title: String,
    pub profile: String,
    pub project: Option<String>,
    pub verdict: String,
    pub matches: Vec<String>,
    pub summary: String,
    pub judged_at: String,
    pub task_ref: Option<String>,
    pub task_status: String,
    pub live_task: Option<ResearchLiveTask>,
    pub feedback: Option<ResearchFeedback>,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchFlags {
    pub total_matching: usize,
    pub page: usize,
    pub page_size: usize,
    pub total_pages: usize,
    pub sort: String,
    pub order: String,
    pub items: Vec<ResearchFlagRow>,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchOverviewQuery {
    pub weeks: Option<i64>,
    pub until: Option<String>,
    pub project: Option<String>,
    pub verdict: Option<String>,
    pub task: Option<String>,
    pub q: Option<String>,
    pub sort: String,
    pub order: String,
    pub page: usize,
    pub page_size: Option<usize>,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchRunRow {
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

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchRunSlot {
    pub current: Option<ResearchRunRow>,
    pub last: Option<ResearchRunRow>,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchMirrorSummary {
    pub pdfs_stored: i64,
    pub pdfs_bytes: i64,
    pub texts_ok: i64,
    pub texts_empty: i64,
    pub texts_failed: i64,
    pub last_target_wanted: Option<i64>,
    pub last_run_at: Option<String>,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchRunsData {
    pub judge: ResearchRunSlot,
    pub daily: ResearchRunSlot,
    pub recent: Vec<ResearchRunRow>,
    pub mirror: Option<ResearchMirrorSummary>,
}

/// `/research` and `/research.json`: research overview, calendar heatmaps,
/// Runs & Mirror status, and paginated flags joined with live `autobahn` task status.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchOverviewData {
    pub generated_at: String,
    pub model: String,
    pub profiles: Vec<ResearchProfile>,
    pub posting: ResearchPosting,
    pub activity: ResearchActivity,
    pub totals: ResearchTotals,
    pub window: ResearchWindow,
    pub days: Vec<ResearchDayCell>,
    pub flags: ResearchFlags,
    pub runs: Option<ResearchRunsData>,
    pub runs_note: Option<String>,
    pub query: ResearchOverviewQuery,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchDayGroup {
    pub profile: String,
    pub project: Option<String>,
    pub flags: Vec<ResearchFlagRow>,
}

/// `/research/day/{date}` and `/research/day.json/{date}`: all flags of one
/// UTC submission day grouped by profile with live task status.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchDayData {
    pub day: String,
    pub prev_day: Option<String>,
    pub next_day: Option<String>,
    pub model: String,
    pub profiles_count: usize,
    pub activity: ResearchActivity,
    pub day_summary: ResearchDaySummary,
    pub groups: Vec<ResearchDayGroup>,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchPaperProfile {
    pub name: String,
    pub project: Option<String>,
    pub title: String,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchPaperVerdict {
    pub profile: String,
    pub project: Option<String>,
    pub verdict: String,
    pub summary: String,
    pub task_ref: Option<String>,
    pub live_task: Option<ResearchLiveTask>,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchPaperRow {
    pub id: String,
    /// Validated `/research/papers/{id}` link constructed in Rust, or `None` if invalid.
    pub paper_href: Option<String>,
    /// Validated `https://arxiv.org/abs/{id}` link constructed in Rust, or `None` if invalid.
    pub arxiv_url: Option<String>,
    pub submitted: String,
    pub submitted_day: String,
    pub title: String,
    pub authors: String,
    pub abstract_text: String,
    pub primary_category: String,
    pub other_categories: Vec<String>,
    pub verdicts: Vec<ResearchPaperVerdict>,
    pub none_profiles: Vec<String>,
    pub unjudged_profiles: Vec<String>,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchPapersQuery {
    pub title: Option<String>,
    pub author: Option<String>,
    pub category: Option<String>,
    pub since: Option<String>,
    pub until: Option<String>,
    pub page: usize,
    pub page_size: Option<usize>,
    pub include_categories: Option<bool>,
}

/// `/research/papers` and `/research/papers.json`: stored papers newest first
/// with search/filter controls and flagged verdicts joined with live `autobahn`
/// task status.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchPapersData {
    pub model: String,
    pub profiles: Vec<ResearchPaperProfile>,
    pub categories: Vec<String>,
    pub category_matched: bool,
    pub page: usize,
    pub page_size: usize,
    pub has_more: bool,
    pub items: Vec<ResearchPaperRow>,
    pub query: ResearchPapersQuery,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchPaperDetailMeta {
    pub id: String,
    /// Validated `/research/papers/{id}` link constructed in Rust, or `None` if invalid.
    pub paper_href: Option<String>,
    /// Validated `https://arxiv.org/abs/{id}` link constructed in Rust, or `None` if invalid.
    pub arxiv_url: Option<String>,
    pub datestamp: String,
    pub submitted: Option<String>,
    pub submitted_day: Option<String>,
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

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchPaperMirrorVersion {
    pub version: i64,
    pub size: i64,
    pub fetched_at: String,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchPaperMirror {
    pub versions: Vec<ResearchPaperMirrorVersion>,
    pub text_status: Option<String>,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchPaperDetailVerdict {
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

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchPaperPostedRow {
    pub profile: String,
    pub project: Option<String>,
    pub task_ref: Option<String>,
    pub live_task: Option<ResearchLiveTask>,
    pub kind: String,
    pub verdict: String,
    pub prompt: String,
    pub posted_at: String,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchPaperFeedbackRow {
    pub profile: String,
    pub project: Option<String>,
    pub source: String,
    pub answer: String,
    pub reason: Option<String>,
    pub task_ref: Option<String>,
    pub live_task: Option<ResearchLiveTask>,
    pub answered_at: String,
}

/// `/research/papers/{*id}` and `/research/papers.json/{*id}`: full paper
/// metadata, mirror status, current and historical verdicts, posted tasks
/// joined with live `autobahn` task status, and recorded feedback.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchPaperDetailData {
    pub model: String,
    pub paper: ResearchPaperDetailMeta,
    pub mirror: ResearchPaperMirror,
    pub verdicts: Vec<ResearchPaperDetailVerdict>,
    pub posted: Vec<ResearchPaperPostedRow>,
    pub feedback: Vec<ResearchPaperFeedbackRow>,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchDigestItem {
    pub paper_id: String,
    /// Validated `/research/papers/{paper_id}` link constructed in Rust, or `None` if invalid.
    pub paper_href: Option<String>,
    /// Validated `https://arxiv.org/abs/{paper_id}` link constructed in Rust, or `None` if invalid.
    pub arxiv_url: Option<String>,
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
    pub live_task: Option<ResearchLiveTask>,
    pub feedback: Option<ResearchFeedback>,
    /// Derived triage display state: "confirmed", "rejected", "open", or "not_posted".
    pub feedback_state: &'static str,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchDigestQuery {
    pub mode: String,
    pub date: Option<String>,
    pub project: Option<String>,
}

/// `/research/digest` and `/research/digest.json`: digested or pending flags
/// ordered confirmed first and rejected last, joined with live `autobahn` task
/// status.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchDigestData {
    pub model: String,
    pub mode: String,
    pub date: Option<String>,
    pub available_dates: Vec<String>,
    pub profiles: Vec<ResearchPaperProfile>,
    pub items: Vec<ResearchDigestItem>,
    pub query: ResearchDigestQuery,
}

#[derive(Serialize, Default)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchFeedbackStats {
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

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchProfileFeedbackStats {
    pub profile: String,
    pub project: Option<String>,
    pub open_flags: i64,
    /// `/p/{project}?proposed=true` when the profile maps to an autobahn project.
    pub inbox_href: Option<String>,
    #[serde(flatten)]
    pub stats: ResearchFeedbackStats,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchNotRelevantReasonItem {
    pub paper_id: String,
    /// Validated `/research/papers/{paper_id}` link constructed in Rust, or `None` if invalid.
    pub paper_href: Option<String>,
    /// Validated `https://arxiv.org/abs/{paper_id}` link constructed in Rust, or `None` if invalid.
    pub arxiv_url: Option<String>,
    pub title: String,
    pub verdict: String,
    pub reason: Option<String>,
    pub source: String,
    pub task_ref: Option<String>,
    pub live_task: Option<ResearchLiveTask>,
    pub answered_at: String,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchNotRelevantReasonsGroup {
    pub profile: String,
    pub project: Option<String>,
    pub total: usize,
    pub items: Vec<ResearchNotRelevantReasonItem>,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchFeedbackQuery {
    pub since: Option<String>,
    pub until: Option<String>,
    pub project: Option<String>,
    pub reasons_limit: Option<usize>,
}

/// `/research/feedback` and `/research/feedback.json`: per-profile precision
/// statistics joined with live open `research-flag` inbox counts and capped
/// not-relevant reasons.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ResearchFeedbackData {
    pub model: Option<String>,
    pub by_profile: Vec<ResearchProfileFeedbackStats>,
    pub totals: ResearchFeedbackStats,
    pub total_open_flags: i64,
    pub not_relevant_reasons: Vec<ResearchNotRelevantReasonsGroup>,
    pub query: ResearchFeedbackQuery,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::accounting::{SpendKind, UsageTotals};
    use crate::service::scorecard::{KindSource, Scorecard, ScorecardRow};
    use crate::web::usage::{
        DaySpend, HeatDay, Kinds, ModelRow, Period, ProjectSpend, Report, Spend, TaskRow,
        UsageData, UsageLine,
    };
    use ts_rs::TS;

    /// The generated TypeScript for every page data type, in the order the
    /// file lists them. A new page adds its types here.
    fn bindings() -> String {
        let cfg = ts_rs::Config::new().with_large_int("number");
        let decls = [
            InboxData::decl(&cfg),
            SignedIn::decl(&cfg),
            InboxQuestion::decl(&cfg),
            InboxOption::decl(&cfg),
            InboxWaiting::decl(&cfg),
            InboxNotification::decl(&cfg),
            InboxTokenData::decl(&cfg),
            InboxItem::decl(&cfg),
            InboxFlags::decl(&cfg),
            LeadRow::decl(&cfg),
            LeadLeaseView::decl(&cfg),
            LeadEndView::decl(&cfg),
            LeadDemandCount::decl(&cfg),
            InboxAlert::decl(&cfg),
            ClientRowView::decl(&cfg),
            LeadsData::decl(&cfg),
            LeadsClient::decl(&cfg),
            LeadsClientProject::decl(&cfg),
            AccountsData::decl(&cfg),
            AccountsClient::decl(&cfg),
            AccountRow::decl(&cfg),
            ActivityData::decl(&cfg),
            ActivityItem::decl(&cfg),
            WindowLink::decl(&cfg),
            AboutData::decl(&cfg),
            DocData::decl(&cfg),
            UsageTotals::decl(&cfg),
            SpendKind::decl(&cfg),
            Period::decl(&cfg),
            Spend::decl(&cfg),
            Kinds::decl(&cfg),
            ProjectSpend::decl(&cfg),
            ModelRow::decl(&cfg),
            TaskRow::decl(&cfg),
            DaySpend::decl(&cfg),
            Report::decl(&cfg),
            KindSource::decl(&cfg),
            ScorecardRow::decl(&cfg),
            Scorecard::decl(&cfg),
            UsageData::decl(&cfg),
            HeatDay::decl(&cfg),
            Heatmaps::decl(&cfg),
            OverviewData::decl(&cfg),
            MemoryActivationRow::decl(&cfg),
            OverviewBadge::decl(&cfg),
            OverviewRow::decl(&cfg),
            PeriodLink::decl(&cfg),
            UsageLine::decl(&cfg),
            ProjectData::decl(&cfg),
            Pipeline::decl(&cfg),
            StageColumn::decl(&cfg),
            FleetPipelineData::decl(&cfg),
            FleetStage::decl(&cfg),
            FleetPipelineRow::decl(&cfg),
            FleetStageCount::decl(&cfg),
            StageRow::decl(&cfg),
            QuestionLink::decl(&cfg),
            BoardColumn::decl(&cfg),
            MoreLink::decl(&cfg),
            WsTag::decl(&cfg),
            BoardCard::decl(&cfg),
            WsRow::decl(&cfg),
            EventRow::decl(&cfg),
            DocRef::decl(&cfg),
            DocRow::decl(&cfg),
            ResearchProfile::decl(&cfg),
            ResearchPosting::decl(&cfg),
            ResearchActivity::decl(&cfg),
            ResearchWindowTotals::decl(&cfg),
            ResearchAllTimeTotals::decl(&cfg),
            ResearchTotals::decl(&cfg),
            ResearchWindow::decl(&cfg),
            ResearchDaySummary::decl(&cfg),
            ResearchDayCell::decl(&cfg),
            ResearchFeedback::decl(&cfg),
            ResearchLiveTask::decl(&cfg),
            ResearchFlagRow::decl(&cfg),
            ResearchFlags::decl(&cfg),
            ResearchRunRow::decl(&cfg),
            ResearchRunSlot::decl(&cfg),
            ResearchMirrorSummary::decl(&cfg),
            ResearchRunsData::decl(&cfg),
            ResearchOverviewQuery::decl(&cfg),
            ResearchOverviewData::decl(&cfg),
            ResearchDayGroup::decl(&cfg),
            ResearchDayData::decl(&cfg),
            ResearchPaperProfile::decl(&cfg),
            ResearchPaperVerdict::decl(&cfg),
            ResearchPaperRow::decl(&cfg),
            ResearchPapersQuery::decl(&cfg),
            ResearchPapersData::decl(&cfg),
            ResearchPaperDetailMeta::decl(&cfg),
            ResearchPaperMirrorVersion::decl(&cfg),
            ResearchPaperMirror::decl(&cfg),
            ResearchPaperDetailVerdict::decl(&cfg),
            ResearchPaperPostedRow::decl(&cfg),
            ResearchPaperFeedbackRow::decl(&cfg),
            ResearchPaperDetailData::decl(&cfg),
            ResearchDigestItem::decl(&cfg),
            ResearchDigestQuery::decl(&cfg),
            ResearchDigestData::decl(&cfg),
            ResearchFeedbackStats::decl(&cfg),
            ResearchProfileFeedbackStats::decl(&cfg),
            ResearchNotRelevantReasonItem::decl(&cfg),
            ResearchNotRelevantReasonsGroup::decl(&cfg),
            ResearchFeedbackQuery::decl(&cfg),
            ResearchFeedbackData::decl(&cfg),
        ];
        let mut out = String::from(
            "// Generated from crates/autobahn-server/src/web/app.rs by ts-rs. Do not edit.\n\
             // Regenerate: UPDATE_TS_BINDINGS=1 cargo test -p autobahn-server --lib ts_bindings\n",
        );
        for d in decls {
            out.push_str("\nexport ");
            out.push_str(&d);
            out.push('\n');
        }
        out
    }

    const BINDINGS: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../web/src/lib/types/api.ts"
    );

    /// The page JSON shapes and the app's TypeScript types come from one
    /// place: this test fails when `web/src/lib/types/api.ts` is not what
    /// ts-rs generates from the structs above.
    #[test]
    fn ts_bindings_are_current() {
        let want = bindings();
        if std::env::var_os("UPDATE_TS_BINDINGS").is_some() {
            std::fs::write(BINDINGS, &want).unwrap();
            return;
        }
        let have = std::fs::read_to_string(BINDINGS).unwrap_or_default();
        assert!(
            have == want,
            "{BINDINGS} is stale. Regenerate it with \
             `UPDATE_TS_BINDINGS=1 cargo test -p autobahn-server --lib ts_bindings`.\n\
             want:\n{want}\nhave:\n{have}"
        );
    }

    #[test]
    fn the_shell_escapes_the_data_and_fills_the_marker() {
        let data = InboxData {
            questions: vec![],
            waiting: vec![],
            needs_conversion: 0,
            items: vec![InboxItem {
                reference: "WEB-1".into(),
                project: "WEB".into(),
                title: "</script><script>alert(1)</script> & co".into(),
                creator: "a/b".into(),
                created: "2026-12-10 00:00".into(),
                created_age: "1 d ago".into(),
                updated_at: "2026-12-10T00:00:00Z".into(),
                research_flag: false,
                excerpt: String::new(),
            }],
            flags: vec![],
            notifications: vec![],
            leads: vec![],
            alerts: vec![],
            auth: None,
        };
        let Html(body) = shell("inbox.html", &data, false).unwrap();
        assert!(!body.contains(DATA_MARKER), "{body}");
        assert!(!body.contains("</script><script>alert"), "{body}");
        assert!(body.contains("\\u003c/script\\u003e"), "{body}");
        assert!(body.contains("\\u0026 co"), "{body}");
        assert_eq!(body.matches("id=\"autobahn-data\"").count(), 1);
        assert!(!body.contains("id=\"autobahn-ui\""), "{body}");

        let Html(with_research) = shell("inbox.html", &data, true).unwrap();
        assert!(
            with_research.contains(
                "<script type=\"application/json\" id=\"autobahn-ui\">{\"research\":true}</script>"
            ),
            "{with_research}"
        );
    }

    #[test]
    fn a_page_the_build_lacks_is_an_error() {
        assert!(shell("nope.html", &(), false).is_err());
    }

    #[test]
    fn content_types_by_extension() {
        assert_eq!(
            content_type("assets/a-1.js"),
            "text/javascript; charset=utf-8"
        );
        assert_eq!(content_type("assets/a-1.css"), "text/css; charset=utf-8");
        assert_eq!(content_type("assets/x"), "application/octet-stream");
    }
}
