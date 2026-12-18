//! Takes requests from the queue, scrapes a bounded number at a time, and sends each result to Java.

use crate::callback::CallbackSender;
use crate::error::{ErrorCode, ScrapeError};
use crate::model::{CallbackPayload, ScrapeRequest};
use crate::queue::{AcceptedRequest, QueueReceiver};
use crate::scraper::browser::{REQUEST_PREFIX, remove_profiles};
use crate::scraper::{Scrape, Scraper};
use futures_util::FutureExt;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{Instrument, info, info_span, warn};

/// How many requests are being worked on now.
#[derive(Default)]
pub struct Activity {
    pub scraping: AtomicUsize,
    pub delivering: AtomicUsize,
}

/// Counts one while it exists.
struct Counted<'a>(&'a AtomicUsize);

impl<'a> Counted<'a> {
    fn new(counter: &'a AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::Relaxed);
        Self(counter)
    }
}

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

pub struct Workers {
    pub scraper: Arc<dyn Scraper>,
    pub callback: CallbackSender,
    pub activity: Arc<Activity>,
    pub profile_root: PathBuf,
    pub max_concurrent_scrapes: usize,
    pub scrape_timeout: Duration,
    /// No new scrape is started, and waiting requests are reported as failed.
    pub stop: CancellationToken,
    /// Running scrapes are cut off too.
    pub abort: CancellationToken,
}

impl Workers {
    /// Runs until `stop` is cancelled. Wait for the tracker afterwards: it has the unfinished requests.
    pub async fn run(self, mut queue: QueueReceiver, tracker: TaskTracker) {
        let this = Arc::new(self);
        let permits = Arc::new(Semaphore::new(this.max_concurrent_scrapes));
        loop {
            // The permit first, so that a request stays in the queue, and counts as waiting, until it can start.
            let next = async {
                let permit = permits.clone().acquire_owned().await.ok()?;
                Some((queue.recv().await?, permit))
            };
            let next = tokio::select! {
                biased;
                _ = this.stop.cancelled() => None,
                next = next => next,
            };
            let Some((accepted, permit)) = next else {
                break;
            };
            let span = span(&accepted.request);
            tracker.spawn(this.clone().handle(accepted, permit).instrument(span));
        }

        queue.close();
        while let Some(accepted) = queue.recv().await {
            let span = span(&accepted.request);
            let this = this.clone();
            tracker.spawn(
                async move { this.report(accepted, Err(stopping())).await }.instrument(span),
            );
        }
        tracker.close();
    }

    async fn handle(self: Arc<Self>, accepted: AcceptedRequest, permit: OwnedSemaphorePermit) {
        let outcome = {
            let _counted = Counted::new(&self.activity.scraping);
            self.scrape(&accepted.request).await
        };
        // Sending can take minutes when Java is away. The next scrape does not wait for that.
        drop(permit);
        self.report(accepted, outcome).await;
    }

    /// Never waits longer than the scrape timeout, and leaves no browser and no profile behind.
    async fn scrape(&self, request: &ScrapeRequest) -> Result<Scrape, ScrapeError> {
        info!("scrape started");
        let started = Instant::now();
        let profiles = self
            .profile_root
            .join(format!("{REQUEST_PREFIX}{}", request.request_id));
        let scrape =
            AssertUnwindSafe(self.scraper.scrape(&request.part_number, &profiles)).catch_unwind();
        // When another branch wins, the scrape is dropped, which stops its browser.
        let outcome = tokio::select! {
            biased;
            _ = self.abort.cancelled() => Err(stopping()),
            finished = tokio::time::timeout(self.scrape_timeout, scrape) => match finished {
                Ok(Ok(outcome)) => outcome,
                Ok(Err(_panic)) => Err(ScrapeError::new(ErrorCode::ScrapeFailed, "The scraper panicked")),
                Err(_elapsed) => Err(ScrapeError::new(
                    ErrorCode::ScrapeTimeout,
                    format!("No result after {:?}", self.scrape_timeout),
                )),
            },
        };
        if let Err(error) = remove_profiles(&profiles).await {
            warn!("the browser profiles were not removed, only at the next start: {error}");
        }
        let seconds = started.elapsed().as_secs();
        match &outcome {
            Ok(Scrape::Page { rows, .. }) => info!(seconds, rows = rows.len(), "scrape finished"),
            Ok(Scrape::PartNotFound) => info!(seconds, "scrape finished: part not found"),
            Err(error) => warn!(seconds, "scrape failed: {error}"),
        }
        outcome
    }

    async fn report(&self, accepted: AcceptedRequest, outcome: Result<Scrape, ScrapeError>) {
        let _counted = Counted::new(&self.activity.delivering);
        let payload = CallbackPayload::new(&accepted.request, outcome);
        self.callback
            .deliver(&accepted.request.callback_url, &payload)
            .await;
    }
}

fn stopping() -> ScrapeError {
    ScrapeError::new(ErrorCode::ServiceStopping, "The service is stopping")
}

fn span(request: &ScrapeRequest) -> tracing::Span {
    info_span!(
        "request",
        request_id = request.request_id,
        part_number = request.part_number
    )
}
