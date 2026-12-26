//! The progress pages of `researcher serve`: `/` (also `/days`) and
//! `/day/<date>`. Server-side HTML from the read-only database, with no
//! JavaScript. [`route`] also answers `/papers`, which [`crate::papers`]
//! renders.
//!
//! `/` has the judge's activity, totals of papers and flags for the last 7
//! and 30 days and all time, two calendar heatmaps (papers per day and flags
//! per day, drawn as SVG from [`crate::heatmap`]), and a table of every
//! strong and weak flag with its project and task, which the query string
//! sorts, filters and pages ([`DaysQuery`]). The filters change the table
//! only. `/day/<date>` lists every strong and weak flag of one day by
//! profile. The browser reloads a page every [`REFRESH_SECS`] seconds,
//! except `/` with a filter, sort or page parameter.
//!
//! A day is a UTC date of `papers.submitted` (the v1 posting time), the
//! same day `match judge` windows use. Its papers are those `match judge`
//! would judge: not deleted, with a title and an abstract. Judge progress
//! and verdicts count only judgements under each profile's current prompt
//! hash and the instance's model, so after a profile edit its pairs count
//! as not judged until the judge runs on them again. Profiles are read from
//! the profiles directory on every request.

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Datelike, Duration, NaiveDate, SecondsFormat, Utc};
use rusqlite::{ToSql, params, params_from_iter};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::db::Db;
use crate::harvest::DEFAULT_REFRESH_DAYS;
use crate::heatmap::{self, LEVELS, SIZE, STEP};
use crate::judge::{self, Prompt};
use crate::papers;
use crate::plan::{ANNOUNCE_DAYS, DayState, day_state};
use crate::post::{self, PostPlan};
use crate::profile;

/// Weeks the heatmaps cover when the request names no `weeks`.
pub const DEFAULT_WEEKS: i64 = 26;
/// The largest `weeks` honoured; a larger one is reduced to it.
pub const MAX_WEEKS: i64 = 156;
/// Rows of the flag table on one page.
pub const PAGE_ROWS: usize = 200;
/// The browser reloads a page after this many seconds.
pub const REFRESH_SECS: u32 = 30;
/// The "now" line counts verdicts stored in this many last minutes.
pub const RECENT_MINUTES: i64 = 10;

/// What the pages need beyond the database.
#[derive(Debug, Clone)]
pub struct Portal {
    /// Profiles directory, read on every request.
    pub profiles: PathBuf,
    /// The judge model whose verdicts the pages count. None: the pages
    /// answer 503 saying how to set it.
    pub model: Option<String>,
    /// The instance's `[autobahn] post_from`. None: `match post` is not
    /// set up, and the pages say so in place of a count of flags awaiting
    /// a task.
    pub post_from: Option<NaiveDate>,
    /// The instance's `[autobahn] url`. Task refs link to `<url>/t/<ref>`;
    /// None: they are plain text.
    pub autobahn_url: Option<String>,
}

/// A column of the flag table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Column {
    Project,
    Verdict,
    Title,
    Submitted,
    Task,
}

impl Column {
    pub(crate) const ALL: [Column; 5] = [
        Column::Project,
        Column::Verdict,
        Column::Title,
        Column::Submitted,
        Column::Task,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Column::Project => "project",
            Column::Verdict => "verdict",
            Column::Title => "title",
            Column::Submitted => "submitted",
            Column::Task => "task",
        }
    }

    /// The order of a first click on the column's header: newest first for
    /// submitted, else ascending.
    pub(crate) fn first_order(self) -> Order {
        match self {
            Column::Submitted => Order::Desc,
            _ => Order::Asc,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
    Asc,
    Desc,
}

impl Order {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Order::Asc => "asc",
            Order::Desc => "desc",
        }
    }

    fn flip(self) -> Order {
        match self {
            Order::Asc => Order::Desc,
            Order::Desc => Order::Asc,
        }
    }
}

/// The task filter: a flag with a task ref, one awaiting a task, or one
/// with neither.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskFilter {
    Posted,
    Awaiting,
    None,
}

impl TaskFilter {
    fn name(self) -> &'static str {
        match self {
            TaskFilter::Posted => "posted",
            TaskFilter::Awaiting => "awaiting",
            TaskFilter::None => "none",
        }
    }
}

/// The query of a `/` request. A parameter left out, or given empty (as a
/// form sends a select left at "any"), is None.
#[derive(Debug, Clone, PartialEq)]
pub struct DaysQuery {
    /// Weeks the heatmaps cover, ending at `until`.
    pub weeks: i64,
    /// Last day of the heatmaps and of the 7- and 30-day totals. None:
    /// today (UTC).
    pub until: Option<NaiveDate>,
    /// Whether `weeks` was given, so links keep it.
    pub weeks_given: bool,
    pub sort: Option<Column>,
    pub order: Option<Order>,
    /// A project key, or a profile name.
    pub project: Option<String>,
    /// `strong` or `weak`.
    pub verdict: Option<String>,
    pub task: Option<TaskFilter>,
    /// A case-insensitive substring of the title.
    pub q: Option<String>,
    /// From 1.
    pub page: Option<usize>,
}

impl Default for DaysQuery {
    fn default() -> Self {
        DaysQuery {
            weeks: DEFAULT_WEEKS,
            until: None,
            weeks_given: false,
            sort: None,
            order: None,
            project: None,
            verdict: None,
            task: None,
            q: None,
            page: None,
        }
    }
}

impl DaysQuery {
    /// Whether a filter, sort or page parameter is set: the page then does
    /// not reload itself.
    pub fn table_params(&self) -> bool {
        self.sort.is_some()
            || self.order.is_some()
            || self.project.is_some()
            || self.verdict.is_some()
            || self.task.is_some()
            || self.q.is_some()
            || self.page.is_some()
    }

    pub(crate) fn sort_column(&self) -> Column {
        self.sort.unwrap_or(Column::Submitted)
    }

    pub(crate) fn sort_order(&self) -> Order {
        self.order
            .unwrap_or_else(|| self.sort_column().first_order())
    }

    /// The link to `/` with these parameters, each set one once, in a fixed
    /// order. Not escaped for HTML.
    fn href(&self) -> String {
        let mut pairs: Vec<(&str, String)> = Vec::new();
        if self.weeks_given {
            pairs.push(("weeks", self.weeks.to_string()));
        }
        if let Some(d) = self.until {
            pairs.push(("until", d.to_string()));
        }
        if let Some(p) = &self.project {
            pairs.push(("project", p.clone()));
        }
        if let Some(v) = &self.verdict {
            pairs.push(("verdict", v.clone()));
        }
        if let Some(t) = self.task {
            pairs.push(("task", t.name().to_string()));
        }
        if let Some(q) = &self.q {
            pairs.push(("q", q.clone()));
        }
        if let Some(s) = self.sort {
            pairs.push(("sort", s.name().to_string()));
        }
        if let Some(o) = self.order {
            pairs.push(("order", o.name().to_string()));
        }
        if let Some(p) = self.page {
            pairs.push(("page", p.to_string()));
        }
        if pairs.is_empty() {
            return "/".to_string();
        }
        let q: Vec<String> = pairs
            .iter()
            .map(|(k, v)| format!("{k}={}", encode(v)))
            .collect();
        format!("/?{}", q.join("&"))
    }
}

/// Parse the query string of a `/` request.
pub fn parse_days_query(query: &str) -> Result<DaysQuery> {
    let mut q = DaysQuery::default();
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
            "q" => q.q = set.map(str::to_string),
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
            _ => bail!("unknown parameter {k:?}"),
        }
    }
    q.weeks = q.weeks.min(MAX_WEEKS);
    Ok(q)
}

/// Decode one name or value of a query string as a form sends it: `+` is
/// a space and `%XX` a byte, and the bytes must be UTF-8. Each `%` must be
/// followed by exactly two ASCII hex digits, and a decoded NUL byte is
/// rejected: both answer 400.
pub(crate) fn decode(s: &str) -> Result<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' => {
                let hex = b
                    .get(i + 1..i + 3)
                    .filter(|h| h.len() == 2 && h.iter().all(u8::is_ascii_hexdigit))
                    .with_context(|| format!("bad percent-encoding in {s:?}"))?;
                // The filter above makes `hex` two ASCII hex digits, so
                // `from_utf8` cannot fail and neither can the radix parse.
                let byte = u8::from_str_radix(std::str::from_utf8(hex).expect("ASCII"), 16)
                    .expect("two hex digits");
                if byte == 0 {
                    bail!("NUL byte in {s:?}");
                }
                out.push(byte);
                i += 2;
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8(out).with_context(|| format!("not UTF-8 after decoding: {s:?}"))
}

/// Percent-encode `s` for a query value or a path segment: everything but
/// ASCII letters, digits and `-._~`.
pub(crate) fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// A `YYYY-MM-DD` date in years [`MIN_YEAR`] to [`MAX_YEAR`]. chrono's
/// `%Y` also takes a sign and more digits, and arithmetic on dates near
/// its limits panics, so the year is bounded here.
pub(crate) fn parse_day(s: &str) -> Result<NaiveDate> {
    let d = NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .ok()
        .with_context(|| format!("not a date (YYYY-MM-DD): {s:?}"))?;
    if !(MIN_YEAR..=MAX_YEAR).contains(&d.year()) {
        return Err(OutOfRange).with_context(|| format!("{s:?}"));
    }
    Ok(d)
}

/// A page to send: status and HTML body.
pub struct Page {
    pub status: u16,
    pub html: String,
}

/// Whether `path` belongs to the standalone HTML portal (`/`, `/days`,
/// `/day/<date>`, or `/papers`).
pub(crate) fn is_portal_path(path: &str) -> bool {
    path == "/" || path == "/days" || path == "/papers" || path.starts_with("/day/")
}

/// An HTML error page response with the given status and message.
pub(crate) fn error_page_response(status: u16, msg: &str) -> Page {
    Page {
        status,
        html: error_page(status, msg),
    }
}

/// The SQLite error code of the first `rusqlite::Error::SqliteFailure` in `err`.
pub(crate) fn sqlite_error_code(err: &anyhow::Error) -> Option<rusqlite::ErrorCode> {
    for cause in err.chain() {
        if let Some(rusqlite::Error::SqliteFailure(ffi, _)) =
            cause.downcast_ref::<rusqlite::Error>()
        {
            return Some(ffi.code);
        }
    }
    None
}

/// Answer a GET of `path` with `query`, or None if `path` is not one of
/// the pages.
pub fn route(db: &Db, portal: &Portal, path: &str, query: &str) -> Option<Page> {
    route_with_retry(db, portal, path, query).map(|(page, _)| page)
}

/// As [`route`], also reporting whether a `503` response is due to SQLite
/// contention (`Retry-After: 1`) rather than a missing model.
pub(crate) fn route_with_retry(
    db: &Db,
    portal: &Portal,
    path: &str,
    query: &str,
) -> Option<(Page, bool)> {
    let now = Utc::now();
    let result = if path == "/" || path == "/days" {
        parse_days_query(query)
            .map_err(|e| (400, e))
            .and_then(|q| days_page(db, portal, &q, now))
    } else if path == "/papers" {
        papers::parse_query(query)
            .map_err(|e| (400, e))
            .and_then(|q| papers::page(db, portal, &q).map_err(|e| (500, e)))
    } else {
        let day = path.strip_prefix("/day/")?;
        if !query.is_empty() {
            Err((400, anyhow::anyhow!("/day/<date> takes no parameters")))
        } else {
            parse_day(day)
                .map_err(|e| (400, e))
                .and_then(|d| day_page(db, portal, d, now).map_err(|e| (500, e)))
        }
    };
    Some(match result {
        Ok(html) => (Page { status: 200, html }, false),
        Err((status, e)) => {
            let mut busy = false;
            let status = if e.downcast_ref::<NoModel>().is_some() {
                503
            } else if e.downcast_ref::<OutOfRange>().is_some()
                || e.downcast_ref::<UnknownProject>().is_some()
            {
                400
            } else if sqlite_error_code(&e) == Some(rusqlite::ErrorCode::OperationInterrupted) {
                504
            } else if matches!(
                sqlite_error_code(&e),
                Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
            ) {
                busy = true;
                503
            } else {
                status
            };
            (
                Page {
                    status,
                    html: error_page(status, &format!("{e:#}")),
                },
                busy,
            )
        }
    })
}

#[derive(Debug, thiserror::Error)]
#[error(
    "no judge model: pass serve --model, set RESEARCHER_LLM_MODEL, or set [judge] model in \
     the instance's config.toml"
)]
pub(crate) struct NoModel;

#[derive(Debug, thiserror::Error)]
#[error("dates must be in years {MIN_YEAR} to {MAX_YEAR}")]
pub(crate) struct OutOfRange;

/// A request naming a project no profile has.
#[derive(Debug, thiserror::Error)]
#[error("project {0:?} is not the autobahn key or the name of any profile")]
pub(crate) struct UnknownProject(pub(crate) String);

/// The years a request may name.
const MIN_YEAR: i32 = 1000;
const MAX_YEAR: i32 = 9999;

/// One profile loaded from `profiles/*.toml` in a single pass.
#[derive(Debug, Clone)]
pub(crate) struct LoadedProfile {
    pub(crate) prompt: Prompt,
    pub(crate) title: String,
    /// The profile's configured `[autobahn]` key, or `None`.
    pub(crate) project: Option<String>,
}

/// Public summary of a visible profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProfileInfo {
    pub(crate) name: String,
    pub(crate) project: Option<String>,
    pub(crate) title: String,
}

/// What a page or API handler needs from the portal and the profiles directory.
pub(crate) struct PageContext<'a> {
    pub(crate) model: &'a str,
    pub(crate) profiles: Vec<LoadedProfile>,
    /// True when the request supplied at least one `exclude_projects` key.
    pub(crate) excluded_active: bool,
}

impl PageContext<'_> {
    pub(crate) fn profile_infos(&self) -> Vec<ProfileInfo> {
        self.profiles
            .iter()
            .map(|p| ProfileInfo {
                name: p.prompt.profile.clone(),
                project: p.project.clone(),
                title: p.title.clone(),
            })
            .collect()
    }

    pub(crate) fn projects_map(&self) -> BTreeMap<String, String> {
        self.profiles
            .iter()
            .filter_map(|p| {
                p.project
                    .as_ref()
                    .map(|k| (p.prompt.profile.clone(), k.clone()))
            })
            .collect()
    }
}

/// Load and check every `*.toml` profile in `dir` once, sorted by profile name.
pub(crate) fn load_profiles(dir: &Path) -> Result<Vec<LoadedProfile>> {
    let files = judge::toml_files(dir)?;
    let mut loaded = Vec::with_capacity(files.len());
    for path in &files {
        let p = profile::load(path).with_context(|| {
            format!(
                "loading profiles from {}; without --instance or --profiles, match commands \
                 read profiles/ in the current directory; name the profiles directory with \
                 --profiles or an instance's profiles key",
                dir.display()
            )
        })?;
        let errors = profile::check(&p, path.file_stem().and_then(|s| s.to_str()));
        if !errors.is_empty() {
            bail!(
                "{} fails profile check: {}",
                path.display(),
                errors.join("; ")
            );
        }
        let prompt = Prompt::new(&p);
        loaded.push(LoadedProfile {
            prompt,
            title: p.title,
            project: p.autobahn,
        });
    }
    if loaded.is_empty() {
        bail!("no profiles in {}", dir.display());
    }
    loaded.sort_by(|a, b| a.prompt.profile.cmp(&b.prompt.profile));
    Ok(loaded)
}

/// Parse a comma-separated `exclude_projects` value into uppercased keys.
pub(crate) fn parse_exclude_projects(raw: &str, out: &mut BTreeSet<String>) {
    for part in raw.split(',') {
        let key = part.trim();
        if !key.is_empty() {
            out.insert(key.to_ascii_uppercase());
        }
    }
}

/// Load all profiles on disk and drop any whose `[autobahn]` key matches
/// `exclude_projects` (case-insensitive).
pub(crate) fn visible_profiles(
    portal: &Portal,
    exclude_projects: &BTreeSet<String>,
) -> Result<Vec<LoadedProfile>> {
    let mut profiles = load_profiles(&portal.profiles)?;
    if !exclude_projects.is_empty() {
        profiles.retain(|p| {
            !p.project.as_deref().is_some_and(|key| {
                exclude_projects
                    .iter()
                    .any(|ex| ex.eq_ignore_ascii_case(key))
            })
        });
    }
    Ok(profiles)
}

pub(crate) fn context<'a>(
    portal: &'a Portal,
    exclude_projects: &BTreeSet<String>,
) -> Result<PageContext<'a>> {
    let model = portal.model.as_deref().ok_or(NoModel)?;
    let profiles = visible_profiles(portal, exclude_projects)?;
    Ok(PageContext {
        model,
        profiles,
        excluded_active: !exclude_projects.is_empty(),
    })
}

/// One strong or weak verdict, under a current prompt, with the paper and
/// its posting and digest state.
#[derive(Debug, Clone)]
struct Flag {
    day: NaiveDate,
    paper_id: String,
    title: String,
    profile: String,
    verdict: String,
    matches: Vec<String>,
    /// The mechanism sentence, or the reason for verdicts stored before it
    /// was asked for.
    summary: String,
    judged_at: String,
    task_ref: Option<String>,
}

/// Day of a stored `submitted` time.
fn day_of(submitted: &str) -> Result<NaiveDate> {
    parse_day(submitted.get(..10).unwrap_or(submitted))
}

/// Papers per day in [since, before) that `match judge` would judge, every
/// day in one query.
fn papers_per_day(db: &Db, since: &str, before: &str) -> Result<BTreeMap<NaiveDate, i64>> {
    let mut stmt = db.conn.prepare_cached(
        "SELECT substr(submitted, 1, 10), count(*) FROM papers
         WHERE submitted >= ?1 AND submitted < ?2 AND deleted = 0
           AND title IS NOT NULL AND abstract IS NOT NULL
         GROUP BY 1",
    )?;
    let rows = stmt.query_map(params![since, before], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
    })?;
    let mut out = BTreeMap::new();
    for row in rows {
        let (d, n) = row?;
        out.insert(parse_day(&d)?, n);
    }
    Ok(out)
}

/// Every row of `papers`, in any state. Counting only the papers `match
/// judge` would judge reads every row of the table (1 to 2.7 s on a copy
/// of a database of 1.08M papers); this reads an index (12 ms).
fn papers_stored(db: &Db) -> Result<i64> {
    Ok(db
        .conn
        .query_row("SELECT count(*) FROM papers", [], |r| r.get(0))?)
}

/// The current prompt hash of each loaded profile.
pub(crate) fn current_prompts(profiles: &[LoadedProfile]) -> HashMap<&str, &str> {
    profiles
        .iter()
        .map(|p| (p.prompt.profile.as_str(), p.prompt.hash.as_str()))
        .collect()
}

/// Pairs judged per day under the current prompts in [since, before). One
/// query for every profile, so each paper row is read once; verdicts under
/// other prompts or excluded profiles are dropped here.
fn judged_per_day(
    db: &Db,
    model: &str,
    profiles: &[LoadedProfile],
    since: &str,
    before: &str,
) -> Result<BTreeMap<NaiveDate, i64>> {
    if profiles.is_empty() {
        return Ok(BTreeMap::new());
    }
    let current = current_prompts(profiles);
    let mut stmt = db.conn.prepare_cached(
        "SELECT substr(p.submitted, 1, 10), j.profile, j.prompt, count(*)
         FROM papers p JOIN judgements j ON j.paper_id = p.id AND j.model = ?3
         WHERE p.submitted >= ?1 AND p.submitted < ?2 AND p.deleted = 0
           AND p.title IS NOT NULL AND p.abstract IS NOT NULL
         GROUP BY 1, 2, 3",
    )?;
    let rows = stmt.query_map(params![since, before, model], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
        ))
    })?;
    let mut out = BTreeMap::new();
    for row in rows {
        let (d, profile, prompt, n) = row?;
        if current.get(profile.as_str()) == Some(&prompt.as_str()) {
            *out.entry(parse_day(&d)?).or_default() += n;
        }
    }
    Ok(out)
}

/// Strong and weak flags under the current prompts of `profiles`, of papers
/// submitted in [since, before), or of every day when `range` is None.
fn flags(
    db: &Db,
    model: &str,
    profiles: &[LoadedProfile],
    range: Option<(&str, &str)>,
) -> Result<(Vec<Flag>, usize)> {
    if profiles.is_empty() {
        return Ok((Vec::new(), 0));
    }
    let current = current_prompts(profiles);
    // Every day: the judgements_flags index finds the flags, a few
    // thousand rows, and each looks up its paper. A day: the papers of
    // that day come first.
    let sql = format!(
        "SELECT p.submitted, p.id, coalesce(p.title, ''), j.profile, j.prompt, j.verdict,
                j.matches, coalesce(j.mechanism, j.reason), j.judged_at, x.task_ref
         FROM judgements j JOIN papers p ON p.id = j.paper_id
         LEFT JOIN posted x ON x.paper_id = j.paper_id AND x.profile = j.profile
         WHERE j.model = ?1 AND j.verdict IN ('strong', 'weak') AND p.deleted = 0
           AND p.title IS NOT NULL AND p.abstract IS NOT NULL AND p.submitted IS NOT NULL
           {}",
        if range.is_some() {
            "AND p.submitted >= ?2 AND p.submitted < ?3"
        } else {
            "AND ?2 IS NULL AND ?3 IS NULL"
        }
    );
    let mut stmt = db.conn.prepare_cached(&sql)?;
    let (since, before) = range.unzip();
    let rows = stmt.query_map(params![model, since, before], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, String>(6)?,
            r.get::<_, String>(7)?,
            r.get::<_, String>(8)?,
            r.get::<_, Option<String>>(9)?,
        ))
    })?;
    let mut out = Vec::new();
    let mut bad_matches = 0usize;
    let mut first_bad: Option<String> = None;
    for row in rows {
        let (
            submitted,
            paper_id,
            title,
            profile,
            prompt,
            verdict,
            matches,
            summary,
            judged_at,
            task_ref,
        ) = row?;
        if current.get(profile.as_str()) != Some(&prompt.as_str()) {
            continue;
        }
        // A row whose `matches` is not a JSON array of strings is skipped
        // and counted, so one bad row does not fail the whole page; the
        // count is logged as a warning.
        let matches = match serde_json::from_str::<Vec<String>>(&matches) {
            Ok(m) => m,
            Err(e) => {
                bad_matches += 1;
                if first_bad.is_none() {
                    first_bad = Some(format!("{paper_id} {profile}: {e}"));
                }
                continue;
            }
        };
        out.push(Flag {
            day: day_of(&submitted)?,
            paper_id,
            title,
            profile,
            verdict,
            matches,
            summary,
            judged_at,
            task_ref,
        });
    }
    if let Some(first) = first_bad {
        tracing::warn!(
            bad_matches,
            first,
            "judgement rows with unparseable matches skipped (paper, profile, error of the first)"
        );
    }
    Ok((out, bad_matches))
}

/// Highlight order: most matches first, then most recently judged, then
/// paper id and profile so the order is total.
fn highlight_order(a: &Flag, b: &Flag) -> Ordering {
    b.matches
        .len()
        .cmp(&a.matches.len())
        .then_with(|| b.judged_at.cmp(&a.judged_at))
        .then_with(|| a.paper_id.cmp(&b.paper_id))
        .then_with(|| a.profile.cmp(&b.profile))
}

/// Strong before weak.
fn strong_first(a: &Flag, b: &Flag) -> Ordering {
    (a.verdict != "strong").cmp(&(b.verdict != "strong"))
}

/// The harvest state of a submission day.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Harvest {
    /// No set has a harvest log (a database filled by pulls).
    NoLog,
    /// Datestamp days D+1 to D+[`ANNOUNCE_DAYS`] are final in every set
    /// that covers the day.
    Final,
    /// `final_days` of those days are final in the covering set with the
    /// fewest (0 when no set covers the day).
    Pending { final_days: i64 },
}

impl Harvest {
    pub(crate) fn state_name(self) -> &'static str {
        match self {
            Harvest::NoLog => "no_log",
            Harvest::Final => "final",
            Harvest::Pending { .. } => "pending",
        }
    }

    pub(crate) fn final_days(self) -> i64 {
        match self {
            Harvest::NoLog => 0,
            Harvest::Final => ANNOUNCE_DAYS,
            Harvest::Pending { final_days } => final_days,
        }
    }
}

/// The harvest log of one set: the datestamp days it has a row for, and
/// those of them that are final.
#[derive(Debug, Default)]
struct SetLog {
    logged: BTreeSet<NaiveDate>,
    finals: BTreeSet<NaiveDate>,
}

/// The harvest logs of the harvested sets that have at least one final
/// day, as `stats` counts them; a set harvested once and never refreshed
/// is left out. None when no set has a harvest log.
fn set_logs(db: &Db) -> Result<Option<Vec<SetLog>>> {
    let sets = db.harvested_sets()?;
    if sets.is_empty() {
        return Ok(None);
    }
    let mut out = Vec::new();
    for set in &sets {
        let mut log = SetLog::default();
        for r in db.harvests(set)? {
            if day_state(Some(&r), DEFAULT_REFRESH_DAYS) == DayState::Final {
                log.finals.insert(r.day);
            }
            log.logged.insert(r.day);
        }
        if !log.finals.is_empty() {
            out.push(log);
        }
    }
    Ok(Some(out))
}

/// A set covers submission day D when its log has a row for any of the
/// datestamp days D+1 to D+[`ANNOUNCE_DAYS`]; only covering sets decide
/// D's state. So a set fetched for a few days does not hold every other
/// day at pending.
fn harvest_state(logs: Option<&[SetLog]>, day: NaiveDate) -> Harvest {
    let Some(logs) = logs else {
        return Harvest::NoLog;
    };
    let announce: Vec<NaiveDate> = (1..=ANNOUNCE_DAYS)
        .filter_map(|k| day.checked_add_signed(Duration::days(k)))
        .collect();
    let mut least: Option<i64> = None;
    for log in logs {
        if !announce.iter().any(|d| log.logged.contains(d)) {
            continue;
        }
        let n = announce.iter().filter(|d| log.finals.contains(d)).count() as i64;
        least = Some(least.map_or(n, |l| l.min(n)));
    }
    match least {
        Some(n) if n == ANNOUNCE_DAYS => Harvest::Final,
        Some(n) => Harvest::Pending { final_days: n },
        None => Harvest::Pending { final_days: 0 },
    }
}

/// The judge's recent activity, from `judgements.judged_at`, any model.
/// When `scope_to_profiles` is true (because `exclude_projects` is active),
/// rows are restricted to `profiles` so hidden project activity does not leak.
struct Activity {
    recent: i64,
    latest: Option<String>,
}

fn activity(
    db: &Db,
    now: DateTime<Utc>,
    profiles: &[LoadedProfile],
    scope_to_profiles: bool,
) -> Result<Activity> {
    let since =
        (now - Duration::minutes(RECENT_MINUTES)).to_rfc3339_opts(SecondsFormat::Secs, true);
    if !scope_to_profiles {
        let (recent, latest) = db.conn.query_row(
            "SELECT count(*) FILTER (WHERE judged_at >= ?1), max(judged_at) FROM judgements",
            params![since],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        return Ok(Activity { recent, latest });
    }
    if profiles.is_empty() {
        return Ok(Activity {
            recent: 0,
            latest: None,
        });
    }
    let placeholders = (0..profiles.len())
        .map(|i| format!("?{}", i + 2))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT count(*) FILTER (WHERE judged_at >= ?1), max(judged_at)
         FROM judgements
         WHERE profile IN ({placeholders})"
    );
    let mut args: Vec<Box<dyn ToSql>> = Vec::with_capacity(profiles.len() + 1);
    args.push(Box::new(since));
    for p in profiles {
        args.push(Box::new(p.prompt.profile.clone()));
    }
    let (recent, latest) = db
        .conn
        .query_row(&sql, params_from_iter(args), |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(Activity { recent, latest })
}

/// Structured judge activity shared between the HTML header and `/api/v1/*`.
#[derive(Debug, Clone)]
pub(crate) struct ActivityData {
    pub(crate) recent_minutes: i64,
    pub(crate) recent_judged: i64,
    pub(crate) rate_per_min: f64,
    pub(crate) latest_judged_at: Option<String>,
    pub(crate) remaining_pairs_in_window: i64,
    pub(crate) eta_seconds: Option<i64>,
}

impl ActivityData {
    fn from_activity(a: Activity, remaining_pairs_in_window: i64) -> Self {
        let remaining = remaining_pairs_in_window.max(0);
        let rate_per_min = a.recent as f64 / RECENT_MINUTES as f64;
        let eta_seconds = (remaining > 0 && a.recent > 0)
            .then_some((remaining as f64 / rate_per_min * 60.0) as i64);
        Self {
            recent_minutes: RECENT_MINUTES,
            recent_judged: a.recent,
            rate_per_min,
            latest_judged_at: a.latest,
            remaining_pairs_in_window: remaining,
            eta_seconds,
        }
    }
}

/// Latest feedback row for a `(paper_id, profile)` pair: prefers the newest
/// non-`none` answer, falling back to the newest `none` row if only `none`
/// rows exist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FeedbackEntry {
    pub(crate) answer: String,
    pub(crate) source: String,
    pub(crate) reason: Option<String>,
    pub(crate) answered_at: String,
}

pub(crate) fn latest_feedback(
    db: &Db,
    pairs: &[(String, String)],
) -> Result<HashMap<(String, String), FeedbackEntry>> {
    if pairs.is_empty() {
        return Ok(HashMap::new());
    }
    let wanted: HashSet<(&str, &str)> = pairs
        .iter()
        .map(|(p, pr)| (p.as_str(), pr.as_str()))
        .collect();
    let mut paper_ids: Vec<&str> = pairs.iter().map(|(p, _)| p.as_str()).collect();
    paper_ids.sort_unstable();
    paper_ids.dedup();
    let mut out = HashMap::new();
    for chunk in paper_ids.chunks(500) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT paper_id, profile, answer, source, reason, answered_at
             FROM (
                 SELECT paper_id, profile, answer, source, reason, answered_at,
                        row_number() OVER (
                            PARTITION BY paper_id, profile
                            ORDER BY CASE WHEN answer <> 'none' THEN 0 ELSE 1 END,
                                     answered_at DESC,
                                     rowid DESC
                        ) AS rn
                 FROM feedback
                 WHERE paper_id IN ({placeholders})
             )
             WHERE rn = 1"
        );
        let mut stmt = db.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(chunk.iter().copied()), |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                FeedbackEntry {
                    answer: r.get(2)?,
                    source: r.get(3)?,
                    reason: r.get(4)?,
                    answered_at: r.get(5)?,
                },
            ))
        })?;
        for row in rows {
            let (paper_id, profile, entry) = row?;
            if wanted.contains(&(paper_id.as_str(), profile.as_str())) {
                out.insert((paper_id, profile), entry);
            }
        }
    }
    Ok(out)
}

/// `secs` as `45 s`, `7 min`, `3 h 05 min` or `2 d 4 h`.
fn span(secs: i64) -> String {
    let secs = secs.max(0);
    if secs < 120 {
        format!("{secs} s")
    } else if secs < 3600 {
        format!("{} min", secs / 60)
    } else if secs < 86_400 {
        format!("{} h {:02} min", secs / 3600, secs / 60 % 60)
    } else {
        format!("{} d {} h", secs / 86_400, secs / 3600 % 24)
    }
}

fn now_line(a: &Activity, left: i64, now: DateTime<Utc>) -> String {
    let rate = a.recent as f64 / RECENT_MINUTES as f64;
    let latest = match &a.latest {
        None => "no verdicts stored yet".to_string(),
        Some(t) => match DateTime::parse_from_rfc3339(t) {
            Ok(at) => format!(
                "latest verdict {} UTC ({} ago)",
                t.replace('T', " ").trim_end_matches('Z'),
                span((now - at.with_timezone(&Utc)).num_seconds())
            ),
            Err(_) => format!("latest verdict {t}"),
        },
    };
    let mut s = if a.recent > 0 {
        format!(
            "Judging: {} pairs in the last {RECENT_MINUTES} min ({rate:.1}/min); {latest}.",
            a.recent
        )
    } else {
        format!("Idle: no verdicts in the last {RECENT_MINUTES} min; {latest}.")
    };
    if left > 0 {
        let _ = write!(s, " {left} pairs in the shown weeks not judged");
        if rate > 0.0 {
            let _ = write!(
                s,
                ", about {} at this rate",
                span((left as f64 / rate * 60.0) as i64)
            );
        }
        s.push('.');
    }
    s
}

/// The task cell of a flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskCell<'a> {
    Ref(&'a str),
    Awaiting,
    Blank,
}

/// One row of the flag table.
struct Row<'a> {
    flag: &'a Flag,
    /// The profile's autobahn key, else the profile name.
    project: &'a str,
    task: TaskCell<'a>,
}

/// A task ref split for sorting: `PK-10` after `PK-9`.
fn ref_key(r: &str) -> (&str, u64, &str) {
    match r.rsplit_once('-') {
        Some((prefix, n)) => match n.parse() {
            Ok(n) => (prefix, n, r),
            Err(_) => (r, u64::MAX, r),
        },
        None => (r, u64::MAX, r),
    }
}

/// Refs first, in ref order, then flags awaiting a task, then the rest.
fn task_order(a: TaskCell, b: TaskCell) -> Ordering {
    let rank = |t: TaskCell| match t {
        TaskCell::Ref(_) => 0,
        TaskCell::Awaiting => 1,
        TaskCell::Blank => 2,
    };
    rank(a).cmp(&rank(b)).then_with(|| match (a, b) {
        (TaskCell::Ref(x), TaskCell::Ref(y)) => ref_key(x).cmp(&ref_key(y)),
        _ => Ordering::Equal,
    })
}

/// The default order: newest day first, strong before weak, then the
/// highlight order.
fn default_order(a: &Row, b: &Row) -> Ordering {
    b.flag
        .day
        .cmp(&a.flag.day)
        .then_with(|| strong_first(a.flag, b.flag))
        .then_with(|| highlight_order(a.flag, b.flag))
}

/// Sort `rows` by `column` in `order`; ties go to the default order.
fn sort_rows(rows: &mut [Row], column: Column, order: Order) {
    rows.sort_by(|a, b| {
        let primary = match column {
            Column::Project => a.project.cmp(b.project),
            Column::Verdict => strong_first(a.flag, b.flag),
            Column::Title => a
                .flag
                .title
                .to_lowercase()
                .cmp(&b.flag.title.to_lowercase()),
            Column::Submitted => a.flag.day.cmp(&b.flag.day),
            Column::Task => task_order(a.task, b.task),
        };
        let primary = match order {
            Order::Asc => primary,
            Order::Desc => primary.reverse(),
        };
        primary.then_with(|| default_order(a, b))
    });
}

/// Whether a row passes the request's filters.
fn keep(row: &Row, q: &DaysQuery, needle: Option<&str>) -> bool {
    if let Some(p) = &q.project
        && row.project != p
        && row.flag.profile != *p
    {
        return false;
    }
    if let Some(v) = &q.verdict
        && row.flag.verdict != *v
    {
        return false;
    }
    if let Some(t) = q.task {
        let ok = matches!(
            (t, row.task),
            (TaskFilter::Posted, TaskCell::Ref(_))
                | (TaskFilter::Awaiting, TaskCell::Awaiting)
                | (TaskFilter::None, TaskCell::Blank)
        );
        if !ok {
            return false;
        }
    }
    if let Some(n) = needle
        && !row.flag.title.to_lowercase().contains(n)
    {
        return false;
    }
    true
}

/// Task posting status of a flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TaskStatus {
    Posted,
    Awaiting,
    None,
}

impl TaskStatus {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            TaskStatus::Posted => "posted",
            TaskStatus::Awaiting => "awaiting",
            TaskStatus::None => "none",
        }
    }
}

/// One flag entry shared by the HTML pages and `/api/v1/overview` + `/api/v1/day/{date}`.
#[derive(Debug, Clone)]
pub(crate) struct FlagEntry {
    pub(crate) day: NaiveDate,
    pub(crate) paper_id: String,
    pub(crate) title: String,
    pub(crate) profile: String,
    /// The profile's configured `[autobahn]` key, or `None`.
    pub(crate) project: Option<String>,
    pub(crate) verdict: String,
    pub(crate) matches: Vec<String>,
    pub(crate) summary: String,
    pub(crate) judged_at: String,
    pub(crate) task_ref: Option<String>,
    pub(crate) task_status: TaskStatus,
    pub(crate) feedback: Option<FeedbackEntry>,
}

/// Counts of one totals window.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Totals {
    pub(crate) papers: i64,
    pub(crate) strong: i64,
    pub(crate) weak: i64,
    pub(crate) tasks: i64,
}

/// Per-day summary in the overview window and on `/api/v1/day/{date}`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DayRow {
    pub(crate) day: NaiveDate,
    pub(crate) papers: i64,
    pub(crate) judged_pairs: i64,
    pub(crate) expected_pairs: i64,
    pub(crate) strong: i64,
    pub(crate) weak: i64,
    pub(crate) harvest: Harvest,
}

/// Options for [`overview_data`].
#[derive(Debug, Clone)]
pub(crate) struct OverviewOptions {
    pub(crate) query: DaysQuery,
    pub(crate) page_size: usize,
    pub(crate) exclude_projects: BTreeSet<String>,
    pub(crate) include_feedback: bool,
}

/// One page of filtered, sorted flags.
#[derive(Debug, Clone)]
pub(crate) struct FlagPage {
    pub(crate) total_matching: usize,
    pub(crate) page: usize,
    pub(crate) page_size: usize,
    pub(crate) total_pages: usize,
    pub(crate) start: usize,
    pub(crate) sort: Column,
    pub(crate) order: Order,
    pub(crate) items: Vec<FlagEntry>,
}

/// Structured overview data consumed by both HTML `/` and `GET /api/v1/overview`.
#[derive(Debug, Clone)]
pub(crate) struct OverviewData {
    pub(crate) generated_at: DateTime<Utc>,
    pub(crate) model: String,
    pub(crate) profiles: Vec<ProfileInfo>,
    pub(crate) posting_enabled: bool,
    pub(crate) post_from: Option<NaiveDate>,
    pub(crate) posting_rule: String,
    pub(crate) activity: ActivityData,
    pub(crate) totals_7d: Totals,
    pub(crate) totals_30d: Totals,
    pub(crate) totals_all_time: Totals,
    pub(crate) window_from: NaiveDate,
    pub(crate) window_until: NaiveDate,
    pub(crate) window_weeks: i64,
    pub(crate) days: Vec<DayRow>,
    pub(crate) flags: FlagPage,
    /// Flags left out because their `matches` could not be read. Shown on
    /// the HTML page only; the JSON API leaves such rows out silently.
    pub(crate) skipped_flags: usize,
}

fn awaiting_for_context(
    db: &Db,
    portal: &Portal,
    ctx: &PageContext<'_>,
    today: NaiveDate,
) -> Result<BTreeSet<(String, String)>> {
    let Some(post_from) = portal.post_from else {
        return Ok(BTreeSet::new());
    };
    let projects = ctx.projects_map();
    if projects.is_empty() {
        return Ok(BTreeSet::new());
    }
    let plan = PostPlan {
        post_from,
        projects,
        prompts: ctx
            .profiles
            .iter()
            .map(|p| (p.prompt.profile.clone(), p.prompt.hash.clone()))
            .collect(),
        model: ctx.model.to_string(),
        skip_old: false,
        dry_run: true,
        // Read only: nothing is written.
        writes: crate::write::Target::Direct,
        deadline: None,
        ref_retry_for: post::REF_RETRY_FOR,
    };
    post::awaiting_task(db, &plan, today)
}

/// Query, filter, sort, and paginate all data for `/` and `/api/v1/overview`.
pub(crate) fn overview_data(
    db: &Db,
    portal: &Portal,
    opts: &OverviewOptions,
    now: DateTime<Utc>,
) -> std::result::Result<OverviewData, (u16, anyhow::Error)> {
    let fail = |e: anyhow::Error| (500, e);
    let q = &opts.query;
    let ctx = context(portal, &opts.exclude_projects).map_err(fail)?;
    if let Some(p) = &q.project
        && !ctx
            .profiles
            .iter()
            .any(|x| x.prompt.profile == *p || x.project.as_deref() == Some(p.as_str()))
    {
        return Err((400, UnknownProject(p.clone()).into()));
    }
    let until = q.until.unwrap_or_else(|| now.date_naive());
    let day_back = |n: i64| {
        until
            .checked_sub_signed(Duration::days(n))
            .ok_or(OutOfRange)
    };
    let from = day_back(q.weeks * 7 - 1).map_err(|e| (400, e.into()))?;
    let w7 = day_back(6).map_err(|e| (400, e.into()))?;
    let w30 = day_back(29).map_err(|e| (400, e.into()))?;
    let _ = until
        .checked_add_signed(Duration::days(1))
        .ok_or(OutOfRange)
        .map_err(|e| (400, e.into()))?;
    // '~' sorts after 'T' in RFC 3339 timestamps and stays valid even on 9999-12-31.
    let before = format!("{until}~");

    // One range covers the heatmaps and both totals windows.
    let first = from.min(w30).to_string();
    let papers = papers_per_day(db, &first, &before).map_err(fail)?;
    let stored = papers_stored(db).map_err(fail)?;
    let judged =
        judged_per_day(db, ctx.model, &ctx.profiles, &from.to_string(), &before).map_err(fail)?;
    let (all, skipped_flags) = flags(db, ctx.model, &ctx.profiles, None).map_err(fail)?;
    let awaiting = awaiting_for_context(db, portal, &ctx, now.date_naive()).map_err(fail)?;
    let logs = set_logs(db).map_err(fail)?;
    let act = activity(db, now, &ctx.profiles, ctx.excluded_active).map_err(fail)?;

    // Totals and per-day flag counts, from the one list of visible flags.
    let mut totals: [Totals; 3] = Default::default();
    let mut strong_by_day: BTreeMap<NaiveDate, i64> = BTreeMap::new();
    let mut weak_by_day: BTreeMap<NaiveDate, i64> = BTreeMap::new();
    let windows = [Some(w7), Some(w30), None];
    for f in &all {
        let strong = f.verdict == "strong";
        let by_day = if strong {
            &mut strong_by_day
        } else {
            &mut weak_by_day
        };
        *by_day.entry(f.day).or_default() += 1;
        for (t, start) in totals.iter_mut().zip(windows) {
            if start.is_some_and(|s| f.day < s) || (start.is_some() && f.day > until) {
                continue;
            }
            if strong {
                t.strong += 1;
            } else {
                t.weak += 1;
            }
            t.tasks += f.task_ref.is_some() as i64;
        }
    }
    for (d, n) in &papers {
        for (t, start) in totals.iter_mut().zip(windows) {
            if let Some(s) = start
                && *d >= s
                && *d <= until
            {
                t.papers += n;
            }
        }
    }
    totals[2].papers = stored;

    let profile_count = ctx.profiles.len() as i64;
    let mut days = Vec::new();
    let mut left = 0i64;
    for d in from.iter_days().take_while(|d| *d <= until) {
        let day_papers = papers.get(&d).copied().unwrap_or(0);
        let judged_pairs = judged.get(&d).copied().unwrap_or(0);
        let expected_pairs = day_papers * profile_count;
        left += expected_pairs - judged_pairs;
        days.push(DayRow {
            day: d,
            papers: day_papers,
            judged_pairs,
            expected_pairs,
            strong: strong_by_day.get(&d).copied().unwrap_or(0),
            weak: weak_by_day.get(&d).copied().unwrap_or(0),
            harvest: harvest_state(logs.as_deref(), d),
        });
    }

    let projects = ctx.projects_map();
    let mut rows: Vec<Row> = all
        .iter()
        .map(|f| Row {
            flag: f,
            project: projects
                .get(&f.profile)
                .map(String::as_str)
                .unwrap_or(f.profile.as_str()),
            task: match &f.task_ref {
                Some(r) => TaskCell::Ref(r),
                None if awaiting.contains(&(f.paper_id.clone(), f.profile.clone())) => {
                    TaskCell::Awaiting
                }
                None => TaskCell::Blank,
            },
        })
        .collect();
    let needle = q.q.as_deref().map(str::to_lowercase);
    rows.retain(|r| keep(r, q, needle.as_deref()));
    let sort = q.sort_column();
    let order = q.sort_order();
    sort_rows(&mut rows, sort, order);
    let page_size = opts.page_size.max(1);
    let total_matching = rows.len();
    let page = q.page.unwrap_or(1);
    let total_pages = total_matching.div_ceil(page_size).max(1);
    let start = (page - 1).saturating_mul(page_size).min(total_matching);
    let shown = &rows[start..(start + page_size).min(total_matching)];

    let fb_map = if opts.include_feedback {
        let pairs: Vec<(String, String)> = shown
            .iter()
            .map(|r| (r.flag.paper_id.clone(), r.flag.profile.clone()))
            .collect();
        latest_feedback(db, &pairs).map_err(fail)?
    } else {
        HashMap::new()
    };

    let items = shown
        .iter()
        .map(|r| {
            let f = r.flag;
            let task_status = match r.task {
                TaskCell::Ref(_) => TaskStatus::Posted,
                TaskCell::Awaiting => TaskStatus::Awaiting,
                TaskCell::Blank => TaskStatus::None,
            };
            let feedback = fb_map
                .get(&(f.paper_id.clone(), f.profile.clone()))
                .cloned();
            FlagEntry {
                day: f.day,
                paper_id: f.paper_id.clone(),
                title: f.title.clone(),
                profile: f.profile.clone(),
                project: projects.get(&f.profile).cloned(),
                verdict: f.verdict.clone(),
                matches: f.matches.clone(),
                summary: f.summary.clone(),
                judged_at: f.judged_at.clone(),
                task_ref: f.task_ref.clone(),
                task_status,
                feedback,
            }
        })
        .collect();

    Ok(OverviewData {
        generated_at: now,
        model: ctx.model.to_string(),
        profiles: ctx.profile_infos(),
        posting_enabled: portal.post_from.is_some(),
        post_from: portal.post_from,
        posting_rule: posting_rule(portal.post_from),
        activity: ActivityData::from_activity(act, left),
        totals_7d: totals[0],
        totals_30d: totals[1],
        totals_all_time: totals[2],
        window_from: from,
        window_until: until,
        window_weeks: q.weeks,
        days,
        flags: FlagPage {
            total_matching,
            page,
            page_size,
            total_pages,
            start,
            sort,
            order,
            items,
        },
        skipped_flags,
    })
}

fn days_page(
    db: &Db,
    portal: &Portal,
    q: &DaysQuery,
    now: DateTime<Utc>,
) -> std::result::Result<String, (u16, anyhow::Error)> {
    let opts = OverviewOptions {
        query: q.clone(),
        page_size: PAGE_ROWS,
        exclude_projects: BTreeSet::new(),
        include_feedback: false,
    };
    let data = overview_data(db, portal, &opts, now)?;
    let from = data.window_from;
    let until = data.window_until;
    let act = Activity {
        recent: data.activity.recent_judged,
        latest: data.activity.latest_judged_at.clone(),
    };
    let left = data.activity.remaining_pairs_in_window;

    let refresh = !q.table_params();
    let mut h = head("researcher: progress", refresh);
    let _ = write!(
        h,
        "<p><a href=\"/papers\">Papers</a></p>\n<h1>Progress</h1>\n<p class=now>{}</p>\n<p class=meta>Model {}; {} profiles. {}{}</p>\n",
        esc(&now_line(&act, left, now)),
        esc(&data.model),
        data.profiles.len(),
        esc(&data.posting_rule),
        if refresh {
            format!(" Reloads every {REFRESH_SECS} s.")
        } else {
            " Does not reload while the table is filtered, sorted or paged.".to_string()
        },
    );
    skipped_line(&mut h, data.skipped_flags);

    // Totals.
    h.push_str("<section class=volume>\n<h2>Volume</h2>\n<p class=totals>");
    let totals = [data.totals_7d, data.totals_30d, data.totals_all_time];
    for (i, (label, key)) in [
        ("Last 7 days", "7d"),
        ("last 30 days", "30d"),
        ("all time", "all"),
    ]
    .iter()
    .enumerate()
    {
        let t = &totals[i];
        let _ = write!(
            h,
            "{label}: <span class=papers-{key}>{}</span> papers{}, \
             <span class=flags-{key}>{}</span> flags (<span class=strong-{key}>{}</span> strong, \
             <span class=weak-{key}>{}</span> weak), <span class=tasks-{key}>{}</span> with a task{}",
            t.papers,
            if i == 2 { " stored (in any state)" } else { "" },
            t.strong + t.weak,
            t.strong,
            t.weak,
            t.tasks,
            if i < 2 { "; " } else { "." },
        );
    }
    let _ = writeln!(
        h,
        " <span class=meta>Days are v1 submission days (UTC); the 7 and 30 days end on \
         {until}. Papers in the 7 and 30 days and in the heatmap are those the judge \
         takes (not deleted, with a title and an abstract); all time counts every row \
         stored.</span></p>"
    );

    // Heatmaps.
    let by_day: BTreeMap<NaiveDate, DayRow> = data.days.iter().map(|d| (d.day, *d)).collect();
    let papers: BTreeMap<NaiveDate, i64> = data.days.iter().map(|d| (d.day, d.papers)).collect();
    let flags_by_day: BTreeMap<NaiveDate, i64> = data
        .days
        .iter()
        .map(|d| (d.day, d.strong + d.weak))
        .collect();
    let title_of = |d: NaiveDate| {
        let row = by_day.get(&d).copied();
        let (n, judged, expected, strong, weak, harvest) = match row {
            Some(r) => (
                r.papers,
                r.judged_pairs,
                r.expected_pairs,
                r.strong,
                r.weak,
                r.harvest,
            ),
            None => (0, 0, 0, 0, 0, Harvest::NoLog),
        };
        let harvest = match harvest {
            Harvest::NoLog => "no harvest log".to_string(),
            Harvest::Final => "harvest final".to_string(),
            Harvest::Pending { final_days } => {
                format!("harvest pending ({final_days} of {ANNOUNCE_DAYS} days final)")
            }
        };
        format!(
            "{d}: {n} papers; judged {judged} of {expected} pairs; {strong} strong, {weak} weak; {harvest}",
        )
    };
    h.push_str("<div class=heatmaps>\n");
    heatmap_svg(
        &mut h,
        "papers",
        "Papers per submission day",
        "papers",
        from,
        until,
        &papers,
        &title_of,
    );
    heatmap_svg(
        &mut h,
        "flags",
        "Flags (strong and weak) per day",
        "flags",
        from,
        until,
        &flags_by_day,
        &title_of,
    );
    h.push_str("</div>\n</section>\n");

    // The flag table.
    let page = data.flags.page;
    let pages = data.flags.total_pages;
    let start = data.flags.start;
    let shown = &data.flags.items;

    let mut options: Vec<String> = data
        .profiles
        .iter()
        .map(|p| p.project.clone().unwrap_or_else(|| p.name.clone()))
        .collect();
    options.sort();
    options.dedup();
    if let Some(p) = &q.project
        && !options.contains(p)
    {
        options.push(p.clone());
    }
    flag_form(&mut h, q, &options);
    let _ = writeln!(
        h,
        "<p class=count><span class=matching>{}</span> flags match{}.</p>",
        data.flags.total_matching,
        if data.flags.total_matching == 0 {
            String::new()
        } else if shown.is_empty() {
            format!("; page {page} is past the last page, {pages}")
        } else {
            format!("; rows {} to {}", start + 1, start + shown.len())
        }
    );
    h.push_str("<table class=flags>\n<thead><tr>");
    for c in Column::ALL {
        let current = q.sort_column() == c;
        let order = if current {
            q.sort_order().flip()
        } else {
            c.first_order()
        };
        let link = DaysQuery {
            sort: Some(c),
            order: Some(order),
            page: None,
            ..q.clone()
        };
        let arrow = match (current, q.sort_order()) {
            (false, _) => "",
            (true, Order::Asc) => " ▲",
            (true, Order::Desc) => " ▼",
        };
        let _ = write!(
            h,
            "<th{}><a href=\"{}\">{}</a>{arrow}</th>",
            if current { " class=sorted" } else { "" },
            esc(&link.href()),
            c.name(),
        );
    }
    h.push_str("</tr></thead>\n<tbody>\n");
    let base = portal
        .autobahn_url
        .as_deref()
        .map(|u| u.trim_end_matches('/'));
    for f in shown {
        let task = match (&f.task_ref, f.task_status, base) {
            (Some(t), _, Some(base)) => format!(
                "<a class=task href=\"{}\">{}</a>",
                esc(&format!("{base}/t/{}", encode(t))),
                esc(t)
            ),
            (Some(t), _, None) => format!("<span class=task>{}</span>", esc(t)),
            (None, TaskStatus::Awaiting, _) => "<span class=awaiting>awaiting</span>".to_string(),
            (None, _, _) => String::new(),
        };
        let project_label = f.project.as_deref().unwrap_or(f.profile.as_str());
        let _ = writeln!(
            h,
            "<tr class=\"flag {verdict}\" data-paper=\"{id}\" data-profile=\"{profile}\">\
             <td>{project}</td><td>{verdict}</td>\
             <td><a href=\"https://arxiv.org/abs/{id}\">{title}</a></td>\
             <td>{day}</td><td>{task}</td></tr>",
            verdict = esc(&f.verdict),
            id = esc(&f.paper_id),
            profile = esc(&f.profile),
            project = esc(project_label),
            title = esc(&f.title),
            day = f.day,
        );
    }
    h.push_str("</tbody>\n</table>\n");
    if pages > 1 {
        h.push_str("<nav class=pages>");
        if page > 1 {
            let prev = DaysQuery {
                page: Some((page - 1).min(pages)),
                ..q.clone()
            };
            let _ = write!(
                h,
                "<a rel=prev href=\"{}\">Previous</a> ",
                esc(&prev.href())
            );
        }
        let _ = write!(h, "Page {page} of {pages}");
        if page < pages {
            let next = DaysQuery {
                page: Some(page + 1),
                ..q.clone()
            };
            let _ = write!(h, " <a rel=next href=\"{}\">Next</a>", esc(&next.href()));
        }
        h.push_str("</nav>\n");
    }
    h.push_str("</body>\n</html>\n");
    Ok(h)
}

/// The filter form of the flag table: a plain GET form. The heatmap range
/// and the sort ride along as hidden fields; a new filter starts at page 1.
fn flag_form(h: &mut String, q: &DaysQuery, projects: &[String]) {
    h.push_str("<h2>Flags</h2>\n<form class=filters method=get action=\"/\">\n");
    let hidden = |h: &mut String, name: &str, value: String| {
        let _ = writeln!(
            h,
            "<input type=hidden name={name} value=\"{}\">",
            esc(&value)
        );
    };
    if q.weeks_given {
        hidden(h, "weeks", q.weeks.to_string());
    }
    if let Some(d) = q.until {
        hidden(h, "until", d.to_string());
    }
    if let Some(s) = q.sort {
        hidden(h, "sort", s.name().to_string());
    }
    if let Some(o) = q.order {
        hidden(h, "order", o.name().to_string());
    }
    let select =
        |h: &mut String, label: &str, name: &str, options: &[&str], chosen: Option<&str>| {
            let _ = write!(
                h,
                "<label>{label} <select name={name}><option value=\"\">any</option>"
            );
            for o in options {
                let _ = write!(
                    h,
                    "<option{}>{}</option>",
                    if chosen == Some(*o) { " selected" } else { "" },
                    esc(o)
                );
            }
            h.push_str("</select></label>\n");
        };
    let projects: Vec<&str> = projects.iter().map(String::as_str).collect();
    select(h, "Project", "project", &projects, q.project.as_deref());
    select(
        h,
        "Verdict",
        "verdict",
        &["strong", "weak"],
        q.verdict.as_deref(),
    );
    select(
        h,
        "Task",
        "task",
        &["posted", "awaiting", "none"],
        q.task.map(TaskFilter::name),
    );
    let _ = writeln!(
        h,
        "<label>Title contains <input type=search name=q value=\"{}\"></label>\n\
         <button type=submit>Filter</button>",
        esc(q.q.as_deref().unwrap_or(""))
    );
    let clear = DaysQuery {
        weeks: q.weeks,
        weeks_given: q.weeks_given,
        until: q.until,
        ..DaysQuery::default()
    };
    let _ = writeln!(h, "<a href=\"{}\">Clear</a>\n</form>", esc(&clear.href()));
}

/// One calendar heatmap: an SVG with a square per day from `from` to `to`,
/// each linked to its `/day/` page with `title_of` the day as its tooltip,
/// and a line under it with the total and the busiest day.
#[allow(clippy::too_many_arguments)]
fn heatmap_svg(
    h: &mut String,
    metric: &str,
    heading: &str,
    unit: &str,
    from: NaiveDate,
    to: NaiveDate,
    values: &BTreeMap<NaiveDate, i64>,
    title_of: &dyn Fn(NaiveDate) -> String,
) {
    let g = heatmap::grid(from, to, values);
    let _ = write!(
        h,
        "<div class=heatmap data-metric={metric}>\n<h3>{}</h3>\n\
         <svg width={} height={} role=img aria-label=\"{}\">\n",
        esc(heading),
        g.width,
        g.height,
        esc(heading),
    );
    for l in g.weekdays.iter().chain(&g.months) {
        let _ = writeln!(h, "<text x={} y={}>{}</text>", l.x, l.y, l.text);
    }
    for c in &g.cells {
        let _ = writeln!(
            h,
            "<a href=\"/day/{d}\"><rect x={} y={} width={SIZE} height={SIZE} rx=2 class=l{} \
             data-day={d} data-value={}><title>{}</title></rect></a>",
            c.x,
            c.y,
            c.level,
            c.value,
            esc(&title_of(c.day)),
            d = c.day,
        );
    }
    let ly = g.legend.y;
    let _ = writeln!(
        h,
        "<text x={} y={}>Less</text>",
        g.legend.less_x,
        ly + SIZE - 1
    );
    for i in 0..LEVELS {
        let _ = writeln!(
            h,
            "<rect x={} y={ly} width={SIZE} height={SIZE} rx=2 class=l{i}></rect>",
            g.legend.squares_x + i * STEP
        );
    }
    let _ = writeln!(
        h,
        "<text x={} y={}>More</text>\n</svg>",
        g.legend.more_x,
        ly + SIZE - 1
    );
    let busiest = match g.busiest {
        Some(d) => format!(
            "; busiest day <a href=\"/day/{d}\" class=busiest>{d}</a> with \
             <span class=busiest-{metric}>{}</span>",
            g.max
        ),
        None => String::new(),
    };
    let _ = writeln!(
        h,
        "<p class=meta><span class=total-{metric}>{}</span> {unit} from {from} to {to}, on {} \
         days{busiest}.</p>\n</div>",
        g.total, g.active
    );
}
/// How the days page counts flags awaiting a task, for its header.
fn posting_rule(post_from: Option<NaiveDate>) -> String {
    match post_from {
        Some(d) => format!(
            "A flag awaits a task from {d} ([autobahn] post_from) on, when its profile \
             names an autobahn project, match post has not made its task yet, and no \
             digest dated before {d} reported it at its verdict or a stronger one. Before \
             {d} no flag awaits a task. A flag whose earlier attempt recorded no task stays \
             awaiting; once judged more than 7 days ago, the post timer (match post \
             --skip-old) leaves it and only a run without --skip-old, such as the daily \
             run, retries it."
        ),
        None => "Posting off: serve has no [autobahn] post_from (it comes from the instance's \
                 config.toml), so no flag awaits a task."
            .to_string(),
    }
}

/// Options for [`day_data`].
#[derive(Debug, Clone, Default)]
pub(crate) struct DayOptions {
    pub(crate) exclude_projects: BTreeSet<String>,
    pub(crate) include_details: bool,
}

/// One profile's flags on a single day.
#[derive(Debug, Clone)]
pub(crate) struct DayGroup {
    pub(crate) profile: String,
    /// The profile's configured `[autobahn]` key, or `None`.
    pub(crate) project: Option<String>,
    pub(crate) flags: Vec<FlagEntry>,
}

/// Structured day data consumed by both HTML `/day/<date>` and `GET /api/v1/day/{date}`.
#[derive(Debug, Clone)]
pub(crate) struct DayData {
    pub(crate) day: NaiveDate,
    pub(crate) model: String,
    pub(crate) profiles_count: usize,
    pub(crate) activity: ActivityData,
    pub(crate) day_summary: DayRow,
    pub(crate) groups: Vec<DayGroup>,
    /// As `OverviewData::skipped_flags`.
    pub(crate) skipped_flags: usize,
}

/// Query and group all flags for one submission day.
pub(crate) fn day_data(
    db: &Db,
    portal: &Portal,
    day: NaiveDate,
    opts: &DayOptions,
    now: DateTime<Utc>,
) -> Result<DayData> {
    let ctx = context(portal, &opts.exclude_projects)?;
    let _ = day
        .checked_add_signed(Duration::days(1))
        .ok_or(OutOfRange)?;
    let since = day.to_string();
    let before = format!("{day}~");
    let (mut all, skipped_flags) = flags(db, ctx.model, &ctx.profiles, Some((&since, &before)))?;
    all.sort_by(|a, b| {
        a.profile
            .cmp(&b.profile)
            .then_with(|| strong_first(a, b))
            .then_with(|| highlight_order(a, b))
    });
    let act = activity(db, now, &ctx.profiles, ctx.excluded_active)?;
    let strong = all.iter().filter(|f| f.verdict == "strong").count() as i64;
    let weak = all.len() as i64 - strong;
    let (day_summary, remaining, awaiting, fb_map) = if opts.include_details {
        let day_papers = papers_per_day(db, &since, &before)?
            .get(&day)
            .copied()
            .unwrap_or(0);
        let judged_pairs = judged_per_day(db, ctx.model, &ctx.profiles, &since, &before)?
            .get(&day)
            .copied()
            .unwrap_or(0);
        let expected_pairs = day_papers * ctx.profiles.len() as i64;
        let logs = set_logs(db)?;
        let harvest = harvest_state(logs.as_deref(), day);
        let awaiting = awaiting_for_context(db, portal, &ctx, now.date_naive())?;
        let pairs: Vec<(String, String)> = all
            .iter()
            .map(|f| (f.paper_id.clone(), f.profile.clone()))
            .collect();
        let fb = latest_feedback(db, &pairs)?;
        (
            DayRow {
                day,
                papers: day_papers,
                judged_pairs,
                expected_pairs,
                strong,
                weak,
                harvest,
            },
            expected_pairs - judged_pairs,
            awaiting,
            fb,
        )
    } else {
        (
            DayRow {
                day,
                papers: 0,
                judged_pairs: 0,
                expected_pairs: 0,
                strong,
                weak,
                harvest: Harvest::NoLog,
            },
            0,
            BTreeSet::new(),
            HashMap::new(),
        )
    };

    let projects = ctx.projects_map();
    let mut groups: Vec<DayGroup> = Vec::new();
    let mut i = 0;
    while i < all.len() {
        let profile = all[i].profile.clone();
        let project = projects.get(&profile).cloned();
        let mut group_flags = Vec::new();
        while i < all.len() && all[i].profile == profile {
            let f = &all[i];
            let task_status = match &f.task_ref {
                Some(_) => TaskStatus::Posted,
                None if awaiting.contains(&(f.paper_id.clone(), f.profile.clone())) => {
                    TaskStatus::Awaiting
                }
                None => TaskStatus::None,
            };
            let feedback = fb_map
                .get(&(f.paper_id.clone(), f.profile.clone()))
                .cloned();
            group_flags.push(FlagEntry {
                day: f.day,
                paper_id: f.paper_id.clone(),
                title: f.title.clone(),
                profile: f.profile.clone(),
                project: project.clone(),
                verdict: f.verdict.clone(),
                matches: f.matches.clone(),
                summary: f.summary.clone(),
                judged_at: f.judged_at.clone(),
                task_ref: f.task_ref.clone(),
                task_status,
                feedback,
            });
            i += 1;
        }
        groups.push(DayGroup {
            profile,
            project,
            flags: group_flags,
        });
    }

    Ok(DayData {
        day,
        model: ctx.model.to_string(),
        profiles_count: ctx.profiles.len(),
        activity: ActivityData::from_activity(act, remaining),
        day_summary,
        groups,
        skipped_flags,
    })
}

fn day_page(db: &Db, portal: &Portal, day: NaiveDate, now: DateTime<Utc>) -> Result<String> {
    let data = day_data(db, portal, day, &DayOptions::default(), now)?;
    let act = Activity {
        recent: data.activity.recent_judged,
        latest: data.activity.latest_judged_at.clone(),
    };
    let mut h = head(&format!("researcher: flags of {day}"), true);
    let _ = write!(
        h,
        "<p><a href=\"/\">All days</a></p>\n<h1>Flags of {day}</h1>\n<p class=now>{}</p>\n\
         <p class=meta>Model {}; strong and weak verdicts under the current prompts of {} \
         profiles, by profile; strong first, then most matches, then most recently \
         judged.</p>\n",
        esc(&now_line(&act, 0, now)),
        esc(&data.model),
        data.profiles_count,
    );
    skipped_line(&mut h, data.skipped_flags);
    if data.groups.is_empty() {
        h.push_str("<p>No strong or weak flags.</p>\n");
    }
    for group in &data.groups {
        let _ = write!(
            h,
            "<section class=profile data-profile=\"{0}\">\n<h2>{0}</h2>\n<ul>\n",
            esc(&group.profile)
        );
        for f in &group.flags {
            flag_item(&mut h, f);
        }
        h.push_str("</ul>\n</section>\n");
    }
    h.push_str("</body>\n</html>\n");
    Ok(h)
}

/// A line saying how many flags were left out of the page, when any were.
fn skipped_line(h: &mut String, n: usize) {
    if n > 0 {
        let _ = writeln!(
            h,
            "<p class=skipped>{n} {} left out: unreadable <code>matches</code></p>",
            if n == 1 { "flag" } else { "flags" }
        );
    }
}

fn flag_item(h: &mut String, f: &FlagEntry) {
    let task = match &f.task_ref {
        Some(t) => format!(" <span class=task>{}</span>", esc(t)),
        None => String::new(),
    };
    let matches = if f.matches.is_empty() {
        String::new()
    } else {
        format!(" <span class=meta>({})</span>", esc(&f.matches.join(", ")))
    };
    let _ = writeln!(
        h,
        "<li class=\"flag {verdict}\" data-paper=\"{id}\"><a href=\"https://arxiv.org/abs/{id}\">{title}</a> \
         <span class=meta>{verdict} for</span> <b>{profile}</b>{matches}{task}<br>\
         <span class=summary>{summary}</span></li>",
        verdict = esc(&f.verdict),
        id = esc(&f.paper_id),
        title = esc(&f.title),
        profile = esc(&f.profile),
        summary = esc(&f.summary),
    );
}

const STYLE: &str = "body{font-family:system-ui,sans-serif;margin:0 auto;max-width:60rem;\
padding:0 .75rem 2rem;line-height:1.4}h1{font-size:1.3rem}h2{font-size:1.05rem;margin:.2rem 0}\
h3{font-size:.95rem;margin:.4rem 0 .1rem}\
section{border-top:1px solid #ccc;padding:.5rem 0}p{margin:.25rem 0}.meta{color:#666;\
font-size:.9em;font-weight:normal}.now{background:#eef4ff;padding:.4rem}\
ul{padding-left:1.1rem}li{margin:.35rem 0}li.weak{opacity:.75}.summary{font-size:.9em}\
.task{font-family:monospace;background:#ffe;padding:0 .2rem}a{color:#14c}\
.heatmaps{display:flex;flex-wrap:wrap;gap:0 1.5rem}.heatmap{overflow-x:auto;max-width:100%}\
.heatmap svg text{font-size:9px;fill:#4a4a4a}.l0{fill:#e4e6ea}.l1{fill:#67a9cf}\
.l2{fill:#3690c0}.l3{fill:#02818a}.l4{fill:#014636}\
form.filters{margin:.4rem 0}form.filters label{margin-right:.6rem}\
table.flags{border-collapse:collapse;width:100%;font-size:.92em}\
table.flags th,table.flags td{text-align:left;padding:.2rem .4rem;border-bottom:1px solid #e5e5e5;\
vertical-align:top}table.flags th a{color:inherit}tr.weak td{color:#555}\
.awaiting{color:#a60}nav.pages{margin:.5rem 0}\
ul.papers{list-style:none;padding:0}ul.papers>li{border-top:1px solid #e5e5e5;padding:.4rem 0}\
ul.verdicts{margin:.2rem 0}ul.verdicts li{margin:.1rem 0}";

/// The head of a page, with a meta refresh when `refresh` is set.
pub(crate) fn head(title: &str, refresh: bool) -> String {
    format!(
        "<!doctype html>\n<html lang=en>\n<head>\n<meta charset=utf-8>\n\
         <meta name=viewport content=\"width=device-width, initial-scale=1\">\n\
         {}<title>{}</title>\n\
         <style>{STYLE}</style>\n</head>\n<body>\n",
        if refresh {
            format!("<meta http-equiv=refresh content=\"{REFRESH_SECS}\">\n")
        } else {
            String::new()
        },
        esc(title)
    )
}

fn error_page(status: u16, msg: &str) -> String {
    let mut h = head(&format!("researcher: error {status}"), false);
    let _ = write!(
        h,
        "<h1>Error {status}</h1>\n<p>{}</p>\n</body>\n</html>\n",
        esc(msg)
    );
    h
}

/// Escape text for HTML element content and quoted attribute values.
pub fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_markup() {
        assert_eq!(
            esc(r#"<b>"x" & 'y'</b>"#),
            "&lt;b&gt;&quot;x&quot; &amp; &#39;y&#39;&lt;/b&gt;"
        );
    }

    #[test]
    fn flag_item_escapes_every_field() {
        let m = "<x>";
        let f = FlagEntry {
            day: NaiveDate::from_ymd_opt(2026, 12, 1).unwrap(),
            paper_id: format!("id{m}"),
            title: format!("title{m}"),
            profile: format!("profile{m}"),
            project: None,
            verdict: format!("strong{m}"),
            matches: vec![format!("match{m}")],
            summary: format!("summary{m}"),
            judged_at: String::new(),
            task_ref: Some(format!("task{m}")),
            task_status: TaskStatus::Posted,
            feedback: None,
        };
        let mut h = String::new();
        flag_item(&mut h, &f);
        assert!(!h.contains(m), "{h}");
        for field in [
            "id", "title", "profile", "strong", "match", "summary", "task",
        ] {
            assert!(h.contains(&format!("{field}&lt;x&gt;")), "{field}: {h}");
        }
    }

    #[test]
    fn days_query() {
        assert_eq!(parse_days_query("").unwrap(), DaysQuery::default());
        let q = parse_days_query("weeks=1000&until=2026-12-01").unwrap();
        assert_eq!(q.weeks, MAX_WEEKS);
        assert_eq!(q.until, NaiveDate::from_ymd_opt(2026, 12, 1));
        assert!(!q.table_params());
        let q = parse_days_query(
            "sort=title&order=desc&project=CACHE&verdict=weak&task=awaiting&q=a+b%26c&page=3",
        )
        .unwrap();
        assert_eq!(q.sort, Some(Column::Title));
        assert_eq!(q.order, Some(Order::Desc));
        assert_eq!(q.project.as_deref(), Some("CACHE"));
        assert_eq!(q.verdict.as_deref(), Some("weak"));
        assert_eq!(q.task, Some(TaskFilter::Awaiting));
        assert_eq!(q.q.as_deref(), Some("a b&c"));
        assert_eq!(q.page, Some(3));
        assert!(q.table_params());
        // A form's empty selects are unset.
        let q = parse_days_query("project=&verdict=&task=&q=&sort=&order=&page=").unwrap();
        assert_eq!(q, DaysQuery::default());
        for bad in [
            "weeks=0",
            "until=yesterday",
            "x=1",
            "days=14",
            "sort=paper",
            "order=up",
            "verdict=none",
            "task=done",
            "page=0",
            "page=x",
            "q=%zz",
            "q=%ff",
            // A `%` needs exactly two ASCII hex digits after it, and a
            // decoded NUL is refused.
            "q=%+1",
            "q=%0",
            "q=%00",
            "q=%zz",
            "q=%g1",
            "q=%4",
            "q=%",
            "until=10000-01-01",
        ] {
            assert!(parse_days_query(bad).is_err(), "{bad}");
        }
        // The last day is accepted: the upper bound is `{until}~`.
        let q = parse_days_query("until=9999-12-31").unwrap();
        assert_eq!(q.until, NaiveDate::from_ymd_opt(9999, 12, 31));
    }

    #[test]
    fn decode_rejects_bad_percent_encoding_and_nul() {
        assert_eq!(decode("a%20b").unwrap(), "a b");
        assert_eq!(decode("%41+%42").unwrap(), "A B");
        for bad in ["%+1", "%0", "%zz", "%00", "%4", "%", "%g1"] {
            assert!(decode(bad).is_err(), "{bad}");
        }
        // Uppercase and lowercase hex digits are both fine, and any
        // non-NUL byte passes through as long as the result is UTF-8.
        assert_eq!(decode("%c3%a9%C3%A9").unwrap(), "\u{e9}\u{e9}");
    }

    /// A link carries every set parameter, encoded, and decodes to the same
    /// query.
    #[test]
    fn href_round_trips() {
        let q = parse_days_query(
            "weeks=4&until=2026-12-01&project=PK&verdict=strong&task=none&q=%3Cb%3E+%22x%22%26y&sort=task&order=asc&page=2",
        )
        .unwrap();
        let href = q.href();
        assert_eq!(
            href,
            "/?weeks=4&until=2026-12-01&project=PK&verdict=strong&task=none\
             &q=%3Cb%3E%20%22x%22%26y&sort=task&order=asc&page=2"
        );
        assert_eq!(parse_days_query(&href[2..]).unwrap(), q);
        assert_eq!(DaysQuery::default().href(), "/");
    }

    #[test]
    fn task_refs_sort_by_number() {
        let mut refs = vec!["PK-10", "AB-3", "PK-9", "PK-x"];
        refs.sort_by(|a, b| ref_key(a).cmp(&ref_key(b)));
        assert_eq!(refs, ["AB-3", "PK-9", "PK-10", "PK-x"]);
        assert_eq!(
            task_order(TaskCell::Awaiting, TaskCell::Ref("Z-1")),
            Ordering::Greater
        );
        assert_eq!(
            task_order(TaskCell::Awaiting, TaskCell::Blank),
            Ordering::Less
        );
    }

    #[test]
    fn harvest_needs_every_announce_day() {
        let d = |n| NaiveDate::from_ymd_opt(2026, 12, n).unwrap();
        let log = |logged: &[u32], finals: &[u32]| SetLog {
            logged: logged.iter().map(|n| d(*n)).collect(),
            finals: finals.iter().map(|n| d(*n)).collect(),
        };
        let cs = log(&[2, 3, 4, 5, 6, 7], &[2, 3, 4, 5, 7]);
        assert_eq!(harvest_state(Some(&[cs]), d(1)), Harvest::Final);
        let cs = log(&[2, 3, 4, 5, 6, 7], &[2, 3, 4, 5, 7]);
        assert_eq!(
            harvest_state(Some(&[cs]), d(2)),
            Harvest::Pending { final_days: 3 }
        );
        assert_eq!(harvest_state(None, d(1)), Harvest::NoLog);
        assert_eq!(
            harvest_state(Some(&[]), d(1)),
            Harvest::Pending { final_days: 0 }
        );
    }

    #[test]
    fn harvest_state_counts_only_covering_sets() {
        let d = |n| NaiveDate::from_ymd_opt(2026, 12, n).unwrap();
        let log = |days: &[u32]| SetLog {
            logged: days.iter().map(|n| d(*n)).collect(),
            finals: days.iter().map(|n| d(*n)).collect(),
        };
        // cs is final from the 2nd to the 9th; math was fetched for the
        // 20th only, so it covers the 16th to the 19th and nothing else.
        let logs = [log(&[2, 3, 4, 5, 6, 7, 8, 9]), log(&[20])];
        assert_eq!(harvest_state(Some(&logs), d(1)), Harvest::Final);
        assert_eq!(harvest_state(Some(&logs), d(5)), Harvest::Final);
        assert_eq!(
            harvest_state(Some(&logs), d(17)),
            Harvest::Pending { final_days: 1 }
        );
        assert_eq!(
            harvest_state(Some(&logs), d(12)),
            Harvest::Pending { final_days: 0 }
        );
    }

    /// What README.md states about a set that was fetched for a few days
    /// only: it covers the four days before that stretch and the stretch
    /// itself but its last day, and a covered day stays pending unless
    /// that set has that day's four announce days final too.
    #[test]
    fn harvest_state_of_a_one_off_set_reaches_beyond_its_own_days() {
        let d = |n| NaiveDate::from_ymd_opt(2026, 12, n).unwrap();
        let log = |days: &[u32]| SetLog {
            logged: days.iter().map(|n| d(*n)).collect(),
            finals: days.iter().map(|n| d(*n)).collect(),
        };
        // cs is fetched every day and has a final row for the whole month;
        // physics was fetched once, for the 20th to the 26th, so it covers
        // the 16th to the 25th.
        let month: Vec<u32> = (1..=31).collect();
        let one_off = [20u32, 21, 22, 23, 24, 25, 26];
        let logs = || [log(&month), log(&one_off)];
        // Not covered: the 15th waits on cs alone, the 26th has no row for
        // any of the 27th to the 30th.
        assert_eq!(harvest_state(Some(&logs()), d(15)), Harvest::Final);
        assert_eq!(harvest_state(Some(&logs()), d(26)), Harvest::Final);
        // Covered just before the stretch: only part of D+1 to D+4 was
        // fetched, so the day holds at pending.
        assert_eq!(
            harvest_state(Some(&logs()), d(16)),
            Harvest::Pending { final_days: 1 }
        );
        // Covered before the stretch: the 19th has the 20th to the 23rd,
        // all final, so it stays final; inside the stretch, the 25th has
        // the 26th only.
        assert_eq!(harvest_state(Some(&logs()), d(19)), Harvest::Final);
        assert_eq!(
            harvest_state(Some(&logs()), d(25)),
            Harvest::Pending { final_days: 1 }
        );
    }

    #[test]
    fn dates_out_of_range_are_rejected() {
        for s in [
            "+262142-12-31",
            "-262143-01-01",
            "0999-12-31",
            "+10000-01-01",
        ] {
            assert!(parse_day(s).is_err(), "{s}");
        }
        assert!(parse_day("9999-12-31").is_ok());
        assert!(parse_days_query("until=%2B262142-12-31").is_err());
    }

    #[test]
    fn spans() {
        assert_eq!(span(59), "59 s");
        assert_eq!(span(600), "10 min");
        assert_eq!(span(3 * 3600 + 300), "3 h 05 min");
        assert_eq!(span(2 * 86_400 + 4 * 3600), "2 d 4 h");
    }
}
