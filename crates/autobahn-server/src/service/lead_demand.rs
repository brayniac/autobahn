//! `lead_demand` (AB-2511): does this project need a lead session now?
//!
//! A read query built like `attention`: scoped to one project the caller can
//! see, over existing tables and the lead lease. autobahn-client's leads
//! loop calls it once per pass for each project it may lead, and launches a
//! lead only when `needed` is true and no lease is held. Design: project doc
//! `design/lead-sessions-in-tmux`, section 1; `docs/design.md`, "Lead
//! demand".
//!
//! Reasons, each with `since`, the time it became true (as near as the
//! tables say):
//!
//! - `review`: a task in `review` that no one holds.
//! - `group_decision`: a task's newest attempt group is `finished` and has
//!   no selection, or its newest selection chose an attempt and the task is
//!   not done (the server's sign that the chosen branch is not merged yet).
//! - `ready_dispatch`: the newest lead handoff doc's "Next dispatches"
//!   section names a task that is `ready`, not proposed, held by no one and
//!   in no running attempt group; since the latest of that doc version, the
//!   task's last update and its newest group's end (AB-4462).
//! - `ready_aged`: a task that is `ready`, not proposed, held by no one and in
//!   no running attempt group, not labelled `needs-owner`, whose last update
//!   and newest group's end are both at least the caller's
//!   `ready_aged_minutes` ago (AB-4157); a task also named in "Next
//!   dispatches" is reported under both kinds; only when the caller passes that
//!   threshold (AB-3694). Work filed outside a lead session is otherwise never
//!   demand, and an unattended lead's "Next dispatches" cannot name work filed
//!   after it suspended.
//! - `research_flag`: an open research flag, only when the caller asks with
//!   `research_inbox`.
//! - `owner_answered`: an owner question (`ask_owner`) that is answered and
//!   not yet applied, since its answer; one reason per question. A question
//!   the asking client applies itself (`applied_by: "client"`) is not a
//!   reason: it is returned, open or answered, in `client_questions`, and
//!   only to the client that asked it.
//! - `experiment_returned`: a `blocked` experiment task, held by no one,
//!   whose latest handoff parks on experiments the caller reports finished.
//!   The server has no SystemsLab connection, so the caller, which reads
//!   SystemsLab for its resume pass, passes `finished_experiments`.
//!
//! Not reasons: running jobs (they come back as `review` or
//! `group_decision`), other blocked tasks, open owner questions, and ready
//! tasks not named in "Next dispatches" (adopted Q3 (a)) unless the caller
//! passes `ready_aged_minutes`.
//!
//! With `client`, the call moves that client's `last_seen` (when a token
//! of the person who registered it calls) and returns `capable` and
//! `missing` for it against the project's `lead.requires` (AB-2531). Every
//! response carries the project's lead `settings`.
//!
//! With `lead.enabled` false, `needed` is false whatever the reasons, which
//! are still returned for information (AB-3708). `claim_lead` refuses a
//! launch reservation for such a project, and autobahn-client does not
//! launch when `settings.enabled` is false, so an old client or an old
//! server alone still keeps the switch off.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::SqliteConnection;

use super::clients::{Capability, capability, lead_settings};
use super::leads::{LeadEnd, LeadLease, LeadRelease, normalize_client};
use super::projects::ProjectRef;
use super::questions::NEEDS_OWNER_LABEL;
use super::questions::OwnerQuestion;
use super::{CLOSED_TASK_STATES, OPEN_FLAG, Service};
use crate::error::{Error, Result};
use crate::model::{Actor, LeadSettings, ts};
use autobahn_types::experiment::{is_experiment_id, parked_experiments};
use autobahn_types::markdown::section;

/// The reason kinds, in the order `lead_demand` returns them.
pub const LEAD_DEMAND_KINDS: [&str; 7] = [
    "review",
    "group_decision",
    "ready_dispatch",
    "ready_aged",
    "research_flag",
    "owner_answered",
    "experiment_returned",
];

/// Most finished experiments one call may report.
pub const MAX_FINISHED_EXPERIMENTS: usize = 1000;

/// The headings a lead handoff's dispatch list goes under: the lead-suspend
/// skill's, and the shorter form of older handoffs.
const NEXT_DISPATCHES: [&str; 2] = ["Next dispatches, in order", "Next dispatches"];

/// Largest `ready_aged_minutes`: 30 days.
pub const MAX_READY_AGED_MINUTES: u32 = 30 * 24 * 60;

/// Most task references read from one "Next dispatches" section.
const MAX_NAMED_TASKS: usize = 100;

/// What the caller adds to a `lead_demand` call, after the project.
#[derive(Debug, Default, Clone, Deserialize, JsonSchema)]
pub struct LeadDemandQuery {
    /// The calling autobahn-client's registry id (register_client). Moves
    /// its last_seen, and the response says whether it is capable.
    #[serde(default)]
    pub client: Option<String>,
    /// Count open research flags as demand: the project opts in with
    /// `research_inbox = true` in client.toml's `[leads.projects]`.
    #[serde(default)]
    pub research_inbox: bool,
    /// Count a ready task (not proposed, held by no one, in no running
    /// attempt group, not labelled `needs-owner`) whose last update and
    /// newest attempt group's end are both at least this many minutes ago
    /// as demand (`ready_aged`): the project opts in with
    /// `ready_aged = true` in client.toml's `[leads.projects]`. 1 to 43200;
    /// absent, no such reason.
    #[serde(default)]
    pub ready_aged_minutes: Option<u32>,
    /// SystemsLab experiments the caller has seen finish, for
    /// `experiment_returned`. The server cannot read SystemsLab itself.
    #[serde(default)]
    pub finished_experiments: Vec<FinishedExperiment>,
}

/// A SystemsLab experiment in a terminal state.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct FinishedExperiment {
    /// The experiment id, a UUID, as in the park line.
    pub id: String,
    /// When it reached its terminal state, RFC 3339.
    pub finished_at: String,
}

/// One reason a project needs a lead.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct DemandReason {
    /// review, group_decision, ready_dispatch, ready_aged, research_flag,
    /// owner_answered or experiment_returned.
    pub kind: String,
    /// Task reference such as "AB-12".
    pub task: String,
    /// For group_decision, the attempt group's id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// For owner_answered, the question's id, e.g. "AB-12#q1".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub question: Option<String>,
    /// When the reason became true.
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub since: i64,
}

/// What `lead_demand` returns.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct LeadDemand {
    pub project: String,
    /// True when there is at least one reason and the project's
    /// `lead.enabled` is true. With `lead.enabled` false it is false, and
    /// the reasons are still listed, for information only (AB-3708).
    pub needed: bool,
    /// In the order of [`LEAD_DEMAND_KINDS`], then oldest since first, then
    /// task reference.
    pub reasons: Vec<DemandReason>,
    /// The earliest since among the reasons; none without reasons.
    #[serde(serialize_with = "ts::ser_opt")]
    #[schemars(with = "Option<String>")]
    pub oldest_since: Option<i64>,
    /// The live unscoped lead lease or launch reservation, if any.
    pub lead_lease: Option<LeadLease>,
    /// The last release of the unscoped lead lease, with its handoff doc.
    pub last_release: Option<LeadRelease>,
    /// The unscoped lease past its expiry, not yet swept; not held.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expired_lease: Option<LeadLease>,
    /// How the last unscoped lead session ended: released or expired.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_end: Option<LeadEnd>,
    /// Only with client: the questions that client asked with
    /// `applied_by: "client"`, open or answered (with the answer) and not
    /// yet applied, oldest first. The client acts on each answer and marks
    /// it with apply_answer. Empty without client.
    pub client_questions: Vec<OwnerQuestion>,
    /// The project's lead settings: enabled, requires, allow_merge,
    /// allow_release.
    pub settings: LeadSettings,
    /// Only with client: whether that client may lead the project now (the
    /// project is in its lead_projects, it has every required tag, and it
    /// is alive). False without client.
    pub capable: bool,
    /// Only with client: the required tags it lacks. Empty without client.
    pub missing: Vec<String>,
    /// Why the client is not capable, when it is not; absent without
    /// client.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capable_note: Option<String>,
}

#[derive(sqlx::FromRow)]
struct TaskRow {
    task: String,
    group_id: Option<String>,
    since: i64,
    body: Option<String>,
}

/// The newest lead handoff doc of the unscoped lead: the latest date among
/// paths `handoffs/lead-YYYY-MM-DD` (a topic lead's
/// `handoffs/lead-YYYY-MM-DD-<scope>` is not its handoff).
#[derive(sqlx::FromRow)]
struct HandoffDoc {
    path: String,
    body: String,
    written_at: i64,
}

fn is_lead_handoff_path(path: &str) -> bool {
    let Some(date) = path.strip_prefix("handoffs/lead-") else {
        return false;
    };
    let b = date.as_bytes();
    b.len() == 10
        && b.iter().enumerate().all(|(i, c)| match i {
            4 | 7 => *c == b'-',
            _ => c.is_ascii_digit(),
        })
}

/// The task references (`KEY-N`) in `text`, in order, without duplicates.
/// A reference is a run of letters, digits and `_` starting with a letter,
/// then `-` and digits, not inside a longer word or hyphenated run. A
/// candidate that names no task is skipped by the caller.
fn task_refs(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let b = text.as_bytes();
    let word = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let mut i = 0;
    while i < b.len() {
        if !b[i].is_ascii_alphabetic() || (i > 0 && (word(b[i - 1]) || b[i - 1] == b'-')) {
            i += 1;
            continue;
        }
        let mut j = i;
        while j < b.len() && word(b[j]) {
            j += 1;
        }
        if j < b.len() && b[j] == b'-' {
            let mut k = j + 1;
            while k < b.len() && b[k].is_ascii_digit() {
                k += 1;
            }
            let ends =
                k == b.len() || !(word(b[k]) || b[k] == b'-' && k + 1 < b.len() && word(b[k + 1]));
            if k > j + 1 && ends {
                let r = text[i..k].to_string();
                if !out.contains(&r) {
                    out.push(r);
                }
                if out.len() >= MAX_NAMED_TASKS {
                    break;
                }
            }
            i = k;
        } else {
            i = j;
        }
    }
    out
}

/// The finished experiments by id, with their finish times; refused when an
/// id or time is malformed.
fn finished_map(finished: &[FinishedExperiment]) -> Result<BTreeMap<String, i64>> {
    if finished.len() > MAX_FINISHED_EXPERIMENTS {
        return Err(Error::Invalid(format!(
            "at most {MAX_FINISHED_EXPERIMENTS} finished_experiments per call"
        )));
    }
    let mut out = BTreeMap::new();
    for f in finished {
        let id = f.id.trim().to_ascii_lowercase();
        if !is_experiment_id(&id) {
            return Err(Error::Invalid(format!(
                "finished_experiments: {:?} is not an experiment id (a UUID)",
                f.id
            )));
        }
        let at = chrono::DateTime::parse_from_rfc3339(f.finished_at.trim())
            .map_err(|e| {
                Error::Invalid(format!(
                    "finished_experiments: finished_at {:?} of {id} is not RFC 3339: {e}",
                    f.finished_at
                ))
            })?
            .timestamp_millis();
        let e = out.entry(id).or_insert(at);
        *e = (*e).max(at);
    }
    Ok(out)
}

/// Parse the HTTP form of `finished_experiments`: comma-separated
/// `<id>@<RFC 3339 time>` items.
pub fn parse_finished(s: &str) -> Result<Vec<FinishedExperiment>> {
    s.split(',')
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .map(|x| {
            let (id, at) = x.split_once('@').ok_or_else(|| {
                Error::Invalid(format!(
                    "finished: {x:?} is not <experiment id>@<RFC 3339 time>"
                ))
            })?;
            Ok(FinishedExperiment {
                id: id.into(),
                finished_at: at.into(),
            })
        })
        .collect()
}

async fn task_rows(
    conn: &mut SqliteConnection,
    project_id: &str,
    sql: &str,
    now: i64,
) -> Result<Vec<TaskRow>> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(sql.to_string()))
        .bind(project_id)
        .bind(now)
        .fetch_all(conn)
        .await?)
}

/// SQL over a task `t`: no live lease. `?2` is the current time.
const UNHELD: &str = "NOT (t.lease_actor_id IS NOT NULL AND t.lease_expires_at > ?2)";
const REF: &str = "p.key || '-' || t.number";

impl Service {
    /// Whether `project` needs a lead, and why; with its unscoped lead lease
    /// and last release. See the module docs for the reasons.
    pub async fn lead_demand(
        &self,
        actor: &Actor,
        project: &str,
        q: &LeadDemandQuery,
    ) -> Result<LeadDemand> {
        let client = normalize_client(q.client.as_deref())?;
        let finished = finished_map(&q.finished_experiments)?;
        if let Some(m) = q
            .ready_aged_minutes
            .filter(|m| !(1..=MAX_READY_AGED_MINUTES).contains(m))
        {
            return Err(Error::Invalid(format!(
                "ready_aged_minutes must be 1 to {MAX_READY_AGED_MINUTES}, not {m}"
            )));
        }
        let p = self.resolve_project(actor, project).await?;
        if let Some(c) = &client {
            self.touch_client(actor, c).await?;
        }
        let status = self.lead_lease(actor, &p.key, None).await?;
        let now = self.clock.now();
        let mut reasons = Vec::new();
        let mut conn = self.pool.acquire().await?;
        let settings = lead_settings(&mut conn, &p.id).await?;
        let cap = match &client {
            Some(c) => capability(&mut conn, actor, &p, c, now).await?,
            None => Capability::default(),
        };

        let sql = format!(
            "SELECT {REF} AS task, NULL AS group_id, t.updated_at AS since, NULL AS body \
             FROM tasks t JOIN projects p ON p.id = t.project_id \
             WHERE t.project_id = ?1 AND t.state = 'review' AND {UNHELD}"
        );
        for r in task_rows(&mut conn, &p.id, &sql, now).await? {
            reasons.push(reason("review", r));
        }

        // The newest group of an open task, finished: undecided (since it
        // finished), or decided for an attempt not yet merged (since the
        // selection). A selection of none sent the task back to ready.
        let sql = format!(
            "SELECT {REF} AS task, g.id AS group_id, \
             COALESCE(s.created_at, g.updated_at) AS since, NULL AS body \
             FROM attempt_groups g JOIN tasks t ON t.id = g.task_id \
             JOIN projects p ON p.id = t.project_id \
             LEFT JOIN group_selections s ON s.rowid = (SELECT MAX(s2.rowid) \
                 FROM group_selections s2 WHERE s2.group_id = g.id) \
             WHERE t.project_id = ?1 AND g.state = 'finished' \
             AND t.state NOT IN {CLOSED_TASK_STATES} AND {UNHELD} \
             AND NOT EXISTS (SELECT 1 FROM attempt_groups g2 \
                 WHERE g2.task_id = g.task_id AND g2.rowid > g.rowid) \
             AND (s.rowid IS NULL OR s.chosen_attempt_id IS NOT NULL)"
        );
        for r in task_rows(&mut conn, &p.id, &sql, now).await? {
            reasons.push(reason("group_decision", r));
        }

        if let Some(doc) = newest_lead_handoff(&mut conn, &p).await? {
            let text = NEXT_DISPATCHES
                .iter()
                .find_map(|h| section(&doc.body, h))
                .unwrap_or_default();
            drop(conn);
            for r in task_refs(&text) {
                // resolve_task follows renames and merges and checks
                // visibility; a reference to another project, or to nothing,
                // is skipped.
                let t = match self.resolve_task(actor, &r).await {
                    Ok(t) => t,
                    Err(Error::NotFound(_)) => continue,
                    Err(e) => return Err(e),
                };
                let held =
                    t.lease_actor_id.is_some() && t.lease_expires_at.is_some_and(|e| e > now);
                if t.project_id != p.id || t.state != "ready" || t.proposed || held {
                    continue;
                }
                if reasons
                    .iter()
                    .any(|x: &DemandReason| x.kind == "ready_dispatch" && x.task == t.reference)
                {
                    continue;
                }
                // Whether a group runs, and the newest group end: abandoning
                // a group before any slot was claimed leaves the task's
                // updated_at as it was (AB-4462, as AB-4157 for ready_aged).
                let (running, ended): (bool, Option<i64>) = sqlx::query_as(
                    "SELECT COALESCE(MAX(state IN ('open', 'abandoning')), 0), \
                     MAX(updated_at) FROM attempt_groups WHERE task_id = ?",
                )
                .bind(&t.id)
                .fetch_one(&self.pool)
                .await?;
                if running {
                    continue;
                }
                reasons.push(DemandReason {
                    kind: "ready_dispatch".into(),
                    task: t.reference,
                    group: None,
                    question: None,
                    since: doc.written_at.max(t.updated_at).max(ended.unwrap_or(0)),
                });
            }
            conn = self.pool.acquire().await?;
        }

        // A task named in Next dispatches is reported under both kinds: the
        // client filters ready_dispatch against a clean end (for a task the
        // ended lead was launched for; otherwise against its launch) and
        // ready_aged against the ended lead's launch, so dropping either
        // would lose a launch. A task labelled needs-owner waits on the
        // owner, not a lead.
        if let Some(m) = q.ready_aged_minutes {
            let age = i64::from(m) * 60_000;
            // A task dates from the later of its update and the end of its
            // newest group: abandoning a group before any slot was claimed
            // leaves the task's updated_at as it was (AB-4157). Every group
            // of a task counted here has ended, so the newest end is the
            // largest updated_at. Abandoning an older finished group later
            // counts as an end too.
            let sql = format!(
                "SELECT task, NULL AS group_id, at + ?3 AS since, NULL AS body FROM \
                 (SELECT {REF} AS task, MAX(t.updated_at, COALESCE((SELECT \
                     MAX(g.updated_at) FROM attempt_groups g WHERE g.task_id = t.id), 0)) \
                     AS at \
                 FROM tasks t JOIN projects p ON p.id = t.project_id \
                 WHERE t.project_id = ?1 AND t.state = 'ready' AND t.proposed = 0 \
                 AND {UNHELD} \
                 AND NOT EXISTS (SELECT 1 FROM task_labels l WHERE l.task_id = t.id \
                     AND l.label = '{NEEDS_OWNER_LABEL}') \
                 AND NOT EXISTS (SELECT 1 FROM attempt_groups g WHERE g.task_id = t.id \
                     AND g.state IN ('open', 'abandoning'))) \
                 WHERE at + ?3 <= ?2"
            );
            let rows: Vec<TaskRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
                .bind(&p.id)
                .bind(now)
                .bind(age)
                .fetch_all(&mut *conn)
                .await?;
            for r in rows {
                reasons.push(reason("ready_aged", r));
            }
        }

        if q.research_inbox {
            let sql = format!(
                "SELECT {REF} AS task, NULL AS group_id, t.created_at AS since, NULL AS body \
                 FROM tasks t JOIN projects p ON p.id = t.project_id \
                 WHERE t.project_id = ?1 AND {OPEN_FLAG} AND ?2 IS NOT NULL"
            );
            for r in task_rows(&mut conn, &p.id, &sql, now).await? {
                reasons.push(reason("research_flag", r));
            }
        }

        for question in self.demand_questions(&mut conn, &p.id, None).await? {
            let Some(since) = question.answered_at else {
                continue;
            };
            reasons.push(DemandReason {
                kind: "owner_answered".into(),
                task: question.task,
                group: None,
                question: Some(question.id),
                since,
            });
        }
        let client_questions = match &client {
            Some(c) => self.demand_questions(&mut conn, &p.id, Some(c)).await?,
            None => Vec::new(),
        };

        if !finished.is_empty() {
            let sql = format!(
                "SELECT {REF} AS task, NULL AS group_id, h.created_at AS since, h.body AS body \
                 FROM tasks t JOIN projects p ON p.id = t.project_id \
                 JOIN handoffs h ON h.id = (SELECT h2.id FROM handoffs h2 \
                     WHERE h2.task_id = t.id AND h2.group_id IS NULL \
                     ORDER BY h2.created_at DESC, h2.id DESC LIMIT 1) \
                 WHERE t.project_id = ?1 AND t.state = 'blocked' AND {UNHELD} \
                 AND EXISTS (SELECT 1 FROM task_labels l WHERE l.task_id = t.id \
                     AND l.label = 'experiment')"
            );
            for mut r in task_rows(&mut conn, &p.id, &sql, now).await? {
                let parked = parked_experiments(r.body.as_deref().unwrap_or(""));
                let at: Option<Vec<i64>> =
                    parked.iter().map(|e| finished.get(e).copied()).collect();
                let Some(at) = at.filter(|a| !a.is_empty()) else {
                    continue;
                };
                r.since = at.into_iter().fold(r.since, i64::max);
                reasons.push(reason("experiment_returned", r));
            }
        }

        let rank = |k: &str| {
            LEAD_DEMAND_KINDS
                .iter()
                .position(|x| *x == k)
                .unwrap_or(usize::MAX)
        };
        reasons.sort_by(|a, b| {
            (rank(&a.kind), a.since)
                .cmp(&(rank(&b.kind), b.since))
                .then_with(|| a.task.cmp(&b.task))
                .then_with(|| a.group.cmp(&b.group))
                .then_with(|| a.question.cmp(&b.question))
        });
        Ok(LeadDemand {
            project: p.key,
            needed: settings.enabled && !reasons.is_empty(),
            oldest_since: reasons.iter().map(|r| r.since).min(),
            reasons,
            lead_lease: status.lease,
            last_release: status.last_release,
            expired_lease: status.expired_lease,
            last_end: status.last_end,
            client_questions,
            settings,
            capable: cap.capable,
            missing: cap.missing,
            capable_note: cap.note,
        })
    }
}

fn reason(kind: &str, r: TaskRow) -> DemandReason {
    DemandReason {
        kind: kind.into(),
        task: r.task,
        group: r.group_id,
        question: None,
        since: r.since,
    }
}

/// The unscoped lead's newest handoff doc in `p`, with its current
/// version's body and when that version was written.
async fn newest_lead_handoff(
    conn: &mut SqliteConnection,
    p: &ProjectRef,
) -> Result<Option<HandoffDoc>> {
    let docs: Vec<HandoffDoc> = sqlx::query_as(
        "SELECT d.path, v.body, v.created_at AS written_at FROM docs d \
         JOIN doc_versions v ON v.doc_id = d.id AND v.version = d.current_version \
         WHERE d.project_id = ? AND d.path LIKE 'handoffs/lead-%'",
    )
    .bind(&p.id)
    .fetch_all(conn)
    .await?;
    Ok(docs
        .into_iter()
        .filter(|d| is_lead_handoff_path(&d.path))
        .max_by(|a, b| a.path.cmp(&b.path)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lead_handoff_paths() {
        assert!(is_lead_handoff_path("handoffs/lead-2026-12-25"));
        assert!(!is_lead_handoff_path("handoffs/lead-2026-12-25-memory"));
        assert!(!is_lead_handoff_path("handoffs/lead-2026-12-2"));
        assert!(!is_lead_handoff_path("handoffs/lead-notes"));
        assert!(!is_lead_handoff_path("design/lead-2026-12-25"));
    }

    #[test]
    fn task_refs_are_whole_words() {
        let text = "1. WEB-12 to claude: next.\n2. group `WEB-3` (WEB-12 again); \
                    see AB-2511, xWEB-4, WEB-5x, WEB-, my-WEB-6 and WEB-7.\n\
                    - WEB_2-8 then WEB-9-10";
        assert_eq!(
            task_refs(text),
            ["WEB-12", "WEB-3", "AB-2511", "xWEB-4", "WEB-7", "WEB_2-8"]
        );
    }

    #[test]
    fn finished_parses_and_refuses() {
        let f = parse_finished(
            "01a251ef-0000-7000-8000-000000000001@2026-12-25T01:00:00Z, \
             01A251EF-0000-7000-8000-000000000001@2026-12-25T02:00:00Z",
        )
        .unwrap();
        let m = finished_map(&f).unwrap();
        assert_eq!(m.len(), 1);
        assert_eq!(m["01a251ef-0000-7000-8000-000000000001"], 1_798_164_000_000);
        assert!(parse_finished("nope").is_err());
        assert!(finished_map(&parse_finished("x@2026-12-25T01:00:00Z").unwrap()).is_err());
        assert!(
            finished_map(&parse_finished("01a251ef-0000-7000-8000-000000000001@soon").unwrap())
                .is_err()
        );
    }
}
