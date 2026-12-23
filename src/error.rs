use std::sync::Arc;

use axum::{
    Json,
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::json;

pub type Result<T> = std::result::Result<T, Error>;

/// The code is part of the API. The message is for people and can change.
#[derive(Clone, Debug)]
pub struct Error {
    status: StatusCode,
    code: &'static str,
    message: String,
    /// What really went wrong, for the log only.
    cause: Option<Arc<str>>,
}

impl Error {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            cause: None,
        }
    }

    fn caused_by(mut self, cause: impl std::fmt::Display) -> Self {
        self.cause = Some(cause.to_string().into());
        self
    }

    pub fn bad(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid_request", message)
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, "conflict", message)
    }

    pub fn index_not_found() -> Self {
        Self::new(StatusCode::NOT_FOUND, "index_not_found", "index not found")
    }

    pub fn document_not_found() -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "document_not_found",
            "document not found",
        )
    }

    pub fn route_not_found() -> Self {
        Self::new(StatusCode::NOT_FOUND, "route_not_found", "route not found")
    }

    pub fn method_not_allowed() -> Self {
        Self::new(
            StatusCode::METHOD_NOT_ALLOWED,
            "method_not_allowed",
            "method not allowed",
        )
    }

    pub fn too_large(limit: usize) -> Self {
        Self::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "body_too_large",
            format!("request body exceeds {} MiB", limit >> 20),
        )
    }

    pub fn upload_timeout() -> Self {
        Self::new(
            StatusCode::REQUEST_TIMEOUT,
            "body_timeout",
            "request body was not received in time",
        )
    }

    fn contention(other: lancedb::Error) -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "write_contention",
            "write contention, retry with the same document versions",
        )
        .caused_by(other)
    }

    pub fn busy() -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "busy",
            "server busy, retry later",
        )
    }

    pub fn optimizing() -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "busy",
            "this index is being optimized, retry later",
        )
    }

    pub fn stopping() -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "busy",
            "server is shutting down, retry later",
        )
    }

    pub fn initializing() -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "index_initializing",
            "index is initializing, retry or run optimize",
        )
    }

    pub fn replaced() -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "index_replaced",
            "index was recreated by another instance, retry",
        )
    }

    pub fn embedding_unavailable() -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "embedding_unavailable",
            "embedding provider unavailable",
        )
    }

    /// Only the operator can resolve this. The cause goes to the log.
    pub fn misconfigured(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_misconfigured",
            message,
        )
    }

    pub fn storage_unavailable() -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "storage_unavailable",
            "storage unavailable",
        )
    }

    pub fn unsafe_storage() -> Self {
        Self::new(
            StatusCode::NOT_IMPLEMENTED,
            "unsafe_storage",
            "storage does not enforce conditional object creation, writes disabled",
        )
    }

    pub fn unauthorized() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "a valid bearer key is required",
        )
    }

    pub fn forbidden() -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            "forbidden",
            "key does not permit this operation",
        )
    }

    pub fn internal(err: impl std::fmt::Display) -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "internal search service error",
        )
        .caused_by(err)
    }

    /// Name the part of the request that caused an input error.
    pub fn within(mut self, part: impl std::fmt::Display) -> Self {
        if self.status == StatusCode::BAD_REQUEST {
            self.message = format!("{part}: {}", self.message);
        }
        self
    }

    /// Whether an index that was dropped or replaced in the meantime can explain this.
    pub fn is_doubtful(&self) -> bool {
        matches!(
            self.code,
            "invalid_request" | "conflict" | "index_not_found" | "internal"
        )
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    /// The most specific description, for the log.
    pub fn detail(&self) -> &str {
        self.cause.as_deref().unwrap_or(&self.message)
    }
}

pub fn can_replan(error: &lancedb::Error) -> bool {
    use lance_core::Error as LanceError;
    matches!(
        error,
        lancedb::Error::Lance {
            source: LanceError::CommitConflict { .. }
                | LanceError::RetryableCommitConflict { .. }
                | LanceError::IncompatibleTransaction { .. }
                | LanceError::VersionConflict { .. }
        }
    )
}

/// The table itself is gone, as opposed to one missing data file.
pub fn table_missing(error: &lancedb::Error) -> bool {
    use lance_core::Error as LanceError;
    match error {
        lancedb::Error::TableNotFound { .. }
        | lancedb::Error::Lance {
            source: LanceError::DatasetNotFound { .. },
        } => true,
        // A handle that is already open looks for the latest manifest instead.
        lancedb::Error::Lance {
            source: LanceError::NotFound { uri, .. },
        } => uri.ends_with("/_versions"),
        _ => false,
    }
}

impl From<lancedb::Error> for Error {
    fn from(error: lancedb::Error) -> Self {
        match error {
            other if table_missing(&other) => Self::index_not_found(),
            lancedb::Error::TableAlreadyExists { .. } => {
                Self::new(StatusCode::CONFLICT, "index_exists", "index already exists")
            }
            other @ lancedb::Error::Lance {
                source: lance_core::Error::TooMuchWriteContention { .. },
            } => Self::contention(other),
            other if can_replan(&other) => Self::contention(other),
            other => Self::internal(other),
        }
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        // Many errors never get this far, because the caller finds another way.
        match &self.cause {
            Some(cause) if self.status == StatusCode::INTERNAL_SERVER_ERROR => {
                tracing::error!(error = &**cause, "search service error");
            }
            Some(cause) => tracing::warn!(error = &**cause, "{}", self.message),
            None => (),
        }
        let body = Json(json!({"error": self.message, "code": self.code}));
        let mut response = (self.status, body).into_response();
        let hint = match self.status {
            StatusCode::SERVICE_UNAVAILABLE => (header::RETRY_AFTER, "1"),
            StatusCode::UNAUTHORIZED => (header::WWW_AUTHENTICATE, "Bearer"),
            _ => return response,
        };
        response
            .headers_mut()
            .insert(hint.0, HeaderValue::from_static(hint.1));
        response
    }
}

#[cfg(test)]
mod tests {
    use std::{io, sync::Mutex};

    use super::*;

    struct Log(Arc<Mutex<Vec<u8>>>);

    impl io::Write for Log {
        fn write(&mut self, line: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().write(line)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn only_returned_errors_reach_the_log() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let log = lines.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || Log(log.clone()))
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            let error = Error::internal("a file is missing");
            assert_eq!(error.detail(), "a file is missing");
            assert_eq!(error.message(), "internal search service error");
            assert!(lines.lock().unwrap().is_empty());
            let _ = error.into_response();
            let _ = Error::index_not_found().into_response();
        });
        let lines = String::from_utf8(lines.lock().unwrap().clone()).unwrap();
        assert_eq!(lines.lines().count(), 1, "{lines}");
        assert!(lines.contains("ERROR") && lines.contains("a file is missing"));
    }
}
