use anyhow::{Context, Result};
use d2w_boodmo_service::api::{ApiState, router};
use d2w_boodmo_service::callback::CallbackSender;
use d2w_boodmo_service::config::Config;
use d2w_boodmo_service::queue::RequestQueue;
use d2w_boodmo_service::scraper::BoodmoScraper;
use d2w_boodmo_service::scraper::browser::{find_browser, remove_leftovers};
use d2w_boodmo_service::worker::{Activity, Workers};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

/// After the grace period: time to stop the browsers and to tell Java.
const LAST_CALLBACKS: Duration = Duration::from_secs(20);

#[tokio::main]
async fn main() -> Result<()> {
    match dotenvy::dotenv() {
        Err(error) if !error.not_found() => return Err(error).context("The .env file is invalid"),
        _ => {}
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
    let config = Config::from_env()?;

    // The address first: a second service started by mistake stops here, before it deletes the first one's profiles.
    let listener = TcpListener::bind((config.host.as_str(), config.port))
        .await
        .with_context(|| format!("Cannot listen on {}:{}", config.host, config.port))?;
    match find_browser(&config.browser) {
        Ok(path) => info!("browser: {}", path.display()),
        Err(error) => warn!("every scrape will fail: {error:#}"),
    }
    if let Err(error) = remove_leftovers(&config.browser.profile_root).await {
        warn!("old browser profiles were not removed: {error}");
    }

    let (queue, receiver) = RequestQueue::new(config.queue_capacity);
    let activity = Arc::new(Activity::default());
    let stop = CancellationToken::new();
    let abort = CancellationToken::new();
    let tracker = TaskTracker::new();
    let workers = Workers {
        callback: CallbackSender::new(config.callback.clone())?,
        activity: activity.clone(),
        profile_root: config.browser.profile_root.clone(),
        max_concurrent_scrapes: config.max_concurrent_scrapes,
        min_scrape_delay: config.min_scrape_delay,
        max_scrape_delay: config.max_scrape_delay,
        scrape_timeout: config.scrape_timeout,
        stop: stop.clone(),
        abort: abort.clone(),
        scraper: Arc::new(BoodmoScraper {
            browser: config.browser.clone(),
        }),
    };
    let workers = tokio::spawn(workers.run(receiver, tracker.clone()));

    let app = router(ApiState {
        queue,
        activity,
        api_secret: config.api_secret.clone(),
        callback_hosts: config.callback.allowed_hosts.clone(),
        max_concurrent_scrapes: config.max_concurrent_scrapes,
    });
    info!(
        "listening on http://{} ({} scrapes at a time, {} may wait)",
        listener.local_addr()?,
        config.max_concurrent_scrapes,
        config.queue_capacity
    );
    let stopped = stop.clone();
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            stop_signal().await;
            info!("stopping: waiting requests are reported to Java as failed");
            stopped.cancel();
        })
        .await?;

    stop.cancel();
    workers.await.context("The workers stopped unexpectedly")?;
    if tokio::time::timeout(config.shutdown_grace, tracker.wait())
        .await
        .is_err()
    {
        abort.cancel();
        if tokio::time::timeout(LAST_CALLBACKS, tracker.wait())
            .await
            .is_err()
        {
            warn!(
                "{} results were not delivered; Java fails their runs after its stale-run timeout",
                tracker.len()
            );
        }
    }
    info!("stopped");
    Ok(())
}

async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = terminate.recv() => {}
                    _ = tokio::signal::ctrl_c() => {}
                }
            }
            Err(_) => drop(tokio::signal::ctrl_c().await),
        }
    }
    #[cfg(windows)]
    {
        // Ctrl+Break is also what a program sends that stops this one as a process group.
        match tokio::signal::windows::ctrl_break() {
            Ok(mut ctrl_break) => {
                tokio::select! {
                    _ = ctrl_break.recv() => {}
                    _ = tokio::signal::ctrl_c() => {}
                }
            }
            Err(_) => drop(tokio::signal::ctrl_c().await),
        }
    }
}
