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
    /// SQLITE_LOCKED (6). Such a statement did not write and its transaction
    /// is rolled back, so the request was not applied. Every handler's writes
    /// are one `write_tx` transaction or one statement, so this holds for a
    /// whole request, not only for the failing statement.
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
