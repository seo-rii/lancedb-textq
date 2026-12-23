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
}

impl Error {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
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
        tracing::warn!(error = %other, "concurrent write exceeded retry budget");
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "write_contention",
            "write contention, retry with the same document versions",
        )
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
            "another server is optimizing this index, retry later",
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
        tracing::error!(error = %err, "search service error");
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "internal search service error",
        )
    }

    /// Name the part of the request that caused an input error.
    pub fn within(mut self, part: impl std::fmt::Display) -> Self {
        if self.status == StatusCode::BAD_REQUEST {
            self.message = format!("{part}: {}", self.message);
        }
        self
    }

    /// Whether the request itself is at fault.
    pub fn is_rejection(&self) -> bool {
        self.status.is_client_error()
    }

    pub fn message(&self) -> &str {
        &self.message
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
