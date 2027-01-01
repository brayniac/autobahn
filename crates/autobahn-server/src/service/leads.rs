//! Lead leases (AB-2510): at most one lead session per project and scope.
//!
//! A lead session claims the lease with `claim_lead`, keeps it with
//! `renew_lead` or `record_lead_usage`, and gives it up with `release_lead`,
//! which stores the release (session, time, handoff doc) for `lead_demand`.
//! A lease expires 30 minutes after its last renewal, as a task lease does.
//! The client that launches an automatic lead first takes a 5-minute launch
//! reservation (`reserve`), which the lead's own claim with the same session
//! converts to the lease. Design: project doc `design/lead-sessions-in-tmux`,
//! sections 2, 4 and 7; `docs/design.md`, "Lead leases".

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::SqliteConnection;

use super::accounting::check_stream_ids;
use super::clients::{capability, lead_settings};
use super::projects::{ProjectRef, refuse_merged};
use super::tasks::MINUTE_MS;
use super::token_holders::note_lead_lease;
use super::{EventScope, Service};
use crate::error::{Error, Result};
use crate::model::{Actor, ts};

/// How long a lead lease lasts after a claim or a renewal.
pub const LEAD_LEASE_MINUTES: i64 = 30;
/// How long a launch reservation lasts. It is not renewed.
pub const LEAD_RESERVATION_MINUTES: i64 = 5;
/// Longest scope, client id and handoff path accepted.
const MAX_SCOPE: usize = 40;
const MAX_CLIENT_ID: usize = 128;
const MAX_HANDOFF_PATH: usize = 512;

/// A `claim_lead` call, after the project.
#[derive(Debug, Default, Clone, Deserialize, JsonSchema)]
pub struct NewLeadClaim {
    /// Topic scope, e.g. "memory": 1-40 characters of a-z, 0-9 or '-'.
    /// Omit (or empty) for the whole project. Scoped and unscoped leases are
    /// independent.
    #[serde(default)]
    pub scope: Option<String>,
    /// The lead session's id (letters, digits, '-' or '_').
    pub session: String,
    /// The autobahn-client registry id of the client that launched the
    /// session, for an automatic lead. Shown to anyone the claim refuses.
    #[serde(default)]
    pub client: Option<String>,
    /// Take the lease over from another session. Recorded as forced_over.
    #[serde(default)]
    pub force: bool,
    /// Take a 5-minute launch reservation instead of the lease. Needs
    /// client. A later claim by the same session converts it to the lease.
    #[serde(default)]
    pub reserve: bool,
}

/// A `release_lead` call, after the project.
#[derive(Debug, Default, Clone, Deserialize, JsonSchema)]
pub struct NewLeadRelease {
    /// Scope of the lease; omit for the whole project.
    #[serde(default)]
    pub scope: Option<String>,
    /// The session that holds the lease.
    pub session: String,
    /// Path of the lead handoff doc this session wrote, e.g.
    /// "handoffs/lead-2026-12-25".
    #[serde(default)]
    pub handoff_path: Option<String>,
    /// That doc's version. Needs handoff_path.
    #[serde(default)]
    pub handoff_version: Option<i64>,
}

/// Who holds a lead lease or reservation.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct LeadLease {
    pub project: String,
    /// None for the whole project.
    pub scope: Option<String>,
    /// The holder's actor, e.g. "alice/claude-code".
    pub holder: String,
    pub session: String,
    pub client: Option<String>,
    /// True for a launch reservation, false for the lease.
    pub reserved: bool,
    /// When this session took the lease (or the reservation).
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub since: i64,
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub expires_at: i64,
}

/// What `claim_lead` returns.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct LeadClaim {
    pub lease: LeadLease,
    /// True when this claim converted the session's launch reservation.
    pub converted: bool,
    /// With force, the lease or reservation this claim took over.
    pub forced_over: Option<LeadLease>,
}

/// The last release of a lead lease.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct LeadRelease {
    pub project: String,
    pub scope: Option<String>,
    /// The actor that released, e.g. "alice/claude-code".
    pub by: String,
    pub session: String,
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub at: i64,
    pub handoff_path: Option<String>,
    pub handoff_version: Option<i64>,
}

/// How the last lead session on a lease ended (AB-2543): released with
/// `release_lead`, or lost because the lease expired.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct LeadEnd {
    /// "released": the session gave the lease up with `release_lead`, the
    /// server's half of a clean suspend. "expired": the lease (or launch
    /// reservation) ran out without a release, so the session died, was
    /// killed or lost its connection.
    pub kind: String,
    /// The holder's actor, e.g. "alice/claude-code".
    pub by: String,
    pub session: String,
    /// When it was released, or when the lease expired.
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub at: i64,
}

/// A project's lead lease for one scope: the live holder, if any, and the
/// last release.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct LeadStatus {
    pub project: String,
    pub scope: Option<String>,
    pub lease: Option<LeadLease>,
    pub last_release: Option<LeadRelease>,
    /// A lease or reservation past its expiry that the sweep has not cleared
    /// yet. It is not held: `lease` is none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expired_lease: Option<LeadLease>,
    /// How the last session to hold the lease ended: the newer of the last
    /// release and the last expiry the server recorded. None when no session
    /// has ended yet. An unswept expiry is in `expired_lease`, not here.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_end: Option<LeadEnd>,
}

#[derive(sqlx::FromRow)]
struct Row {
    actor_id: Option<String>,
    holder: Option<String>,
    holder_user: Option<String>,
    session_id: Option<String>,
    client_id: Option<String>,
    reserved: bool,
    since: Option<i64>,
    expires_at: Option<i64>,
    released_by: Option<String>,
    released_user: Option<String>,
    released_session_id: Option<String>,
    released_at: Option<i64>,
    handoff_path: Option<String>,
    handoff_version: Option<i64>,
}

impl Row {
    fn lease(&self, p: &ProjectRef, scope: &str) -> Option<LeadLease> {
        self.actor_id.as_ref()?;
        Some(LeadLease {
            project: p.key.clone(),
            scope: scope_out(scope),
            holder: self.holder.clone().unwrap_or_else(|| "?".into()),
            session: self.session_id.clone().unwrap_or_default(),
            client: self.client_id.clone(),
            reserved: self.reserved,
            since: self.since.unwrap_or_default(),
            expires_at: self.expires_at.unwrap_or_default(),
        })
    }

    fn live(&self, now: i64) -> bool {
        self.actor_id.is_some() && self.expires_at.is_some_and(|e| e > now)
    }

    /// Whether `actor` with `session` is this row's holder: the same session
    /// id and the same person. Another agent token of the same person counts,
    /// so the lead's own claim converts the reservation its client took.
    fn held_by(&self, actor: &Actor, session: &str) -> bool {
        self.session_id.as_deref() == Some(session)
            && self.holder_user.as_deref() == Some(actor.user_id.as_str())
    }

    fn last_release(&self, p: &ProjectRef, scope: &str) -> Option<LeadRelease> {
        Some(LeadRelease {
            project: p.key.clone(),
            scope: scope_out(scope),
            by: self.released_by.clone().unwrap_or_else(|| "?".into()),
            session: self.released_session_id.clone()?,
            at: self.released_at?,
            handoff_path: self.handoff_path.clone(),
            handoff_version: self.handoff_version,
        })
    }
}

fn scope_out(scope: &str) -> Option<String> {
    (!scope.is_empty()).then(|| scope.to_string())
}

/// Trim and lower-case a scope; empty means the whole project, stored as ''.
fn normalize_scope(scope: Option<&str>) -> Result<String> {
    let s = scope.unwrap_or("").trim().to_ascii_lowercase();
    let ok = s.is_empty()
        || (s.len() <= MAX_SCOPE
            && s.chars()
                .next()
                .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            && s.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'));
    if ok {
        Ok(s)
    } else {
        Err(Error::Invalid(format!(
            "scope must be 1-{MAX_SCOPE} characters of a-z, 0-9 or '-', \
             starting with a letter or digit, or empty for the whole project: {s:?}"
        )))
    }
}

pub(super) fn normalize_client(client: Option<&str>) -> Result<Option<String>> {
    let Some(c) = client.map(str::trim).filter(|c| !c.is_empty()) else {
        return Ok(None);
    };
    let ok = c.len() <= MAX_CLIENT_ID
        && c.chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_');
    if !ok {
        return Err(Error::Invalid(format!(
            "client must be 1-{MAX_CLIENT_ID} letters, digits, '-' or '_'"
        )));
    }
    Ok(Some(c.to_string()))
}

/// "AB" or "AB (scope memory)".
fn lease_name(p: &ProjectRef, scope: &str) -> String {
    match scope {
        "" => p.key.clone(),
        s => format!("{} (scope {s})", p.key),
    }
}

/// "alice/claude-code, session S, client C, since T, until E".
fn holder_text(l: &LeadLease) -> String {
    let client = l
        .client
        .as_deref()
        .map(|c| format!(", client {c}"))
        .unwrap_or_default();
    format!(
        "{}, session {}{client}, since {}, until {}",
        l.holder,
        l.session,
        ts::fmt(l.since),
        ts::fmt(l.expires_at)
    )
}

fn lease_json(l: &LeadLease) -> serde_json::Value {
    json!({
        "holder": l.holder,
        "session": l.session,
        "client": l.client,
        "reserved": l.reserved,
        "since": ts::fmt(l.since),
        "expires_at": ts::fmt(l.expires_at),
    })
}

async fn fetch(conn: &mut SqliteConnection, project_id: &str, scope: &str) -> Result<Option<Row>> {
    Ok(sqlx::query_as(
        "SELECT l.actor_id, an.display AS holder, a.user_id AS holder_user, l.session_id, \
         l.client_id, l.reserved, l.since, l.expires_at, rn.display AS released_by, \
         ra.user_id AS released_user, l.released_session_id, l.released_at, \
         l.handoff_path, l.handoff_version \
         FROM lead_leases l \
         LEFT JOIN actor_names an ON an.id = l.actor_id \
         LEFT JOIN actors a ON a.id = l.actor_id \
         LEFT JOIN actor_names rn ON rn.id = l.released_actor_id \
         LEFT JOIN actors ra ON ra.id = l.released_actor_id \
         WHERE l.project_id = ? AND l.scope = ?",
    )
    .bind(project_id)
    .bind(scope)
    .fetch_optional(conn)
    .await?)
}

/// Refuse a claim naming a `client` that is not capable for the project
/// (design section 7, "Matching"): not registered by this person, the
/// project not in its `lead_projects`, a required tag missing, or stale. A
/// claim without `client` (a hand-run lead) is never checked.
async fn check_client_capable(
    conn: &mut SqliteConnection,
    actor: &Actor,
    project: &ProjectRef,
    client: Option<&str>,
    now: i64,
) -> Result<()> {
    let Some(client) = client else {
        return Ok(());
    };
    let c = capability(conn, actor, project, client, now).await?;
    match c.note {
        None => Ok(()),
        Some(why) => Err(Error::Forbidden(format!(
            "client {client} is not capable of leading {}: {why}",
            project.key
        ))),
    }
}

impl Service {
    /// Claim the lead lease on `project` for `c.session`, or with
    /// `c.reserve` a launch reservation. A claim by the session that holds
    /// the lease renews it; one by the session holding a reservation
    /// converts it to the lease. A lease or reservation of another session
    /// refuses the claim, naming the holder, unless `c.force`, which takes
    /// it over and records `lead_forced` with the previous holder.
    pub async fn claim_lead(
        &self,
        actor: &Actor,
        project: &str,
        c: &NewLeadClaim,
    ) -> Result<LeadClaim> {
        actor.refuse_job_worker("claim_lead")?;
        if actor.is_held() {
            return Err(Error::Forbidden(format!(
                "{} is held and cannot claim a lead lease; a lead needs a trusted actor",
                actor.display
            )));
        }
        let session = c.session.trim();
        check_stream_ids(session, None)?;
        let scope = normalize_scope(c.scope.as_deref())?;
        let client = normalize_client(c.client.as_deref())?;
        if c.reserve && client.is_none() {
            return Err(Error::Invalid(
                "a launch reservation (reserve) needs client, the launching client's id".into(),
            ));
        }
        let p = self.resolve_project(actor, project).await?;
        let mut tx = self.write_tx().await?;
        refuse_merged(&mut tx, &p.id).await?;
        // The off switch (AB-3708): a launch reservation is the automatic
        // launch's first step, so lead.enabled = false refuses it. A hand-run
        // lead claims without reserve and is unaffected.
        if c.reserve && !lead_settings(&mut tx, &p.id).await?.enabled {
            return Err(Error::Forbidden(format!(
                "{} has lead.enabled = false (update_project's lead settings): no \
                 automatic lead is launched for it, so no launch reservation is taken",
                p.key
            )));
        }
        check_client_capable(&mut tx, actor, &p, client.as_deref(), self.clock.now()).await?;
        let now = self.clock.now();
        let mut row = fetch(&mut tx, &p.id, &scope).await?;
        if let Some(r) = row
            .as_ref()
            .filter(|r| r.actor_id.is_some() && !r.live(now))
        {
            self.expire(&mut tx, &p, &scope, r).await?;
            row = fetch(&mut tx, &p.id, &scope).await?;
        }
        let held = row.as_ref().filter(|r| r.live(now));
        let lease_ms = if c.reserve {
            LEAD_RESERVATION_MINUTES
        } else {
            LEAD_LEASE_MINUTES
        } * MINUTE_MS;
        let mut forced_over = None;
        let mut converted = false;
        if let Some(r) = held {
            let current = r.lease(&p, &scope).expect("a live row has a holder");
            if r.held_by(actor, session) {
                match (r.reserved, c.reserve) {
                    // The lead's own claim converts its reservation.
                    (true, false) => converted = true,
                    // A renewal by the holder.
                    (false, false) => {
                        sqlx::query(
                            "UPDATE lead_leases SET expires_at = MAX(expires_at, ?), \
                             client_id = COALESCE(?, client_id) \
                             WHERE project_id = ? AND scope = ?",
                        )
                        .bind(now + lease_ms)
                        .bind(&client)
                        .bind(&p.id)
                        .bind(&scope)
                        .execute(&mut *tx)
                        .await?;
                        note_lead_lease(&mut tx, actor, &p.id, session, now).await?;
                        let lease = fetch(&mut tx, &p.id, &scope)
                            .await?
                            .and_then(|r| r.lease(&p, &scope))
                            .expect("the lease was just renewed");
                        tx.commit().await?;
                        return Ok(LeadClaim {
                            lease,
                            converted: false,
                            forced_over: None,
                        });
                    }
                    // A repeated reservation, or a reserve by the lease's
                    // own session: left as it is, so a retry neither extends
                    // a reservation nor turns a lease back into one.
                    (_, true) => {
                        tx.commit().await?;
                        return Ok(LeadClaim {
                            lease: current,
                            converted: false,
                            forced_over: None,
                        });
                    }
                }
            } else if !c.force {
                let what = if r.reserved {
                    "reserved for a launch by"
                } else {
                    "held by"
                };
                let attach = match &current.client {
                    Some(cl) => format!(
                        "; it is an automatic lead: attach to it on client {cl} \
                         (autobahn-client leads prints the command)"
                    ),
                    None => String::new(),
                };
                return Err(Error::Conflict(format!(
                    "the lead lease on {} is {what} {}{attach}; pass force to take it over",
                    lease_name(&p, &scope),
                    holder_text(&current)
                )));
            } else {
                forced_over = Some(current);
            }
        }
        // Converting keeps the reservation's client when the lead names none.
        sqlx::query(
            "INSERT INTO lead_leases (project_id, scope, actor_id, session_id, client_id, \
             reserved, since, expires_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
             ON CONFLICT (project_id, scope) DO UPDATE SET actor_id = ?3, session_id = ?4, \
             client_id = CASE WHEN ?9 THEN COALESCE(?5, client_id) ELSE ?5 END, \
             reserved = ?6, since = ?7, expires_at = ?8",
        )
        .bind(&p.id)
        .bind(&scope)
        .bind(&actor.id)
        .bind(session)
        .bind(&client)
        .bind(c.reserve)
        .bind(now)
        .bind(now + lease_ms)
        .bind(converted)
        .execute(&mut *tx)
        .await?;
        note_lead_lease(&mut tx, actor, &p.id, session, now).await?;
        let lease = fetch(&mut tx, &p.id, &scope)
            .await?
            .and_then(|r| r.lease(&p, &scope))
            .expect("the lease was just taken");
        let mut data = json!({
            "scope": lease.scope,
            "session": lease.session,
            "client": lease.client,
            "reserved": lease.reserved,
            "expires_at": ts::fmt(lease.expires_at),
        });
        if converted {
            data["converted"] = json!(true);
        }
        let kind = match &forced_over {
            Some(f) => {
                data["forced_over"] = lease_json(f);
                "lead_forced"
            }
            None => "lead_claimed",
        };
        self.record(&mut tx, Some(actor), event_scope(&p), kind, data)
            .await?;
        tx.commit().await?;
        Ok(LeadClaim {
            lease,
            converted,
            forced_over,
        })
    }

    /// Extend the lease `session` holds on `project` to 30 minutes from now.
    /// Refused, saying so, when the session no longer holds it: another
    /// session took it over, it was released, or it expired. A launch
    /// reservation is not renewed; the lead converts it with `claim_lead`.
    pub async fn renew_lead(
        &self,
        actor: &Actor,
        project: &str,
        scope: Option<&str>,
        session: &str,
    ) -> Result<LeadLease> {
        actor.refuse_job_worker("renew_lead")?;
        let session = session.trim();
        check_stream_ids(session, None)?;
        let scope = normalize_scope(scope)?;
        let p = self.resolve_project(actor, project).await?;
        let mut tx = self.write_tx().await?;
        let now = self.clock.now();
        let row = fetch(&mut tx, &p.id, &scope).await?;
        let name = lease_name(&p, &scope);
        let Some(r) = row.as_ref().filter(|r| r.held_by(actor, session)) else {
            return Err(lost(&p, &scope, row.as_ref(), session, now));
        };
        if !r.live(now) {
            return Err(Error::Conflict(format!(
                "session {session} lost the lead lease on {name}: it expired at {}; \
                 claim_lead again",
                ts::fmt(r.expires_at.unwrap_or_default())
            )));
        }
        if r.reserved {
            return Err(Error::Conflict(format!(
                "session {session} holds a launch reservation on {name}, not the lease; \
                 claim_lead with this session converts it"
            )));
        }
        sqlx::query(
            "UPDATE lead_leases SET expires_at = MAX(expires_at, ?) \
             WHERE project_id = ? AND scope = ?",
        )
        .bind(now + LEAD_LEASE_MINUTES * MINUTE_MS)
        .bind(&p.id)
        .bind(&scope)
        .execute(&mut *tx)
        .await?;
        note_lead_lease(&mut tx, actor, &p.id, session, now).await?;
        let lease = fetch(&mut tx, &p.id, &scope)
            .await?
            .and_then(|r| r.lease(&p, &scope))
            .expect("the lease was just renewed");
        tx.commit().await?;
        Ok(lease)
    }

    /// Give up the lease (or reservation) `r.session` holds, and store the
    /// release with its handoff doc as the project's last release. Releasing
    /// a reservation frees it without changing the last release. Repeating
    /// the release of a lease returns the stored one; a reservation's
    /// release is not stored, so repeating it is refused as not held.
    pub async fn release_lead(
        &self,
        actor: &Actor,
        project: &str,
        r: &NewLeadRelease,
    ) -> Result<LeadRelease> {
        actor.refuse_job_worker("release_lead")?;
        let session = r.session.trim();
        check_stream_ids(session, None)?;
        let scope = normalize_scope(r.scope.as_deref())?;
        let path = r
            .handoff_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if path.is_some_and(|s| s.len() > MAX_HANDOFF_PATH) {
            return Err(Error::Invalid(format!(
                "handoff_path is over {MAX_HANDOFF_PATH} bytes"
            )));
        }
        match (path, r.handoff_version) {
            (None, Some(_)) => {
                return Err(Error::Invalid("handoff_version needs handoff_path".into()));
            }
            (_, Some(v)) if v < 1 => {
                return Err(Error::Invalid("handoff_version must be at least 1".into()));
            }
            _ => {}
        }
        let p = self.resolve_project(actor, project).await?;
        let mut tx = self.write_tx().await?;
        let now = self.clock.now();
        let row = fetch(&mut tx, &p.id, &scope).await?;
        let Some(held) = row
            .as_ref()
            .filter(|x| x.actor_id.is_some() && x.held_by(actor, session))
        else {
            // A repeated release by the same person's session.
            if let Some(x) = row.as_ref().filter(|x| {
                x.released_session_id.as_deref() == Some(session)
                    && x.released_user.as_deref() == Some(actor.user_id.as_str())
                    && !x.held_by(actor, session)
            }) && let Some(last) = x.last_release(&p, &scope)
            {
                return Ok(last);
            }
            return Err(lost(&p, &scope, row.as_ref(), session, now));
        };
        let lease = held.lease(&p, &scope).expect("a held row has a holder");
        let clear = "actor_id = NULL, session_id = NULL, client_id = NULL, reserved = 0, \
                     since = NULL, expires_at = NULL";
        if lease.reserved {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE lead_leases SET {clear} WHERE project_id = ? AND scope = ?"
            )))
            .bind(&p.id)
            .bind(&scope)
            .execute(&mut *tx)
            .await?;
        } else {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE lead_leases SET {clear}, released_actor_id = ?, \
                 released_session_id = ?, released_at = ?, handoff_path = ?, \
                 handoff_version = ? WHERE project_id = ? AND scope = ?"
            )))
            .bind(&actor.id)
            .bind(session)
            .bind(now)
            .bind(path)
            .bind(r.handoff_version)
            .bind(&p.id)
            .bind(&scope)
            .execute(&mut *tx)
            .await?;
        }
        self.record(
            &mut tx,
            Some(actor),
            event_scope(&p),
            "lead_released",
            json!({
                "scope": lease.scope,
                "session": session,
                "client": lease.client,
                "reserved": lease.reserved,
                "handoff_path": path,
                "handoff_version": r.handoff_version,
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(LeadRelease {
            project: p.key.clone(),
            scope: lease.scope,
            by: actor.display.clone(),
            session: session.to_string(),
            at: now,
            handoff_path: path.map(str::to_string),
            handoff_version: r.handoff_version,
        })
    }

    /// The live lead lease on `project` for `scope`, if any, and its last
    /// release. A lease past its expiry that the sweep has not cleared yet is
    /// reported as not held.
    pub async fn lead_lease(
        &self,
        actor: &Actor,
        project: &str,
        scope: Option<&str>,
    ) -> Result<LeadStatus> {
        let scope = normalize_scope(scope)?;
        let p = self.resolve_project(actor, project).await?;
        let now = self.clock.now();
        let mut conn = self.pool.acquire().await?;
        let row = fetch(&mut conn, &p.id, &scope).await?;
        let last_release = row.as_ref().and_then(|r| r.last_release(&p, &scope));
        let expiry = last_expiry(&mut conn, &p.id, &scope).await?;
        let last_end = match (&last_release, expiry) {
            (Some(r), Some(e)) if e.at > r.at => Some(e),
            (Some(r), _) => Some(LeadEnd {
                kind: "released".into(),
                by: r.by.clone(),
                session: r.session.clone(),
                at: r.at,
            }),
            (None, e) => e,
        };
        Ok(LeadStatus {
            project: p.key.clone(),
            scope: scope_out(&scope),
            lease: row
                .as_ref()
                .filter(|r| r.live(now))
                .and_then(|r| r.lease(&p, &scope)),
            expired_lease: row
                .as_ref()
                .filter(|r| !r.live(now))
                .and_then(|r| r.lease(&p, &scope)),
            last_release,
            last_end,
        })
    }

    /// Clear every lead lease and reservation past its expiry, recording
    /// `lead_expired` for each. Returns how many were cleared.
    pub async fn sweep_expired_lead_leases(&self) -> Result<u64> {
        let mut tx = self.write_tx().await?;
        let now = self.clock.now();
        let expired: Vec<(String, String, String, String)> = sqlx::query_as(
            "SELECT l.project_id, p.customer_id, p.key, l.scope FROM lead_leases l \
             JOIN projects p ON p.id = l.project_id \
             WHERE l.actor_id IS NOT NULL AND l.expires_at <= ?",
        )
        .bind(now)
        .fetch_all(&mut *tx)
        .await?;
        for (id, customer_id, key, scope) in &expired {
            let p = ProjectRef {
                id: id.clone(),
                customer_id: customer_id.clone(),
                key: key.clone(),
            };
            if let Some(r) = fetch(&mut tx, id, scope).await? {
                self.expire(&mut tx, &p, scope, &r).await?;
            }
        }
        tx.commit().await?;
        Ok(expired.len() as u64)
    }

    /// Clear the expired holder of `r` and record `lead_expired`.
    async fn expire(
        &self,
        conn: &mut SqliteConnection,
        p: &ProjectRef,
        scope: &str,
        r: &Row,
    ) -> Result<()> {
        let Some(lease) = r.lease(p, scope) else {
            return Ok(());
        };
        sqlx::query(
            "UPDATE lead_leases SET actor_id = NULL, session_id = NULL, client_id = NULL, \
             reserved = 0, since = NULL, expires_at = NULL WHERE project_id = ? AND scope = ?",
        )
        .bind(&p.id)
        .bind(scope)
        .execute(&mut *conn)
        .await?;
        let mut data = lease_json(&lease);
        data["scope"] = json!(lease.scope);
        self.record(conn, None, event_scope(p), "lead_expired", data)
            .await
    }
}

/// The newest `lead_expired` event of the lease on `project_id` for `scope`,
/// as a [`LeadEnd`] at the lease's expiry (the event's time when its data
/// has none). The sweep and a claim over an unswept lease record it.
async fn last_expiry(
    conn: &mut SqliteConnection,
    project_id: &str,
    scope: &str,
) -> Result<Option<LeadEnd>> {
    #[derive(sqlx::FromRow)]
    struct Expiry {
        at: i64,
        holder: Option<String>,
        session: Option<String>,
        expires_at: Option<String>,
    }
    let row: Option<Expiry> = sqlx::query_as(
        "SELECT at, json_extract(data, '$.holder') AS holder, \
         json_extract(data, '$.session') AS session, \
         json_extract(data, '$.expires_at') AS expires_at FROM events \
         WHERE project_id = ? AND kind = 'lead_expired' \
         AND COALESCE(json_extract(data, '$.scope'), '') = ? \
         ORDER BY id DESC LIMIT 1",
    )
    .bind(project_id)
    .bind(scope)
    .fetch_optional(conn)
    .await?;
    Ok(row.map(|r| LeadEnd {
        kind: "expired".into(),
        by: r.holder.unwrap_or_else(|| "?".into()),
        session: r.session.unwrap_or_default(),
        at: r
            .expires_at
            .and_then(|e| chrono::DateTime::parse_from_rfc3339(&e).ok())
            .map_or(r.at, |e| e.timestamp_millis()),
    }))
}

/// The error for a renewal or release by `session`, which does not hold the
/// lease on `p` for `scope`.
fn lost(p: &ProjectRef, scope: &str, row: Option<&Row>, session: &str, now: i64) -> Error {
    let name = lease_name(p, scope);
    let msg = match row {
        Some(r) if r.live(now) => {
            let l = r.lease(p, scope).expect("a live row has a holder");
            format!(
                "session {session} does not hold the lead lease on {name}: it is held by {}",
                holder_text(&l)
            )
        }
        Some(r) if r.released_session_id.as_deref() == Some(session) && r.released_at.is_some() => {
            format!(
                "session {session} does not hold the lead lease on {name}: it released it at {}",
                ts::fmt(r.released_at.unwrap_or_default())
            )
        }
        _ => format!(
            "session {session} does not hold the lead lease on {name}: \
             it expired or was never claimed; claim_lead again"
        ),
    };
    Error::Conflict(msg)
}

fn event_scope(p: &ProjectRef) -> EventScope<'_> {
    EventScope {
        customer_id: &p.customer_id,
        project_id: Some(&p.id),
        ..Default::default()
    }
}

/// Renew every lead lease `actor`'s person holds on `project_id` with
/// `session`: `record_lead_usage` for a session is a sign it is alive. A
/// reservation or an expired lease is not renewed. Returns how many were.
pub(super) async fn renew_for_usage(
    conn: &mut SqliteConnection,
    project_id: &str,
    actor: &Actor,
    session: &str,
    now: i64,
) -> Result<u64> {
    let n = sqlx::query(
        "UPDATE lead_leases SET expires_at = MAX(expires_at, ?1) \
         WHERE project_id = ?2 AND session_id = ?3 AND reserved = 0 \
         AND expires_at > ?4 \
         AND actor_id IN (SELECT id FROM actors WHERE user_id = ?5)",
    )
    .bind(now + LEAD_LEASE_MINUTES * MINUTE_MS)
    .bind(project_id)
    .bind(session)
    .bind(now)
    .bind(&actor.user_id)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if n > 0 {
        note_lead_lease(conn, actor, project_id, session, now).await?;
    }
    Ok(n)
}
