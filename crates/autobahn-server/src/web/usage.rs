//! Token spend and daily activity in the web UI (AB-158): the `/usage`
//! page (with the model scorecard, AB-543, the heatmaps and `?project=`,
//! AB-4426), the usage line of a project page, the heatmaps on the overview,
//! and the JSON endpoints beside them.
//!
//! Every figure comes from the service layer: `usage_in_period` (spend by
//! kind, by worker and model, and by task over a period), `usage_by_day`
//! (spend per day) and `activity_by_day` (events and completions per day).
//! Each page embeds its initial data in the shell (one request on load, and
//! the handler decides the status code); the overview `/` polls
//! `/overview.json` under `connect-src 'self'` (AB-177).

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Extension;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};

use super::{Hidden, Page, Ui, WebError, viewer};
use crate::error::Error;
use crate::model::Actor;
use crate::service::Service;
use crate::service::accounting::{COST_NOTE, SpendKind, UsageTotals, cmp_cost_desc};
use crate::service::scorecard::Scorecard;
use autobahn_types::lead::DAY_MS;

/// The period a page covers when the request gives none, the periods it
/// offers, and the longest it accepts.
const DEFAULT_DAYS: i64 = 30;
pub(super) const OFFERED_DAYS: [i64; 4] = [7, 30, 90, 365];
const MAX_DAYS: i64 = 365;
/// Days a heatmap covers, today included.
const HEATMAP_DAYS: i64 = 365;
/// Top tasks by spend on `/usage` (with or without `?project=`) and in
/// `/p/KEY/usage.json`.
const TOP_TASKS_ALL: usize = 20;
const TOP_TASKS_PROJECT: usize = 10;

/// What the usage figures do not count, stated in the method notes of
/// `/usage` and of the overview's heatmaps. The project page's usage line
/// links to `/usage`, which states it.
pub(super) const NOT_COVERED: &str = "Not counted: lead sessions before server 0.1.20, and lead \
    sessions that never called record_lead_usage; tokens and cost of attempts and reviews \
    recorded without usage (they count as records only); work done outside autobahn attempts, \
    reviews and lead sessions; projects hidden from the web UI.";

/// `v` as JSON with `<`, `>` and `&` written as `\u003c`, `\u003e` and `\u0026`.
/// serde_json writes those characters only inside strings, where
/// the escapes mean the same, so the text parses to the same value; with
/// them gone, a name or title cannot close a `<script>` element or start a
/// tag wherever the JSON ends up.
pub(super) fn safe_json<T: Serialize>(v: &T) -> String {
    serde_json::to_string(v)
        .expect("usage views serialize")
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
}

pub(super) fn json_response<T: Serialize>(v: &T) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        safe_json(v),
    )
        .into_response()
}

// ---- Period ---------------------------------------------------------------

/// A run of whole UTC days ending today.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct Period {
    pub days: i64,
    /// First and last day, `YYYY-MM-DD`.
    pub from: String,
    pub to: String,
}

fn day_string(day: i64) -> String {
    chrono::DateTime::from_timestamp_millis(day.saturating_mul(DAY_MS))
        .map(|t| t.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

impl Period {
    /// The last `days` UTC days at `now_ms`, today included. `days` is
    /// clamped to 1..=365; `None` is 30.
    pub fn ending(now_ms: i64, days: Option<i64>) -> Self {
        let days = days.unwrap_or(DEFAULT_DAYS).clamp(1, MAX_DAYS);
        let today = now_ms.div_euclid(DAY_MS);
        Period {
            days,
            from: day_string(today - (days - 1)),
            to: day_string(today),
        }
    }
}

/// One of the period links above a usage table.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct PeriodLink {
    pub days: i64,
    pub href: String,
    pub current: bool,
}

/// The offered periods as links to `path`, with `extra` (an already encoded
/// `name=value&` prefix, or empty) kept in each query.
pub(super) fn period_links(path: &str, extra: &str, current: i64) -> Vec<PeriodLink> {
    OFFERED_DAYS
        .iter()
        .map(|&d| PeriodLink {
            days: d,
            href: format!("{path}?{extra}days={d}"),
            current: d == current,
        })
        .collect()
}

/// Reads `?days=` leniently: an integer is kept (`Period::ending` clamps it
/// to 1..=365) and anything else, including an empty value or a number
/// too large for `i64`, becomes `None`, which means 30 days. A bad `days`
/// never makes a page answer 400.
pub(super) fn lenient_days<'de, D>(d: D) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<String>::deserialize(d)?;
    Ok(raw.and_then(|s| s.trim().parse::<i64>().ok()))
}

#[derive(Deserialize, Default)]
pub(super) struct DaysQuery {
    #[serde(default, deserialize_with = "lenient_days")]
    pub days: Option<i64>,
}

// ---- Views ----------------------------------------------------------------

/// Usage totals with their token sum, as the pages and the JSON show them.
#[derive(Debug, Clone, Default, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct Spend {
    #[serde(flatten)]
    pub totals: UsageTotals,
    /// Input, output, cache read and cache write tokens together.
    pub tokens: i64,
}

impl Spend {
    fn of(t: &UsageTotals) -> Self {
        Spend {
            tokens: t.tokens(),
            totals: t.clone(),
        }
    }

    fn add(&mut self, t: &UsageTotals) {
        self.totals.merge(t);
        self.tokens = self.totals.tokens();
    }
}

/// Spend by kind. `lead_unattributed` is part of `lead`.
#[derive(Debug, Clone, Default, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct Kinds {
    pub attempts: Spend,
    pub reviews: Spend,
    pub lead: Spend,
    pub lead_unattributed: Spend,
    pub total: Spend,
}

impl Kinds {
    fn add(&mut self, o: &Kinds) {
        self.attempts.add(&o.attempts.totals);
        self.reviews.add(&o.reviews.totals);
        self.lead.add(&o.lead.totals);
        self.lead_unattributed.add(&o.lead_unattributed.totals);
        self.total.add(&o.total.totals);
    }
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ProjectSpend {
    pub key: String,
    pub name: String,
    #[serde(flatten)]
    pub kinds: Kinds,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct ModelRow {
    pub kind: SpendKind,
    pub worker: Option<String>,
    pub model: Option<String>,
    #[serde(flatten)]
    pub spend: Spend,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct TaskRow {
    pub task: String,
    pub title: String,
    pub project: String,
    #[serde(flatten)]
    pub spend: Spend,
}

/// One day's spend, split by kind. Each cost is `None` when no record of that
/// kind on that day had a recorded cost.
#[derive(Debug, Clone, Default, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct DaySpend {
    pub day: String,
    pub attempts_cost_usd: Option<f64>,
    pub reviews_cost_usd: Option<f64>,
    pub lead_cost_usd: Option<f64>,
    pub cost_usd: Option<f64>,
    pub records: usize,
    pub with_cost: usize,
    pub tokens: i64,
}

fn add_opt_cost(acc: &mut Option<f64>, v: Option<f64>) {
    if let Some(c) = v {
        *acc = Some(acc.unwrap_or(0.0) + c);
    }
}

/// The usage figures for a set of projects over a period: the JSON of
/// `/usage.json` and of the usage part of `/p/KEY/usage.json`.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct Report {
    #[serde(flatten)]
    pub period: Period,
    /// Per project, most spend first; on a project page, the one project.
    pub projects: Vec<ProjectSpend>,
    /// Across `projects`.
    pub kinds: Kinds,
    pub by_model: Vec<ModelRow>,
    pub top_tasks: Vec<TaskRow>,
    /// Days with any usage, oldest first.
    pub daily: Vec<DaySpend>,
    pub note: &'static str,
    pub not_covered: &'static str,
}

/// A visible project, by current key and name.
pub(super) struct Visible {
    pub key: String,
    pub name: String,
}

/// Every project the UI shows, by key.
pub(super) async fn visible_projects(
    svc: &Service,
    v: &Actor,
    hidden: &Hidden,
) -> Result<Vec<Visible>, Error> {
    let mut out: Vec<Visible> = svc
        .list_projects(v, None, true)
        .await?
        .into_iter()
        .filter(|p| !hidden.has(&p.key))
        .map(|p| Visible {
            key: p.key,
            name: p.name,
        })
        .collect();
    out.sort_by(|a, b| a.key.cmp(&b.key));
    Ok(out)
}

/// The usage report for `projects` over `period`, with the `top` tasks.
pub(super) async fn report(
    svc: &Service,
    v: &Actor,
    projects: &[Visible],
    period: Period,
    top: usize,
) -> Result<Report, Error> {
    let mut kinds = Kinds::default();
    let mut rows = Vec::new();
    let mut models: BTreeMap<(SpendKind, Option<String>, Option<String>), Spend> = BTreeMap::new();
    let mut tasks = Vec::new();
    let mut daily: BTreeMap<String, DaySpend> = BTreeMap::new();
    for p in projects {
        let u = svc.usage_in_period(v, &p.key, Some(&period.from)).await?;
        let k = Kinds {
            attempts: Spend::of(&u.attempts),
            reviews: Spend::of(&u.reviews),
            lead: Spend::of(&u.lead.totals),
            lead_unattributed: Spend::of(&u.lead.unattributed),
            total: Spend::of(&u.total),
        };
        kinds.add(&k);
        rows.push(ProjectSpend {
            key: p.key.clone(),
            name: p.name.clone(),
            kinds: k,
        });
        for m in u.by_model {
            models
                .entry((m.kind, m.worker, m.model))
                .or_default()
                .add(&m.totals);
        }
        tasks.extend(u.tasks.into_iter().map(|t| TaskRow {
            spend: Spend::of(&t.total),
            task: t.task,
            title: t.title,
            project: p.key.clone(),
        }));
        let by_day = svc
            .usage_by_day(v, &p.key, Some(&period.from), Some(&period.to))
            .await?;
        for d in by_day.days {
            let e = daily.entry(d.day.clone()).or_insert_with(|| DaySpend {
                day: d.day.clone(),
                ..DaySpend::default()
            });
            add_opt_cost(&mut e.attempts_cost_usd, d.attempts.cost_usd);
            add_opt_cost(&mut e.reviews_cost_usd, d.reviews.cost_usd);
            add_opt_cost(&mut e.lead_cost_usd, d.lead.cost_usd);
            add_opt_cost(&mut e.cost_usd, d.total.cost_usd);
            e.records += d.total.records;
            e.with_cost += d.total.with_cost;
            e.tokens = e.tokens.saturating_add(d.total.tokens());
        }
    }
    rows.sort_by(|a, b| {
        cmp_cost_desc(a.kinds.total.totals.cost_usd, b.kinds.total.totals.cost_usd)
            .then(b.kinds.total.tokens.cmp(&a.kinds.total.tokens))
            .then_with(|| a.key.cmp(&b.key))
    });
    tasks.sort_by(|a, b| {
        cmp_cost_desc(a.spend.totals.cost_usd, b.spend.totals.cost_usd)
            .then(b.spend.tokens.cmp(&a.spend.tokens))
            .then_with(|| a.task.cmp(&b.task))
    });
    tasks.truncate(top);
    Ok(Report {
        period,
        projects: rows,
        kinds,
        by_model: models
            .into_iter()
            .map(|((kind, worker, model), spend)| ModelRow {
                kind,
                worker,
                model,
                spend,
            })
            .collect(),
        top_tasks: tasks,
        daily: daily.into_values().collect(),
        note: COST_NOTE,
        not_covered: NOT_COVERED,
    })
}

// ---- Heatmaps -------------------------------------------------------------

/// One day of the heatmaps. `cost_usd` is `None` when no record that day had a
/// recorded cost (`with_cost == 0`).
#[derive(Debug, Clone, Default, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct HeatDay {
    pub day: String,
    pub events: i64,
    pub completed: i64,
    pub cost_usd: Option<f64>,
    pub records: usize,
    pub with_cost: usize,
    pub tokens: i64,
}

/// The three heatmaps' data: events, completions and spend per UTC day,
/// summed over a set of projects. `days` lists only days with something.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct Heatmaps {
    pub from: String,
    pub to: String,
    pub days: Vec<HeatDay>,
    pub note: &'static str,
    pub not_covered: &'static str,
}

pub(super) async fn heatmaps(
    svc: &Service,
    v: &Actor,
    projects: &[Visible],
    now_ms: i64,
) -> Result<Heatmaps, Error> {
    let period = Period::ending(now_ms, Some(HEATMAP_DAYS));
    let mut days: BTreeMap<String, HeatDay> = BTreeMap::new();
    for p in projects {
        for a in svc.activity_by_day(v, &p.key, &period.from).await? {
            let d = days.entry(a.day.clone()).or_insert_with(|| HeatDay {
                day: a.day.clone(),
                ..HeatDay::default()
            });
            d.events += a.events;
            d.completed += a.completed;
        }
        let usage = svc
            .usage_by_day(v, &p.key, Some(&period.from), Some(&period.to))
            .await?;
        for u in usage.days {
            let d = days.entry(u.day.clone()).or_insert_with(|| HeatDay {
                day: u.day.clone(),
                ..HeatDay::default()
            });
            add_opt_cost(&mut d.cost_usd, u.total.cost_usd);
            d.records += u.total.records;
            d.with_cost += u.total.with_cost;
            d.tokens = d.tokens.saturating_add(u.total.tokens());
        }
    }
    Ok(Heatmaps {
        from: period.from,
        to: period.to,
        days: days.into_values().collect(),
        note: COST_NOTE,
        not_covered: NOT_COVERED,
    })
}

// ---- /usage ---------------------------------------------------------------

/// The query of `/usage` and `/usage.json`: the period, and `?project=` to
/// narrow the page to one project.
#[derive(Deserialize, Default)]
pub(super) struct UsageQuery {
    #[serde(default, deserialize_with = "lenient_days")]
    pub days: Option<i64>,
    pub project: Option<String>,
}

/// The `/usage` page's data and the JSON of `/usage.json`: the usage report,
/// the heatmaps and the model scorecard for the same projects, the report and
/// the scorecard over the period.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct UsageData {
    #[serde(flatten)]
    pub report: Report,
    pub heatmaps: Heatmaps,
    pub scorecard: Scorecard,
    /// `?project=` as shown: the project's current key, or the value as given
    /// when no visible project has it. `None` without `?project=`.
    pub project_filter: Option<String>,
    /// Set when `?project=` names no visible project; the page then lists no
    /// project.
    pub project_note: Option<String>,
    /// The page without `?project=`, keeping the period.
    pub project_clear_href: String,
    /// Every visible project's key, for the filter form's select.
    pub project_keys: Vec<String>,
    /// The offered periods, keeping a known `?project=`.
    pub period_links: Vec<PeriodLink>,
    /// This data as JSON, with the same query.
    pub json_href: String,
}

/// What `?project=` selects: every visible project, the one it names, or
/// none when it names no visible project.
pub(super) enum ProjectSel {
    All,
    One(Visible),
    Unknown(String),
}

pub(super) async fn project_sel(
    svc: &Service,
    v: &Actor,
    hidden: &Hidden,
    project: Option<&str>,
) -> Result<ProjectSel, Error> {
    let Some(given) = project.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(ProjectSel::All);
    };
    // `Hidden::project` resolves a former key to the project's current one,
    // and answers a hidden project as not found.
    match hidden.project(svc, v, given).await {
        Ok(p) => Ok(ProjectSel::One(Visible {
            key: p.key,
            name: p.name,
        })),
        Err(Error::NotFound(_) | Error::Invalid(_)) => Ok(ProjectSel::Unknown(given.to_string())),
        Err(e) => Err(e),
    }
}

async fn usage_data(
    svc: &Service,
    v: &Actor,
    hidden: &Hidden,
    q: &UsageQuery,
) -> Result<UsageData, Error> {
    let all = visible_projects(svc, v, hidden).await?;
    let project_keys: Vec<String> = all.iter().map(|p| p.key.clone()).collect();
    let (projects, project_filter, project_note, known) =
        match project_sel(svc, v, hidden, q.project.as_deref()).await? {
            ProjectSel::All => (all, None, None, None),
            ProjectSel::One(p) => {
                let key = p.key.clone();
                (vec![p], Some(key.clone()), None, Some(key))
            }
            ProjectSel::Unknown(given) => (
                Vec::new(),
                Some(given.clone()),
                Some(format!("no project with key {given:?}")),
                None,
            ),
        };
    let now = svc.clock().now();
    let period = Period::ending(now, q.days);
    let days = period.days;
    let keys: Vec<String> = projects.iter().map(|p| p.key.clone()).collect();
    let scorecard = svc
        .model_scorecard(v, Some(&keys), Some(&period.from))
        .await?;
    // A key passes `validate_key` (letters and digits), so it needs no
    // escaping in a query.
    let extra = known
        .as_ref()
        .map(|k| format!("project={k}&"))
        .unwrap_or_default();
    Ok(UsageData {
        report: report(svc, v, &projects, period, TOP_TASKS_ALL).await?,
        heatmaps: heatmaps(svc, v, &projects, now).await?,
        scorecard,
        project_filter,
        project_note,
        project_clear_href: format!("/usage?days={days}"),
        project_keys,
        period_links: period_links("/usage", &extra, days),
        json_href: format!("/usage.json?{extra}days={days}"),
    })
}

/// `/usage`: the report as the Svelte app's data.
pub(super) async fn usage_page(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    Query(q): Query<UsageQuery>,
) -> Page {
    let v = viewer();
    let hidden = Hidden::load(&svc, &v, &ui).await.map_err(|e| ui.fail(e))?;
    let data = usage_data(&svc, &v, &hidden, &q)
        .await
        .map_err(|e| ui.fail(e))?;
    super::app::shell("usage.html", &data, ui.research_enabled()).map_err(|e| ui.fail(e))
}

pub(super) async fn usage_json(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    Query(q): Query<UsageQuery>,
) -> Result<Response, WebError> {
    let v = viewer();
    let hidden = Hidden::load(&svc, &v, &ui).await.map_err(|e| ui.fail(e))?;
    Ok(json_response(
        &usage_data(&svc, &v, &hidden, &q)
            .await
            .map_err(|e| ui.fail(e))?,
    ))
}

/// `/heatmaps.json`: the overview's heatmaps, over every visible project.
pub(super) async fn heatmaps_json(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
) -> Result<Response, WebError> {
    let v = viewer();
    let hidden = Hidden::load(&svc, &v, &ui).await.map_err(|e| ui.fail(e))?;
    let projects = visible_projects(&svc, &v, &hidden)
        .await
        .map_err(|e| ui.fail(e))?;
    Ok(json_response(
        &heatmaps(&svc, &v, &projects, svc.clock().now())
            .await
            .map_err(|e| ui.fail(e))?,
    ))
}

// ---- /p/KEY ---------------------------------------------------------------

/// The project page's usage line: the project's spend over the period and
/// its records by kind, linking to `/usage?project=KEY` for the rest.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct UsageLine {
    pub days: i64,
    pub total: Spend,
    /// Worker attempts, reviews and lead windows recorded in the period.
    pub attempts: usize,
    pub reviews: usize,
    pub lead_windows: usize,
    /// `/usage?project=KEY&days=N`.
    pub href: String,
}

pub(super) async fn usage_line(
    svc: &Service,
    v: &Actor,
    key: &str,
    days: Option<i64>,
) -> Result<UsageLine, Error> {
    let period = Period::ending(svc.clock().now(), days);
    let u = svc.usage_in_period(v, key, Some(&period.from)).await?;
    Ok(UsageLine {
        days: period.days,
        total: Spend::of(&u.total),
        attempts: u.attempts.records,
        reviews: u.reviews.records,
        lead_windows: u.lead.totals.records,
        href: format!("/usage?project={key}&days={}", period.days),
    })
}

/// The usage figures of one project: the report and its heatmaps, the JSON of
/// `/p/KEY/usage.json`.
#[derive(Debug, Clone, Serialize)]
pub(super) struct ProjectUsageData {
    pub usage: Report,
    pub heatmaps: Heatmaps,
}

async fn project_usage_data(
    svc: &Service,
    v: &Actor,
    key: &str,
    name: &str,
    days: Option<i64>,
) -> Result<ProjectUsageData, Error> {
    let now = svc.clock().now();
    let one = [Visible {
        key: key.to_string(),
        name: name.to_string(),
    }];
    Ok(ProjectUsageData {
        usage: report(svc, v, &one, Period::ending(now, days), TOP_TASKS_PROJECT).await?,
        heatmaps: heatmaps(svc, v, &one, now).await?,
    })
}

/// `/p/KEY/usage.json`: one project's usage figures. The project page no
/// longer shows them; `/usage?project=KEY` does.
pub(super) async fn project_usage_json(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    Path(key): Path<String>,
    Query(q): Query<DaysQuery>,
) -> Result<Response, WebError> {
    let v = viewer();
    let hidden = Hidden::load(&svc, &v, &ui).await.map_err(|e| ui.fail(e))?;
    let p = hidden
        .project(&svc, &v, &key)
        .await
        .map_err(|e| ui.fail(e))?;
    Ok(json_response(
        &project_usage_data(&svc, &v, &p.key, &p.name, q.days)
            .await
            .map_err(|e| ui.fail(e))?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_period_ends_today_and_counts_today() {
        // 2026-12-10T12:00:00Z
        let now = 1_796_904_000_000;
        let p = Period::ending(now, None);
        assert_eq!(
            (p.days, p.from.as_str(), p.to.as_str()),
            (30, "2026-11-11", "2026-12-10")
        );
        let p = Period::ending(now, Some(1));
        assert_eq!(
            (p.from.as_str(), p.to.as_str()),
            ("2026-12-10", "2026-12-10")
        );
        assert_eq!(Period::ending(now, Some(0)).days, 1);
        assert_eq!(Period::ending(now, Some(10_000)).days, 365);
    }

    #[test]
    fn safe_json_escapes_markup_and_parses_to_the_same_value() {
        let v = serde_json::json!({"t": "</script><u>a & b</u>"});
        let s = safe_json(&v);
        assert!(
            !s.contains('<') && !s.contains('>') && !s.contains('&'),
            "{s}"
        );
        assert_eq!(serde_json::from_str::<serde_json::Value>(&s).unwrap(), v);
    }
}
