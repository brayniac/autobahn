use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("not found: {0}")]
    NotFound(String),
    #[error("forbidden: {0}")]
    Forbidden(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("invalid: {0}")]
    Invalid(String),
    #[error("unauthorized")]
    Unauthorized,
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("{0}")]
    Other(#[from] anyhow::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn status(&self) -> StatusCode {
        match self {
            Error::NotFound(_) => StatusCode::NOT_FOUND,
            Error::Forbidden(_) => StatusCode::FORBIDDEN,
            Error::Conflict(_) => StatusCode::CONFLICT,
            Error::Invalid(_) => StatusCode::BAD_REQUEST,
            Error::Unauthorized => StatusCode::UNAUTHORIZED,
            Error::Db(_) if self.is_busy() => StatusCode::SERVICE_UNAVAILABLE,
            Error::Db(_) | Error::Other(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// Whether this is a statement that failed with SQLITE_BUSY (5) or
    /// SQLITE_LOCKED (6), which the server answers as "not applied" (503 with
    /// `Retry-After`, or a tool error starting
    /// [`autobahn_types::BUSY_NOT_APPLIED`]). sqlx reports the extended result
    /// code, so only these primary codes match; an extended code such as
    /// SQLITE_BUSY_SNAPSHOT (517) is answered as any other database error.
    ///
    /// Such a statement did not write, and a COMMIT that fails with it leaves
    /// the transaction to be rolled back. In a request handler the writes are
    /// one `write_tx` transaction or one statement. The exception is
    /// `authenticate`'s `last_used_at` update, which runs before the handler
    /// and is safe to repeat. So the answer holds for the whole request as
    /// long as nothing that runs after the commit can return it: pass the
    /// result of a read made after a commit through [`after_commit`]. The one
    /// write after a commit, `catch_up`'s read mark, follows a read-only
    /// transaction, so a BUSY there applied nothing and keeps the marker.
    pub fn is_busy(&self) -> bool {
        let Error::Db(sqlx::Error::Database(e)) = self else {
            return false;
        };
        matches!(e.code().as_deref(), Some("5" | "6"))
    }

    /// The text a tool returns for this error. A busy database gets the
    /// prefix the client recognises as "not applied".
    pub fn tool_text(&self) -> String {
        if self.is_busy() {
            format!("{} {self}", autobahn_types::BUSY_NOT_APPLIED)
        } else {
            self.to_string()
        }
    }
}

/// For a statement that runs after the request's transaction committed,
/// such as the read that builds the response. A BUSY there would tell the
/// client that a committed request was not applied, and the client would
/// send it again, so it becomes `Error::Other`: a 500 over HTTP and a tool
/// error without the marker over MCP. The client repeats neither. Other
/// errors pass through unchanged.
pub(crate) fn after_commit<T>(r: Result<T>) -> Result<T> {
    r.map_err(|e| {
        if e.is_busy() {
            Error::Other(anyhow::anyhow!(
                "the change was committed, but reading it back failed: {e}"
            ))
        } else {
            e
        }
    })
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let status = self.status();
        if status.is_server_error() {
            tracing::error!(error = %self, "request failed");
        }
        let body = serde_json::json!({ "error": self.to_string() });
        let mut resp = (status, axum::Json(body)).into_response();
        if self.is_busy() {
            resp.headers_mut().insert(
                axum::http::header::RETRY_AFTER,
                autobahn_types::BUSY_RETRY_AFTER_SECS.into(),
            );
        }
        resp
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::ConnectOptions;
    use sqlx::sqlite::SqliteConnectOptions;

    /// A real SQLITE_BUSY: one connection holds the write lock and another,
    /// with no busy timeout, tries to write.
    async fn busy_error() -> Error {
        let dir = tempfile::tempdir().unwrap();
        let opts = SqliteConnectOptions::new()
            .filename(dir.path().join("db"))
            .create_if_missing(true)
            .busy_timeout(std::time::Duration::ZERO);
        let mut holder = opts.connect().await.unwrap();
        sqlx::query("CREATE TABLE t (x)")
            .execute(&mut holder)
            .await
            .unwrap();
        sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut holder)
            .await
            .unwrap();
        let mut other = opts.connect().await.unwrap();
        let e = sqlx::query("INSERT INTO t VALUES (1)")
            .execute(&mut other)
            .await
            .unwrap_err();
        Error::Db(e)
    }

    #[tokio::test]
    async fn a_busy_error_after_a_commit_is_a_500_without_the_marker() {
        let e = busy_error().await;
        assert!(e.is_busy(), "{e}");
        assert_eq!(e.status(), StatusCode::SERVICE_UNAVAILABLE);
        let e = after_commit::<()>(Err(e)).unwrap_err();
        assert!(!e.is_busy(), "{e}");
        assert_eq!(e.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!e.tool_text().contains(autobahn_types::BUSY_NOT_APPLIED));
        let resp = e.into_response();
        assert!(!resp.headers().contains_key(axum::http::header::RETRY_AFTER));
        // Anything else passes through.
        let e = after_commit::<()>(Err(Error::NotFound("x".into()))).unwrap_err();
        assert!(matches!(e, Error::NotFound(_)));
    }
}
