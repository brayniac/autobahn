//! The stuck-state scan (AB-4879): a periodic pass over every active
//! project that looks for the shapes a state-machine bug leaves behind,
//! files each one it finds and clears it once the shape is gone. Design:
//! `docs/stuck-scan.md`.
//!
//! The scan reads tracker state only. Its one automatic response is to file:
//! a `stuck_findings` row, a `stuck_found` event naming the detector, and
//! one `lead_alert` notification per project per scan for the findings it
//! raised. It never changes a task, a lease, a group or a lead lease; the
//! acting half (stopping an inert session, relaunching) belongs to the
//! client, which can see its own sessions. A finding's event carries the
//! task only when no live lease holds the task, checked in the same
//! transaction, so a running job's task gets nothing written to it.
//!
//! Detectors, each with a threshold in minutes ([`StuckConfig`]):
//!
//! - `demand_unserved` (default 60): `lead_demand` says `needed`, no lead
//!   lease is held, a capable client is alive, and that has held for the
//!   threshold since the later of the oldest reason and the last lead's end.
//!   With no capable client alive the no-lead alert (`check_lead_alerts`)
//!   already files it.
//! - `ready_undemanded` (default 360): a ready task, not proposed, held by no
//!   one, in no running group and not labelled `needs-owner`, dated as
//!   `ready_aged` dates it, past the threshold, in a lead-enabled project
//!   whose demand (without the client's opt-ins) is empty and whose lead
//!   lease is not held.
//! - `attempt_untouched` (default 180): a task's newest attempt, recorded
//!   past the threshold, with no review, in no running group, on a task that
//!   is not done, canceled or blocked, held by no one, and on which no actor
//!   other than the attempt's has recorded an event since its
//!   `attempt_recorded` event (or, for an attempt with none, since its
//!   time).
//! - `group_idle` (default 30): an `open` or `abandoning` attempt group with
//!   no claimed slot whose last activity (its creation or update, a slot
//!   claim, an event on its task other than the scan's own) is past the
//!   threshold: the server's view of the client's `needs_lead`.
//!
//! A detector can be silenced for one project (`stuck_silence`); a silenced
//! detector is not run for it and its open findings are cleared.

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::Serialize;
use serde_json::json;
use sqlx::SqliteConnection;

use super::clients::{capable_client_alive, system_actor};
use super::lead_demand::LeadDemandQuery;
use super::projects::{ProjectRef, refuse_held_project_write};
use super::questions::NEEDS_OWNER_LABEL;
use super::{EventScope, Service, new_id, push_visible};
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
/// order.
pub const DEFAULT_THRESHOLDS: [u32; 4] = [60, 360, 180, 30];

/// The default minutes between scans.
pub const DEFAULT_SCAN_MINUTES: u32 = 5;

/// Scans kept in `stuck_scans`.
const KEPT_SCANS: i64 = 100;

/// Longest silence reason.
const MAX_REASON_CHARS: usize = 500;

const MINUTE_MS: i64 = 60_000;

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
    /// What was found, in words.
    pub text: String,
    /// When the stuck shape began.
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub since: i64,
    /// When a scan first saw it.
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub found_at: i64,
    /// The last scan that still saw it.
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub seen_at: i64,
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

/// The last scan, as stored.
#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct StuckScanRecord {
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub started_at: i64,
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub finished_at: i64,
    pub projects: i64,
    pub open: i64,
    pub raised: i64,
    pub cleared: i64,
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

/// One stuck shape a detector saw in this scan.
struct Candidate {
    detector: &'static str,
    subject: String,
    task_id: Option<String>,
    group_id: Option<String>,
    text: String,
    since: i64,
}

#[derive(sqlx::FromRow)]
struct ProjectRow {
    id: String,
    customer_id: String,
    key: String,
    lead_enabled: bool,
}

/// Minutes as "N min" up to two hours, then hours.
fn ago(ms: i64) -> String {
    let m = ms.max(0) / MINUTE_MS;
    if m < 120 {
        format!("{m} min")
    } else {
        format!("{} h", m / 60)
    }
}

/// SQL over a task `t`: no live lease. `?2` is the current time.
const UNHELD: &str = "NOT (t.lease_actor_id IS NOT NULL AND t.lease_expires_at > ?2)";

const FINDING_SELECT: &str = "SELECT f.id, p.key AS project, f.detector, \
    CASE WHEN t.id IS NULL THEN NULL ELSE tp.key || '-' || t.number END AS task, \
    f.group_id AS \"group\", f.text, f.since, f.found_at, f.seen_at, f.cleared_at, \
    f.cleared_reason \
    FROM stuck_findings f JOIN projects p ON p.id = f.project_id \
    LEFT JOIN tasks t ON t.id = f.task_id LEFT JOIN projects tp ON tp.id = t.project_id \
    WHERE 1=1";

impl Service {
    /// Run every detector over every active project, file what is new,
    /// clear what is gone and record the scan.
    pub async fn stuck_scan(&self, cfg: &StuckConfig) -> Result<StuckScan> {
        let started = self.clock.now();
        let mut scan = StuckScan::default();
        let projects: Vec<ProjectRow> = sqlx::query_as(
            "SELECT id, customer_id, key, lead_enabled FROM projects \
             WHERE status = 'active' AND merged_into IS NULL ORDER BY key",
        )
        .fetch_all(&self.pool)
        .await?;
        let active: BTreeSet<String> = projects.iter().map(|p| p.id.clone()).collect();
        // Findings of projects no longer scanned (paused, archived, merged).
        let stale: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT f.id, f.project_id, p.customer_id FROM stuck_findings f \
             JOIN projects p ON p.id = f.project_id WHERE f.cleared_at IS NULL",
        )
        .fetch_all(&self.pool)
        .await?;
        for (id, project_id, customer_id) in stale {
            if !active.contains(&project_id) {
                let p = ProjectRef {
                    id: project_id,
                    customer_id,
                    key: String::new(),
                };
                if self.clear_finding(&p, &id, "project_inactive").await? {
                    scan.cleared += 1;
                }
            }
        }
        for row in projects {
            scan.projects += 1;
            let p = ProjectRef {
                id: row.id,
                customer_id: row.customer_id,
                key: row.key,
            };
            self.scan_project(cfg, &p, row.lead_enabled, &mut scan)
                .await?;
        }
        scan.open =
            sqlx::query_scalar("SELECT COUNT(*) FROM stuck_findings WHERE cleared_at IS NULL")
                .fetch_one(&self.pool)
                .await?;
        let finished = self.clock.now();
        sqlx::query(
            "INSERT INTO stuck_scans (started_at, finished_at, projects, open, raised, cleared) \
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(started)
        .bind(finished)
        .bind(scan.projects)
        .bind(scan.open)
        .bind(scan.raised)
        .bind(scan.cleared)
        .execute(&self.pool)
        .await?;
        sqlx::query("DELETE FROM stuck_scans WHERE id <= (SELECT MAX(id) FROM stuck_scans) - ?")
            .bind(KEPT_SCANS)
            .execute(&self.pool)
            .await?;
        Ok(scan)
    }

    async fn scan_project(
        &self,
        cfg: &StuckConfig,
        p: &ProjectRef,
        lead_enabled: bool,
        scan: &mut StuckScan,
    ) -> Result<()> {
        let silenced: BTreeSet<String> =
            sqlx::query_scalar("SELECT detector FROM stuck_silences WHERE project_id = ?")
                .bind(&p.id)
                .fetch_all(&self.pool)
                .await?
                .into_iter()
                .collect();
        let on = |d: &str| !silenced.contains(d);
        let now = self.clock.now();
        let mut found: Vec<Candidate> = Vec::new();
        if lead_enabled && (on("demand_unserved") || on("ready_undemanded")) {
            self.lead_detectors(cfg, p, now, &on, &mut found).await?;
        }
        let mut conn = self.pool.acquire().await?;
        if on("attempt_untouched") {
            attempt_untouched(&mut conn, cfg, p, now, &mut found).await?;
        }
        if on("group_idle") {
            group_idle(&mut conn, cfg, p, now, &mut found).await?;
        }
        let open: BTreeMap<(String, String), String> =
            sqlx::query_as::<_, (String, String, String)>(
                "SELECT detector, subject, id FROM stuck_findings \
                 WHERE project_id = ? AND cleared_at IS NULL",
            )
            .bind(&p.id)
            .fetch_all(&mut *conn)
            .await?
            .into_iter()
            .map(|(d, s, id)| ((d, s), id))
            .collect();
        drop(conn);
        let mut seen = BTreeSet::new();
        let mut raised = Vec::new();
        for c in found {
            let key = (c.detector.to_string(), c.subject.clone());
            if !seen.insert(key.clone()) {
                continue;
            }
            match open.get(&key) {
                Some(id) => {
                    sqlx::query("UPDATE stuck_findings SET seen_at = ?, text = ? WHERE id = ?")
                        .bind(now)
                        .bind(&c.text)
                        .bind(id)
                        .execute(&self.pool)
                        .await?;
                }
                None => {
                    let id = self.raise_finding(p, &c).await?;
                    raised.push((id, c));
                    scan.raised += 1;
                }
            }
        }
        for (key, id) in &open {
            if seen.contains(key) {
                continue;
            }
            let reason = if silenced.contains(&key.0) {
                "silenced"
            } else if !lead_enabled && is_lead(&key.0) {
                "lead_disabled"
            } else {
                "resolved"
            };
            if self.clear_finding(p, id, reason).await? {
                scan.cleared += 1;
            }
        }
        if !raised.is_empty() {
            self.notify_findings(p, &raised).await;
        }
        Ok(())
    }

    /// `demand_unserved` and `ready_undemanded`: both read `lead_demand`.
    async fn lead_detectors(
        &self,
        cfg: &StuckConfig,
        p: &ProjectRef,
        now: i64,
        on: &impl Fn(&str) -> bool,
        found: &mut Vec<Candidate>,
    ) -> Result<()> {
        let sys = system_actor();
        let demand = self
            .lead_demand(&sys, &p.key, &LeadDemandQuery::default())
            .await?;
        if demand.lead_lease.is_some() {
            return Ok(());
        }
        let last_end = demand.last_end.as_ref().map(|e| e.at);
        if on("demand_unserved") && demand.needed {
            let since = demand
                .oldest_since
                .into_iter()
                .chain(last_end)
                .max()
                .unwrap_or(now);
            let mut conn = self.pool.acquire().await?;
            if now - since >= cfg.ms("demand_unserved")
                && capable_client_alive(&mut conn, p, now).await?
            {
                let first = &demand.reasons[0];
                let end = match &demand.last_end {
                    Some(e) => format!("the last lead {} at {}", e.kind, ts::fmt(e.at)),
                    None => "no lead has run".to_string(),
                };
                found.push(Candidate {
                    detector: "demand_unserved",
                    subject: p.id.clone(),
                    task_id: None,
                    group_id: None,
                    text: format!(
                        "{} needs a lead ({} reason(s), first {} {} since {}) and none has \
                         run for {} while a capable client is alive; {end}",
                        p.key,
                        demand.reasons.len(),
                        first.kind,
                        first.task,
                        ts::fmt(first.since),
                        ago(now - since),
                    ),
                    since,
                });
            }
        }
        if on("ready_undemanded") && demand.reasons.is_empty() {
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
                    group_id: None,
                    text: format!(
                        "{task} has been ready and unheld for {} with no lead demand in {} \
                         (no handoff names it and no ready_aged reason starts a lead for it)",
                        ago(now - at),
                        p.key
                    ),
                    since: at,
                });
            }
        }
        Ok(())
    }

    /// File `c`: the row and a `stuck_found` event naming the detector. The
    /// event carries the task only when no live lease holds it.
    async fn raise_finding(&self, p: &ProjectRef, c: &Candidate) -> Result<String> {
        let id = new_id();
        let now = self.clock.now();
        let mut tx = self.write_tx().await?;
        let task_unheld = match &c.task_id {
            Some(t) => sqlx::query_scalar::<_, bool>(
                "SELECT NOT (lease_actor_id IS NOT NULL AND lease_expires_at > ?) \
                 FROM tasks WHERE id = ?",
            )
            .bind(now)
            .bind(t)
            .fetch_optional(&mut *tx)
            .await?
            .unwrap_or(false),
            None => false,
        };
        sqlx::query(
            "INSERT INTO stuck_findings (id, project_id, detector, subject, task_id, group_id, \
             text, since, found_at, seen_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(&p.id)
        .bind(c.detector)
        .bind(&c.subject)
        .bind(&c.task_id)
        .bind(&c.group_id)
        .bind(&c.text)
        .bind(c.since)
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        let scope = EventScope {
            customer_id: &p.customer_id,
            project_id: Some(&p.id),
            task_id: c.task_id.as_deref().filter(|_| task_unheld),
            ..Default::default()
        };
        self.record(
            &mut tx,
            None,
            scope,
            "stuck_found",
            json!({
                "finding": id,
                "detector": c.detector,
                "action": "filed",
                "group": c.group_id,
                "text": c.text,
                "since": ts::fmt(c.since),
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(id)
    }

    /// Clear an open finding with `reason`, recording `stuck_cleared`.
    /// False when it was already cleared.
    async fn clear_finding(&self, p: &ProjectRef, id: &str, reason: &str) -> Result<bool> {
        let mut tx = self.write_tx().await?;
        let row: Option<(String, Option<String>)> = sqlx::query_as(
            "UPDATE stuck_findings SET cleared_at = ?, cleared_reason = ? \
             WHERE id = ? AND cleared_at IS NULL RETURNING detector, task_id",
        )
        .bind(self.clock.now())
        .bind(reason)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((detector, task_id)) = row else {
            return Ok(false);
        };
        let task_unheld = match &task_id {
            Some(t) => sqlx::query_scalar::<_, bool>(
                "SELECT NOT (lease_actor_id IS NOT NULL AND lease_expires_at > ?) \
                 FROM tasks WHERE id = ?",
            )
            .bind(self.clock.now())
            .bind(t)
            .fetch_optional(&mut *tx)
            .await?
            .unwrap_or(false),
            None => false,
        };
        let scope = EventScope {
            customer_id: &p.customer_id,
            project_id: Some(&p.id),
            task_id: task_id.as_deref().filter(|_| task_unheld),
            ..Default::default()
        };
        self.record(
            &mut tx,
            None,
            scope,
            "stuck_cleared",
            json!({ "finding": id, "detector": detector, "action": "cleared", "reason": reason }),
        )
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// One `lead_alert` notification for the findings a scan raised in
    /// `p`. A failure is logged: the findings stay filed.
    async fn notify_findings(&self, p: &ProjectRef, raised: &[(String, Candidate)]) {
        let text = match raised {
            [(_, c)] => format!("stuck: {}: {}", c.detector, c.text),
            _ => {
                let mut by: BTreeMap<&str, usize> = BTreeMap::new();
                for (_, c) in raised {
                    *by.entry(c.detector).or_default() += 1;
                }
                let parts: Vec<String> = by.iter().map(|(d, n)| format!("{n} {d}")).collect();
                format!(
                    "stuck: {} new finding(s) in {}: {}; see stuck_findings",
                    raised.len(),
                    p.key,
                    parts.join(", ")
                )
            }
        };
        match self.queue_lead_alert(&p.key, None, &text).await {
            Ok(n) => {
                for (id, _) in raised {
                    if let Err(e) =
                        sqlx::query("UPDATE stuck_findings SET notification_id = ? WHERE id = ?")
                            .bind(&n)
                            .bind(id)
                            .execute(&self.pool)
                            .await
                    {
                        tracing::error!(project = %p.key, error = %e, "linking a stuck notification failed");
                    }
                }
            }
            Err(e) => {
                tracing::error!(project = %p.key, error = %e, "queueing a stuck notification failed")
            }
        }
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
        let last_scan = sqlx::query_as(
            "SELECT started_at, finished_at, projects, open, raised, cleared FROM stuck_scans \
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
        refuse_held_project_write(actor, "stuck_silence")?;
        let d = detector(name.trim())?;
        let p = self.resolve_project(actor, project).await?;
        let reason = reason.map(str::trim).unwrap_or_default();
        if silenced && (reason.is_empty() || reason.chars().count() > MAX_REASON_CHARS) {
            return Err(Error::Invalid(format!(
                "silencing a detector needs a reason of 1 to {MAX_REASON_CHARS} characters"
            )));
        }
        let mut tx = self.write_tx().await?;
        let changed = if silenced {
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
            let scope = EventScope {
                customer_id: &p.customer_id,
                project_id: Some(&p.id),
                ..Default::default()
            };
            let kind = if silenced {
                "stuck_silenced"
            } else {
                "stuck_unsilenced"
            };
            self.record(
                &mut tx,
                Some(actor),
                scope,
                kind,
                json!({ "detector": d, "reason": silenced.then_some(reason) }),
            )
            .await?;
        }
        tx.commit().await?;
        if silenced {
            let ids: Vec<String> = sqlx::query_scalar(
                "SELECT id FROM stuck_findings WHERE project_id = ? AND detector = ? \
                 AND cleared_at IS NULL",
            )
            .bind(&p.id)
            .bind(d)
            .fetch_all(&self.pool)
            .await?;
            for id in ids {
                self.clear_finding(&p, &id, "silenced").await?;
            }
        }
        Ok(self
            .stuck_report(actor, Some(&p.key), false)
            .await?
            .silenced)
    }
}

/// The report as text, for `autobahn-server stuck`.
pub fn format_report(r: &StuckReport) -> String {
    let mut out = String::new();
    match &r.last_scan {
        Some(s) => out.push_str(&format!(
            "last scan {} ({} projects): {} open, {} raised, {} cleared\n",
            ts::fmt(s.finished_at),
            s.projects,
            s.open,
            s.raised,
            s.cleared
        )),
        None => out.push_str("no stuck scan has run\n"),
    }
    if r.open.is_empty() {
        out.push_str("no open findings\n");
    }
    for f in &r.open {
        out.push_str(&format!(
            "{} {} since {} (found {}): {}\n",
            f.project,
            f.detector,
            ts::fmt(f.since),
            ts::fmt(f.found_at),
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
async fn attempt_untouched(
    conn: &mut SqliteConnection,
    cfg: &StuckConfig,
    p: &ProjectRef,
    now: i64,
    found: &mut Vec<Candidate>,
) -> Result<()> {
    let sql = format!(
        "SELECT t.id, p.key || '-' || t.number AS task, a.id, a.outcome, a.created_at \
         FROM tasks t JOIN projects p ON p.id = t.project_id \
         JOIN attempts a ON a.id = (SELECT a2.id FROM attempts a2 WHERE a2.task_id = t.id \
             ORDER BY a2.created_at DESC, a2.rowid DESC LIMIT 1) \
         WHERE t.project_id = ?1 AND t.state NOT IN ('done', 'canceled', 'blocked') \
         AND {UNHELD} AND a.created_at + ?3 <= ?2 \
         AND NOT EXISTS (SELECT 1 FROM reviews r WHERE r.attempt_id = a.id) \
         AND NOT EXISTS (SELECT 1 FROM attempt_groups g WHERE g.id = a.group_id \
             AND g.state IN ('open', 'abandoning')) \
         AND NOT EXISTS (SELECT 1 FROM events e WHERE e.task_id = t.id \
             AND e.id > COALESCE((SELECT MAX(r.id) FROM events r WHERE r.task_id = t.id \
                 AND r.kind = 'attempt_recorded' \
                 AND json_extract(r.data, '$.attempt_id') = a.id), \
                 (SELECT COALESCE(MAX(b.id), 0) FROM events b WHERE b.task_id = t.id \
                 AND b.at <= a.created_at)) \
             AND e.actor_id IS NOT NULL AND e.actor_id != a.actor_id) \
         ORDER BY a.created_at"
    );
    let rows: Vec<(String, String, String, String, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(&p.id)
        .bind(now)
        .bind(cfg.ms("attempt_untouched"))
        .fetch_all(conn)
        .await?;
    for (id, task, attempt, outcome, at) in rows {
        found.push(Candidate {
            detector: "attempt_untouched",
            subject: id.clone(),
            task_id: Some(id),
            group_id: None,
            text: format!(
                "{task}'s newest attempt {attempt} ({outcome}) was recorded {} ago; no one \
                 holds the task, the attempt has no review, and no one else has touched the \
                 task since",
                ago(now - at)
            ),
            since: at,
        });
    }
    Ok(())
}

/// `group_idle`.
async fn group_idle(
    conn: &mut SqliteConnection,
    cfg: &StuckConfig,
    p: &ProjectRef,
    now: i64,
    found: &mut Vec<Candidate>,
) -> Result<()> {
    let sql = format!(
        "SELECT gid, tid, task, state, at FROM \
         (SELECT g.id AS gid, t.id AS tid, p.key || '-' || t.number AS task, g.state, \
             MAX(g.created_at, g.updated_at, \
                 COALESCE((SELECT MAX(j.claimed_at) FROM group_jobs j \
                     WHERE j.group_id = g.id), 0), \
                 COALESCE((SELECT MAX(e.at) FROM events e WHERE e.task_id = t.id \
                     AND e.kind NOT LIKE 'stuck\\_%' ESCAPE '\\'), 0)) AS at \
         FROM attempt_groups g JOIN tasks t ON t.id = g.task_id \
         JOIN projects p ON p.id = t.project_id \
         WHERE t.project_id = ?1 AND g.state IN ('open', 'abandoning') AND {UNHELD} \
         AND NOT EXISTS (SELECT 1 FROM group_jobs j WHERE j.group_id = g.id \
             AND j.state = 'claimed')) \
         WHERE at + ?3 <= ?2 ORDER BY at"
    );
    let rows: Vec<(String, String, String, String, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(&p.id)
        .bind(now)
        .bind(cfg.ms("group_idle"))
        .fetch_all(conn)
        .await?;
    for (gid, tid, task, state, at) in rows {
        found.push(Candidate {
            detector: "group_idle",
            subject: gid.clone(),
            task_id: Some(tid),
            group_id: Some(gid.clone()),
            text: format!(
                "attempt group {gid} of {task} is {state} with no job running and nothing \
                 has happened on it for {}: its next slot waits for the lead (needs_lead)",
                ago(now - at)
            ),
            since: at,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overrides_parse_and_refuse() {
        let c = StuckConfig::with_overrides(&["group_idle=45".into()]).unwrap();
        assert_eq!(c.minutes("group_idle"), 45);
        assert_eq!(c.minutes("demand_unserved"), 60);
        assert!(StuckConfig::with_overrides(&["nope=4".into()]).is_err());
        assert!(StuckConfig::with_overrides(&["group_idle=0".into()]).is_err());
        assert!(StuckConfig::with_overrides(&["group_idle".into()]).is_err());
    }

    #[test]
    fn ago_reads_in_minutes_then_hours() {
        assert_eq!(ago(59 * MINUTE_MS), "59 min");
        assert_eq!(ago(180 * MINUTE_MS), "3 h");
    }
}
