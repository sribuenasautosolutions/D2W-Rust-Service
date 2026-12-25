//! Reading Boodmo. `Scraper` is what the workers use; tests replace it.

mod boodmo;
pub mod browser;
mod browser_process;

use crate::config::BrowserConfig;
use crate::error::ScrapeError;
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// One vehicle of a compatibility list, as Boodmo shows it. "model" holds the complete vehicle title.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompatRow {
    pub part_number: String,
    pub maker: String,
    pub model: String,
    pub year: String,
    pub engine: String,
    pub power_hp: String,
    pub fuel: String,
    pub engine_code: String,
    pub source_url: String,
}

/// How the catalog page was chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectedBy {
    /// Boodmo opened the part page itself.
    Redirect,
    /// A search result shows the number, or a shortened number that fits.
    SearchMatch,
    /// No search result shows the number: Boodmo's first result. It can be another part.
    TopResult,
}

impl SelectedBy {
    pub fn code(self) -> &'static str {
        match self {
            SelectedBy::Redirect => "REDIRECT",
            SelectedBy::SearchMatch => "SEARCH_MATCH",
            SelectedBy::TopResult => "TOP_RESULT",
        }
    }
}

/// Optional category/product metadata read from the Boodmo part page breadcrumb and header.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartMeta {
    pub category: Option<String>,
    pub subcategory: Option<String>,
    pub part_type: Option<String>,
    pub brand: Option<String>,
    pub name: Option<String>,
}

/// What Boodmo says about a part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scrape {
    PartNotFound,
    Page {
        url: String,
        selected_by: SelectedBy,
        rows: Vec<CompatRow>,
        meta: Option<PartMeta>,
    },
}

pub trait Scraper: Send + Sync + 'static {
    /// Reads the part from Boodmo. Dropping the future must stop everything it started. `profiles` is a folder for this
    /// scrape alone; the caller deletes it.
    fn scrape<'a>(
        &'a self,
        part_number: &'a str,
        profiles: &'a Path,
    ) -> BoxFuture<'a, Result<Scrape, ScrapeError>>;
}

/// The real one: Chrome or Edge on boodmo.com.
pub struct BoodmoScraper {
    pub browser: BrowserConfig,
}

impl Scraper for BoodmoScraper {
    fn scrape<'a>(
        &'a self,
        part_number: &'a str,
        profiles: &'a Path,
    ) -> BoxFuture<'a, Result<Scrape, ScrapeError>> {
        Box::pin(boodmo::scrape(part_number, &self.browser, profiles))
    }
}
