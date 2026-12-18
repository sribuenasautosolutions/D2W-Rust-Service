//! Sends a finished result to the Java backend, signed, and again when that fails for a temporary reason.
//!
//! ```text
//! X-Boodmo-Timestamp: seconds since 1970
//! X-Boodmo-Signature: sha256=<hex HMAC-SHA256 of "<timestamp>.<body>">
//! ```
//!
//! Sending the same result twice is safe: Java imports a run once and answers the repeated one with 200.

use crate::config::CallbackConfig;
use crate::model::CallbackPayload;
use anyhow::{Context, Result};
use hmac::{Hmac, Mac};
use reqwest::{StatusCode, header};
use sha2::Sha256;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::{error, info, warn};

pub const TIMESTAMP_HEADER: &str = "X-Boodmo-Timestamp";
pub const SIGNATURE_HEADER: &str = "X-Boodmo-Signature";

pub fn sign(secret: &str, timestamp: u64, body: &[u8]) -> String {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key length");
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

pub struct CallbackSender {
    client: reqwest::Client,
    config: CallbackConfig,
}

enum Attempt {
    Delivered,
    /// Trying again cannot help: Java refused this result.
    Refused(StatusCode),
    Failed(String),
}

impl CallbackSender {
    pub fn new(config: CallbackConfig) -> Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(config.timeout)
            .connect_timeout(config.timeout.min(Duration::from_secs(10)))
            // A redirect could lead to a host that is not allowed.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("Cannot create the callback client")?;
        Ok(Self { client, config })
    }

    /// True when Java has the result.
    pub async fn deliver(&self, url: &str, payload: &CallbackPayload) -> bool {
        let body = match serde_json::to_vec(payload) {
            Ok(body) => body,
            Err(problem) => {
                error!("the result could not be written as JSON: {problem}");
                return false;
            }
        };
        let mut backoff = self.config.initial_backoff;
        for attempt in 1..=self.config.max_attempts {
            match self.send(url, &body).await {
                Attempt::Delivered => {
                    info!(attempt, status = ?payload.status, rows = payload.rows.len(), "result delivered");
                    return true;
                }
                Attempt::Refused(status) => {
                    error!(attempt, %status, "Java refused the result; it is not sent again");
                    return false;
                }
                Attempt::Failed(reason) if attempt < self.config.max_attempts => {
                    warn!(attempt, reason, retry_in = ?backoff, "the result was not delivered");
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(self.config.max_backoff);
                }
                Attempt::Failed(reason) => {
                    error!(
                        attempt,
                        reason,
                        "the result is given up; Java fails the run after its stale-run timeout"
                    );
                }
            }
        }
        false
    }

    async fn send(&self, url: &str, body: &[u8]) -> Attempt {
        // A new timestamp for every attempt: Java refuses old ones.
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let answer = self
            .client
            .post(url)
            .header(header::CONTENT_TYPE, "application/json")
            .header(TIMESTAMP_HEADER, timestamp)
            .header(SIGNATURE_HEADER, sign(&self.config.secret, timestamp, body))
            .body(body.to_vec())
            .send()
            .await;
        match answer {
            Ok(response) if response.status().is_success() => Attempt::Delivered,
            Ok(response) if is_temporary(response.status()) => {
                Attempt::Failed(format!("HTTP {}", response.status()))
            }
            Ok(response) => Attempt::Refused(response.status()),
            Err(problem) if problem.is_timeout() => Attempt::Failed("timeout".into()),
            Err(problem) if problem.is_connect() => Attempt::Failed("no connection".into()),
            Err(problem) => Attempt::Failed(problem.without_url().to_string()),
        }
    }
}

fn is_temporary(status: StatusCode) -> bool {
    status.is_server_error()
        || matches!(
            status,
            StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_EARLY | StatusCode::TOO_MANY_REQUESTS
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Java test BoodmoCallbackSignatureTest checks the same values.
    #[test]
    fn the_signature_is_the_one_that_java_expects() {
        assert_eq!(
            sign(
                "test-callback-secret-0123456789abcdef",
                1_700_000_000,
                br#"{"requestId":"42"}"#
            ),
            "sha256=3767274d584c4ef9d053baef67341b0423551ec6b3444f861b4348507b9fec01"
        );
    }
}
