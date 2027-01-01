//! The client capability registry, project lead settings and the
//! no-capable-client alert (AB-2531).
//!
//! An autobahn-client service registers itself with `register_client`: its
//! id (a uuid it keeps per state directory), display name, version,
//! capability `tags`, display-only `facts` and the projects it may lead
//! (`lead_projects`), and optionally its automatic-work budget summary
//! (`budget`, AB-5349), which only the client's owner and an admin read
//! back. A project's `lead.requires` lists tags; a client is
//! **capable** for the project when the project is in its `lead_projects`,
//! it has every required tag and it is alive (seen within
//! [`CLIENT_ALIVE_MINUTES`]). `lead_demand` with `client` moves the client's
//! `last_seen` and reports `capable` and `missing`; `claim_lead` with
//! `client` refuses an incapable one. The background loop deletes clients
//! unseen for [`CLIENT_RETENTION_DAYS`] and raises one alert per project
//! that needs a lead while no capable client is alive. Design: project doc
//! `design/lead-sessions-in-tmux`, section 7; `docs/design.md`, "Client
//! registry and lead placement".

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::SqliteConnection;

use super::lead_demand::LeadDemandQuery;
use super::leads::normalize_client;
use super::projects::{ProjectRef, find_project};
use super::tasks::MINUTE_MS;
use super::{EventScope, Service, new_id};
use crate::error::{Error, Result};
use crate::model::{Actor, INTAKE_TRUSTED, LeadSettings, ts};
pub use autobahn_types::budget::BudgetReport;

/// A client is alive while its `last_seen` is at most this old.
pub const CLIENT_ALIVE_MINUTES: i64 = 5;
/// A client unseen for this long is deleted by the background loop.
pub const CLIENT_RETENTION_DAYS: i64 = 30;
/// The default of `serve --no-lead-alert-minutes`.
pub const DEFAULT_NO_LEAD_ALERT_MINUTES: i64 = 30;
/// Most tags one client may register.
pub const MAX_CLIENT_TAGS: usize = 64;
/// Most tags a project's `lead.requires` may list.
pub const MAX_REQUIRED_TAGS: usize = 32;
/// Longest tag.
const MAX_TAG: usize = 64;
/// Most projects one client may lead.
const MAX_LEAD_PROJECTS: usize = 100;
/// Longest display name and version.
const MAX_DISPLAY: usize = 100;
const MAX_VERSION: usize = 64;
/// Largest `facts` object, as compact JSON.
const MAX_FACTS_BYTES: usize = 2048;
const DAY_MS: i64 = 24 * 60 * MINUTE_MS;

/// Check and normalize capability tags: each trimmed and lower-cased, 1-64
/// characters of a-z, 0-9 and `:-_./+=`; duplicates dropped; sorted.
pub(crate) fn normalize_tags(tags: &[String], max: usize, what: &str) -> Result<Vec<String>> {
    let mut out: Vec<String> = Vec::with_capacity(tags.len());
    for t in tags {
        let t = t.trim().to_ascii_lowercase();
        let ok = !t.is_empty()
            && t.len() <= MAX_TAG
            && t.chars()
                .all(|c| c.is_ascii_alphanumeric() || ":-_./+=".contains(c));
        if !ok {
            return Err(Error::Invalid(format!(
                "{what}: each tag is 1-{MAX_TAG} characters of a-z, 0-9 and ':-_./+=': {t:?}"
            )));
        }
        out.push(t);
    }
    out.sort();
    out.dedup();
    if out.len() > max {
        return Err(Error::Invalid(format!(
            "{what}: at most {max} tags, got {}",
            out.len()
        )));
    }
    Ok(out)
}

/// A change to a project's lead settings, in `update_project`. Each field
/// left out keeps its value.
#[derive(Debug, Default, Clone, Deserialize, JsonSchema)]
pub struct LeadSettingsUpdate {
    /// False: no automatic lead for the project on any client.
    #[serde(default)]
    pub enabled: Option<bool>,
    /// Replaces the tags a client must all have, e.g. ["os:macos",
    /// "worker:claude"]. An empty list requires none.
    #[serde(default)]
    pub requires: Option<Vec<String>>,
    /// Whether an unattended lead may merge.
    #[serde(default)]
    pub allow_merge: Option<bool>,
    /// Whether an unattended lead may release without a per-release owner
    /// question.
    #[serde(default)]
    pub allow_release: Option<bool>,
}

/// A `register_client` call, after the client id.
#[derive(Debug, Default, Clone, Deserialize, JsonSchema)]
pub struct NewClientRegistration {
    /// The machine's name as dispatch records it (`--machine` or the host
    /// name). 1-100 characters.
    pub display: String,
    /// The autobahn-client version.
    pub version: String,
    /// Capability tags, e.g. "os:macos", "arch:aarch64", "worker:claude",
    /// "isolated:claude", "label:gpu". Replaces the registered list.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Facts shown beside the tags and never matched, e.g. {"cores": 24,
    /// "mem_gb": 128}. A JSON object of at most 2 KiB. Omitted: {}.
    #[serde(default)]
    pub facts: Option<serde_json::Map<String, serde_json::Value>>,
    /// Keys of the projects this client may lead (client.toml's enabled
    /// `[leads.projects]`). Each must be a project the caller can see.
    /// Replaces the registered list.
    #[serde(default)]
    pub lead_projects: Vec<String>,
    /// The automatic-work budget of each `[subscriptions]` entry of
    /// client.toml (AB-5349): config keys, shares, percentages and the
    /// standing, never a token, path or account name. Replaces the stored
    /// one; omitted clears it. Returned by list_clients only to the
    /// client's owner and to an admin.
    #[serde(default)]
    pub budget: Option<BudgetReport>,
}

/// A registered client.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ClientInfo {
    /// The client's id.
    pub id: String,
    /// The actor that registered it, e.g. "alice/autobahn-client".
    pub owner: String,
    pub display: String,
    pub version: String,
    pub tags: Vec<String>,
    pub facts: serde_json::Map<String, serde_json::Value>,
    /// Keys of the projects it may lead that the reader can see.
    pub lead_projects: Vec<String>,
    /// True while `last_seen` is at most 5 minutes old.
    pub alive: bool,
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub first_seen: i64,
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub last_seen: i64,
    /// The last register_client call.
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub registered_at: i64,
    /// Its budget summary as last registered (AB-5349). Only for the
    /// client's owner (any actor of the same person) and an admin; absent
    /// for everyone else, and when the client sent none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget: Option<BudgetReport>,
    /// A budget summary is stored but this server cannot read it. Only
    /// for a reader who would get `budget`; absent when false.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub budget_unreadable: bool,
}

/// Whether a client can lead a project, for `lead_demand` and `claim_lead`.
#[derive(Debug, Clone, Default)]
pub(crate) struct Capability {
    pub capable: bool,
    /// Required tags the client lacks; every required tag for a client
    /// that is not registered.
    pub missing: Vec<String>,
    /// Why it is not capable, when it is not.
    pub note: Option<String>,
}

/// A no-capable-client alert.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct LeadAlert {
    pub id: String,
    pub project: String,
    /// "no client can lead AB: needs os:macos; capable clients: none
    /// registered".
    pub text: String,
    /// When the condition began: the latest of the oldest demand, the last
    /// moment a capable client was alive and the last lead session's end.
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub since: i64,
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub raised_at: i64,
    /// When it cleared itself; none while open.
    #[serde(serialize_with = "ts::ser_opt")]
    #[schemars(with = "Option<String>")]
    pub cleared_at: Option<i64>,
    /// capable_client_alive, demand_ended, lease_held, lead_disabled or
    /// project_inactive.
    pub cleared_reason: Option<String>,
    /// The lead_alert notification it queued.
    pub notification: Option<String>,
}

/// What one pass of [`Service::check_lead_alerts`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LeadAlertSweep {
    pub raised: u64,
    pub cleared: u64,
}

#[derive(sqlx::FromRow)]
struct ClientRow {
    id: String,
    owner: String,
    owner_user: String,
    display: String,
    version: String,
    tags: String,
    facts: String,
    lead_projects: String,
    budget: Option<String>,
    first_seen: i64,
    last_seen: i64,
    registered_at: i64,
}

impl ClientRow {
    fn tags(&self) -> Vec<String> {
        serde_json::from_str(&self.tags).unwrap_or_default()
    }

    fn project_ids(&self) -> Vec<String> {
        serde_json::from_str(&self.lead_projects).unwrap_or_default()
    }

    fn alive(&self, now: i64) -> bool {
        now - self.last_seen <= CLIENT_ALIVE_MINUTES * MINUTE_MS
    }
}

const CLIENT_SELECT: &str = "SELECT c.id, an.display AS owner, \
    a.user_id AS owner_user, c.display, c.version, c.tags, c.facts, c.lead_projects, \
    c.budget, c.first_seen, c.last_seen, c.registered_at \
    FROM clients c JOIN actors a ON a.id = c.actor_id \
    JOIN actor_names an ON an.id = c.actor_id";

async fn client_row(conn: &mut SqliteConnection, id: &str) -> Result<Option<ClientRow>> {
    let sql = format!("{CLIENT_SELECT} WHERE c.id = ?");
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(conn)
        .await?)
}

/// The clients whose `lead_projects` holds `project_id`, by display.
async fn project_client_rows(
    conn: &mut SqliteConnection,
    project_id: &str,
) -> Result<Vec<ClientRow>> {
    let sql = format!(
        "{CLIENT_SELECT} WHERE EXISTS (SELECT 1 FROM json_each(c.lead_projects) j \
         WHERE j.value = ?) ORDER BY c.display, c.id"
    );
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(project_id)
        .fetch_all(conn)
        .await?)
}

/// Whether the user `user_id` can see projects of `customer_id`: an admin,
/// or a member. A client's owner must still see the project for the client
/// to be capable, so removing a member stops their clients from leading.
async fn user_sees(conn: &mut SqliteConnection, user_id: &str, customer_id: &str) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM users u WHERE u.id = ?1 AND (u.is_admin = 1 \
         OR EXISTS (SELECT 1 FROM customer_members m WHERE m.user_id = ?1 \
         AND m.customer_id = ?2)))",
    )
    .bind(user_id)
    .bind(customer_id)
    .fetch_one(conn)
    .await?)
}

/// A project's lead settings.
pub(crate) async fn lead_settings(
    conn: &mut SqliteConnection,
    project_id: &str,
) -> Result<LeadSettings> {
    let (enabled, requires, allow_merge, allow_release): (bool, String, bool, bool) =
        sqlx::query_as(
            "SELECT lead_enabled, lead_requires, lead_allow_merge, lead_allow_release \
             FROM projects WHERE id = ?",
        )
        .bind(project_id)
        .fetch_one(conn)
        .await?;
    Ok(LeadSettings {
        enabled,
        requires: serde_json::from_str(&requires).unwrap_or_default(),
        allow_merge,
        allow_release,
    })
}

/// The tags of `requires` that `tags` lacks, in `requires` order.
fn missing_tags(requires: &[String], tags: &[String]) -> Vec<String> {
    requires
        .iter()
        .filter(|r| !tags.contains(r))
        .cloned()
        .collect()
}

/// Whether `row` would be capable for `p` but for liveness: it leads `p`,
/// its owner sees `p`, and it has every tag in `requires`.
async fn matches(
    conn: &mut SqliteConnection,
    row: &ClientRow,
    p: &ProjectRef,
    requires: &[String],
) -> Result<bool> {
    Ok(row.project_ids().contains(&p.id)
        && missing_tags(requires, &row.tags()).is_empty()
        && user_sees(conn, &row.owner_user, &p.customer_id).await?)
}

/// Whether a client that could lead `p` (it lists `p`, has every required
/// tag and its owner sees `p`) is alive at `now`: the half of
/// `check_lead_alerts`'s test the stuck scan's `demand_unserved` needs.
pub(crate) async fn capable_client_alive(
    conn: &mut SqliteConnection,
    p: &ProjectRef,
    now: i64,
) -> Result<bool> {
    let requires = lead_settings(conn, &p.id).await?.requires;
    for row in project_client_rows(conn, &p.id).await? {
        if row.alive(now) && matches(conn, &row, p, &requires).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether client `client` can lead `p` now, asked by `actor`. A client
/// registered by another person is treated as not registered, so one
/// person cannot borrow another's client.
pub(crate) async fn capability(
    conn: &mut SqliteConnection,
    actor: &Actor,
    p: &ProjectRef,
    client: &str,
    now: i64,
) -> Result<Capability> {
    let settings = lead_settings(conn, &p.id).await?;
    let requires = settings.requires;
    let row = client_row(conn, client)
        .await?
        .filter(|r| r.owner_user == actor.user_id);
    let Some(row) = row else {
        return Ok(Capability {
            capable: false,
            missing: requires,
            note: Some(format!(
                "client {client} is not registered (register_client) by this user"
            )),
        });
    };
    let missing = missing_tags(&requires, &row.tags());
    let note = if !row.project_ids().contains(&p.id) {
        Some(format!(
            "{} is not in client {client}'s lead_projects",
            p.key
        ))
    } else if !user_sees(conn, &row.owner_user, &p.customer_id).await? {
        Some(format!(
            "client {client}'s owner {} cannot see {}",
            row.owner, p.key
        ))
    } else if !missing.is_empty() {
        Some(format!(
            "client {client} lacks the tags {} that {} requires",
            missing.join(", "),
            p.key
        ))
    } else if !row.alive(now) {
        Some(format!(
            "client {client} is stale: last seen {}, more than {CLIENT_ALIVE_MINUTES} minutes ago",
            ts::fmt(row.last_seen)
        ))
    } else {
        None
    };
    Ok(Capability {
        capable: note.is_none(),
        missing,
        note,
    })
}

/// The actor the background loop reads `lead_demand` as: an admin that
/// exists only in memory and is never recorded.
pub(crate) fn system_actor() -> Actor {
    Actor {
        id: "server-lead-alerts".into(),
        user_id: "server-lead-alerts".into(),
        handle: "server".into(),
        kind: "agent".into(),
        display: "server".into(),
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

pub(crate) fn check_text(what: &str, s: &str, max: usize) -> Result<String> {
    let s = s.trim();
    if s.is_empty() || s.chars().count() > max || s.chars().any(char::is_control) {
        return Err(Error::Invalid(format!(
            "{what} must be 1-{max} characters with no control characters"
        )));
    }
    Ok(s.to_string())
}

impl Service {
    /// Register (or re-register) client `client` as `actor`: upsert its
    /// display, version, tags, facts, lead projects and budget, and move
    /// `last_seen`. A client id registered by another actor is refused.
    pub async fn register_client(
        &self,
        actor: &Actor,
        client: &str,
        r: &NewClientRegistration,
    ) -> Result<ClientInfo> {
        actor.refuse_job_worker("register_client")?;
        if actor.is_held() {
            return Err(Error::Forbidden(format!(
                "{} is held and cannot register a client; a lead needs a trusted actor",
                actor.display
            )));
        }
        let id = normalize_client(Some(client))?
            .ok_or_else(|| Error::Invalid("client id is required".into()))?;
        let display = check_text("display", &r.display, MAX_DISPLAY)?;
        let version = check_text("version", &r.version, MAX_VERSION)?;
        let tags = normalize_tags(&r.tags, MAX_CLIENT_TAGS, "tags")?;
        let facts = serde_json::Value::Object(r.facts.clone().unwrap_or_default()).to_string();
        if facts.len() > MAX_FACTS_BYTES {
            return Err(Error::Invalid(format!(
                "facts must be at most {MAX_FACTS_BYTES} bytes as JSON, got {}",
                facts.len()
            )));
        }
        if r.lead_projects.len() > MAX_LEAD_PROJECTS {
            return Err(Error::Invalid(format!(
                "at most {MAX_LEAD_PROJECTS} lead_projects, got {}",
                r.lead_projects.len()
            )));
        }
        let budget = match &r.budget {
            Some(b) => {
                b.validate().map_err(Error::Invalid)?;
                Some(serde_json::to_string(b).expect("a budget report serializes"))
            }
            None => None,
        };
        let mut tx = self.write_tx().await?;
        let mut project_ids: Vec<String> = Vec::new();
        for key in &r.lead_projects {
            let p = find_project(&mut tx, actor, key.trim()).await?;
            if !project_ids.contains(&p.id) {
                project_ids.push(p.id);
            }
        }
        let owner: Option<String> = sqlx::query_scalar("SELECT actor_id FROM clients WHERE id = ?")
            .bind(&id)
            .fetch_optional(&mut *tx)
            .await?;
        if owner.as_deref().is_some_and(|o| o != actor.id) {
            return Err(Error::Forbidden(format!(
                "client {id} is registered by another actor; a client registers with its own \
                 token, and a new state directory makes a new client id"
            )));
        }
        let now = self.clock.now();
        sqlx::query(
            "INSERT INTO clients (id, actor_id, display, version, tags, facts, lead_projects, \
             budget, first_seen, last_seen, registered_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT (id) DO UPDATE SET display = excluded.display, \
             version = excluded.version, tags = excluded.tags, facts = excluded.facts, \
             lead_projects = excluded.lead_projects, budget = excluded.budget, \
             last_seen = MAX(clients.last_seen, excluded.last_seen), \
             registered_at = excluded.registered_at",
        )
        .bind(&id)
        .bind(&actor.id)
        .bind(&display)
        .bind(&version)
        .bind(serde_json::to_string(&tags).expect("a list of strings serializes"))
        .bind(&facts)
        .bind(serde_json::to_string(&project_ids).expect("a list of strings serializes"))
        .bind(&budget)
        .bind(now)
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        let row = client_row(&mut tx, &id)
            .await?
            .expect("the client was just written");
        let info = self.client_info(&mut tx, actor, row, now).await?;
        tx.commit().await?;
        Ok(info)
    }

    async fn client_info(
        &self,
        conn: &mut SqliteConnection,
        reader: &Actor,
        row: ClientRow,
        now: i64,
    ) -> Result<ClientInfo> {
        let mut keys = Vec::new();
        for pid in row.project_ids() {
            let k: Option<(String, String)> =
                sqlx::query_as("SELECT key, customer_id FROM projects WHERE id = ?")
                    .bind(&pid)
                    .fetch_optional(&mut *conn)
                    .await?;
            if let Some((key, customer_id)) = k
                && (reader.is_admin || user_sees(conn, &reader.user_id, &customer_id).await?)
            {
                keys.push(key);
            }
        }
        let alive = row.alive(now);
        let tags = row.tags();
        // A subscription's name and usage are its owner's business: a
        // reader who shares a project with the client sees the client, not
        // its budget (AB-5349).
        // A job's worker token and a held actor of the owner do not get it
        // either: the owner's own sessions and the web UI do.
        let may_read = (reader.is_admin || reader.user_id == row.owner_user)
            && reader.refuse_job_worker("budget").is_ok()
            && !reader.is_held();
        let stored = may_read.then_some(row.budget.as_deref()).flatten();
        let budget: Option<BudgetReport> = stored.and_then(|b| match serde_json::from_str(b) {
            Ok(r) => Some(r),
            Err(e) => {
                tracing::warn!(
                    "client {}: its stored budget summary cannot be read: {e}",
                    row.id
                );
                None
            }
        });
        let budget_unreadable = stored.is_some() && budget.is_none();
        Ok(ClientInfo {
            budget,
            budget_unreadable,
            facts: serde_json::from_str(&row.facts).unwrap_or_default(),
            id: row.id,
            owner: row.owner,
            display: row.display,
            version: row.version,
            tags,
            lead_projects: keys,
            alive,
            first_seen: row.first_seen,
            last_seen: row.last_seen,
            registered_at: row.registered_at,
        })
    }

    /// The clients that may lead `project`, by display: visible to anyone
    /// who can see the project, each with its budget summary only for the
    /// client's owner and an admin.
    pub async fn list_clients(&self, actor: &Actor, project: &str) -> Result<Vec<ClientInfo>> {
        let p = self.resolve_project(actor, project).await?;
        let now = self.clock.now();
        let mut conn = self.pool.acquire().await?;
        let rows = project_client_rows(&mut conn, &p.id).await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push(self.client_info(&mut conn, actor, row, now).await?);
        }
        Ok(out)
    }

    /// Move `client`'s `last_seen` to now, when a token of the person who
    /// registered it calls. Returns whether a row moved.
    pub(crate) async fn touch_client(&self, actor: &Actor, client: &str) -> Result<bool> {
        let mut tx = self.write_tx().await?;
        let n = sqlx::query(
            "UPDATE clients SET last_seen = MAX(last_seen, ?) WHERE id = ? \
             AND actor_id IN (SELECT id FROM actors WHERE user_id = ?)",
        )
        .bind(self.clock.now())
        .bind(client)
        .bind(&actor.user_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(n > 0)
    }

    /// Delete clients unseen for [`CLIENT_RETENTION_DAYS`]. Returns how
    /// many.
    pub async fn sweep_stale_clients(&self) -> Result<u64> {
        let cutoff = self.clock.now() - CLIENT_RETENTION_DAYS * DAY_MS;
        let mut tx = self.write_tx().await?;
        let n = sqlx::query("DELETE FROM clients WHERE last_seen < ?")
            .bind(cutoff)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        tx.commit().await?;
        Ok(n)
    }

    /// Raise or clear the no-capable-client alert of every project. An
    /// alert is raised, once, for an active project with `lead.enabled`
    /// whose `lead_demand` is needed, with no lead lease held and no
    /// capable client alive, when that has lasted `threshold_minutes`
    /// (measured from the latest of the oldest demand, the last moment a
    /// capable client was alive and the last lead session's end). It queues
    /// a `lead_alert` notification. An open alert is cleared, with the time
    /// and the reason, as soon as any of those conditions stops holding.
    pub async fn check_lead_alerts(&self, threshold_minutes: i64) -> Result<LeadAlertSweep> {
        let threshold = threshold_minutes.max(0) * MINUTE_MS;
        let sys = system_actor();
        let mut sweep = LeadAlertSweep::default();
        let projects: Vec<(String, String, String, String, bool, bool)> = sqlx::query_as(
            "SELECT id, customer_id, key, status, lead_enabled, merged_into IS NOT NULL \
             FROM projects ORDER BY key",
        )
        .fetch_all(&self.pool)
        .await?;
        let open: BTreeMap<String, String> = sqlx::query_as::<_, (String, String)>(
            "SELECT project_id, id FROM lead_alerts WHERE cleared_at IS NULL",
        )
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .collect();
        for (id, customer_id, key, status, enabled, merged) in projects {
            let p = ProjectRef {
                id,
                customer_id,
                key,
            };
            let alert = open.get(&p.id);
            let clear = |reason: &'static str| (alert.cloned(), reason);
            let off = if merged || status != "active" {
                Some(clear("project_inactive"))
            } else if !enabled {
                Some(clear("lead_disabled"))
            } else {
                None
            };
            if let Some((a, reason)) = off {
                if let Some(a) = a {
                    self.clear_lead_alert(&p, &a, reason).await?;
                    sweep.cleared += 1;
                }
                continue;
            }
            let demand = self
                .lead_demand(&sys, &p.key, &LeadDemandQuery::default())
                .await?;
            let now = self.clock.now();
            let reason = if demand.lead_lease.is_some() {
                Some("lease_held")
            } else if !demand.needed {
                Some("demand_ended")
            } else {
                None
            };
            let mut conn = self.pool.acquire().await?;
            let requires = lead_settings(&mut conn, &p.id).await?.requires;
            let rows = project_client_rows(&mut conn, &p.id).await?;
            let mut capable = Vec::new();
            let mut lacking = 0usize;
            for row in rows {
                if matches(&mut conn, &row, &p, &requires).await? {
                    capable.push(row);
                } else {
                    lacking += 1;
                }
            }
            drop(conn);
            let reason = reason.or_else(|| {
                capable
                    .iter()
                    .any(|r| r.alive(now))
                    .then_some("capable_client_alive")
            });
            if let Some(reason) = reason {
                if let Some(a) = alert {
                    self.clear_lead_alert(&p, a, reason).await?;
                    sweep.cleared += 1;
                }
                continue;
            }
            if alert.is_some() {
                continue;
            }
            let last = capable.iter().max_by_key(|r| r.last_seen);
            let since = [
                demand.oldest_since,
                last.map(|r| r.last_seen + CLIENT_ALIVE_MINUTES * MINUTE_MS),
                demand.last_end.as_ref().map(|e| e.at),
            ]
            .into_iter()
            .flatten()
            .max()
            .unwrap_or(now);
            if now - since < threshold {
                continue;
            }
            let needs = if requires.is_empty() {
                "needs no tags".to_string()
            } else {
                format!("needs {}", requires.join(", "))
            };
            let clients = match last {
                Some(r) => format!(
                    "none alive, last seen {} ({})",
                    ts::fmt(r.last_seen),
                    r.display
                ),
                None => "none registered".to_string(),
            };
            let lacking = match lacking {
                0 => String::new(),
                1 => format!(
                    "; 1 other client lists {} but lacks a required tag or access",
                    p.key
                ),
                n => format!(
                    "; {n} other clients list {} but lack a required tag or access",
                    p.key
                ),
            };
            let text = format!(
                "no client can lead {}: {needs}; capable clients: {clients}{lacking}",
                p.key
            );
            self.raise_lead_alert(&p, &text, since).await?;
            sweep.raised += 1;
        }
        Ok(sweep)
    }

    async fn raise_lead_alert(&self, p: &ProjectRef, text: &str, since: i64) -> Result<()> {
        let id = new_id();
        let now = self.clock.now();
        let mut tx = self.write_tx().await?;
        sqlx::query(
            "INSERT INTO lead_alerts (id, project_id, text, since, raised_at) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(&p.id)
        .bind(text)
        .bind(since)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        let scope = EventScope {
            customer_id: &p.customer_id,
            project_id: Some(&p.id),
            ..Default::default()
        };
        self.record(
            &mut tx,
            None,
            scope,
            "lead_alert_raised",
            json!({ "alert": id, "text": text, "since": ts::fmt(since) }),
        )
        .await?;
        tx.commit().await?;
        // Queued after the alert commits: a failure here leaves the alert
        // in the inbox without a push, which the next pass does not retry.
        match self.queue_lead_alert(&p.key, None, text).await {
            Ok(n) => {
                sqlx::query("UPDATE lead_alerts SET notification_id = ? WHERE id = ?")
                    .bind(&n)
                    .bind(&id)
                    .execute(&self.pool)
                    .await?;
            }
            Err(e) => {
                tracing::error!(project = %p.key, error = %e, "queueing a lead alert failed")
            }
        }
        Ok(())
    }

    async fn clear_lead_alert(&self, p: &ProjectRef, id: &str, reason: &str) -> Result<()> {
        let mut tx = self.write_tx().await?;
        let n = sqlx::query(
            "UPDATE lead_alerts SET cleared_at = ?, cleared_reason = ? \
             WHERE id = ? AND cleared_at IS NULL",
        )
        .bind(self.clock.now())
        .bind(reason)
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if n > 0 {
            let scope = EventScope {
                customer_id: &p.customer_id,
                project_id: Some(&p.id),
                ..Default::default()
            };
            self.record(
                &mut tx,
                None,
                scope,
                "lead_alert_cleared",
                json!({ "alert": id, "reason": reason }),
            )
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// No-capable-client alerts of the projects `actor` can see, newest
    /// first: open ones only, or with `include_cleared` the cleared ones
    /// too. `project` narrows to one project.
    pub async fn lead_alerts(
        &self,
        actor: &Actor,
        project: Option<&str>,
        include_cleared: bool,
    ) -> Result<Vec<LeadAlert>> {
        let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
            "SELECT a.id, p.key AS project, a.text, a.since, a.raised_at, a.cleared_at, \
             a.cleared_reason, a.notification_id AS notification \
             FROM lead_alerts a JOIN projects p ON p.id = a.project_id WHERE 1=1",
        );
        super::push_visible(&mut qb, actor, "p.customer_id");
        if let Some(key) = project {
            let p = self.resolve_project(actor, key).await?;
            qb.push(" AND a.project_id = ").push_bind(p.id);
        } else {
            // What is left of a merged project is in no listing; its alerts
            // are read only by naming its `_MERGED` key.
            qb.push(" AND p.merged_into IS NULL");
        }
        if !include_cleared {
            qb.push(" AND a.cleared_at IS NULL");
        }
        qb.push(" ORDER BY a.raised_at DESC, a.id DESC LIMIT 200");
        let rows: Vec<AlertRow> = qb.build_query_as().fetch_all(&self.pool).await?;
        Ok(rows
            .into_iter()
            .map(|r| LeadAlert {
                id: r.id,
                project: r.project,
                text: r.text,
                since: r.since,
                raised_at: r.raised_at,
                cleared_at: r.cleared_at,
                cleared_reason: r.cleared_reason,
                notification: r.notification,
            })
            .collect())
    }
}

#[derive(sqlx::FromRow)]
struct AlertRow {
    id: String,
    project: String,
    text: String,
    since: i64,
    raised_at: i64,
    cleared_at: Option<i64>,
    cleared_reason: Option<String>,
    notification: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_are_normalized() {
        let t = normalize_tags(
            &[" OS:macos".into(), "label:gpu".into(), "os:macos".into()],
            10,
            "tags",
        )
        .unwrap();
        assert_eq!(t, ["label:gpu", "os:macos"]);
        assert!(normalize_tags(&["a b".into()], 10, "tags").is_err());
        assert!(normalize_tags(&["".into()], 10, "tags").is_err());
        assert!(normalize_tags(&["a".into(), "b".into()], 1, "tags").is_err());
    }

    #[test]
    fn missing_keeps_requires_order() {
        let r = ["os:macos".to_string(), "label:gpu".into(), "arch:x".into()];
        assert_eq!(
            missing_tags(&r, &["arch:x".to_string()]),
            ["os:macos", "label:gpu"]
        );
    }
}
