//! API errors and how they reach the client.
//!
//! Internal failures deliberately do not leak their detail into the response
//! body — a database error string can carry table names, constraint names and
//! occasionally fragments of data. The detail is logged; the client gets the
//! status code and a generic message.

use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("{0}")]
    BadRequest(String),

    #[error("invalid email or password")]
    InvalidCredentials,

    #[error("authentication required")]
    Unauthenticated,

    #[error("{0} not found")]
    NotFound(&'static str),

    #[error("an account with that email already exists")]
    EmailTaken,

    #[error("that vault is already registered")]
    VaultTaken,

    #[error("that customer reference is already in use")]
    ReferenceTaken,

    #[error(transparent)]
    Store(#[from] root_store::StoreError),

    #[error("{0}")]
    Internal(String),
}

impl ApiError {
    fn status(&self) -> StatusCode {
        match self {
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::InvalidCredentials | Self::Unauthenticated => StatusCode::UNAUTHORIZED,
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::EmailTaken | Self::VaultTaken | Self::ReferenceTaken => StatusCode::CONFLICT,
            Self::Store(_) | Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// What the client is allowed to see.
    fn public_message(&self) -> String {
        match self {
            Self::Store(_) | Self::Internal(_) => "internal error".to_owned(),
            other => other.to_string(),
        }
    }

    /// Re-map a store error into `taken` when it was a unique violation.
    pub fn or_conflict(err: root_store::StoreError, taken: ApiError) -> Self {
        if err.is_unique_violation() {
            taken
        } else {
            Self::Store(err)
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = self.status();

        if status.is_server_error() {
            tracing::error!(error = %self, "request failed");
        }

        (status, Json(json!({ "error": self.public_message() }))).into_response()
    }
}

pub type ApiResult<T> = Result<T, ApiError>;
