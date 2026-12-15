//! Users, actors, tokens and customer membership.

use sha2::{Digest, Sha256};

use super::{Service, new_id, unique_to_conflict};
use crate::error::{Error, Result, after_commit};
use crate::model::{Actor, Customer, INTAKE_HELD, INTAKE_TRUSTED};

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

const ACTOR_SELECT: &str = "SELECT a.id, u.id AS user_id, u.handle, a.kind, an.display, u.is_admin, a.intake, a.can_accept, a.can_claim \
    FROM actors a JOIN users u ON u.id = a.user_id JOIN actor_names an ON an.id = a.id";

type ActorRow = (
    String,
    String,
    String,
    String,
    String,
    bool,
    String,
    bool,
    bool,
);

type TokenRow = (
    String,
    String,
    String,
    String,
    String,
    i64,
    Option<i64>,
    Option<i64>,
);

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
            revoked_at: r.7,
        }
    }
}

fn actor_from_row(r: ActorRow) -> Actor {
    Actor {
        id: r.0,
        user_id: r.1,
        handle: r.2,
        kind: r.3,
        display: r.4,
        is_admin: r.5,
        intake: r.6,
        can_accept: r.7,
        can_claim: r.8,
    }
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
        let existing: Option<(String, String, bool, bool)> = sqlx::query_as(
            "SELECT id, intake, can_accept, can_claim FROM actors WHERE user_id = ? AND kind = ? AND name = ?",
        )
        .bind(&user_id)
        .bind(kind)
        .bind(name)
        .fetch_optional(&mut *tx)
        .await?;
        let actor_id = match existing {
            Some((_, intake, _, _)) if held && intake != INTAKE_HELD => {
                return Err(Error::Conflict(format!(
                    "actor {name:?} of {handle} already exists and is {intake}; \
                     change it with actor-intake"
                )));
            }
            Some((_, _, true, _)) if !can_accept => {
                return Err(Error::Conflict(format!(
                    "actor {name:?} of {handle} already exists and can accept tasks; \
                     change it with actor-accept"
                )));
            }
            Some((_, _, _, true)) if !can_claim => {
                return Err(Error::Conflict(format!(
                    "actor {name:?} of {handle} already exists and can claim tasks; \
                     change it with actor-claim"
                )));
            }
            Some((id, _, _, _)) => id,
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
                id
            }
        };
        let token = format!("ab_{}", hex::encode(rand::random::<[u8; 32]>()));
        sqlx::query("INSERT INTO tokens (id, actor_id, token_hash, label, created_at) VALUES (?, ?, ?, ?, ?)")
            .bind(new_id())
            .bind(&actor_id)
            .bind(hash_token(&token))
            .bind(label)
            .bind(self.clock.now())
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
        let (kind, name) = match agent {
            Some(a) => ("agent", a),
            None => ("human", handle),
        };
        let id: String = sqlx::query_scalar(
            "UPDATE actors SET intake = ? WHERE kind = ? AND name = ? \
             AND user_id = (SELECT id FROM users WHERE handle = ?) RETURNING id",
        )
        .bind(intake)
        .bind(kind)
        .bind(name)
        .bind(handle)
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| match agent {
            Some(a) => Error::NotFound(format!("agent {a:?} of user {handle:?}")),
            None => Error::NotFound(format!("user {handle:?}")),
        })?;
        self.actor_by_id(&id).await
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
        let (kind, name) = match agent {
            Some(a) => ("agent", a),
            None => ("human", handle),
        };
        let id: String = sqlx::query_scalar(
            "UPDATE actors SET can_accept = ? WHERE kind = ? AND name = ? \
             AND user_id = (SELECT id FROM users WHERE handle = ?) RETURNING id",
        )
        .bind(can_accept)
        .bind(kind)
        .bind(name)
        .bind(handle)
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| match agent {
            Some(a) => Error::NotFound(format!("agent {a:?} of user {handle:?}")),
            None => Error::NotFound(format!("user {handle:?}")),
        })?;
        self.actor_by_id(&id).await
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
        let (kind, name) = match agent {
            Some(a) => ("agent", a),
            None => ("human", handle),
        };
        let id: String = sqlx::query_scalar(
            "UPDATE actors SET can_claim = ? WHERE kind = ? AND name = ? \
             AND user_id = (SELECT id FROM users WHERE handle = ?) RETURNING id",
        )
        .bind(can_claim)
        .bind(kind)
        .bind(name)
        .bind(handle)
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| match agent {
            Some(a) => Error::NotFound(format!("agent {a:?} of user {handle:?}")),
            None => Error::NotFound(format!("user {handle:?}")),
        })?;
        self.actor_by_id(&id).await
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
        let (kind, name) = match agent {
            Some(a) => ("agent", a),
            None => ("human", handle),
        };
        let (id, stored): (String, bool) = sqlx::query_as(
            "UPDATE actors SET files_flags = ? WHERE kind = ? AND name = ? \
             AND user_id = (SELECT id FROM users WHERE handle = ?) RETURNING id, files_flags",
        )
        .bind(files_flags)
        .bind(kind)
        .bind(name)
        .bind(handle)
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| match agent {
            Some(a) => Error::NotFound(format!("agent {a:?} of user {handle:?}")),
            None => Error::NotFound(format!("user {handle:?}")),
        })?;
        Ok((self.actor_by_id(&id).await?, stored))
    }

    /// Resolve a bearer token to its actor.
    ///
    /// Also records when the token was last used, at most once per
    /// [`LAST_USED_INTERVAL_MS`]. That write is bookkeeping: if it fails (the
    /// database stays locked past the busy timeout), the failure is logged
    /// and the request goes ahead.
    pub async fn authenticate(&self, token: &str) -> Result<Actor> {
        let hash = hash_token(token);
        let row: Option<ActorRow> = sqlx::QueryBuilder::new(ACTOR_SELECT)
            .push(" JOIN tokens k ON k.actor_id = a.id WHERE k.revoked_at IS NULL AND k.token_hash = ")
            .push_bind(&hash)
            .build_query_as()
            .fetch_optional(&self.pool)
            .await?;
        let actor = row.map(actor_from_row).ok_or(Error::Unauthorized)?;
        let now = self.clock.now();
        // Read first: an UPDATE takes the write lock even when it changes
        // no row.
        let last: Option<i64> =
            sqlx::query_scalar("SELECT last_used_at FROM tokens WHERE token_hash = ?")
                .bind(&hash)
                .fetch_optional(&self.pool)
                .await?
                .flatten();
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

    /// Tokens with their owner and agent, newest first. Active tokens only
    /// unless `include_revoked`. Never returns the token or its hash.
    pub async fn list_tokens(
        &self,
        handle: Option<&str>,
        include_revoked: bool,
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
             t.revoked_at FROM tokens t JOIN actors a ON a.id = t.actor_id \
             JOIN users u ON u.id = a.user_id \
             WHERE (?1 IS NULL OR u.handle = ?1) AND (?2 OR t.revoked_at IS NULL) \
             ORDER BY t.created_at DESC, t.id",
        )
        .bind(handle)
        .bind(include_revoked)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(TokenInfo::from).collect())
    }

    /// Revoke the active token with this id.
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

    /// Revoke the one active token with this label, and return it. Refuses
    /// when more than one active token has the label, listing their ids.
    pub async fn revoke_token_by_label(&self, label: &str) -> Result<TokenInfo> {
        if label.is_empty() {
            return Err(Error::Invalid(
                "label is empty; use --id for a token without a label".into(),
            ));
        }
        let matches: Vec<TokenInfo> = self
            .list_tokens(None, false)
            .await?
            .into_iter()
            .filter(|t| t.label == label)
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
