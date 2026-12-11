//! Token spend and daily activity in the web UI (AB-158): the `/usage`
//! page, the usage section of a project page, the heatmaps on the overview
//! and project pages, the JSON endpoints beside them, and the vendored
//! scripts that draw the charts.
//!
//! Every figure comes from the service layer: `usage_in_period` (spend by
//! kind, by worker and model, and by task over a period), `usage_by_day`
//! (spend per day) and `activity_by_day` (events and completions per day).
//! A page embeds the same JSON its endpoint serves in a `data-` attribute,
//! because the CSP has no `connect-src` and the script cannot fetch.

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
use crate::service::accounting::{COST_NOTE, SpendKind, UsageTotals};
use autobahn_types::lead::DAY_MS;

/// Chart.js, vendored: see `static/README.md` for its source, checksum and
/// how to update it.
pub const CHART_JS_PATH: &str = "/static/chart-4.6.3.umd.min.js";
const CHART_JS: &[u8] = include_bytes!("../../static/chart-4.6.3.umd.min.js");
/// autobahn's own chart script: the heatmaps, and the Chart.js setup. Its
/// path carries the server version, so a release that changes the script
/// changes the URL, and a year of caching is safe.
pub const CHARTS_JS_PATH: &str = concat!("/static/charts-", env!("CARGO_PKG_VERSION"), ".js");
const CHARTS_JS: &[u8] = include_bytes!("../../static/charts.js");

/// The period a page covers when the request gives none, the periods it
/// offers, and the longest it accepts.
const DEFAULT_DAYS: i64 = 30;
pub(super) const OFFERED_DAYS: [i64; 4] = [7, 30, 90, 365];
const MAX_DAYS: i64 = 365;
/// Days a heatmap covers, today included.
const HEATMAP_DAYS: i64 = 365;
/// Top tasks by spend on `/usage` and on a project page.
const TOP_TASKS_ALL: usize = 20;
const TOP_TASKS_PROJECT: usize = 10;

/// What the usage figures do not count, stated on every page that shows
/// them.
pub(super) const NOT_COVERED: &str = "Not counted: lead sessions before server 0.1.20, and lead \
    sessions that never called record_lead_usage; tokens and cost of attempts and reviews \
    recorded without usage (they count as records only); work done outside autobahn attempts, \
    reviews and lead sessions; projects hidden from the web UI.";

/// A JavaScript response for a vendored script.
async fn script(body: &'static [u8]) -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
        ],
        body,
    )
        .into_response()
}

pub(super) async fn chart_js() -> Response {
    script(CHART_JS).await
}

pub(super) async fn charts_js() -> Response {
    script(CHARTS_JS).await
}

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

    /// The notional cost to the cent.
    pub fn cost(&self) -> String {
        format!("{:.2}", self.totals.cost_usd)
    }

    /// Records with no usage.
    pub fn without_usage(&self) -> usize {
        self.totals.records - self.totals.with_usage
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

impl ModelRow {
    pub fn kind_label(&self) -> &'static str {
        kind_label(self.kind)
    }
}

fn kind_label(k: SpendKind) -> &'static str {
    match k {
        SpendKind::Attempt => "worker attempts",
        SpendKind::Review => "reviews",
        SpendKind::Lead => "lead sessions",
    }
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

/// One day's spend, split by kind.
#[derive(Debug, Clone, Default, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct DaySpend {
    pub day: String,
    pub attempts_cost_usd: f64,
    pub reviews_cost_usd: f64,
    pub lead_cost_usd: f64,
    pub cost_usd: f64,
    pub tokens: i64,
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
            e.attempts_cost_usd += d.attempts.cost_usd;
            e.reviews_cost_usd += d.reviews.cost_usd;
            e.lead_cost_usd += d.lead.cost_usd;
            e.cost_usd += d.total.cost_usd;
            e.tokens = e.tokens.saturating_add(d.total.tokens());
        }
    }
    rows.sort_by(|a, b| {
        b.kinds
            .total
            .totals
            .cost_usd
            .total_cmp(&a.kinds.total.totals.cost_usd)
            .then(b.kinds.total.tokens.cmp(&a.kinds.total.tokens))
            .then_with(|| a.key.cmp(&b.key))
    });
    tasks.sort_by(|a, b| {
        b.spend
            .totals
            .cost_usd
            .total_cmp(&a.spend.totals.cost_usd)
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

/// One row of the "by kind" table.
pub(super) struct KindRow {
    pub label: &'static str,
    pub spend: Spend,
}

impl Report {
    pub fn kind_rows(&self) -> Vec<KindRow> {
        let k = &self.kinds;
        vec![
            KindRow {
                label: "Worker attempts",
                spend: k.attempts.clone(),
            },
            KindRow {
                label: "Reviews",
                spend: k.reviews.clone(),
            },
            KindRow {
                label: "Lead sessions",
                spend: k.lead.clone(),
            },
            KindRow {
                label: "of which unattributed lead",
                spend: k.lead_unattributed.clone(),
            },
            KindRow {
                label: "Total",
                spend: k.total.clone(),
            },
        ]
    }
}

// ---- Heatmaps -------------------------------------------------------------

/// One day of the heatmaps.
#[derive(Debug, Clone, Default, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct HeatDay {
    pub day: String,
    pub events: i64,
    pub completed: i64,
    pub cost_usd: f64,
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
            d.cost_usd += u.total.cost_usd;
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

/// `/usage`: the report as the Svelte app's data.
pub(super) async fn usage_page(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    Query(q): Query<DaysQuery>,
) -> Page {
    let v = viewer();
    let hidden = Hidden::load(&svc, &v, &ui).await?;
    let projects = visible_projects(&svc, &v, &hidden).await?;
    let period = Period::ending(svc.clock().now(), q.days);
    let report = report(&svc, &v, &projects, period, TOP_TASKS_ALL).await?;
    Ok(super::app::shell("usage.html", &report)?)
}

pub(super) async fn usage_json(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    Query(q): Query<DaysQuery>,
) -> Result<Response, WebError> {
    let v = viewer();
    let hidden = Hidden::load(&svc, &v, &ui).await?;
    let projects = visible_projects(&svc, &v, &hidden).await?;
    let period = Period::ending(svc.clock().now(), q.days);
    Ok(json_response(
        &report(&svc, &v, &projects, period, TOP_TASKS_ALL).await?,
    ))
}

/// `/heatmaps.json`: the overview's heatmaps, over every visible project.
pub(super) async fn heatmaps_json(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
) -> Result<Response, WebError> {
    let v = viewer();
    let hidden = Hidden::load(&svc, &v, &ui).await?;
    let projects = visible_projects(&svc, &v, &hidden).await?;
    Ok(json_response(
        &heatmaps(&svc, &v, &projects, svc.clock().now()).await?,
    ))
}

/// A project page's usage section: the report for the one project and its
/// heatmaps.
#[derive(Debug, Clone, Serialize)]
pub(super) struct ProjectUsageData {
    pub usage: Report,
    pub heatmaps: Heatmaps,
}

pub(super) async fn project_usage_data(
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

/// `/p/KEY/usage.json`: the data of the project page's usage section.
pub(super) async fn project_usage_json(
    State(svc): State<Service>,
    Extension(ui): Extension<Arc<Ui>>,
    Path(key): Path<String>,
    Query(q): Query<DaysQuery>,
) -> Result<Response, WebError> {
    let v = viewer();
    let hidden = Hidden::load(&svc, &v, &ui).await?;
    let p = hidden.project(&svc, &v, &key).await?;
    Ok(json_response(
        &project_usage_data(&svc, &v, &p.key, &p.name, q.days).await?,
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
