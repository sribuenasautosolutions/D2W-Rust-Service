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
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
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
    pub min_scrape_delay: Duration,
    pub max_scrape_delay: Duration,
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
            if !self.wait_pacing_delay().await {
                Err(stopping())
            } else {
                self.scrape(&accepted.request).await
            }
        };
        // Sending can take minutes when Java is away. The next scrape does not wait for that.
        drop(permit);
        self.report(accepted, outcome).await;
    }

    /// Sleeps a bounded random delay between scrapes to avoid bursting requests against Boodmo.
    /// Returns false if shutdown was requested during the sleep.
    async fn wait_pacing_delay(&self) -> bool {
        let delay = pick_delay(self.min_scrape_delay, self.max_scrape_delay);
        if delay.is_zero() {
            return true;
        }
        tokio::select! {
            biased;
            _ = self.stop.cancelled() => false,
            _ = self.abort.cancelled() => false,
            _ = tokio::time::sleep(delay) => true,
        }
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

fn pick_delay(min: Duration, max: Duration) -> Duration {
    if max.is_zero() || max < min {
        return Duration::ZERO;
    }
    if min == max {
        return min;
    }
    let span_ms = (max - min).as_millis() as u64;
    if span_ms == 0 {
        return min;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos() as u64;
    min + Duration::from_millis(nanos % (span_ms + 1))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{BrowserConfig, CallbackConfig};
    use crate::scraper::BoodmoScraper;

    /// The real scraper with a program that is no browser and ends at once: no page is opened and nothing is contacted.
    #[tokio::test]
    async fn a_browser_that_does_not_start_leaves_no_profile_behind() {
        let program = if cfg!(windows) {
            r"C:\Windows\System32\whoami.exe"
        } else {
            "/bin/true"
        };
        let profile_root =
            std::env::temp_dir().join(format!("boodmo-worker-test-{}", std::process::id()));
        let workers = Workers {
            scraper: Arc::new(BoodmoScraper {
                browser: BrowserConfig {
                    executable: Some(program.into()),
                    headed: false,
                    profile_root: profile_root.clone(),
                    tor_proxy: None,
                },
            }),
            callback: CallbackSender::new(CallbackConfig {
                secret: "callback-secret-for-tests".into(),
                allowed_hosts: vec![],
                timeout: Duration::from_secs(1),
                max_attempts: 1,
                initial_backoff: Duration::ZERO,
                max_backoff: Duration::ZERO,
            })
            .unwrap(),
            activity: Arc::default(),
            profile_root: profile_root.clone(),
            max_concurrent_scrapes: 1,
            min_scrape_delay: Duration::ZERO,
            max_scrape_delay: Duration::ZERO,
            scrape_timeout: Duration::from_secs(30),
            stop: CancellationToken::new(),
            abort: CancellationToken::new(),
        };
        let request = ScrapeRequest {
            request_id: "failed-start".into(),
            part_number: "LOCAL-TEST".into(),
            callback_url: "http://127.0.0.1/unused".into(),
        };
        // What a browser can have written before it ended, and the profile of another request.
        let mine = profile_root.join(format!("{REQUEST_PREFIX}failed-start"));
        let other = profile_root.join(format!("{REQUEST_PREFIX}other"));
        for folder in [&mine, &other] {
            std::fs::create_dir_all(folder.join("profile-0")).unwrap();
            std::fs::write(folder.join("profile-0").join("Preferences"), "{}").unwrap();
        }

        let error = workers.scrape(&request).await.unwrap_err();
        let (mine_left, other_left) = (mine.exists(), other.exists());
        std::fs::remove_dir_all(&profile_root).unwrap();

        assert_eq!(error.code, ErrorCode::BrowserStartFailed, "{error}");
        assert!(!mine_left, "the profile of the failed request");
        assert!(other_left, "the profile of another request");
    }
}
