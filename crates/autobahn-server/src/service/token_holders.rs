//! Finishing a token rotation (AB-4965): which lead sessions and jobs still
//! hold a token, and revoking a token only once it has been idle.
//!
//! A request's token is known at authentication (`Actor::token_id`). Each
//! transaction that sets or extends a lead lease or a task lease records, in
//! `token_leases`, that this token renewed that lease for that session or
//! job. The report joins those rows to the leases as they are now.

use sqlx::SqliteConnection;

use super::Service;
use super::auth::{TokenInfo, hash_token};
use crate::error::{Error, Result};
use crate::model::Actor;

/// How recently a token must have renewed a live lease to count as held by
/// the lease's session or job. An automatic lead's client renews its lease
/// every 10 minutes (`LEAD_USAGE_INTERVAL` in autobahn-client) and a
/// dispatched job's supervisor every 10 minutes (`RENEW_EVERY`), so a
/// session still on the token renewed with it within this. A lease renewed
/// only by another token for this long (a session resumed in a new process
/// with the new token) no longer counts for the old one.
pub const HOLDER_WINDOW_MS: i64 = 30 * 60_000;

/// How long a `token_leases` row is kept after its last renewal. Older rows
/// name no lease the report would show; they are removed when the report or
/// `token-revoke --when-idle` runs.
const KEEP_MS: i64 = 7 * 24 * 60 * 60_000;

/// The smallest `--when-idle` threshold: `last_used_at` can be up to
/// [`super::LAST_USED_INTERVAL_MS`] (a minute) behind, so a threshold near
/// that would revoke a token in use.
pub const MIN_IDLE_MS: i64 = 5 * 60_000;

/// Which token an admin command names.
#[derive(Debug, Clone, Copy)]
pub enum TokenRef<'a> {
    /// The token itself; only its hash is compared.
    Value(&'a str),
    Id(&'a str),
    /// The one unrevoked token with this label.
    Label(&'a str),
}

/// What `revoke_token_when_idle` did.
#[derive(Debug, Clone, PartialEq)]
pub enum IdleRevoke {
    Revoked(TokenInfo),
    /// Not revoked: the token was used (or, never used, created) at
    /// `last_active`, less than the threshold ago.
    InUse {
        token: TokenInfo,
        last_active: i64,
    },
}

/// A lease a token renewed within [`HOLDER_WINDOW_MS`] that is still held.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct TokenHolder {
    pub token_id: String,
    /// `lead`, `job` (a task lease whose session is a job id) or `task`.
    pub kind: String,
    /// The project's key, with `/scope` for a topic lead.
    pub project: String,
    /// The task's reference, for a task lease.
    pub task: Option<String>,
    /// The lead session or the job id; empty for a task lease with none.
    pub session: String,
    /// When this token last set or extended the lease.
    pub renewed_at: i64,
    pub lease_expires_at: i64,
}

/// One token of the holder report and what holds it.
#[derive(Debug, Clone, PartialEq)]
pub struct TokenHolders {
    pub token: TokenInfo,
    pub holders: Vec<TokenHolder>,
}

/// Record that `actor`'s token set or extended the lease on `task_id`. Run
/// in the transaction that wrote the lease, after the write. A call with no
/// token (the web UI's session) records nothing, and neither does a
/// `log_progress` by an actor that does not hold the lease: it adds a note
/// and extends nothing.
pub(crate) async fn note_task_lease(
    conn: &mut SqliteConnection,
    actor: &Actor,
    task_id: &str,
    now: i64,
) -> Result<()> {
    let Some(token) = &actor.token_id else {
        return Ok(());
    };
    sqlx::query(
        "INSERT INTO token_leases (token_id, kind, project_id, scope, task_id, session_id, \
         last_at) SELECT ?1, 'task', t.project_id, '', t.id, COALESCE(t.lease_session_id, ''), ?3 \
         FROM tasks t WHERE t.id = ?2 AND t.lease_actor_id = ?4 \
         ON CONFLICT (token_id, kind, project_id, scope, task_id, session_id) \
         DO UPDATE SET last_at = MAX(last_at, excluded.last_at)",
    )
    .bind(token)
    .bind(task_id)
    .bind(now)
    .bind(&actor.id)
    .execute(conn)
    .await?;
    Ok(())
}

/// Record that `actor`'s token set or extended the lead leases `session`
/// holds on `project_id`. A launch reservation is the launching client's
/// call, not the session's, so it is not recorded.
pub(crate) async fn note_lead_lease(
    conn: &mut SqliteConnection,
    actor: &Actor,
    project_id: &str,
    session: &str,
    now: i64,
) -> Result<()> {
    let Some(token) = &actor.token_id else {
        return Ok(());
    };
    sqlx::query(
        "INSERT INTO token_leases (token_id, kind, project_id, scope, task_id, session_id, \
         last_at) SELECT ?1, 'lead', l.project_id, l.scope, '', l.session_id, ?4 \
         FROM lead_leases l WHERE l.project_id = ?2 AND l.session_id = ?3 \
         AND l.actor_id IS NOT NULL AND l.reserved = 0 AND l.expires_at > ?4 \
         ON CONFLICT (token_id, kind, project_id, scope, task_id, session_id) \
         DO UPDATE SET last_at = MAX(last_at, excluded.last_at)",
    )
    .bind(token)
    .bind(project_id)
    .bind(session)
    .bind(now)
    .execute(conn)
    .await?;
    Ok(())
}

async fn prune(conn: &mut SqliteConnection, now: i64) -> Result<()> {
    sqlx::query(
        "DELETE FROM token_leases WHERE last_at < ?1 \
         OR token_id IN (SELECT id FROM tokens WHERE revoked_at IS NOT NULL)",
    )
    .bind(now - KEEP_MS)
    .execute(conn)
    .await?;
    Ok(())
}

impl Service {
    /// Revoke the token `which` names only if it has not been used for
    /// `idle_ms`: its `last_used_at`, or its `created_at` if it was never
    /// used, is at least that old. The check and the revocation are one
    /// write transaction, so no use recorded between them is missed; a use
    /// within the last minute may not be recorded yet
    /// ([`super::LAST_USED_INTERVAL_MS`]), which [`MIN_IDLE_MS`] covers.
    pub async fn revoke_token_when_idle(
        &self,
        which: TokenRef<'_>,
        idle_ms: i64,
    ) -> Result<IdleRevoke> {
        if idle_ms < MIN_IDLE_MS {
            return Err(Error::Invalid(format!(
                "an idle threshold under {} minutes cannot tell a token in use from an idle \
                 one: last_used is up to a minute behind",
                MIN_IDLE_MS / 60_000
            )));
        }
        let mut tx = self.write_tx().await?;
        let now = self.clock.now();
        let (by, arg, what) = match which {
            TokenRef::Value(v) => ("hash", hash_token(v), "active token".to_string()),
            TokenRef::Id(id) => ("id", id.to_string(), format!("active token with id {id:?}")),
            TokenRef::Label(l) => {
                if l.is_empty() {
                    return Err(Error::Invalid(
                        "label is empty; use --id for a token without a label".into(),
                    ));
                }
                (
                    "label",
                    l.to_string(),
                    format!("active token labelled {l:?}"),
                )
            }
        };
        let rows: Vec<super::auth::TokenRow> = sqlx::query_as(
            "SELECT t.id, u.handle, a.kind, a.name, t.label, t.created_at, t.last_used_at, \
             t.expires_at, t.revoked_at FROM tokens t JOIN actors a ON a.id = t.actor_id \
             JOIN users u ON u.id = a.user_id WHERE t.revoked_at IS NULL AND CASE ?1 \
             WHEN 'hash' THEN t.token_hash = ?2 WHEN 'id' THEN t.id = ?2 ELSE t.label = ?2 END",
        )
        .bind(by)
        .bind(&arg)
        .fetch_all(&mut *tx)
        .await?;
        let mut found: Vec<TokenInfo> = rows.into_iter().map(TokenInfo::from).collect();
        let token = match found.len() {
            0 => return Err(Error::NotFound(what)),
            1 => found.remove(0),
            n => {
                return Err(Error::Conflict(format!(
                    "{n} active tokens are labelled {arg:?}; revoke one with --id: {}",
                    found
                        .iter()
                        .map(|t| format!("{} ({}/{})", t.id, t.handle, t.actor))
                        .collect::<Vec<_>>()
                        .join(", ")
                )));
            }
        };
        let last_active = token.last_used_at.unwrap_or(token.created_at);
        if now - last_active < idle_ms {
            tx.commit().await?;
            return Ok(IdleRevoke::InUse { token, last_active });
        }
        sqlx::query("UPDATE tokens SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL")
            .bind(now)
            .bind(&token.id)
            .execute(&mut *tx)
            .await?;
        prune(&mut tx, now).await?;
        tx.commit().await?;
        Ok(IdleRevoke::Revoked(TokenInfo {
            revoked_at: Some(now),
            ..token
        }))
    }

    /// Every active token (of `handle`'s user, or only the one with `id`),
    /// newest first, with the lead leases and task leases it renewed within
    /// [`HOLDER_WINDOW_MS`] that are still held. Never returns a token.
    pub async fn token_holders(
        &self,
        handle: Option<&str>,
        id: Option<&str>,
    ) -> Result<Vec<TokenHolders>> {
        let tokens: Vec<TokenInfo> = self
            .list_tokens(handle, false)
            .await?
            .into_iter()
            .filter(|t| id.is_none_or(|i| t.id == i))
            .collect();
        if let (Some(i), true) = (id, tokens.is_empty()) {
            return Err(Error::NotFound(format!("active token with id {i:?}")));
        }
        let now = self.clock.now();
        {
            let mut tx = self.write_tx().await?;
            prune(&mut tx, now).await?;
            tx.commit().await?;
        }
        let rows: Vec<TokenHolder> = sqlx::query_as(
            "SELECT r.token_id, 'lead' AS kind, \
             p.key || CASE WHEN r.scope = '' THEN '' ELSE '/' || r.scope END AS project, \
             NULL AS task, r.session_id AS session, r.last_at AS renewed_at, \
             l.expires_at AS lease_expires_at FROM token_leases r \
             JOIN lead_leases l ON l.project_id = r.project_id AND l.scope = r.scope \
             AND l.session_id = r.session_id JOIN projects p ON p.id = r.project_id \
             WHERE r.kind = 'lead' AND l.actor_id IS NOT NULL AND l.reserved = 0 \
             AND l.expires_at > ?1 AND r.last_at > ?2 \
             UNION ALL \
             SELECT r.token_id, 'task', p.key, p.key || '-' || t.number, r.session_id, \
             r.last_at, t.lease_expires_at FROM token_leases r \
             JOIN tasks t ON t.id = r.task_id AND COALESCE(t.lease_session_id, '') = r.session_id \
             JOIN projects p ON p.id = t.project_id \
             WHERE r.kind = 'task' AND t.lease_actor_id IS NOT NULL \
             AND t.lease_expires_at > ?1 AND r.last_at > ?2 \
             ORDER BY 1, 6 DESC",
        )
        .bind(now)
        .bind(now - HOLDER_WINDOW_MS)
        .fetch_all(&self.pool)
        .await?;
        Ok(tokens
            .into_iter()
            .map(|token| {
                let holders = rows
                    .iter()
                    .filter(|h| h.token_id == token.id)
                    .cloned()
                    .map(|mut h| {
                        if h.kind == "task" && autobahn_types::is_job_id(&h.session) {
                            h.kind = "job".into();
                        }
                        h
                    })
                    .collect();
                TokenHolders { token, holders }
            })
            .collect())
    }
}
