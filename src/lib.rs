//! Reads the vehicle compatibility of a part from boodmo.com for the D2W SmartStore backend.
//!
//! Java asks for a scrape (`api`), the request waits in memory (`queue`), a bounded number of scrapes run (`worker`,
//! `scraper`), and the signed result is sent back to Java (`callback`). This service has no database.

pub mod api;
pub mod callback;
pub mod config;
pub mod error;
pub mod model;
pub mod queue;
pub mod scraper;
pub mod worker;
