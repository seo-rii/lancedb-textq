use axum::{
    Json,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::json;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Debug)]
pub struct Error(StatusCode, String);

impl Error {
    pub fn bad(message: impl Into<String>) -> Self {
        Self(StatusCode::BAD_REQUEST, message.into())
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self(StatusCode::CONFLICT, message.into())
    }

    fn contention(other: lancedb::Error) -> Self {
        tracing::warn!(error = %other, "concurrent write exceeded retry budget");
        Self::unavailable("write contention, retry with the same document versions")
    }

    pub fn unavailable(message: impl Into<String>) -> Self {
        Self(StatusCode::SERVICE_UNAVAILABLE, message.into())
    }

    pub fn unsafe_storage() -> Self {
        Self(
            StatusCode::NOT_IMPLEMENTED,
            "storage does not enforce conditional object creation, writes disabled".into(),
        )
    }

    pub fn unauthorized() -> Self {
        Self(
            StatusCode::UNAUTHORIZED,
            "a valid bearer key is required".into(),
        )
    }

    pub fn forbidden() -> Self {
        Self(
            StatusCode::FORBIDDEN,
            "key does not permit this operation".into(),
        )
    }

    pub fn internal(err: impl std::fmt::Display) -> Self {
        tracing::error!(error = %err, "search service error");
        Self(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal search service error".into(),
        )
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

impl From<lancedb::Error> for Error {
    fn from(error: lancedb::Error) -> Self {
        match error {
            lancedb::Error::TableNotFound { .. } => {
                Self(StatusCode::NOT_FOUND, "index not found".into())
            }
            lancedb::Error::TableAlreadyExists { .. } => {
                Self(StatusCode::CONFLICT, "index already exists".into())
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
        let mut response = (self.0, Json(json!({"error": self.1}))).into_response();
        if self.0 == StatusCode::SERVICE_UNAVAILABLE {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, header::HeaderValue::from_static("1"));
        }
        response
    }
}
