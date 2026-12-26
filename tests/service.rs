//! The whole service over HTTP, with a fake scraper and a fake Java backend. Boodmo is never contacted.

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use d2w_boodmo_service::api::{ApiState, router};
use d2w_boodmo_service::callback::{CallbackSender, SIGNATURE_HEADER, TIMESTAMP_HEADER, sign};
use d2w_boodmo_service::config::CallbackConfig;
use d2w_boodmo_service::error::{ErrorCode, ScrapeError};
use d2w_boodmo_service::queue::RequestQueue;
use d2w_boodmo_service::scraper::{CompatRow, Scrape, Scraper, SelectedBy};
use d2w_boodmo_service::worker::{Activity, Workers};
use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

const API_SECRET: &str = "api-secret-for-tests-0123456789abcdef";
const CALLBACK_SECRET: &str = "callback-secret-for-tests-0123456789";
const PAGE: &str = "https://boodmo.com/catalog/part-pump-1/";

/// Answers by part number, and counts how many scrapes run at once. A scrape of "WAIT…" needs a permit of `gate`.
struct FakeScraper {
    gate: Semaphore,
    /// How often it was called, counted before anything else happens.
    calls: AtomicUsize,
    running: AtomicUsize,
    most_running: AtomicUsize,
    dropped: Arc<AtomicUsize>,
}

struct CountDrop(Arc<AtomicUsize>);

impl Drop for CountDrop {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

impl Scraper for FakeScraper {
    fn scrape<'a>(
        &'a self,
        part_number: &'a str,
        profiles: &'a Path,
    ) -> BoxFuture<'a, Result<Scrape, ScrapeError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            let _dropped = CountDrop(self.dropped.clone());
            std::fs::create_dir_all(profiles.join("profile-0")).unwrap();
            let running = self.running.fetch_add(1, Ordering::SeqCst) + 1;
            self.most_running.fetch_max(running, Ordering::SeqCst);
            if part_number.starts_with("WAIT") {
                self.gate.acquire().await.unwrap().forget();
            }
            self.running.fetch_sub(1, Ordering::SeqCst);
            let page = |rows| {
                Ok(Scrape::Page {
                    url: PAGE.into(),
                    selected_by: SelectedBy::SearchMatch,
                    rows,
                    meta: None,
                })
            };
            match part_number {
                "UNKNOWN" => Ok(Scrape::PartNotFound),
                "EMPTY" => page(vec![]),
                "BLOCKED" => Err(ScrapeError::new(
                    ErrorCode::BoodmoBlocked,
                    "secret internal detail",
                )),
                "PANIC" => panic!("scraper bug"),
                _ => page(vec![row(part_number)]),
            }
        })
    }
}

fn row(part_number: &str) -> CompatRow {
    CompatRow {
        part_number: part_number.into(),
        maker: "MARUTI SUZUKI".into(),
        model: "SWIFT 3RD GEN 1.3L VDI MT".into(),
        year: "01.2018 - 02.2020".into(),
        engine: "1.3 L".into(),
        power_hp: "74 h.p.".into(),
        fuel: "Diesel".into(),
        engine_code: "D13A".into(),
        source_url: PAGE.into(),
    }
}

/// Keeps every callback it gets. Answers with the prepared statuses first, then with 200.
#[derive(Default)]
struct FakeJava {
    received: Mutex<Vec<(HeaderMap, Bytes)>>,
    answers: Mutex<VecDeque<u16>>,
}

async fn receive(State(java): State<Arc<FakeJava>>, headers: HeaderMap, body: Bytes) -> StatusCode {
    java.received.lock().unwrap().push((headers, body));
    let answer = java.answers.lock().unwrap().pop_front().unwrap_or(200);
    StatusCode::from_u16(answer).unwrap()
}

struct Service {
    url: String,
    callback_url: String,
    http: reqwest::Client,
    java: Arc<FakeJava>,
    scraper: Arc<FakeScraper>,
    stop: CancellationToken,
    abort: CancellationToken,
    tracker: TaskTracker,
    profiles: PathBuf,
}

async fn serve(app: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

impl Service {
    async fn start(capacity: usize, concurrency: usize, scrape_timeout: Duration) -> Self {
        static NUMBER: AtomicUsize = AtomicUsize::new(0);
        let profiles = std::env::temp_dir().join(format!(
            "boodmo-service-test-{}-{}",
            std::process::id(),
            NUMBER.fetch_add(1, Ordering::SeqCst)
        ));
        let java = Arc::new(FakeJava::default());
        let callback_url = serve(
            Router::new()
                .route("/callback", post(receive))
                .with_state(java.clone()),
        )
        .await
            + "/callback";
        let scraper = Arc::new(FakeScraper {
            gate: Semaphore::new(0),
            calls: AtomicUsize::new(0),
            running: AtomicUsize::new(0),
            most_running: AtomicUsize::new(0),
            dropped: Arc::default(),
        });
        let (queue, receiver) = RequestQueue::new(capacity);
        let activity = Arc::new(Activity::default());
        let (stop, abort, tracker) = (
            CancellationToken::new(),
            CancellationToken::new(),
            TaskTracker::new(),
        );
        let workers = Workers {
            scraper: scraper.clone(),
            callback: CallbackSender::new(CallbackConfig {
                secret: CALLBACK_SECRET.into(),
                allowed_hosts: vec![],
                timeout: Duration::from_secs(5),
                max_attempts: 3,
                initial_backoff: Duration::from_millis(20),
                max_backoff: Duration::from_millis(50),
            })
            .unwrap(),
            activity: activity.clone(),
            profile_root: profiles.clone(),
            max_concurrent_scrapes: concurrency,
            min_scrape_delay: Duration::ZERO,
            max_scrape_delay: Duration::ZERO,
            scrape_timeout,
            stop: stop.clone(),
            abort: abort.clone(),
        };
        tokio::spawn(workers.run(receiver, tracker.clone()));
        let url = serve(router(ApiState {
            queue,
            activity,
            api_secret: API_SECRET.into(),
            callback_hosts: vec!["127.0.0.1".into()],
            max_concurrent_scrapes: concurrency,
        }))
        .await;
        Self {
            url,
            callback_url,
            http: reqwest::Client::new(),
            java,
            scraper,
            stop,
            abort,
            tracker,
            profiles,
        }
    }

    async fn post(&self, secret: Option<&str>, body: String) -> reqwest::Response {
        let mut request = self
            .http
            .post(format!("{}/api/v1/scrapes", self.url))
            .header("Content-Type", "application/json")
            .body(body);
        if let Some(secret) = secret {
            request = request.bearer_auth(secret);
        }
        request.send().await.unwrap()
    }

    async fn scrape(&self, id: &str, part: &str) -> reqwest::Response {
        let body = json!({"requestId": id, "partNumber": part, "callbackUrl": self.callback_url});
        self.post(Some(API_SECRET), body.to_string()).await
    }

    /// Like `post`, with exactly this Authorization header.
    async fn post_as(&self, authorization: &str, body: &str) -> reqwest::Response {
        self.http
            .post(format!("{}/api/v1/scrapes", self.url))
            .header("Content-Type", "application/json")
            .header("Authorization", authorization)
            .body(body.to_string())
            .send()
            .await
            .unwrap()
    }

    /// For a service with one worker that got only refused requests so far. The queue keeps its order, so a refused
    /// request that was queued by mistake is scraped before this last, good one.
    async fn assert_nothing_was_scraped(&self) {
        assert_eq!(self.scrape("last", "LAST").await.status(), 202);
        let callbacks = self.wait_for_callbacks(1).await;
        assert_eq!(callbacks[0]["requestId"], "last");
        assert_eq!(self.scraper.calls.load(Ordering::SeqCst), 1);
    }

    async fn health(&self) -> Value {
        let response = self
            .http
            .get(format!("{}/api/v1/health", self.url))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        response.json().await.unwrap()
    }

    fn callbacks(&self) -> Vec<Value> {
        let received = self.java.received.lock().unwrap();
        received
            .iter()
            .map(|(_, body)| serde_json::from_slice(body).unwrap())
            .collect()
    }

    async fn wait_for_callbacks(&self, count: usize) -> Vec<Value> {
        wait_until(|| self.callbacks().len() >= count).await;
        self.callbacks()
    }

    async fn wait_until_running(&self, count: usize) {
        wait_until(|| self.scraper.running.load(Ordering::SeqCst) == count).await;
    }

    fn profiles_left(&self) -> usize {
        std::fs::read_dir(&self.profiles).map_or(0, Iterator::count)
    }
}

async fn wait_until(done: impl Fn() -> bool) {
    for _ in 0..500 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("it did not happen within 5 seconds");
}

const LONG: Duration = Duration::from_secs(60);

#[tokio::test]
async fn a_request_is_accepted_at_once_and_its_signed_result_follows() {
    let service = Service::start(5, 1, LONG).await;
    let response = service.scrape("42", " 17400M86J31 ").await;
    assert_eq!(response.status(), 202);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"requestId": "42", "status": "ACCEPTED"})
    );

    let callback = service.wait_for_callbacks(1).await.remove(0);
    assert_eq!(callback["requestId"], "42");
    assert_eq!(callback["partNumber"], "17400M86J31");
    assert_eq!(callback["status"], "COMPLETED");
    assert_eq!(callback["partNotFound"], false);
    assert_eq!(callback["sourceUrl"], PAGE);
    assert_eq!(callback["selectedBy"], "SEARCH_MATCH");
    assert_eq!(callback["rows"][0]["engine_code"], "D13A");
    assert_eq!(callback["errorCode"], Value::Null);

    let (headers, body) = service.java.received.lock().unwrap()[0].clone();
    let timestamp: u64 = headers[TIMESTAMP_HEADER].to_str().unwrap().parse().unwrap();
    assert_eq!(
        headers[SIGNATURE_HEADER],
        sign(CALLBACK_SECRET, timestamp, &body).as_str()
    );
    assert_ne!(
        headers[SIGNATURE_HEADER],
        sign("another-secret", timestamp, &body).as_str()
    );
    wait_until(|| service.profiles_left() == 0).await;
}

#[tokio::test]
async fn every_outcome_is_reported_without_internal_details() {
    let service = Service::start(5, 1, LONG).await;
    for (id, part) in [
        ("1", "UNKNOWN"),
        ("2", "EMPTY"),
        ("3", "BLOCKED"),
        ("4", "PANIC"),
    ] {
        assert_eq!(service.scrape(id, part).await.status(), 202);
    }
    let mut callbacks = service.wait_for_callbacks(4).await;
    callbacks.sort_by_key(|callback| callback["requestId"].to_string());
    let seen: Vec<_> = callbacks
        .iter()
        .map(|it| (&it["status"], &it["partNotFound"], &it["errorCode"]))
        .collect();
    assert_eq!(
        json!(seen),
        json!([
            ["PART_NOT_FOUND", true, null],
            ["NO_DATA", false, null],
            ["FAILED", false, "BOODMO_BLOCKED"],
            ["FAILED", false, "SCRAPE_FAILED"]
        ])
    );
    assert!(!json!(callbacks).to_string().contains("internal detail"));
    wait_until(|| service.profiles_left() == 0).await;
}

#[tokio::test]
async fn requests_without_the_secret_or_with_invalid_input_are_refused() {
    let service = Service::start(5, 1, LONG).await;
    let good = json!({"requestId": "1", "partNumber": "A1", "callbackUrl": service.callback_url});
    for secret in [None, Some("wrong"), Some("")] {
        let response = service.post(secret, good.to_string()).await;
        assert_eq!(response.status(), 401);
        assert!(!response.text().await.unwrap().contains(API_SECRET));
    }
    for (field, value) in [
        ("requestId", json!("")),
        ("requestId", json!("../../x")),
        ("requestId", json!(null)),
        ("partNumber", json!("  ")),
        ("partNumber", json!("A\u{0}1")),
        ("partNumber", json!("-/-")),
        ("partNumber", json!("A".repeat(256))),
        ("callbackUrl", json!("not a url")),
        ("callbackUrl", json!("file:///c:/x")),
        ("callbackUrl", json!("http://user:pass@127.0.0.1/")),
        ("callbackUrl", json!("http://evil.example/")),
    ] {
        let mut body = good.clone();
        body[field] = value.clone();
        let response = service.post(Some(API_SECRET), body.to_string()).await;
        assert_eq!(response.status(), 400, "{field} = {value}");
        assert_eq!(
            response.json::<Value>().await.unwrap()["code"],
            "INVALID_REQUEST"
        );
    }
    let response = service.post(Some(API_SECRET), "{".into()).await;
    assert_eq!(response.status(), 400);
    assert_eq!(service.health().await["queueDepth"], 0);
    assert!(service.callbacks().is_empty());
}

#[tokio::test]
async fn a_refused_request_never_reaches_the_scraper() {
    let service = Service::start(20, 1, LONG).await;
    let good = json!({"requestId": "1", "partNumber": "A1", "callbackUrl": service.callback_url});
    for secret in [None, Some(""), Some("wrong")] {
        let response = service.post(secret, good.to_string()).await;
        assert_eq!(response.status(), 401);
    }
    for (field, value) in [
        ("requestId", "../../x"),
        ("partNumber", "-/-"),
        ("callbackUrl", "not a url"),
        ("callbackUrl", "http://evil.example/"),
    ] {
        let mut body = good.clone();
        body[field] = json!(value);
        let response = service.post(Some(API_SECRET), body.to_string()).await;
        assert_eq!(response.status(), 400, "{field} = {value}");
    }
    service.assert_nothing_was_scraped().await;
}

#[tokio::test]
async fn a_callback_host_that_only_looks_allowed_is_refused() {
    let service = Service::start(20, 1, LONG).await;
    for url in [
        "http://127.0.0.1.evil.example/callback",
        "http://evil.example.127.0.0.1.example/callback",
        "http://127.0.0.1-evil.example/callback",
        "http://127.0.0.10/callback",
        "http://evil.example/127.0.0.1",
        "http://evil.example/?host=127.0.0.1",
        "http://evil.example/#127.0.0.1",
    ] {
        let body = json!({"requestId": "1", "partNumber": "A1", "callbackUrl": url});
        let response = service.post(Some(API_SECRET), body.to_string()).await;
        assert_eq!(response.status(), 400, "{url}");
        // The reason too: the address itself is valid, only its host is not allowed.
        let answer = response.text().await.unwrap();
        assert!(answer.contains("host of callbackUrl"), "{url}: {answer}");
    }
    service.assert_nothing_was_scraped().await;
}

#[tokio::test]
async fn only_the_exact_bearer_secret_is_accepted_and_it_is_checked_before_the_body() {
    let service = Service::start(20, 1, LONG).await;
    let good = json!({"requestId": "1", "partNumber": "A1", "callbackUrl": service.callback_url});
    let good = good.to_string();
    let shorter = &API_SECRET[..API_SECRET.len() - 1];
    for authorization in [
        format!("Basic {API_SECRET}"),
        API_SECRET.to_string(),
        format!("Bearer{API_SECRET}"),
        format!("Bearer {API_SECRET}x"),
        format!("Bearer x{API_SECRET}"),
        format!("Bearer {shorter}"),
        format!("Bearer {shorter}x"),
        format!("Bearer {}", API_SECRET.to_uppercase()),
        format!("Bearer {CALLBACK_SECRET}"),
    ] {
        // With a body that is refused too, the answer is still 401.
        for body in [good.as_str(), "{", "{}"] {
            let response = service.post_as(&authorization, body).await;
            assert_eq!(response.status(), 401, "{authorization} with {body}");
        }
    }
    // The same bodies with the right secret: now they are read.
    for body in ["{", "{}"] {
        let response = service.post_as(&format!("Bearer {API_SECRET}"), body).await;
        assert_eq!(response.status(), 400, "{body}");
    }
    service.assert_nothing_was_scraped().await;
}

#[tokio::test]
async fn a_full_queue_answers_429_and_health_shows_the_load() {
    let service = Service::start(2, 1, LONG).await;
    assert_eq!(service.scrape("1", "WAIT1").await.status(), 202);
    service.wait_until_running(1).await;
    assert_eq!(service.scrape("2", "WAIT2").await.status(), 202);
    assert_eq!(service.scrape("3", "WAIT3").await.status(), 202);

    let full = service.scrape("4", "WAIT4").await;
    assert_eq!(full.status(), 429);
    assert_eq!(full.headers()["Retry-After"], "30");
    assert_eq!(full.json::<Value>().await.unwrap()["code"], "QUEUE_FULL");
    assert_eq!(
        service.health().await,
        json!({
            "status": "UP", "activeScrapes": 1, "queueDepth": 2, "maxConcurrentScrapes": 1,
            "availableQueueCapacity": 0, "pendingCallbacks": 0
        })
    );

    // Running and waiting requests keep their numbers.
    for (id, part, code) in [
        ("1", "WAIT1", "DUPLICATE_REQUEST"),
        ("2", "WAIT2", "DUPLICATE_REQUEST"),
        ("2", "OTHER", "REQUEST_ID_CONFLICT"),
    ] {
        let again = service.scrape(id, part).await;
        assert_eq!(again.status(), 409);
        assert_eq!(again.json::<Value>().await.unwrap()["code"], code);
    }

    service.scraper.gate.add_permits(3);
    assert_eq!(service.wait_for_callbacks(3).await.len(), 3);
}

#[tokio::test]
async fn scrapes_run_side_by_side_up_to_the_limit() {
    let service = Service::start(10, 3, LONG).await;
    for id in 0..8 {
        let response = service.scrape(&id.to_string(), &format!("WAIT{id}")).await;
        assert_eq!(response.status(), 202);
    }
    service.wait_until_running(3).await;
    service.scraper.gate.add_permits(8);

    let callbacks = service.wait_for_callbacks(8).await;
    assert_eq!(service.scraper.most_running.load(Ordering::SeqCst), 3);
    for callback in callbacks {
        // Every result belongs to its own request.
        let id = callback["requestId"].as_str().unwrap();
        assert_eq!(callback["partNumber"], format!("WAIT{id}"));
        assert_eq!(callback["rows"][0]["part_number"], format!("WAIT{id}"));
    }
}

#[tokio::test]
async fn a_scrape_that_takes_too_long_is_cut_off_and_cleaned_up() {
    let service = Service::start(5, 1, Duration::from_millis(100)).await;
    service.scrape("1", "WAIT").await;
    service.scrape("2", "NEXT").await;

    let callbacks = service.wait_for_callbacks(2).await;
    assert_eq!(callbacks[0]["errorCode"], "SCRAPE_TIMEOUT");
    assert_eq!(callbacks[1]["status"], "COMPLETED");
    assert_eq!(service.scraper.dropped.load(Ordering::SeqCst), 2);
    wait_until(|| service.profiles_left() == 0).await;
}

#[tokio::test]
async fn a_temporary_callback_failure_is_tried_again_with_the_same_result() {
    let service = Service::start(5, 1, LONG).await;
    *service.java.answers.lock().unwrap() = [503, 429].into();
    service.scrape("1", "A1").await;

    let callbacks = service.wait_for_callbacks(3).await;
    assert_eq!(callbacks[0], callbacks[1]);
    assert_eq!(callbacks[1], callbacks[2]);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(service.callbacks().len(), 3, "delivered, so not again");
}

#[tokio::test]
async fn callback_attempts_are_bounded_and_a_refusal_is_final() {
    let service = Service::start(5, 1, LONG).await;
    *service.java.answers.lock().unwrap() = [500, 500, 500, 401].into();
    service.scrape("1", "A1").await;
    service.wait_for_callbacks(3).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(service.callbacks().len(), 3);

    service.scrape("2", "A2").await;
    service.wait_for_callbacks(4).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(service.callbacks().len(), 4, "401 is not tried again");
}

#[tokio::test]
async fn stopping_reports_every_unfinished_request() {
    let service = Service::start(5, 1, LONG).await;
    service.scrape("1", "WAIT1").await;
    service.wait_until_running(1).await;
    service.scrape("2", "A2").await;

    service.stop.cancel();
    let callbacks = service.wait_for_callbacks(1).await;
    assert_eq!(callbacks[0]["requestId"], "2", "it was waiting");
    assert_eq!(callbacks[0]["errorCode"], "SERVICE_STOPPING");
    assert_eq!(service.scrape("3", "A3").await.status(), 503);

    service.abort.cancel();
    let callbacks = service.wait_for_callbacks(2).await;
    assert_eq!(callbacks[1]["requestId"], "1", "it was running");
    assert_eq!(callbacks[1]["errorCode"], "SERVICE_STOPPING");
    tokio::time::timeout(Duration::from_secs(5), service.tracker.wait())
        .await
        .unwrap();
    assert_eq!(service.profiles_left(), 0);
}
