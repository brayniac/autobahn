//! The stuck-state scan (AB-4879): a periodic pass over every active
//! project that looks for the shapes a state-machine bug leaves behind,
//! files each one it finds and clears it once the shape is gone. Design:
//! `docs/stuck-scan.md`.
//!
//! The scan reads tracker state only. Its one automatic response is to file:
//! a `stuck_findings` row per finding, one `stuck_found` event per project
//! per scan naming each finding's detector, and one `lead_alert`
//! notification per project for the findings not pushed yet. It never
//! changes a task, a lease, a group or a lead lease, and it writes no event
//! to a task: its events are on the project alone. The acting half
//! (stopping an inert session, relaunching) belongs to the client, which can
//! see its own sessions.
//!
//! Detectors, each with a threshold in minutes ([`StuckConfig`]). Whether a
//! subject matches depends only on the subject, and its `since` comes from
//! the subject alone; whether it may be filed now depends on leads, clients
//! and time (`LeadGate`):
//!
//! - `demand_unserved` (default 120): `lead_demand` says `needed` and its
//!   oldest reason is past the threshold (since: that reason's, a
//!   `ready_dispatch` one dated from its task's update; `demand_since`).
//!   Filed once no lead lease has been held for the threshold, while a
//!   capable client is alive; with none alive the no-lead alert
//!   (`check_lead_alerts`) files it.
//! - `ready_undemanded` (default 360): a ready task, not proposed, held by no
//!   one, in no running group and not labelled `needs-owner`, dated as
//!   `ready_aged` dates it, past the threshold, in a lead-enabled project.
//!   Filed while the project's demand (without the client's opt-ins) is
//!   empty and its lead lease is not held.
//! - `attempt_untouched` (default 720): a task's newest attempt past the
//!   threshold (since: its creation), with no review, in no running group,
//!   on a task that is not done, canceled or blocked and is held by no one,
//!   untouched past the job's own events. Filed once no lead lease has been
//!   held for the threshold, or the attempt is three thresholds old.
//! - `group_idle` (default 30): an `open` or `abandoning` attempt group with
//!   no running slot whose last activity (its creation or update, a slot
//!   claim, an event on its task) is past the threshold: the server's view
//!   of the client's `needs_lead`. Filed as `attempt_untouched` is.
//!
//! A detector that matches a subject but may not file it now keeps the
//! subject's open finding and raises none; a finding clears only when its
//! subject no longer matches, matches from a later since (then it is filed
//! anew; for `demand_unserved` the since must also be later than the
//! finding's filing), its detector is silenced, or leads are turned off
//! for the project.
//!
//! A detector can be silenced for one project (`stuck_silence`); a silenced
//! detector is not run for it and its open findings are cleared.

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::Serialize;
use serde_json::json;
use sqlx::SqliteConnection;

use super::clients::{capable_client_alive, check_text, system_actor};
use super::lead_demand::{DemandReason, LeadDemandQuery};
use super::leads::LeadStatus;
use super::projects::{ProjectRef, refuse_held_project_write};
use super::questions::NEEDS_OWNER_LABEL;
use super::{CLOSED_TASK_STATES, EventScope, Service, new_id, push_visible};
use crate::error::{Error, Result};
use crate::model::{Actor, ts};

/// The detectors, in the order the scan runs and reports them.
pub const STUCK_DETECTORS: [&str; 4] = [
    "demand_unserved",
    "ready_undemanded",
    "attempt_untouched",
    "group_idle",
];

/// Each detector's default threshold in minutes, in [`STUCK_DETECTORS`]
/// order. `docs/stuck-scan.md` gives the reason for each.
pub const DEFAULT_THRESHOLDS: [u32; 4] = [120, 360, 720, 30];

/// The default minutes between scans.
pub const DEFAULT_SCAN_MINUTES: u32 = 5;

/// The web page a stuck push links to: `/activity` lists the scan's
/// `stuck_found` events (they are catch_up kinds).
pub const STUCK_PUSH_URL: &str = "/activity";

/// Scans kept in `stuck_scans`.
const KEPT_SCANS: i64 = 100;

/// Longest silence reason.
const MAX_REASON_CHARS: usize = 500;

/// Findings a `stuck_found` or `stuck_cleared` event names by reference in
/// its `text`; the rest are counted.
const NAMED_IN_TEXT: usize = 10;

const MINUTE_MS: i64 = 60_000;

/// How long a claimed group slot's task must have been unheld before the
/// slot counts as dead for `group_idle`: 12 hours.
const DEAD_SLOT_MS: i64 = 12 * 60 * MINUTE_MS;

/// How many thresholds a matching subject waits for leads at most; see
/// [`LeadGate::may_raise`].
const LEAD_WAIT_CAP: i64 = 3;

/// The scan's thresholds, in minutes, by detector.
#[derive(Debug, Clone)]
pub struct StuckConfig {
    thresholds: BTreeMap<&'static str, u32>,
}

impl Default for StuckConfig {
    fn default() -> Self {
        Self {
            thresholds: STUCK_DETECTORS
                .into_iter()
                .zip(DEFAULT_THRESHOLDS)
                .collect(),
        }
    }
}

impl StuckConfig {
    /// The defaults with `overrides` (`detector=minutes` items) applied;
    /// an unknown detector or a threshold outside 1 to 43200 is refused.
    pub fn with_overrides(overrides: &[String]) -> Result<Self> {
        let mut c = Self::default();
        for o in overrides {
            let (name, minutes) = o.split_once('=').ok_or_else(|| {
                Error::Invalid(format!("stuck threshold {o:?} is not <detector>=<minutes>"))
            })?;
            let d = detector(name.trim())?;
            let m: u32 = minutes
                .trim()
                .parse()
                .ok()
                .filter(|m| (1..=43_200).contains(m))
                .ok_or_else(|| {
                    Error::Invalid(format!(
                        "stuck threshold for {d}: {minutes:?} is not 1 to 43200 minutes"
                    ))
                })?;
            c.thresholds.insert(d, m);
        }
        Ok(c)
    }

    /// The threshold of `detector`, in minutes.
    pub fn minutes(&self, detector: &str) -> u32 {
        self.thresholds.get(detector).copied().unwrap_or(60)
    }

    fn ms(&self, detector: &str) -> i64 {
        i64::from(self.minutes(detector)) * MINUTE_MS
    }
}

/// The detector named `name`, refused when unknown.
fn detector(name: &str) -> Result<&'static str> {
    STUCK_DETECTORS
        .into_iter()
        .find(|d| *d == name)
        .ok_or_else(|| {
            Error::Invalid(format!(
                "unknown stuck detector {name:?}; one of {}",
                STUCK_DETECTORS.join(", ")
            ))
        })
}

/// What one scan did.
#[derive(Debug, Default, Clone, Serialize, JsonSchema)]
pub struct StuckScan {
    /// Projects scanned.
    pub projects: i64,
    /// Findings open after the scan.
    pub open: i64,
    /// Findings the scan raised.
    pub raised: i64,
    /// Findings the scan cleared.
    pub cleared: i64,
    /// Projects whose detectors failed; the errors are in the log.
    pub failed: i64,
}

/// A finding, open or cleared.
#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct StuckFinding {
    pub id: String,
    pub project: String,
    /// One of demand_unserved, ready_undemanded, attempt_untouched,
    /// group_idle.
    pub detector: String,
    /// The task reference, if the finding is about a task.
    pub task: Option<String>,
    /// The attempt group's id, for group_idle.
    pub group: Option<String>,
    /// What was found, in words, as of the filing.
    pub text: String,
    /// When the stuck shape began.
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub since: i64,
    /// When a scan first saw it. A `demand_unserved` finding filed again
    /// quietly keeps the time of the filing the owner was told of.
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub found_at: i64,
    /// The last scan that still saw it.
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub seen_at: i64,
    /// True when it was filed without a push: by its project's first scan,
    /// or as the same stuck shape (detector, subject and since) seen again
    /// that was pushed or quiet then.
    pub quiet: bool,
    #[serde(serialize_with = "ts::ser_opt")]
    #[schemars(with = "Option<String>")]
    pub cleared_at: Option<i64>,
    /// resolved, silenced, lead_disabled or project_inactive.
    pub cleared_reason: Option<String>,
}

/// A detector silenced for a project.
#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct StuckSilence {
    pub project: String,
    pub detector: String,
    /// Who silenced it.
    pub by: String,
    pub reason: String,
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub at: i64,
}

/// The last scan. The counts over every project (projects, raised, cleared,
/// failed) are given to an admin only; `open` counts the open findings the
/// caller can see.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct StuckScanRecord {
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub started_at: i64,
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub finished_at: i64,
    pub open: i64,
    pub projects: Option<i64>,
    pub raised: Option<i64>,
    pub cleared: Option<i64>,
    pub failed: Option<i64>,
}

/// What `stuck_findings` returns.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct StuckReport {
    /// The last scan; none before the first.
    pub last_scan: Option<StuckScanRecord>,
    /// Open findings the caller can see, by project, detector and since.
    pub open: Vec<StuckFinding>,
    /// With include_cleared, the newest 50 cleared findings, newest first.
    pub cleared: Vec<StuckFinding>,
    /// Silenced detectors the caller can see, by project and detector.
    pub silenced: Vec<StuckSilence>,
}

/// One subject a detector matched in this scan.
struct Candidate {
    detector: &'static str,
    subject: String,
    task_id: Option<String>,
    /// The task's reference, or the group's or project's id: how an event
    /// names it.
    label: String,
    group_id: Option<String>,
    text: String,
    since: i64,
    /// Whether it is past its detector's threshold. One that is not is
    /// never filed; it only keeps an open finding. Only `demand_unserved`
    /// reports such a candidate: the oldest demand left can be younger than
    /// the threshold and still be demand the open finding told of.
    ripe: bool,
    /// Whether the scan may file it now. A candidate that may not keeps
    /// its open finding but raises none.
    may_raise: bool,
}

impl Candidate {
    /// Whether an open finding with `since`, filed at `found_at`, is of an
    /// older shape than this one. The oldest demand reason moves later as
    /// each one is served, so demand restarts only with a reason that began
    /// after the filing: the owner was told of the rest.
    fn restarts(&self, since: i64, found_at: i64) -> bool {
        if self.detector == "demand_unserved" {
            self.since > found_at
        } else {
            self.since > since
        }
    }
}

#[derive(sqlx::FromRow)]
struct ProjectRow {
    id: String,
    customer_id: String,
    key: String,
    lead_enabled: bool,
}

#[derive(sqlx::FromRow)]
struct ScanRow {
    started_at: i64,
    finished_at: i64,
    projects: i64,
    raised: i64,
    cleared: i64,
    failed: i64,
}

/// One finding a scan clears: (id, detector, label, reason).
type Clearing = (String, String, String, &'static str);

/// Minutes as "N min" up to two hours, then hours.
fn ago(ms: i64) -> String {
    let m = ms.max(0) / MINUTE_MS;
    if m < 120 {
        format!("{m} min")
    } else {
        format!("{} h", m / 60)
    }
}

/// `labels` joined, the first [`NAMED_IN_TEXT`] of them, with a count of
/// the rest.
fn named(labels: &[&str]) -> String {
    let mut s = labels
        .iter()
        .take(NAMED_IN_TEXT)
        .copied()
        .collect::<Vec<_>>()
        .join(", ");
    if labels.len() > NAMED_IN_TEXT {
        s.push_str(&format!(" and {} more", labels.len() - NAMED_IN_TEXT));
    }
    s
}

/// "2 ready_undemanded, 1 group_idle", in [`STUCK_DETECTORS`] order.
fn by_detector<'a>(detectors: impl Iterator<Item = &'a str>) -> String {
    let mut by: BTreeMap<usize, (&str, usize)> = BTreeMap::new();
    for d in detectors {
        let rank = STUCK_DETECTORS.iter().position(|x| *x == d).unwrap_or(9);
        by.entry(rank).or_insert((d, 0)).1 += 1;
    }
    by.values()
        .map(|(d, n)| format!("{n} {d}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// SQL over a task `t`: no live lease. `?2` is the current time.
const UNHELD: &str = "NOT (t.lease_actor_id IS NOT NULL AND t.lease_expires_at > ?2)";

const FINDING_SELECT: &str = "SELECT f.id, p.key AS project, f.detector, \
    CASE WHEN t.id IS NULL THEN NULL ELSE tp.key || '-' || t.number END AS task, \
    f.group_id AS \"group\", f.text, f.since, f.found_at, f.seen_at, f.quiet, \
    f.cleared_at, f.cleared_reason \
    FROM stuck_findings f JOIN projects p ON p.id = f.project_id \
    LEFT JOIN tasks t ON t.id = f.task_id LEFT JOIN projects tp ON tp.id = t.project_id \
    WHERE 1=1";

impl Service {
    /// Run every detector over every active project, file what is new,
    /// clear what is gone and record the scan. A project whose detectors
    /// fail is logged and counted in `failed`, and the scan goes on; the
    /// scan's row is written whatever the projects did.
    pub async fn stuck_scan(&self, cfg: &StuckConfig) -> Result<StuckScan> {
        let started = self.clock.now();
        let mut scan = StuckScan::default();
        let projects: Vec<ProjectRow> = sqlx::query_as(
            "SELECT id, customer_id, key, lead_enabled FROM projects \
             WHERE status = 'active' AND merged_into IS NULL ORDER BY key",
        )
        .fetch_all(&self.pool)
        .await?;
        match self.clear_inactive().await {
            Ok(n) => scan.cleared += n,
            Err(e) => {
                tracing::error!(error = %e, "stuck scan: clearing inactive projects' findings failed")
            }
        }
        for row in projects {
            scan.projects += 1;
            let p = ProjectRef {
                id: row.id,
                customer_id: row.customer_id,
                key: row.key,
            };
            match self.scan_project(cfg, &p, row.lead_enabled).await {
                Ok((raised, cleared)) => {
                    scan.raised += raised;
                    scan.cleared += cleared;
                }
                Err(e) => {
                    scan.failed += 1;
                    tracing::error!(project = %p.key, error = %e, "stuck scan of a project failed");
                }
            }
            self.notify_findings(&p).await;
        }
        scan.open =
            sqlx::query_scalar("SELECT COUNT(*) FROM stuck_findings WHERE cleared_at IS NULL")
                .fetch_one(&self.pool)
                .await?;
        let finished = self.clock.now();
        sqlx::query(
            "INSERT INTO stuck_scans (started_at, finished_at, projects, open, raised, cleared, \
             failed) VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(started)
        .bind(finished)
        .bind(scan.projects)
        .bind(scan.open)
        .bind(scan.raised)
        .bind(scan.cleared)
        .bind(scan.failed)
        .execute(&self.pool)
        .await?;
        sqlx::query("DELETE FROM stuck_scans WHERE id <= (SELECT MAX(id) FROM stuck_scans) - ?")
            .bind(KEPT_SCANS)
            .execute(&self.pool)
            .await?;
        Ok(scan)
    }

    /// Clear the open findings of projects no longer scanned (paused,
    /// archived, merged away), one transaction per project.
    async fn clear_inactive(&self) -> Result<i64> {
        let stale: Vec<(String, String, String, String, String)> = sqlx::query_as(
            "SELECT f.id, f.detector, f.subject, f.project_id, p.customer_id \
             FROM stuck_findings f JOIN projects p ON p.id = f.project_id \
             WHERE f.cleared_at IS NULL \
             AND NOT (p.status = 'active' AND p.merged_into IS NULL) ORDER BY f.project_id",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut by: BTreeMap<(String, String), Vec<Clearing>> = BTreeMap::new();
        for (id, d, subject, project_id, customer_id) in stale {
            by.entry((project_id, customer_id)).or_default().push((
                id,
                d,
                subject,
                "project_inactive",
            ));
        }
        let mut n = 0;
        for ((id, customer_id), clears) in by {
            let p = ProjectRef {
                id,
                customer_id,
                key: String::new(),
            };
            let mut tx = self.write_tx().await?;
            n += self.clear_findings(&mut tx, &p, &clears).await?;
            tx.commit().await?;
        }
        Ok(n)
    }

    /// One project's scan: run its detectors, then file, keep and clear in
    /// one write transaction. Returns (raised, cleared).
    async fn scan_project(
        &self,
        cfg: &StuckConfig,
        p: &ProjectRef,
        lead_enabled: bool,
    ) -> Result<(i64, i64)> {
        let silenced = silences(&self.pool, &p.id).await?;
        let on = |d: &str| !silenced.contains(d);
        let now = self.clock.now();
        let gate = LeadGate::new(&self.lead_lease(&system_actor(), &p.key, None).await?);
        let mut found: Vec<Candidate> = Vec::new();
        if lead_enabled && (on("demand_unserved") || on("ready_undemanded")) {
            self.lead_detectors(cfg, p, now, &gate, &on, &mut found)
                .await?;
        }
        if on("attempt_untouched") {
            let mut conn = self.pool.acquire().await?;
            attempt_untouched(&mut conn, cfg, p, now, &gate, &mut found).await?;
        }
        if on("group_idle") {
            let mut conn = self.pool.acquire().await?;
            group_idle(&mut conn, cfg, p, now, &gate, &mut found).await?;
        }

        let mut tx = self.write_tx().await?;
        // What the reads above saw may have changed before this
        // transaction began: a silence set (stuck_silence clears at once, so
        // a finding filed now would outlive it), a lead started or a task
        // claimed. These are read again here, where no other writer can
        // change them; the rest of what matched is not.
        let silenced: BTreeSet<String> = silenced
            .into_iter()
            .chain(silences(&mut *tx, &p.id).await?)
            .collect();
        let held = held_tasks(&mut tx, &found, now).await?;
        found.retain(|c| {
            !silenced.contains(c.detector) && !c.task_id.as_ref().is_some_and(|t| held.contains(t))
        });
        if lead_held(&mut tx, &p.id, now).await? {
            for c in &mut found {
                c.may_raise = false;
            }
        }
        // A project's first scan files what matches quietly, whatever may
        // be filed now.
        let first: bool = sqlx::query_scalar(
            "SELECT NOT EXISTS (SELECT 1 FROM stuck_scanned_projects WHERE project_id = ?)",
        )
        .bind(&p.id)
        .fetch_one(&mut *tx)
        .await?;
        let open: BTreeMap<(String, String), (String, i64, i64)> =
            sqlx::query_as::<_, (String, String, String, i64, i64)>(
                "SELECT detector, subject, id, since, found_at FROM stuck_findings \
                 WHERE project_id = ? AND cleared_at IS NULL",
            )
            .bind(&p.id)
            .fetch_all(&mut *tx)
            .await?
            .into_iter()
            .map(|(d, s, id, since, found_at)| ((d, s), (id, since, found_at)))
            .collect();
        let mut matched = BTreeSet::new();
        let mut seen_ids = Vec::new();
        let mut fresh: Vec<Candidate> = Vec::new();
        // Open findings whose subject now matches from a later start (every
        // demand reason the finding told of went, and one that began since
        // is left): the old shape is gone, so it clears, and the new one is
        // filed once it is past the threshold.
        let mut restarted: BTreeSet<(String, String)> = BTreeSet::new();
        for c in found {
            let key = (c.detector.to_string(), c.subject.clone());
            if !matched.insert(key.clone()) {
                continue;
            }
            match open.get(&key) {
                Some((id, since, found_at)) if !c.restarts(*since, *found_at) => {
                    seen_ids.push(id.clone());
                    continue;
                }
                Some(_) => {
                    restarted.insert(key);
                }
                None => {}
            }
            if c.ripe {
                fresh.push(c);
            }
        }
        if !seen_ids.is_empty() {
            sqlx::query(
                "UPDATE stuck_findings SET seen_at = ? \
                 WHERE id IN (SELECT value FROM json_each(?))",
            )
            .bind(now)
            .bind(serde_json::to_string(&seen_ids).expect("ids serialize"))
            .execute(&mut *tx)
            .await?;
        }
        let ids: BTreeMap<(String, String), String> = open
            .iter()
            .map(|(k, (id, _, _))| (k.clone(), id.clone()))
            .collect();
        let labels = self.finding_labels(&mut tx, &ids).await?;
        let mut clears: Vec<Clearing> = Vec::new();
        for (key, id) in &ids {
            if matched.contains(key) && !restarted.contains(key) {
                continue;
            }
            let reason = if silenced.contains(&key.0) {
                "silenced"
            } else if !lead_enabled && is_lead(&key.0) {
                "lead_disabled"
            } else {
                "resolved"
            };
            let label = labels.get(id).cloned().unwrap_or_else(|| key.1.clone());
            clears.push((id.clone(), key.0.clone(), label, reason));
        }
        let cleared = self.clear_findings(&mut tx, p, &clears).await?;
        let mut raised: Vec<(String, bool, Candidate)> = Vec::new();
        for c in fresh {
            if !(c.may_raise || first) {
                continue;
            }
            let id = new_id();
            let told = told_before(&mut tx, &c).await?;
            let quiet = first || told.is_some();
            // Demand told of before keeps that filing's time, so demand that
            // began between the two is still filed once it is the oldest. A
            // first scan covers everything there is.
            let found_at = match told {
                Some(at) if c.detector == "demand_unserved" && !first => at,
                _ => now,
            };
            sqlx::query(
                "INSERT INTO stuck_findings (id, project_id, detector, subject, task_id, \
                 group_id, text, since, found_at, seen_at, quiet) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&id)
            .bind(&p.id)
            .bind(c.detector)
            .bind(&c.subject)
            .bind(&c.task_id)
            .bind(&c.group_id)
            .bind(&c.text)
            .bind(c.since)
            .bind(found_at)
            .bind(now)
            .bind(quiet)
            .execute(&mut *tx)
            .await?;
            raised.push((id, quiet, c));
        }
        if !raised.is_empty() {
            let refs: Vec<&str> = raised.iter().map(|(_, _, c)| c.label.as_str()).collect();
            let text = match raised.as_slice() {
                [(_, _, c)] => format!("{}: {}", c.detector, c.text),
                _ => format!(
                    "{} ({}): {}",
                    raised.len(),
                    by_detector(raised.iter().map(|(_, _, c)| c.detector)),
                    named(&refs)
                ),
            };
            let findings: Vec<_> = raised
                .iter()
                .map(|(id, quiet, c)| {
                    json!({
                        "finding": id,
                        "detector": c.detector,
                        "subject": c.label,
                        "since": ts::fmt(c.since),
                        "quiet": quiet,
                    })
                })
                .collect();
            self.record(
                &mut tx,
                None,
                project_scope(p),
                "stuck_found",
                json!({
                    "action": "filed",
                    "count": raised.len(),
                    "text": text,
                    "findings": findings,
                }),
            )
            .await?;
        }
        if first {
            sqlx::query(
                "INSERT OR IGNORE INTO stuck_scanned_projects (project_id, first_at) VALUES (?, ?)",
            )
            .bind(&p.id)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok((raised.len() as i64, cleared))
    }

    /// Each open finding's label: its task's reference, else its group's or
    /// project's id.
    async fn finding_labels(
        &self,
        conn: &mut SqliteConnection,
        open: &BTreeMap<(String, String), String>,
    ) -> Result<BTreeMap<String, String>> {
        if open.is_empty() {
            return Ok(BTreeMap::new());
        }
        let ids: Vec<&String> = open.values().collect();
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT f.id, COALESCE(tp.key || '-' || t.number, f.group_id, f.subject) \
             FROM stuck_findings f LEFT JOIN tasks t ON t.id = f.task_id \
             LEFT JOIN projects tp ON tp.id = t.project_id \
             WHERE f.id IN (SELECT value FROM json_each(?))",
        )
        .bind(serde_json::to_string(&ids).expect("ids serialize"))
        .fetch_all(conn)
        .await?;
        Ok(rows.into_iter().collect())
    }

    /// `demand_unserved` and `ready_undemanded`: both read `lead_demand`.
    async fn lead_detectors(
        &self,
        cfg: &StuckConfig,
        p: &ProjectRef,
        now: i64,
        gate: &LeadGate,
        on: &impl Fn(&str) -> bool,
        found: &mut Vec<Candidate>,
    ) -> Result<()> {
        let sys = system_actor();
        let demand = self
            .lead_demand(&sys, &p.key, &LeadDemandQuery::default())
            .await?;
        let thr = cfg.ms("demand_unserved");
        if on("demand_unserved")
            && demand.needed
            && let Some(needed_since) = demand.oldest_since
        {
            let since = self.demand_since(p, &demand.reasons).await?;
            let since = since.unwrap_or(needed_since);
            let ripe = now - since >= thr;
            let alive = ripe && {
                let mut conn = self.pool.acquire().await?;
                capable_client_alive(&mut conn, p, now).await?
            };
            let first = &demand.reasons[0];
            let end = match gate.last_end {
                Some(at) => format!("the last lead ended at {}", ts::fmt(at)),
                None => "no lead has run".to_string(),
            };
            found.push(Candidate {
                detector: "demand_unserved",
                subject: p.id.clone(),
                task_id: None,
                label: p.key.clone(),
                group_id: None,
                // In lead_demand's own dates, which clients see.
                text: format!(
                    "{} has needed a lead since {} ({} at filing; {} reason(s), first {} {}) \
                     and no lead has served it while a capable client is alive; {end}",
                    p.key,
                    ts::fmt(needed_since),
                    ago(now - needed_since),
                    demand.reasons.len(),
                    first.kind,
                    first.task,
                ),
                since,
                ripe,
                // Filed once no lead has run for the threshold (a lead that
                // keeps ending and starting again is serving the demand),
                // and once clients have seen the demand for as long: a
                // handoff doc written outside a lead lease is fresh demand,
                // however old the task it names.
                may_raise: alive && gate.free_for(now, thr) && now - needed_since >= thr,
            });
        }
        if on("ready_undemanded") {
            let may_raise = !gate.held && demand.reasons.is_empty();
            let age = cfg.ms("ready_undemanded");
            // Dated as ready_aged dates a task (lead_demand.rs, AB-4157).
            let sql = format!(
                "SELECT id, task, at FROM \
                 (SELECT t.id, p.key || '-' || t.number AS task, MAX(t.updated_at, \
                     COALESCE((SELECT MAX(g.updated_at) FROM attempt_groups g \
                     WHERE g.task_id = t.id), 0)) AS at \
                 FROM tasks t JOIN projects p ON p.id = t.project_id \
                 WHERE t.project_id = ?1 AND t.state = 'ready' AND t.proposed = 0 \
                 AND {UNHELD} \
                 AND NOT EXISTS (SELECT 1 FROM task_labels l WHERE l.task_id = t.id \
                     AND l.label = '{NEEDS_OWNER_LABEL}') \
                 AND NOT EXISTS (SELECT 1 FROM attempt_groups g WHERE g.task_id = t.id \
                     AND g.state IN ('open', 'abandoning'))) \
                 WHERE at + ?3 <= ?2 ORDER BY at"
            );
            let rows: Vec<(String, String, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
                .bind(&p.id)
                .bind(now)
                .bind(age)
                .fetch_all(&self.pool)
                .await?;
            for (id, task, at) in rows {
                found.push(Candidate {
                    detector: "ready_undemanded",
                    subject: id.clone(),
                    task_id: Some(id),
                    label: task.clone(),
                    group_id: None,
                    text: format!(
                        "{task} has been ready and unheld since {} ({} at filing), and \
                         {} reported no lead demand: no lead handoff names it and nothing \
                         else needs a lead",
                        ts::fmt(at),
                        ago(now - at),
                        p.key
                    ),
                    since: at,
                    ripe: true,
                    may_raise,
                });
            }
        }
        Ok(())
    }

    /// The earliest since of `reasons`, with each `ready_dispatch` reason
    /// dated from its task's own update. `lead_demand` dates one from the
    /// handoff doc too, which every lead session writes anew, so its
    /// `oldest_since` moves with each lead; clients rely on that.
    async fn demand_since(&self, p: &ProjectRef, reasons: &[DemandReason]) -> Result<Option<i64>> {
        let numbers: Vec<i64> = reasons
            .iter()
            .filter(|r| r.kind == "ready_dispatch")
            .filter_map(|r| r.task.rsplit_once('-')?.1.parse().ok())
            .collect();
        let updated: BTreeMap<String, i64> = if numbers.is_empty() {
            BTreeMap::new()
        } else {
            sqlx::query_as::<_, (String, i64)>(
                "SELECT p.key || '-' || t.number, t.updated_at FROM tasks t \
                 JOIN projects p ON p.id = t.project_id \
                 WHERE t.project_id = ? AND t.number IN (SELECT value FROM json_each(?))",
            )
            .bind(&p.id)
            .bind(serde_json::to_string(&numbers).expect("numbers serialize"))
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .collect()
        };
        Ok(reasons
            .iter()
            .map(|r| match r.kind.as_str() {
                "ready_dispatch" => updated.get(&r.task).copied().unwrap_or(r.since),
                _ => r.since,
            })
            .min())
    }

    /// Clear `clears` in `p` inside `tx`, recording one `stuck_cleared`
    /// event on the project for them. Returns how many it cleared (one
    /// another writer cleared first is skipped).
    async fn clear_findings(
        &self,
        tx: &mut SqliteConnection,
        p: &ProjectRef,
        clears: &[Clearing],
    ) -> Result<i64> {
        let now = self.clock.now();
        let mut done = Vec::new();
        for (id, detector, label, reason) in clears {
            let n = sqlx::query(
                "UPDATE stuck_findings SET cleared_at = ?, cleared_reason = ? \
                 WHERE id = ? AND cleared_at IS NULL",
            )
            .bind(now)
            .bind(reason)
            .bind(id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if n > 0 {
                done.push((id, detector, label, reason));
            }
        }
        if done.is_empty() {
            return Ok(0);
        }
        let reasons: BTreeSet<&str> = done.iter().map(|c| *c.3).collect();
        let refs: Vec<&str> = done.iter().map(|c| c.2.as_str()).collect();
        let text = format!(
            "{} ({}), {}: {}",
            done.len(),
            by_detector(done.iter().map(|c| c.1.as_str())),
            reasons.into_iter().collect::<Vec<_>>().join(", "),
            named(&refs)
        );
        let findings: Vec<_> = done
            .iter()
            .map(|(id, d, label, reason)| {
                json!({ "finding": id, "detector": d, "subject": label, "reason": reason })
            })
            .collect();
        self.record(
            tx,
            None,
            project_scope(p),
            "stuck_cleared",
            json!({
                "action": "cleared",
                "count": done.len(),
                "text": text,
                "findings": findings,
            }),
        )
        .await?;
        Ok(done.len() as i64)
    }

    /// One `lead_alert` notification for `p`'s open findings that are not
    /// quiet and have none yet, linking to [`STUCK_PUSH_URL`]. It reads the
    /// table, not what this scan raised, so a push a failure lost is sent by
    /// the next scan. A failure is logged: the findings stay filed.
    async fn notify_findings(&self, p: &ProjectRef) {
        if let Err(e) = self.try_notify_findings(p).await {
            tracing::error!(project = %p.key, error = %e, "queueing a stuck notification failed");
        }
    }

    async fn try_notify_findings(&self, p: &ProjectRef) -> Result<()> {
        // One transaction: a push is queued only with the mark that says
        // which findings it carries, so a failed mark cannot push again.
        let mut tx = self.write_tx().await?;
        let rows: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT id, detector, text FROM stuck_findings WHERE project_id = ? \
             AND cleared_at IS NULL AND notification_id IS NULL AND quiet = 0 \
             ORDER BY found_at, id",
        )
        .bind(&p.id)
        .fetch_all(&mut *tx)
        .await?;
        let text = match rows.as_slice() {
            [] => return Ok(()),
            [(_, d, t)] => format!("stuck: {d}: {t}"),
            _ => format!(
                "stuck: {} new finding(s) in {}: {}; see stuck_findings",
                rows.len(),
                p.key,
                by_detector(rows.iter().map(|r| r.1.as_str()))
            ),
        };
        let n = self
            .queue_lead_alert_in(&mut tx, &p.key, None, &text, STUCK_PUSH_URL)
            .await?;
        let ids: Vec<&String> = rows.iter().map(|r| &r.0).collect();
        sqlx::query(
            "UPDATE stuck_findings SET notification_id = ? \
             WHERE id IN (SELECT value FROM json_each(?))",
        )
        .bind(&n)
        .bind(serde_json::to_string(&ids).expect("ids serialize"))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// The last scan, the open findings and the silences the caller can
    /// see, in one project or all.
    pub async fn stuck_report(
        &self,
        actor: &Actor,
        project: Option<&str>,
        include_cleared: bool,
    ) -> Result<StuckReport> {
        let p = match project {
            Some(k) => Some(self.resolve_project(actor, k).await?),
            None => None,
        };
        let row: Option<ScanRow> = sqlx::query_as(
            "SELECT started_at, finished_at, projects, raised, cleared, failed FROM stuck_scans \
             ORDER BY id DESC LIMIT 1",
        )
        .fetch_optional(&self.pool)
        .await?;
        let findings = |cleared: bool| {
            let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(FINDING_SELECT);
            push_visible(&mut qb, actor, "p.customer_id");
            qb.push(if cleared {
                " AND f.cleared_at IS NOT NULL"
            } else {
                " AND f.cleared_at IS NULL"
            });
            if let Some(p) = &p {
                qb.push(" AND f.project_id = ").push_bind(p.id.clone());
            }
            if cleared {
                qb.push(" ORDER BY f.cleared_at DESC, f.id DESC LIMIT 50");
            } else {
                qb.push(" ORDER BY p.key, f.detector, f.since, f.id");
            }
            qb
        };
        let mut qb = findings(false);
        let mut open: Vec<StuckFinding> = qb.build_query_as().fetch_all(&self.pool).await?;
        let rank = |d: &str| STUCK_DETECTORS.iter().position(|x| *x == d);
        open.sort_by(|a, b| {
            (&a.project, rank(&a.detector), a.since, &a.id).cmp(&(
                &b.project,
                rank(&b.detector),
                b.since,
                &b.id,
            ))
        });
        let last_scan = match row {
            None => None,
            Some(r) => {
                let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                    "SELECT COUNT(*) FROM stuck_findings f JOIN projects p \
                     ON p.id = f.project_id WHERE f.cleared_at IS NULL",
                );
                push_visible(&mut qb, actor, "p.customer_id");
                let visible_open: i64 = qb.build_query_scalar().fetch_one(&self.pool).await?;
                let all = actor.is_admin;
                Some(StuckScanRecord {
                    started_at: r.started_at,
                    finished_at: r.finished_at,
                    open: visible_open,
                    projects: all.then_some(r.projects),
                    raised: all.then_some(r.raised),
                    cleared: all.then_some(r.cleared),
                    failed: all.then_some(r.failed),
                })
            }
        };
        let cleared = if include_cleared {
            let mut qb = findings(true);
            qb.build_query_as().fetch_all(&self.pool).await?
        } else {
            Vec::new()
        };
        let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
            "SELECT p.key AS project, s.detector, an.display AS by, s.reason, \
             s.created_at AS at FROM stuck_silences s JOIN projects p ON p.id = s.project_id \
             JOIN actor_names an ON an.id = s.actor_id WHERE 1=1",
        );
        push_visible(&mut qb, actor, "p.customer_id");
        if let Some(p) = &p {
            qb.push(" AND s.project_id = ").push_bind(p.id.clone());
        }
        qb.push(" ORDER BY p.key, s.detector");
        let silenced = qb.build_query_as().fetch_all(&self.pool).await?;
        Ok(StuckReport {
            last_scan,
            open,
            cleared,
            silenced,
        })
    }

    /// [`Service::stuck_report`] over every project, for the server's own
    /// `stuck` command.
    pub async fn stuck_report_admin(
        &self,
        project: Option<&str>,
        include_cleared: bool,
    ) -> Result<StuckReport> {
        self.stuck_report(&system_actor(), project, include_cleared)
            .await
    }

    /// Silence `detector` for `project` (with a reason), or lift the
    /// silence. Silencing clears the detector's open findings there at once.
    pub async fn stuck_silence(
        &self,
        actor: &Actor,
        project: &str,
        name: &str,
        silenced: bool,
        reason: Option<&str>,
    ) -> Result<Vec<StuckSilence>> {
        actor.refuse_job_worker("stuck_silence")?;
        refuse_held_project_write(actor, "stuck_silence")?;
        let d = detector(name.trim())?;
        let p = self.resolve_project(actor, project).await?;
        let reason = if silenced {
            Some(check_text(
                "a silence reason",
                reason.unwrap_or_default(),
                MAX_REASON_CHARS,
            )?)
        } else {
            None
        };
        let mut tx = self.write_tx().await?;
        let changed = if let Some(reason) = &reason {
            sqlx::query(
                "INSERT INTO stuck_silences (project_id, detector, actor_id, reason, created_at) \
                 VALUES (?, ?, ?, ?, ?) ON CONFLICT (project_id, detector) DO UPDATE SET \
                 actor_id = excluded.actor_id, reason = excluded.reason, \
                 created_at = excluded.created_at",
            )
            .bind(&p.id)
            .bind(d)
            .bind(&actor.id)
            .bind(reason)
            .bind(self.clock.now())
            .execute(&mut *tx)
            .await?
            .rows_affected()
        } else {
            sqlx::query("DELETE FROM stuck_silences WHERE project_id = ? AND detector = ?")
                .bind(&p.id)
                .bind(d)
                .execute(&mut *tx)
                .await?
                .rows_affected()
        };
        if changed > 0 {
            let kind = if silenced {
                "stuck_silenced"
            } else {
                "stuck_unsilenced"
            };
            self.record(
                &mut tx,
                Some(actor),
                project_scope(&p),
                kind,
                json!({ "detector": d, "reason": reason }),
            )
            .await?;
        }
        if silenced {
            let open: BTreeMap<(String, String), String> =
                sqlx::query_as::<_, (String, String, String)>(
                    "SELECT detector, subject, id FROM stuck_findings \
                     WHERE project_id = ? AND detector = ? AND cleared_at IS NULL",
                )
                .bind(&p.id)
                .bind(d)
                .fetch_all(&mut *tx)
                .await?
                .into_iter()
                .map(|(d, s, id)| ((d, s), id))
                .collect();
            let labels = self.finding_labels(&mut tx, &open).await?;
            let clears: Vec<Clearing> = open
                .iter()
                .map(|((d, s), id)| {
                    let label = labels.get(id).cloned().unwrap_or_else(|| s.clone());
                    (id.clone(), d.clone(), label, "silenced")
                })
                .collect();
            self.clear_findings(&mut tx, &p, &clears).await?;
        }
        tx.commit().await?;
        Ok(self
            .stuck_report(actor, Some(&p.key), false)
            .await?
            .silenced)
    }
}

fn project_scope(p: &ProjectRef) -> EventScope<'_> {
    EventScope {
        customer_id: &p.customer_id,
        project_id: Some(&p.id),
        ..Default::default()
    }
}

/// The report as text, for `autobahn-server stuck`.
pub fn format_report(r: &StuckReport) -> String {
    let mut out = String::new();
    match &r.last_scan {
        Some(s) => {
            let n = |v: Option<i64>| v.map_or_else(|| "?".to_string(), |v| v.to_string());
            out.push_str(&format!(
                "last scan {} ({} projects): {} open, {} raised, {} cleared",
                ts::fmt(s.finished_at),
                n(s.projects),
                s.open,
                n(s.raised),
                n(s.cleared)
            ));
            if let Some(f) = s.failed.filter(|f| *f > 0) {
                out.push_str(&format!(", {f} project(s) failed (see the server log)"));
            }
            out.push('\n');
        }
        None => out.push_str("no stuck scan has run\n"),
    }
    if r.open.is_empty() {
        out.push_str("no open findings\n");
    }
    for f in &r.open {
        out.push_str(&format!(
            "{} {} since {} (found {}{}): {}\n",
            f.project,
            f.detector,
            ts::fmt(f.since),
            ts::fmt(f.found_at),
            if f.quiet { ", not pushed" } else { "" },
            f.text
        ));
    }
    for f in &r.cleared {
        out.push_str(&format!(
            "cleared {} {} {} at {}: {}\n",
            f.cleared_reason.as_deref().unwrap_or(""),
            f.project,
            f.detector,
            f.cleared_at.map(ts::fmt).unwrap_or_default(),
            f.text
        ));
    }
    for s in &r.silenced {
        out.push_str(&format!(
            "silenced {} {} by {} at {}: {}\n",
            s.project,
            s.detector,
            s.by,
            ts::fmt(s.at),
            s.reason
        ));
    }
    out
}

fn is_lead(detector: &str) -> bool {
    matches!(detector, "demand_unserved" | "ready_undemanded")
}

/// `attempt_untouched`.
///
/// The job's own events are those its actor records from its last
/// `task_claimed` before the attempt up to and including its first
/// `task_released` after that claim, whichever side of the attempt the
/// release falls on (a supervisor releases before it records the attempt).
/// Every later event with an actor is a touch, so a lead that shares the
/// job's token is seen; with no such release (the lease ran out) only
/// another actor's event after the attempt is. An event with no actor (the
/// lease sweep, the scan) is never a touch. An attempt with no
/// `attempt_recorded` event is placed after the task's last event at or
/// before its creation.
///
/// `rec` (the attempt's event) and `job_end` (that release) are
/// materialized, or SQLite computes both again for each later event of the
/// task.
async fn attempt_untouched(
    conn: &mut SqliteConnection,
    cfg: &StuckConfig,
    p: &ProjectRef,
    now: i64,
    gate: &LeadGate,
    found: &mut Vec<Candidate>,
) -> Result<()> {
    let thr = cfg.ms("attempt_untouched");
    let sql = format!(
        "WITH x AS MATERIALIZED \
         (SELECT t.id AS tid, p.key || '-' || t.number AS task, a.id AS aid, a.outcome, \
             a.created_at AS since, a.actor_id AS aactor, \
             COALESCE((SELECT MAX(r.id) FROM events r WHERE r.task_id = t.id \
                 AND r.kind = 'attempt_recorded' \
                 AND json_extract(r.data, '$.attempt_id') = a.id), \
                 (SELECT COALESCE(MAX(b.id), 0) FROM events b WHERE b.task_id = t.id \
                 AND b.at <= a.created_at)) AS rec \
         FROM tasks t JOIN projects p ON p.id = t.project_id \
         JOIN attempts a ON a.id = (SELECT a2.id FROM attempts a2 WHERE a2.task_id = t.id \
             ORDER BY a2.created_at DESC, a2.rowid DESC LIMIT 1) \
         WHERE t.project_id = ?1 AND t.state NOT IN {CLOSED_TASK_STATES} AND t.state != 'blocked' \
         AND a.created_at + ?3 <= ?2 AND {UNHELD} \
         AND NOT EXISTS (SELECT 1 FROM reviews r WHERE r.attempt_id = a.id) \
         AND NOT EXISTS (SELECT 1 FROM attempt_groups g WHERE g.id = a.group_id \
             AND g.state IN ('open', 'abandoning'))), \
         y AS MATERIALIZED \
         (SELECT x.*, COALESCE( \
             (SELECT MIN(rl.id) FROM events rl WHERE rl.task_id = x.tid \
                 AND rl.kind = 'task_released' AND rl.actor_id = x.aactor \
                 AND rl.id > COALESCE((SELECT MAX(c.id) FROM events c \
                     WHERE c.task_id = x.tid AND c.kind = 'task_claimed' \
                     AND c.actor_id = x.aactor AND c.id <= x.rec), 0)), \
             9223372036854775807) AS job_end FROM x) \
         SELECT tid, task, aid, outcome, since FROM y \
         WHERE NOT EXISTS (SELECT 1 FROM events e WHERE e.task_id = y.tid AND e.id > y.rec \
             AND e.actor_id IS NOT NULL AND (e.actor_id != y.aactor OR e.id > y.job_end)) \
         ORDER BY since"
    );
    let rows: Vec<(String, String, String, String, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(&p.id)
        .bind(now)
        .bind(thr)
        .fetch_all(conn)
        .await?;
    for (id, task, attempt, outcome, since) in rows {
        found.push(Candidate {
            detector: "attempt_untouched",
            subject: id.clone(),
            task_id: Some(id),
            label: task.clone(),
            group_id: None,
            text: format!(
                "{task}'s newest attempt {attempt} ({outcome}) has had no review and no \
                 touch since {} ({} at filing); no one holds the task",
                ts::fmt(since),
                ago(now - since)
            ),
            since,
            ripe: true,
            may_raise: gate.may_raise(now, since, thr),
        });
    }
    Ok(())
}

/// `group_idle`. A claimed slot counts as a running job until its task has
/// been unheld for [`DEAD_SLOT_MS`]: past that its job is gone and the
/// slot was never ended.
async fn group_idle(
    conn: &mut SqliteConnection,
    cfg: &StuckConfig,
    p: &ProjectRef,
    now: i64,
    gate: &LeadGate,
    found: &mut Vec<Candidate>,
) -> Result<()> {
    let thr = cfg.ms("group_idle");
    let sql = format!(
        "SELECT gid, tid, task, state, at FROM \
         (SELECT g.id AS gid, t.id AS tid, p.key || '-' || t.number AS task, g.state, \
             MAX(g.created_at, g.updated_at, \
                 COALESCE((SELECT MAX(j.claimed_at) FROM group_jobs j \
                     WHERE j.group_id = g.id), 0), \
                 COALESCE((SELECT MAX(e.at) FROM events e WHERE e.task_id = t.id), 0)) AS at, \
             MAX(COALESCE(t.lease_expires_at, 0), \
                 COALESCE((SELECT MAX(e.at) FROM events e WHERE e.task_id = t.id), 0)) \
                 AS unheld_since \
         FROM attempt_groups g JOIN tasks t ON t.id = g.task_id \
         JOIN projects p ON p.id = t.project_id \
         WHERE t.project_id = ?1 AND g.state IN ('open', 'abandoning') AND {UNHELD}) \
         WHERE at + ?3 <= ?2 \
         AND (unheld_since + ?4 <= ?2 OR NOT EXISTS (SELECT 1 FROM group_jobs j \
             WHERE j.group_id = gid AND j.state = 'claimed')) \
         ORDER BY at"
    );
    let rows: Vec<(String, String, String, String, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(&p.id)
        .bind(now)
        .bind(thr)
        .bind(DEAD_SLOT_MS)
        .fetch_all(conn)
        .await?;
    for (gid, tid, task, state, at) in rows {
        found.push(Candidate {
            detector: "group_idle",
            subject: gid.clone(),
            task_id: Some(tid),
            label: gid.clone(),
            group_id: Some(gid.clone()),
            text: format!(
                "attempt group {gid} of {task} is {state} with no job running and nothing \
                 has happened on it since {} ({} at filing): its next slot waits for the \
                 lead (needs_lead)",
                ts::fmt(at),
                ago(now - at)
            ),
            since: at,
            ripe: true,
            may_raise: gate.may_raise(now, at, thr),
        });
    }
    Ok(())
}

/// When the owner was told of `c` before, if so: the filing time of a
/// cleared finding of the same stuck shape that was pushed or quiet. One
/// whose push was never queued does not count.
///
/// For a task or a group the same shape is the same subject and since, in
/// any project: a merge moves a task and keeps its id. `demand_unserved` has
/// the project as its subject, so there it is the same since in this project
/// or one merged into it. When that finding was cleared with its demand
/// still there (a silence, a merge, a pause), it is also any demand that
/// began by its filing, because the oldest reason may have been served
/// since. That ends once the demand it left was seen to end: a later quiet
/// finding of it was cleared as `resolved`.
async fn told_before(conn: &mut SqliteConnection, c: &Candidate) -> Result<Option<i64>> {
    let sql = if c.detector == "demand_unserved" {
        "WITH RECURSIVE here(id) AS (SELECT ?2 UNION \
             SELECT p.id FROM projects p JOIN here ON p.merged_into = here.id) \
         SELECT MAX(f.found_at) FROM stuck_findings f WHERE f.detector = ?1 \
         AND f.project_id IN (SELECT id FROM here) AND f.cleared_at IS NOT NULL \
         AND (f.since = ?3 OR (f.cleared_reason != 'resolved' AND f.found_at >= ?3 \
             AND NOT EXISTS (SELECT 1 FROM stuck_findings r WHERE r.detector = ?1 \
                 AND r.project_id IN (SELECT id FROM here) AND r.quiet = 1 \
                 AND r.cleared_reason = 'resolved' AND r.cleared_at >= f.cleared_at \
                 AND r.found_at >= f.found_at))) \
         AND (f.notification_id IS NOT NULL OR f.quiet = 1)"
    } else {
        "SELECT MAX(found_at) FROM stuck_findings WHERE detector = ?1 \
         AND subject = ?2 AND since = ?3 AND cleared_at IS NOT NULL \
         AND (notification_id IS NOT NULL OR quiet = 1)"
    };
    Ok(sqlx::query_scalar(sql)
        .bind(c.detector)
        .bind(&c.subject)
        .bind(c.since)
        .fetch_one(conn)
        .await?)
}

/// The tasks of `found` under a live lease now.
async fn held_tasks(
    conn: &mut SqliteConnection,
    found: &[Candidate],
    now: i64,
) -> Result<BTreeSet<String>> {
    let ids: Vec<&String> = found.iter().filter_map(|c| c.task_id.as_ref()).collect();
    if ids.is_empty() {
        return Ok(BTreeSet::new());
    }
    Ok(sqlx::query_scalar(
        "SELECT id FROM tasks WHERE id IN (SELECT value FROM json_each(?)) \
         AND lease_actor_id IS NOT NULL AND lease_expires_at > ?",
    )
    .bind(serde_json::to_string(&ids).expect("ids serialize"))
    .bind(now)
    .fetch_all(conn)
    .await?
    .into_iter()
    .collect())
}

/// The detectors silenced for the project `project_id`.
async fn silences<'c, E>(conn: E, project_id: &str) -> Result<BTreeSet<String>>
where
    E: sqlx::Executor<'c, Database = sqlx::Sqlite>,
{
    Ok(
        sqlx::query_scalar("SELECT detector FROM stuck_silences WHERE project_id = ?")
            .bind(project_id)
            .fetch_all(conn)
            .await?
            .into_iter()
            .collect(),
    )
}

/// Whether the project's unscoped lead lease is held now. A scoped (topic)
/// lead lease holds nothing back: it leads one topic, not the project.
async fn lead_held(conn: &mut SqliteConnection, project_id: &str, now: i64) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM lead_leases WHERE project_id = ? AND scope = '' \
         AND actor_id IS NOT NULL AND expires_at > ?)",
    )
    .bind(project_id)
    .bind(now)
    .fetch_one(conn)
    .await?)
}

/// What the project's unscoped lead lease says about filing now.
struct LeadGate {
    /// A lead holds the lease (or its launch reservation).
    held: bool,
    /// When the last lead session ended: its release, its recorded expiry,
    /// or the expiry of a lease the sweep has not cleared yet.
    last_end: Option<i64>,
}

impl LeadGate {
    fn new(s: &LeadStatus) -> Self {
        Self {
            held: s.lease.is_some(),
            last_end: s
                .last_end
                .as_ref()
                .map(|e| e.at)
                .into_iter()
                .chain(s.expired_lease.as_ref().map(|l| l.expires_at))
                .max(),
        }
    }

    /// No lead holds the lease, and none has for `thr` ms.
    fn free_for(&self, now: i64, thr: i64) -> bool {
        !self.held && self.last_end.is_none_or(|e| now - e >= thr)
    }

    /// Whether a subject matching since `since` may be filed now: no lead
    /// holds the lease, and none has for `thr` ms or the subject has
    /// matched for [`LEAD_WAIT_CAP`] times `thr` (leads that keep coming
    /// and going without touching it do not hide it for good).
    fn may_raise(&self, now: i64, since: i64, thr: i64) -> bool {
        self.free_for(now, thr) || (!self.held && now - since >= LEAD_WAIT_CAP * thr)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overrides_parse_and_refuse() {
        let c = StuckConfig::with_overrides(&["group_idle=45".into()]).unwrap();
        assert_eq!(c.minutes("group_idle"), 45);
        assert_eq!(c.minutes("demand_unserved"), 120);
        assert!(StuckConfig::with_overrides(&["nope=4".into()]).is_err());
        assert!(StuckConfig::with_overrides(&["group_idle=0".into()]).is_err());
        assert!(StuckConfig::with_overrides(&["group_idle".into()]).is_err());
    }

    #[test]
    fn ago_reads_in_minutes_then_hours() {
        assert_eq!(ago(59 * MINUTE_MS), "59 min");
        assert_eq!(ago(180 * MINUTE_MS), "3 h");
    }

    #[test]
    fn texts_name_ten_and_count_the_rest() {
        let l: Vec<String> = (1..=12).map(|n| format!("WEB-{n}")).collect();
        let r: Vec<&str> = l.iter().map(String::as_str).collect();
        assert!(named(&r).ends_with("WEB-10 and 2 more"), "{}", named(&r));
        assert_eq!(
            by_detector(["group_idle", "ready_undemanded", "ready_undemanded"].into_iter()),
            "2 ready_undemanded, 1 group_idle"
        );
    }
}
