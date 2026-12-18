//! Why a scrape failed, and the error answers of the HTTP API.

use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use std::fmt;

/// Sent to Java as errorCode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    BrowserStartFailed,
    BrowserCrashed,
    RenderTimeout,
    NetworkError,
    BoodmoBlocked,
    IncompleteResult,
    ScrapeTimeout,
    ServiceStopping,
    ScrapeFailed,
}

impl ErrorCode {
    pub fn safe_message(self) -> &'static str {
        match self {
            ErrorCode::BrowserStartFailed => "The browser could not be started.",
            ErrorCode::BrowserCrashed => "The browser stopped before the page was read.",
            ErrorCode::RenderTimeout => "Boodmo did not show the page in time.",
            ErrorCode::NetworkError => "Boodmo could not be reached.",
            ErrorCode::BoodmoBlocked => {
                "Boodmo refused the request or limits the number of requests."
            }
            ErrorCode::IncompleteResult => "Boodmo showed only a part of the compatibility list.",
            ErrorCode::ScrapeTimeout => "Reading Boodmo took too long.",
            ErrorCode::ServiceStopping => {
                "The scraping service was stopped before the part was read."
            }
            ErrorCode::ScrapeFailed => "The compatibility could not be read.",
        }
    }
}

/// A failed scrape. The detail is for this service's own log only.
#[derive(Debug)]
pub struct ScrapeError {
    pub code: ErrorCode,
    pub detail: anyhow::Error,
}

impl ScrapeError {
    pub fn new(code: ErrorCode, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: anyhow::anyhow!(detail.into()),
        }
    }
}

impl fmt::Display for ScrapeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:?}: {:#}", self.code, self.detail)
    }
}

/// Any error without a more exact reason.
impl From<anyhow::Error> for ScrapeError {
    fn from(detail: anyhow::Error) -> Self {
        Self {
            code: ErrorCode::ScrapeFailed,
            detail,
        }
    }
}

/// Gives an error its reason.
pub trait WithCode<T> {
    fn code(self, code: ErrorCode, context: &'static str) -> Result<T, ScrapeError>;
}

impl<T, E: Into<anyhow::Error>> WithCode<T> for Result<T, E> {
    fn code(self, code: ErrorCode, context: &'static str) -> Result<T, ScrapeError> {
        self.map_err(|error| ScrapeError {
            code,
            detail: error.into().context(context),
        })
    }
}

/// A refused API request: { "code": ..., "message": ... }.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiError {
    Invalid(String),
    Unauthorized,
    /// The same request is already waiting, running or being delivered.
    Duplicate,
    /// The request number is in use for another part or callback.
    RequestIdConflict,
    QueueFull {
        retry_after_seconds: u64,
    },
    Stopping,
    NotFound,
    MethodNotAllowed,
}

#[derive(Serialize)]
struct ErrorBody {
    code: &'static str,
    message: String,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut retry_after = None;
        let (status, code, message) = match self {
            ApiError::Invalid(message) => (StatusCode::BAD_REQUEST, "INVALID_REQUEST", message),
            ApiError::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                "UNAUTHORIZED",
                "A valid API secret is required".into(),
            ),
            ApiError::Duplicate => (
                StatusCode::CONFLICT,
                "DUPLICATE_REQUEST",
                "This request was already accepted and is not finished".into(),
            ),
            ApiError::RequestIdConflict => (
                StatusCode::CONFLICT,
                "REQUEST_ID_CONFLICT",
                "requestId is in use for another part number or callback".into(),
            ),
            ApiError::QueueFull {
                retry_after_seconds,
            } => {
                retry_after = Some(retry_after_seconds);
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    "QUEUE_FULL",
                    "The queue is full. Try again later".into(),
                )
            }
            ApiError::Stopping => {
                retry_after = Some(30);
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "SERVICE_STOPPING",
                    "The service is stopping".into(),
                )
            }
            ApiError::NotFound => (StatusCode::NOT_FOUND, "NOT_FOUND", "No such address".into()),
            ApiError::MethodNotAllowed => (
                StatusCode::METHOD_NOT_ALLOWED,
                "METHOD_NOT_ALLOWED",
                "Method not allowed".into(),
            ),
        };
        let mut response = (status, Json(ErrorBody { code, message })).into_response();
        if let Some(seconds) = retry_after {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(seconds));
        }
        response
    }
}
