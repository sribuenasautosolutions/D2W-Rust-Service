//! The HTTP API for the Java backend.

use crate::error::ApiError;
use crate::model::ScrapeRequest;
use crate::queue::RequestQueue;
use crate::worker::Activity;
use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use subtle::ConstantTimeEq;
use tracing::{info, warn};
use url::Url;

const MAX_BODY: usize = 16 * 1024;
/// About one scrape: then a place in the queue is likely free.
const RETRY_AFTER_SECONDS: u64 = 30;

pub struct ApiState {
    pub queue: RequestQueue,
    pub activity: Arc<Activity>,
    pub api_secret: String,
    pub callback_hosts: Vec<String>,
    pub max_concurrent_scrapes: usize,
}

pub fn router(state: ApiState) -> Router {
    let state = Arc::new(state);
    Router::new()
        .route("/api/v1/scrapes", post(start_scrape))
        .route_layer(middleware::from_fn_with_state(state.clone(), authenticate))
        .route("/api/v1/health", get(health))
        .fallback(async || ApiError::NotFound)
        .method_not_allowed_fallback(async || ApiError::MethodNotAllowed)
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .with_state(state)
}

async fn authenticate(
    State(state): State<Arc<ApiState>>,
    request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let given = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .unwrap_or_default();
    if !bool::from(given.as_bytes().ct_eq(state.api_secret.as_bytes())) {
        warn!("a request without a valid API secret was refused");
        return Err(ApiError::Unauthorized);
    }
    Ok(next.run(request).await)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScrapeBody {
    request_id: String,
    part_number: String,
    callback_url: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Accepted {
    request_id: String,
    status: &'static str,
}

async fn start_scrape(
    State(state): State<Arc<ApiState>>,
    body: Result<Json<ScrapeBody>, JsonRejection>,
) -> Result<(StatusCode, Json<Accepted>), ApiError> {
    let Json(body) = body.map_err(|_| {
        ApiError::Invalid(
            "The body must be JSON with requestId, partNumber and callbackUrl as text".into(),
        )
    })?;
    let request = validate(body, &state.callback_hosts)?;
    let request_id = request.request_id.clone();
    if let Err(refused) = state.queue.push(request, RETRY_AFTER_SECONDS) {
        warn!(request_id, ?refused, "request refused");
        return Err(refused);
    }
    info!(
        request_id,
        waiting = state.queue.depth(),
        "request accepted"
    );
    Ok((
        StatusCode::ACCEPTED,
        Json(Accepted {
            request_id,
            status: "ACCEPTED",
        }),
    ))
}

fn validate(body: ScrapeBody, callback_hosts: &[String]) -> Result<ScrapeRequest, ApiError> {
    let invalid = |message: &str| Err(ApiError::Invalid(message.into()));

    // It is also used as a folder name.
    let id = &body.request_id;
    if id.is_empty()
        || id.len() > 64
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return invalid("requestId must have 1 to 64 letters, digits, - or _");
    }

    let part = body.part_number.trim();
    if part.chars().count() > 255
        || part.chars().any(char::is_control)
        || !part.chars().any(|it| it.is_ascii_alphanumeric())
    {
        return invalid("partNumber must have 1 to 255 characters with a letter or digit");
    }

    let url = Url::parse(&body.callback_url).ok().filter(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.username().is_empty()
            && url.password().is_none()
    });
    let Some(url) = url else {
        return invalid("callbackUrl must be an http or https address");
    };
    if !url
        .host_str()
        .is_some_and(|host| callback_hosts.iter().any(|allowed| allowed == host))
    {
        return invalid("the host of callbackUrl is not allowed (BOODMO_CALLBACK_ALLOWED_HOSTS)");
    }

    Ok(ScrapeRequest {
        part_number: part.to_string(),
        callback_url: url.into(),
        request_id: body.request_id,
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Health {
    status: &'static str,
    active_scrapes: usize,
    queue_depth: usize,
    max_concurrent_scrapes: usize,
    available_queue_capacity: usize,
    /// Results that are being sent to Java.
    pending_callbacks: usize,
}

async fn health(State(state): State<Arc<ApiState>>) -> Json<Health> {
    Json(Health {
        status: "UP",
        active_scrapes: state.activity.scraping.load(Ordering::Relaxed),
        queue_depth: state.queue.depth(),
        max_concurrent_scrapes: state.max_concurrent_scrapes,
        available_queue_capacity: state.queue.available(),
        pending_callbacks: state.activity.delivering.load(Ordering::Relaxed),
    })
}
