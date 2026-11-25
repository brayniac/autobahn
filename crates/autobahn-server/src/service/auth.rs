//! Users, actors, tokens and customer membership.

use sha2::{Digest, Sha256};

use super::{Service, new_id, unique_to_conflict};
use crate::error::{Error, Result};
use crate::model::{Actor, Customer, ts};

const ACTOR_SELECT: &str = "SELECT a.id, u.id AS user_id, u.handle, a.kind, an.display, u.is_admin \
    FROM actors a JOIN users u ON u.id = a.user_id JOIN actor_names an ON an.id = a.id";

type ActorRow = (String, String, String, String, String, bool);

fn actor_from_row(r: ActorRow) -> Actor {
    Actor {
        id: r.0,
        user_id: r.1,
        handle: r.2,
        kind: r.3,
        display: r.4,
        is_admin: r.5,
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
        let now = ts::now();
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
        self.actor_by_id(&actor_id).await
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

    /// Issue a bearer token for `handle`'s human actor, or for the agent
    /// actor `agent` (created if it does not exist). Returns the token, which
    /// is not stored and cannot be recovered.
    pub async fn create_token(
        &self,
        handle: &str,
        agent: Option<&str>,
        label: &str,
    ) -> Result<(Actor, String)> {
        let mut tx = self.write_tx().await?;
        let user_id: String = sqlx::query_scalar("SELECT id FROM users WHERE handle = ?")
            .bind(handle)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| Error::NotFound(format!("user {handle:?}")))?;
        let (kind, name) = match agent {
            Some(a) => {
                validate_name("agent name", a)?;
                ("agent", a)
            }
            None => ("human", handle),
        };
        let existing: Option<String> =
            sqlx::query_scalar("SELECT id FROM actors WHERE user_id = ? AND kind = ? AND name = ?")
                .bind(&user_id)
                .bind(kind)
                .bind(name)
                .fetch_optional(&mut *tx)
                .await?;
        let actor_id = match existing {
            Some(id) => id,
            None => {
                let id = new_id();
                sqlx::query("INSERT INTO actors (id, user_id, kind, name, created_at) VALUES (?, ?, ?, ?, ?)")
                    .bind(&id)
                    .bind(&user_id)
                    .bind(kind)
                    .bind(name)
                    .bind(ts::now())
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
            .bind(ts::now())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok((self.actor_by_id(&actor_id).await?, token))
    }

    /// Resolve a bearer token to its actor.
    pub async fn authenticate(&self, token: &str) -> Result<Actor> {
        let hash = hash_token(token);
        let row: Option<ActorRow> = sqlx::QueryBuilder::new(ACTOR_SELECT)
            .push(" JOIN tokens k ON k.actor_id = a.id WHERE k.revoked_at IS NULL AND k.token_hash = ")
            .push_bind(&hash)
            .build_query_as()
            .fetch_optional(&self.pool)
            .await?;
        let actor = row.map(actor_from_row).ok_or(Error::Unauthorized)?;
        sqlx::query("UPDATE tokens SET last_used_at = ? WHERE token_hash = ?")
            .bind(ts::now())
            .bind(&hash)
            .execute(&self.pool)
            .await?;
        Ok(actor)
    }

    pub async fn revoke_token(&self, token: &str) -> Result<()> {
        let n = sqlx::query(
            "UPDATE tokens SET revoked_at = ? WHERE token_hash = ? AND revoked_at IS NULL",
        )
        .bind(ts::now())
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
}
