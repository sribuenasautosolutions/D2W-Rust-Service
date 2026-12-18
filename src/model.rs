//! What is exchanged with the Java backend.

use crate::error::{ErrorCode, ScrapeError};
use crate::scraper::{CompatRow, Scrape};
use serde::Serialize;

/// An accepted scrape request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrapeRequest {
    pub request_id: String,
    pub part_number: String,
    pub callback_url: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ResultStatus {
    /// The part was found and has compatibility rows.
    Completed,
    /// The part was found, but its page lists no vehicles.
    NoData,
    /// Boodmo has no catalog part for the number.
    PartNotFound,
    /// Nothing is known about the part: see errorCode.
    Failed,
}

/// The body of a callback. The rows keep the snake_case names that the Java backend already reads.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CallbackPayload {
    pub request_id: String,
    pub part_number: String,
    pub status: ResultStatus,
    pub part_not_found: bool,
    pub source_url: Option<String>,
    /// How the catalog page was chosen: REDIRECT, SEARCH_MATCH or TOP_RESULT.
    pub selected_by: Option<&'static str>,
    pub rows: Vec<CompatRow>,
    pub error_code: Option<ErrorCode>,
    /// Safe to show: never contains internal details.
    pub error_message: Option<&'static str>,
}

impl CallbackPayload {
    pub fn new(request: &ScrapeRequest, outcome: Result<Scrape, ScrapeError>) -> Self {
        let mut payload = Self {
            request_id: request.request_id.clone(),
            part_number: request.part_number.clone(),
            status: ResultStatus::Failed,
            part_not_found: false,
            source_url: None,
            selected_by: None,
            rows: Vec::new(),
            error_code: None,
            error_message: None,
        };
        match outcome {
            Ok(Scrape::PartNotFound) => {
                payload.status = ResultStatus::PartNotFound;
                payload.part_not_found = true;
            }
            Ok(Scrape::Page {
                url,
                selected_by,
                rows,
            }) => {
                payload.status = if rows.is_empty() {
                    ResultStatus::NoData
                } else {
                    ResultStatus::Completed
                };
                payload.source_url = Some(url);
                payload.selected_by = Some(selected_by.code());
                payload.rows = rows;
            }
            Err(error) => {
                payload.error_code = Some(error.code);
                payload.error_message = Some(error.code.safe_message());
            }
        }
        payload
    }
}
