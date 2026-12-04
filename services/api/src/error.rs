use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use utoipa::ToSchema;

#[derive(Debug, Serialize, ToSchema)]
pub struct ErrorResponse {
    pub error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("{0}")]
    BadRequest(String),

    #[error("{0}")]
    BadRequestCode(String, String),

    #[error("{0}")]
    Unauthorized(String),

    #[error("{0}")]
    Forbidden(String),

    #[error("{0}")]
    NotFound(String),

    #[error("{0}")]
    Conflict(String),

    #[error("{0}")]
    Unprocessable(String),

    #[error("{0}")]
    TooManyRequests(String),

    #[error("{0}")]
    PayloadTooLarge(String),

    #[error("{0}")]
    ServiceUnavailable(String),

    #[error("{0}")]
    Internal(String),

    #[error("Database error: {0}")]
    Sqlx(#[from] sqlx::Error),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("ZIP error: {0}")]
    Zip(#[from] zip::result::ZipError),
}

impl AppError {
    pub fn msg(msg: impl Into<String>) -> Self {
        Self::Internal(msg.into())
    }

    pub fn bad_request_code(msg: impl Into<String>, code: impl Into<String>) -> Self {
        Self::BadRequestCode(msg.into(), code.into())
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let (status, message, code) = match &self {
            Self::BadRequest(m) => (StatusCode::BAD_REQUEST, m.clone(), None),
            Self::BadRequestCode(m, c) => (StatusCode::BAD_REQUEST, m.clone(), Some(c.clone())),
            Self::Unauthorized(m) => (StatusCode::UNAUTHORIZED, m.clone(), None),
            Self::Forbidden(m) => (StatusCode::FORBIDDEN, m.clone(), None),
            Self::NotFound(m) => (StatusCode::NOT_FOUND, m.clone(), None),
            Self::Conflict(m) => (StatusCode::CONFLICT, m.clone(), None),
            Self::Unprocessable(m) => (StatusCode::UNPROCESSABLE_ENTITY, m.clone(), None),
            Self::TooManyRequests(m) => (StatusCode::TOO_MANY_REQUESTS, m.clone(), None),
            Self::PayloadTooLarge(m) => (StatusCode::PAYLOAD_TOO_LARGE, m.clone(), None),
            Self::ServiceUnavailable(m) => (StatusCode::SERVICE_UNAVAILABLE, m.clone(), None),
            Self::Internal(m) => {
                tracing::error!(error = %m, "Internal server error");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Internal server error".to_owned(),
                    None,
                )
            }
            Self::Sqlx(err) => {
                tracing::error!(error = %err, "Database error");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Internal server error".to_owned(),
                    None,
                )
            }
            Self::Io(err) => {
                tracing::error!(error = %err, "I/O error");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Internal server error".to_owned(),
                    None,
                )
            }
            Self::Zip(zip::result::ZipError::Io(io_err)) => {
                tracing::error!(error = %io_err, "EPUB archive I/O error");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Internal server error".to_owned(),
                    None,
                )
            }
            Self::Zip(_) => (StatusCode::BAD_REQUEST, "Invalid EPUB archive".to_owned(), None),
        };

        (status, Json(ErrorResponse { error: message, code })).into_response()
    }
}

pub fn is_unique_violation(err: &AppError, constraint: Option<&str>) -> bool {
    let AppError::Sqlx(sqlx_err) = err else {
        return false;
    };
    let Some(db_err) = sqlx_err.as_database_error() else {
        return false;
    };
    if db_err.code().as_deref() != Some("23505") {
        return false;
    }
    match constraint {
        Some(name) => db_err.constraint() == Some(name),
        None => true,
    }
}

pub type AppResult<T> = Result<T, AppError>;
