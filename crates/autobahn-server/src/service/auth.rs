//! Users, actors, tokens and customer membership.

use sha2::{Digest, Sha256};
use sqlx::SqliteConnection;

use super::roles::Role;
use super::tasks::{DEFAULT_LEASE_MINUTES, MINUTE_MS, fetch_task};
use super::{Service, new_id, unique_to_conflict};
use crate::error::{Error, Result, after_commit};
use crate::model::{
    Actor, Customer, INTAKE_HELD, INTAKE_TRUSTED, JobSide, JobTokens, TokenJob, ts,
};

/// How a new actor is created by [`Service::create_token_with`].
#[derive(Debug, Clone, Copy)]
pub struct ActorSettings {
    /// Create it `held`: its tasks are proposed until a trusted actor
    /// accepts them.
    pub held: bool,
    /// Whether it may accept proposed tasks. False for worker actors.
    pub can_accept: bool,
    /// Whether it may take a lease with claim_task.
    pub can_claim: bool,
}

impl Default for ActorSettings {
    fn default() -> Self {
        ActorSettings {
            held: false,
            can_accept: true,
            can_claim: true,
        }
    }
}

/// How stale a token's `last_used_at` may get before a request updates it.
/// Without a limit every request writes, and that write is the one that
/// queues behind any other writer.
pub const LAST_USED_INTERVAL_MS: i64 = 60_000;

/// `tokens.kind` of an answer token.
const TOKEN_KIND_ANSWER: &str = "answer";

const ACTOR_SELECT: &str = "SELECT a.id, u.id AS user_id, u.handle, a.kind, an.display, u.is_admin, a.intake, a.can_accept, a.can_claim, a.role \
    FROM actors a JOIN users u ON u.id = a.user_id JOIN actor_names an ON an.id = a.id";

#[derive(sqlx::FromRow)]
struct ActorRow {
    id: String,
    user_id: String,
    handle: String,
    kind: String,
    display: String,
    is_admin: bool,
    intake: String,
    can_accept: bool,
    can_claim: bool,
    role: Option<String>,
}

pub(super) type TokenRow = (
    String,
    String,
    String,
    String,
    String,
    i64,
    Option<i64>,
    Option<i64>,
    Option<i64>,
);

/// What a request needs of its token's row.
#[derive(sqlx::FromRow)]
struct AuthRow {
    id: String,
    actor_id: String,
    job_id: Option<String>,
    task_id: Option<String>,
    job_side: Option<String>,
    /// `answer` for an answer token, else NULL.
    kind: Option<String>,
    /// The reference of `task_id`'s task.
    task: Option<String>,
    last_used_at: Option<i64>,
}

/// A token as `token-list` shows it: everything but the secret.
#[derive(Debug, Clone, PartialEq)]
pub struct TokenInfo {
    pub id: String,
    pub handle: String,
    /// `human`, or the agent's name, e.g. `claude-code`.
    pub actor: String,
    pub label: String,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
    /// Set for a job token only.
    pub expires_at: Option<i64>,
    pub revoked_at: Option<i64>,
}

impl From<TokenRow> for TokenInfo {
    fn from(r: TokenRow) -> Self {
        TokenInfo {
            id: r.0,
            handle: r.1,
            actor: if r.2 == "human" { "human".into() } else { r.3 },
            label: r.4,
            created_at: r.5,
            last_used_at: r.6,
            expires_at: r.7,
            revoked_at: r.8,
        }
    }
}

/// Fails for a role this server does not know (set by a newer one), so such
/// an actor is refused rather than treated as one with no role.
fn actor_from_row(r: ActorRow) -> Result<Actor> {
    Ok(Actor {
        id: r.id,
        user_id: r.user_id,
        handle: r.handle,
        kind: r.kind,
        display: r.display,
        is_admin: r.is_admin,
        intake: r.intake,
        can_accept: r.can_accept,
        can_claim: r.can_claim,
        role: r.role.as_deref().map(Role::parse).transpose()?,
        job: None,
        token_id: None,
        answer_only: false,
        web_session: false,
    })
}

/// A new token's text. Only its hash is stored.
fn new_token() -> String {
    format!("ab_{}", hex::encode(rand::random::<[u8; 32]>()))
}

/// The id of `handle`'s human actor or of its agent actor `agent`, for a
/// command that changes one of the settings a role decides. Refuses an actor
/// that has a role.
async fn settable_actor(
    conn: &mut SqliteConnection,
    handle: &str,
    agent: Option<&str>,
) -> Result<String> {
    let (id, role) = find_actor(conn, handle, agent).await?;
    match role {
        Some(role) => Err(Error::Conflict(format!(
            "actor {:?} of {handle} has the role {role}, which decides this setting; \
             change the role with actor-role",
            agent.unwrap_or(handle)
        ))),
        None => Ok(id),
    }
}

/// The id and role of `handle`'s human actor or of its agent actor `agent`.
async fn find_actor(
    conn: &mut SqliteConnection,
    handle: &str,
    agent: Option<&str>,
) -> Result<(String, Option<String>)> {
    let (kind, name) = match agent {
        Some(a) => ("agent", a),
        None => ("human", handle),
    };
    sqlx::query_as(
        "SELECT id, role FROM actors WHERE kind = ? AND name = ? \
         AND user_id = (SELECT id FROM users WHERE handle = ?)",
    )
    .bind(kind)
    .bind(name)
    .bind(handle)
    .fetch_optional(conn)
    .await?
    .ok_or_else(|| match agent {
        Some(a) => Error::NotFound(format!("agent {a:?} of user {handle:?}")),
        None => Error::NotFound(format!("user {handle:?}")),
    })
}

/// Refuse a caller whose token was revoked, or whose actor's role changed,
/// after it authenticated. For a call that writes tokens, in its write
/// transaction: `actor` was read before that began, and actor-role can commit
/// in between.
async fn check_still_current(conn: &mut SqliteConnection, actor: &Actor) -> Result<()> {
    if let Some(id) = &actor.token_id {
        let live: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM tokens WHERE id = ? AND revoked_at IS NULL)",
        )
        .bind(id)
        .fetch_one(&mut *conn)
        .await?;
        if !live {
            return Err(Error::Unauthorized);
        }
    }
    let role: Option<String> = sqlx::query_scalar("SELECT role FROM actors WHERE id = ?")
        .bind(&actor.id)
        .fetch_one(conn)
        .await?;
    if role.as_deref() != actor.role.map(Role::as_str) {
        return Err(Error::Conflict(format!(
            "the role of {} changed during this call; nothing was done",
            actor.display
        )));
    }
    Ok(())
}

/// Write `role` and its settings into the actor's row.
async fn write_role(conn: &mut SqliteConnection, actor_id: &str, role: Role) -> Result<()> {
    let p = role.policy();
    sqlx::query(
        "UPDATE actors SET role = ?, intake = ?, can_accept = ?, can_claim = ?, files_flags = ? \
         WHERE id = ?",
    )
    .bind(role.as_str())
    .bind(if p.held { INTAKE_HELD } else { INTAKE_TRUSTED })
    .bind(p.can_accept)
    .bind(p.can_claim)
    .bind(p.files_flags)
    .bind(actor_id)
    .execute(conn)
    .await?;
    Ok(())
}

pub(crate) fn hash_token(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

fn validate_name(what: &str, s: &str) -> Result<()> {
    let ok = !s.is_empty()
        && s.len() <= 40
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
    if ok {
        Ok(())
    } else {
        Err(Error::Invalid(format!(
            "{what} must be 1-40 characters of a-z, 0-9, '-' or '_': {s:?}"
        )))
    }
}

impl Service {
    /// Create a user and their human actor. Returns the human actor.
    pub async fn create_user(
        &self,
        handle: &str,
        display_name: &str,
        admin: bool,
    ) -> Result<Actor> {
        validate_name("handle", handle)?;
        let mut tx = self.write_tx().await?;
        let user_id = new_id();
        let now = self.clock.now();
        sqlx::query(
            "INSERT INTO users (id, handle, display_name, is_admin, created_at) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(&user_id)
        .bind(handle)
        .bind(display_name)
        .bind(admin)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|e| unique_to_conflict(e, || format!("user {handle:?} already exists")))?;
        let actor_id = new_id();
        sqlx::query(
            "INSERT INTO actors (id, user_id, kind, name, created_at) VALUES (?, ?, 'human', ?, ?)",
        )
        .bind(&actor_id)
        .bind(&user_id)
        .bind(handle)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        after_commit(self.actor_by_id(&actor_id).await)
    }

    pub async fn actor_by_id(&self, id: &str) -> Result<Actor> {
        let row: Option<ActorRow> = sqlx::QueryBuilder::new(ACTOR_SELECT)
            .push(" WHERE a.id = ")
            .push_bind(id)
            .build_query_as()
            .fetch_optional(&self.pool)
            .await?;
        row.map(actor_from_row)
            .transpose()?
            .ok_or_else(|| Error::NotFound(format!("actor {id}")))
    }

    /// Look up `handle`'s human actor without writing to the database.
    /// CLI-only (for example `search-eval --user`); API callers authenticate
    /// with tokens.
    pub async fn human_actor(&self, handle: &str) -> Result<Actor> {
        let row: Option<ActorRow> = sqlx::QueryBuilder::new(ACTOR_SELECT)
            .push(" WHERE u.handle = ")
            .push_bind(handle)
            .push(" AND a.kind = 'human'")
            .build_query_as()
            .fetch_optional(&self.pool)
            .await?;
        row.map(actor_from_row)
            .transpose()?
            .ok_or_else(|| Error::NotFound(format!("user {handle:?}")))
    }

    /// Issue a bearer token for `handle`'s human actor, or for the agent
    /// actor `agent` (created `trusted` if it does not exist). Returns the
    /// token, which is not stored and cannot be recovered.
    pub async fn create_token(
        &self,
        handle: &str,
        agent: Option<&str>,
        label: &str,
    ) -> Result<(Actor, String)> {
        self.create_token_with_intake(handle, agent, label, false)
            .await
    }

    /// [`Service::create_token`], creating the actor `held` when `held` is
    /// set. Refuses when `held` is set and the actor already exists as
    /// `trusted`: changing an existing actor is `set_actor_intake`'s job.
    pub async fn create_token_with_intake(
        &self,
        handle: &str,
        agent: Option<&str>,
        label: &str,
        held: bool,
    ) -> Result<(Actor, String)> {
        self.create_token_with(
            handle,
            agent,
            label,
            ActorSettings {
                held,
                ..ActorSettings::default()
            },
        )
        .await
    }

    /// [`Service::create_token`], creating the actor with `settings` if it
    /// does not exist. Refuses when the actor exists and `settings` asks
    /// for `held` or for `can_accept` false and the actor is not already
    /// so: changing an existing actor is `set_actor_intake`'s and
    /// `set_actor_can_accept`'s job.
    pub async fn create_token_with(
        &self,
        handle: &str,
        agent: Option<&str>,
        label: &str,
        settings: ActorSettings,
    ) -> Result<(Actor, String)> {
        self.issue_token(handle, agent, label, settings, None).await
    }

    /// Issue a token for an actor of `role`, creating the actor with the
    /// role's settings if it does not exist. Refuses an actor that exists
    /// without that role: changing one is [`Service::set_actor_role`]'s job.
    pub async fn create_role_token(
        &self,
        handle: &str,
        agent: Option<&str>,
        label: &str,
        role: Role,
    ) -> Result<(Actor, String)> {
        self.issue_token(handle, agent, label, ActorSettings::default(), Some(role))
            .await
    }

    /// Issue an answer token for `handle`'s human actor (created if it does
    /// not exist): a token the server accepts only for `answer_question` and
    /// the reads the web inbox needs (AB-2529). The person pastes it once on
    /// the inbox's token page.
    pub async fn create_answer_token(&self, handle: &str, label: &str) -> Result<(Actor, String)> {
        let (mut actor, token) = self
            .issue_token_of_kind(
                handle,
                None,
                label,
                ActorSettings::default(),
                None,
                Some(TOKEN_KIND_ANSWER),
            )
            .await?;
        actor.answer_only = true;
        Ok((actor, token))
    }

    async fn issue_token(
        &self,
        handle: &str,
        agent: Option<&str>,
        label: &str,
        settings: ActorSettings,
        role: Option<Role>,
    ) -> Result<(Actor, String)> {
        self.issue_token_of_kind(handle, agent, label, settings, role, None)
            .await
    }

    async fn issue_token_of_kind(
        &self,
        handle: &str,
        agent: Option<&str>,
        label: &str,
        settings: ActorSettings,
        role: Option<Role>,
        token_kind: Option<&str>,
    ) -> Result<(Actor, String)> {
        let ActorSettings {
            held,
            can_accept,
            can_claim,
        } = settings;
        if label.chars().any(char::is_control) {
            return Err(Error::Invalid(format!(
                "label must not contain control characters: {label:?}"
            )));
        }
        // token-list prints `-` for a token without a label.
        if label == "-" {
            return Err(Error::Invalid(
                "label \"-\" is reserved; omit --label for a token without one".into(),
            ));
        }
        let mut tx = self.write_tx().await?;
        let user_id: String = sqlx::query_scalar("SELECT id FROM users WHERE handle = ?")
            .bind(handle)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| Error::NotFound(format!("user {handle:?}")))?;
        let (kind, name) = match agent {
            Some(a) => {
                validate_name("agent name", a)?;
                // token-list shows a user's own token as `human`.
                if a == "human" {
                    return Err(Error::Invalid(
                        "agent name \"human\" is reserved; omit --agent for the user's own token"
                            .into(),
                    ));
                }
                ("agent", a)
            }
            None => ("human", handle),
        };
        let existing: Option<(String, String, bool, bool, Option<String>)> = sqlx::query_as(
            "SELECT id, intake, can_accept, can_claim, role FROM actors WHERE user_id = ? AND kind = ? AND name = ?",
        )
        .bind(&user_id)
        .bind(kind)
        .bind(name)
        .fetch_optional(&mut *tx)
        .await?;
        let actor_id = match existing {
            Some((_, _, _, _, has)) if role.is_some_and(|r| has.as_deref() != Some(r.as_str())) => {
                return Err(Error::Conflict(format!(
                    "actor {name:?} of {handle} already exists with {}; change it with actor-role",
                    has.map_or("no role".into(), |h| format!("the role {h}"))
                )));
            }
            Some((_, intake, _, _, _)) if held && intake != INTAKE_HELD => {
                return Err(Error::Conflict(format!(
                    "actor {name:?} of {handle} already exists and is {intake}; \
                     change it with actor-intake"
                )));
            }
            Some((_, _, true, _, _)) if !can_accept => {
                return Err(Error::Conflict(format!(
                    "actor {name:?} of {handle} already exists and can accept tasks; \
                     change it with actor-accept"
                )));
            }
            Some((_, _, _, true, _)) if !can_claim => {
                return Err(Error::Conflict(format!(
                    "actor {name:?} of {handle} already exists and can claim tasks; \
                     change it with actor-claim"
                )));
            }
            Some((id, ..)) => id,
            None => {
                let id = new_id();
                sqlx::query("INSERT INTO actors (id, user_id, kind, name, created_at, intake, can_accept, can_claim) VALUES (?, ?, ?, ?, ?, ?, ?, ?)")
                    .bind(&id)
                    .bind(&user_id)
                    .bind(kind)
                    .bind(name)
                    .bind(self.clock.now())
                    .bind(if held { INTAKE_HELD } else { INTAKE_TRUSTED })
                    .bind(can_accept)
                    .bind(can_claim)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| unique_to_conflict(e, || format!("actor name {name:?} is taken")))?;
                if let Some(role) = role {
                    write_role(&mut tx, &id, role).await?;
                }
                id
            }
        };
        let token = new_token();
        sqlx::query("INSERT INTO tokens (id, actor_id, token_hash, label, created_at, kind) VALUES (?, ?, ?, ?, ?, ?)")
            .bind(new_id())
            .bind(&actor_id)
            .bind(hash_token(&token))
            .bind(label)
            .bind(self.clock.now())
            .bind(token_kind)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok((after_commit(self.actor_by_id(&actor_id).await)?, token))
    }

    /// Set the intake setting of `handle`'s human actor, or of its agent
    /// actor `agent`, to `intake` (`trusted` or `held`). Bootstrap
    /// operation; no actor check. Tasks already created keep their proposed
    /// marker: making an actor trusted does not accept its proposed tasks.
    pub async fn set_actor_intake(
        &self,
        handle: &str,
        agent: Option<&str>,
        intake: &str,
    ) -> Result<Actor> {
        if intake != INTAKE_TRUSTED && intake != INTAKE_HELD {
            return Err(Error::Invalid(format!(
                "intake must be {INTAKE_TRUSTED} or {INTAKE_HELD}: {intake:?}"
            )));
        }
        let mut tx = self.write_tx().await?;
        let id = settable_actor(&mut tx, handle, agent).await?;
        sqlx::query("UPDATE actors SET intake = ? WHERE id = ?")
            .bind(intake)
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        after_commit(self.actor_by_id(&id).await)
    }

    /// Set whether `handle`'s human actor, or its agent actor `agent`, may
    /// accept proposed tasks with accept_task. Bootstrap operation; no actor
    /// check.
    pub async fn set_actor_can_accept(
        &self,
        handle: &str,
        agent: Option<&str>,
        can_accept: bool,
    ) -> Result<Actor> {
        let mut tx = self.write_tx().await?;
        let id = settable_actor(&mut tx, handle, agent).await?;
        sqlx::query("UPDATE actors SET can_accept = ? WHERE id = ?")
            .bind(can_accept)
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        after_commit(self.actor_by_id(&id).await)
    }

    /// Set whether `handle`'s human actor, or its agent actor `agent`, may
    /// take a lease with claim_task. Bootstrap operation; no actor check.
    /// Leases it already holds are kept until they end.
    pub async fn set_actor_can_claim(
        &self,
        handle: &str,
        agent: Option<&str>,
        can_claim: bool,
    ) -> Result<Actor> {
        let mut tx = self.write_tx().await?;
        let id = settable_actor(&mut tx, handle, agent).await?;
        sqlx::query("UPDATE actors SET can_claim = ? WHERE id = ?")
            .bind(can_claim)
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        after_commit(self.actor_by_id(&id).await)
    }

    /// Set whether `handle`'s human actor, or its agent actor `agent`, files
    /// research flags: whether a proposed task it created that carries the
    /// `research-flag` label, and whose title, body, acceptance and labels no
    /// other actor has changed, counts as a flag, left out of `attention` and
    /// counted in the brief's inbox. Bootstrap operation; no actor check.
    /// Returns the actor and the setting as stored.
    pub async fn set_actor_files_flags(
        &self,
        handle: &str,
        agent: Option<&str>,
        files_flags: bool,
    ) -> Result<(Actor, bool)> {
        let mut tx = self.write_tx().await?;
        let id = settable_actor(&mut tx, handle, agent).await?;
        let stored: bool = sqlx::query_scalar(
            "UPDATE actors SET files_flags = ? WHERE id = ? RETURNING files_flags",
        )
        .bind(files_flags)
        .bind(&id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok((after_commit(self.actor_by_id(&id).await)?, stored))
    }

    /// Set the role of `handle`'s human actor, or of its agent actor `agent`,
    /// writing the role's settings into the actor's. `None` takes the role
    /// away and leaves the settings as they are, open to the single-setting
    /// commands again. A change of role revokes the actor's job tokens, which
    /// were minted for the earlier one. Bootstrap operation; no actor check.
    pub async fn set_actor_role(
        &self,
        handle: &str,
        agent: Option<&str>,
        role: Option<Role>,
    ) -> Result<Actor> {
        let mut tx = self.write_tx().await?;
        let (id, before) = find_actor(&mut tx, handle, agent).await?;
        match role {
            Some(role) => write_role(&mut tx, &id, role).await?,
            None => {
                sqlx::query("UPDATE actors SET role = NULL WHERE id = ?")
                    .bind(&id)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        if before.as_deref() != role.map(Role::as_str) {
            sqlx::query(
                "UPDATE tokens SET revoked_at = ? \
                 WHERE actor_id = ? AND job_id IS NOT NULL AND revoked_at IS NULL",
            )
            .bind(self.clock.now())
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        after_commit(self.actor_by_id(&id).await)
    }

    /// Mint the tokens of the dispatched job `job_id` on a task: one for its
    /// supervisor and one for its worker, for the caller's actor and role,
    /// bound to the task and job. For a job that has tokens on the task
    /// already, replaces only the supervisor's: the worker's is fixed in the
    /// worker's configuration for the job's life.
    ///
    /// They expire in [`DEFAULT_LEASE_MINUTES`], or with the job's live lease
    /// if that is later; each call that sets or extends the lease moves that
    /// (`extend_job_tokens`).
    pub async fn mint_job_token(
        &self,
        actor: &Actor,
        reference: &str,
        job_id: &str,
    ) -> Result<JobTokens> {
        if actor.job.is_some() {
            return Err(Error::Forbidden(
                "a job token cannot mint job tokens; the role's token does".into(),
            ));
        }
        if !actor.only_mints() {
            return Err(Error::Forbidden(format!(
                "{} cannot mint job tokens: only the token of a role whose work runs as \
                 dispatched jobs can",
                actor.display
            )));
        }
        if !autobahn_types::is_job_id(job_id) {
            return Err(Error::Invalid(format!("not a job id: {job_id:?}")));
        }
        super::handoffs::check_len("job", job_id)?;
        let id = self.resolve_task(actor, reference).await?.id;
        let mut tx = self.write_tx().await?;
        check_still_current(&mut tx, actor).await?;
        let task = fetch_task(&mut tx, &id).await?;
        let now = self.clock.now();
        let current: Vec<(String, String)> = sqlx::query_as(
            "SELECT actor_id, task_id FROM tokens WHERE job_id = ? AND revoked_at IS NULL",
        )
        .bind(job_id)
        .fetch_all(&mut *tx)
        .await?;
        if current.iter().any(|(_, t)| *t != task.id) {
            return Err(Error::Conflict(format!(
                "job {job_id} has tokens for another task, not {}",
                task.reference
            )));
        }
        if current.iter().any(|(a, _)| *a != actor.id) {
            return Err(Error::Conflict(format!(
                "job {job_id} has tokens of another actor"
            )));
        }
        let again = !current.is_empty();
        if again {
            sqlx::query(
                "UPDATE tokens SET revoked_at = ? \
                 WHERE job_id = ? AND job_side = 'supervisor' AND revoked_at IS NULL",
            )
            .bind(now)
            .bind(job_id)
            .execute(&mut *tx)
            .await?;
        }
        let ours = task.lease_actor_id.as_deref() == Some(actor.id.as_str())
            && task.lease_session_id.as_deref() == Some(job_id);
        let expires_at = (now + DEFAULT_LEASE_MINUTES * MINUTE_MS)
            .max(task.lease_expires_at.filter(|_| ours).unwrap_or(0));
        let mut mint = async |side: JobSide| -> Result<String> {
            let token = new_token();
            sqlx::query(
                "INSERT INTO tokens (id, actor_id, token_hash, label, created_at, job_id, \
                 task_id, job_side, expires_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(new_id())
            .bind(&actor.id)
            .bind(hash_token(&token))
            .bind(format!("job {job_id} {}", side.as_str()))
            .bind(now)
            .bind(job_id)
            .bind(&task.id)
            .bind(side.as_str())
            .bind(expires_at)
            .execute(&mut *tx)
            .await?;
            Ok(token)
        };
        let supervisor_token = mint(JobSide::Supervisor).await?;
        let worker_token = match again {
            true => None,
            false => Some(mint(JobSide::Worker).await?),
        };
        tx.commit().await?;
        Ok(JobTokens {
            task: task.reference,
            job_id: job_id.to_string(),
            supervisor_token,
            worker_token,
            expires_at: ts::fmt(expires_at),
        })
    }

    /// Revoke both tokens of a job. The job's supervisor may, for its own job,
    /// and the user's token of the job's role for any job of the role. Returns
    /// how many were revoked: 0 when the job has none left, so a caller that
    /// lost the first answer can call again.
    pub async fn revoke_job_token(&self, actor: &Actor, job_id: &str) -> Result<u64> {
        actor.refuse_job_worker("revoke_job_token")?;
        actor.check_job_id(Some(job_id))?;
        if !autobahn_types::is_job_id(job_id) {
            return Err(Error::Invalid(format!("not a job id: {job_id:?}")));
        }
        let Some(role) = actor
            .role
            .filter(|_| actor.job.is_some() || actor.only_mints())
        else {
            return Err(Error::Forbidden(format!(
                "{} cannot revoke job tokens: only the job's supervisor and the token of its \
                 role can",
                actor.display
            )));
        };
        let mut tx = self.write_tx().await?;
        check_still_current(&mut tx, actor).await?;
        let foreign: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM tokens k JOIN actors a ON a.id = k.actor_id \
             WHERE k.job_id = ? AND k.revoked_at IS NULL \
             AND NOT (a.user_id = ? AND a.role IS ?))",
        )
        .bind(job_id)
        .bind(&actor.user_id)
        .bind(role.as_str())
        .fetch_one(&mut *tx)
        .await?;
        if foreign {
            return Err(Error::Forbidden(format!(
                "job {job_id} is not a job of {}'s role {}",
                actor.handle,
                role.as_str()
            )));
        }
        let n =
            sqlx::query("UPDATE tokens SET revoked_at = ? WHERE job_id = ? AND revoked_at IS NULL")
                .bind(self.clock.now())
                .bind(job_id)
                .execute(&mut *tx)
                .await?
                .rows_affected();
        tx.commit().await?;
        Ok(n)
    }

    /// Resolve a bearer token to its actor and, for a job token, its job. An
    /// expired or revoked token is unauthorized, and so is a job token whose
    /// actor's present role runs no dispatched jobs.
    ///
    /// Also records when the token was last used, at most once per
    /// [`LAST_USED_INTERVAL_MS`]. That write is bookkeeping: if it fails (the
    /// database stays locked past the busy timeout), the failure is logged
    /// and the request goes ahead.
    pub async fn authenticate(&self, token: &str) -> Result<Actor> {
        let hash = hash_token(token);
        let now = self.clock.now();
        let row: Option<AuthRow> = sqlx::query_as(
            "SELECT k.id, k.actor_id, k.job_id, k.task_id, k.job_side, k.kind, k.last_used_at, \
             p.key || '-' || t.number AS task FROM tokens k \
             LEFT JOIN tasks t ON t.id = k.task_id LEFT JOIN projects p ON p.id = t.project_id \
             WHERE k.token_hash = ? AND k.revoked_at IS NULL \
             AND (k.expires_at IS NULL OR k.expires_at > ?)",
        )
        .bind(&hash)
        .bind(now)
        .fetch_optional(&self.pool)
        .await?;
        let row = row.ok_or(Error::Unauthorized)?;
        let mut actor = self.actor_by_id(&row.actor_id).await?;
        actor.token_id = Some(row.id);
        match row.kind.as_deref() {
            None => {}
            // Issued for a user's human actor only; a row that says
            // otherwise must not pass as a full token.
            Some(TOKEN_KIND_ANSWER) if actor.kind == "human" && row.job_id.is_none() => {
                actor.answer_only = true;
            }
            Some(_) => return Err(Error::Unauthorized),
        }
        if let Some(job_id) = row.job_id {
            // actor-role revokes these; this covers a row it did not.
            if !actor.role.is_some_and(Role::runs_jobs) {
                return Err(Error::Unauthorized);
            }
            // The columns are written together. A row missing one must not
            // pass as an unbound token.
            let side = row.job_side.as_deref().and_then(JobSide::parse);
            let (Some(task_id), Some(task), Some(job_side)) = (row.task_id, row.task, side) else {
                return Err(Error::Unauthorized);
            };
            actor.job = Some(TokenJob {
                job_id,
                task,
                task_id,
                job_side,
            });
        }
        // Read first: an UPDATE takes the write lock even when it changes
        // no row.
        let last = row.last_used_at;
        if last.is_none_or(|t| now - t >= LAST_USED_INTERVAL_MS) {
            let r = sqlx::query("UPDATE tokens SET last_used_at = ? WHERE token_hash = ?")
                .bind(now)
                .bind(&hash)
                .execute(&self.pool)
                .await;
            if let Err(e) = r {
                tracing::warn!("could not record a token's last use: {e}");
            }
        }
        Ok(actor)
    }

    /// Tokens with their owner and agent, newest first. Active tokens only,
    /// neither revoked nor expired, unless `include_inactive`. Never returns
    /// the token or its hash.
    pub async fn list_tokens(
        &self,
        handle: Option<&str>,
        include_inactive: bool,
    ) -> Result<Vec<TokenInfo>> {
        if let Some(h) = handle {
            let known: Option<String> = sqlx::query_scalar("SELECT id FROM users WHERE handle = ?")
                .bind(h)
                .fetch_optional(&self.pool)
                .await?;
            if known.is_none() {
                return Err(Error::NotFound(format!("user {h:?}")));
            }
        }
        let rows: Vec<TokenRow> = sqlx::query_as(
            "SELECT t.id, u.handle, a.kind, a.name, t.label, t.created_at, t.last_used_at, \
             t.expires_at, t.revoked_at FROM tokens t JOIN actors a ON a.id = t.actor_id \
             JOIN users u ON u.id = a.user_id \
             WHERE (?1 IS NULL OR u.handle = ?1) \
             AND (?2 OR (t.revoked_at IS NULL AND (t.expires_at IS NULL OR t.expires_at > ?3))) \
             ORDER BY t.created_at DESC, t.id",
        )
        .bind(handle)
        .bind(include_inactive)
        .bind(self.clock.now())
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(TokenInfo::from).collect())
    }

    /// Revoke the unrevoked token with this id, expired or not: its job's next
    /// claim makes an expired job token valid again.
    pub async fn revoke_token_by_id(&self, id: &str) -> Result<()> {
        let n = sqlx::query("UPDATE tokens SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL")
            .bind(self.clock.now())
            .bind(id)
            .execute(&self.pool)
            .await?
            .rows_affected();
        if n == 0 {
            return Err(Error::NotFound(format!("active token with id {id:?}")));
        }
        Ok(())
    }

    /// Revoke the one unrevoked token with this label, expired or not, and
    /// return it. Refuses when more than one has the label, listing their ids.
    pub async fn revoke_token_by_label(&self, label: &str) -> Result<TokenInfo> {
        if label.is_empty() {
            return Err(Error::Invalid(
                "label is empty; use --id for a token without a label".into(),
            ));
        }
        let matches: Vec<TokenInfo> = self
            .list_tokens(None, true)
            .await?
            .into_iter()
            .filter(|t| t.revoked_at.is_none() && t.label == label)
            .collect();
        match matches.as_slice() {
            [] => Err(Error::NotFound(format!("active token labelled {label:?}"))),
            [t] => {
                self.revoke_token_by_id(&t.id).await?;
                Ok(t.clone())
            }
            many => Err(Error::Conflict(format!(
                "{} active tokens are labelled {label:?}; revoke one with --id: {}",
                many.len(),
                many.iter()
                    .map(|t| format!("{} ({}/{})", t.id, t.handle, t.actor))
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
        }
    }

    pub async fn revoke_token(&self, token: &str) -> Result<()> {
        let n = sqlx::query(
            "UPDATE tokens SET revoked_at = ? WHERE token_hash = ? AND revoked_at IS NULL",
        )
        .bind(self.clock.now())
        .bind(hash_token(token))
        .execute(&self.pool)
        .await?
        .rows_affected();
        if n == 0 {
            return Err(Error::NotFound("active token".into()));
        }
        Ok(())
    }

    /// Give `handle` access to `customer`. Bootstrap operation; no actor check.
    pub async fn add_member(&self, customer_slug: &str, handle: &str) -> Result<()> {
        let customer_id: String = sqlx::query_scalar("SELECT id FROM customers WHERE slug = ?")
            .bind(customer_slug)
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| Error::NotFound(format!("customer {customer_slug:?}")))?;
        let user_id: String = sqlx::query_scalar("SELECT id FROM users WHERE handle = ?")
            .bind(handle)
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| Error::NotFound(format!("user {handle:?}")))?;
        sqlx::query("INSERT OR IGNORE INTO customer_members (customer_id, user_id) VALUES (?, ?)")
            .bind(customer_id)
            .bind(user_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Customers visible to `actor`.
    pub async fn list_customers(&self, actor: &Actor) -> Result<Vec<Customer>> {
        let mut qb = sqlx::QueryBuilder::new(
            "SELECT c.id, c.slug, c.name, c.created_at FROM customers c WHERE c.archived_at IS NULL",
        );
        super::push_visible(&mut qb, actor, "c.id");
        qb.push(" ORDER BY c.slug");
        Ok(qb.build_query_as().fetch_all(&self.pool).await?)
    }

    /// Display names ("alice/finder") of every actor whose intake is held,
    /// sorted. The web UI marks the tasks these actors created.
    pub async fn held_actor_names(&self) -> Result<Vec<String>> {
        Ok(sqlx::query_scalar(
            "SELECT an.display FROM actors a JOIN actor_names an ON an.id = a.id \
             WHERE a.intake = ? ORDER BY an.display",
        )
        .bind(INTAKE_HELD)
        .fetch_all(&self.pool)
        .await?)
    }
}
