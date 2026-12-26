//! Runs one script on one Boodmo page in a new browser, through the browser's debugging connection.

use super::browser_process::BrowserProcess;
use crate::config::BrowserConfig;
use crate::error::{ErrorCode, ScrapeError, WithCode};
use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::process::{Child, Command};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use tracing::warn;
use url::Url;

type DevToolsSocket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

const START_TIMEOUT: Duration = Duration::from_secs(20);
const RENDER_TIMEOUT: Duration = Duration::from_secs(45);
/// The page scripts wait for the page themselves, for longer when a part fits many makes.
const SCRIPT_TIMEOUT: Duration = Duration::from_secs(120);
/// The name of a scrape's folder in the profile root starts with this.
pub const REQUEST_PREFIX: &str = "boodmo-request-";

#[derive(Deserialize)]
struct DevToolsTarget {
    #[serde(rename = "type")]
    target_type: String,
    #[serde(rename = "webSocketDebuggerUrl")]
    websocket_url: String,
}

/// The configured browser, or the first Edge or Chrome that is found.
pub fn find_browser(config: &BrowserConfig) -> Result<PathBuf> {
    if let Some(path) = &config.executable {
        return Ok(path.clone());
    }

    let mut candidates = Vec::new();
    if cfg!(windows) {
        candidates.extend([
            PathBuf::from(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"),
            PathBuf::from(r"C:\Program Files\Microsoft\Edge\Application\msedge.exe"),
            PathBuf::from(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
            PathBuf::from(r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe"),
        ]);
        if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
            candidates
                .push(PathBuf::from(local_app_data).join(r"Google\Chrome\Application\chrome.exe"));
        }
    } else {
        for directory in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
            for name in [
                "google-chrome",
                "chromium",
                "chromium-browser",
                "microsoft-edge",
            ] {
                candidates.push(directory.join(name));
            }
        }
    }

    candidates
        .into_iter()
        .find(|path| path.is_file())
        .context("Chrome or Edge is required to read Boodmo's JavaScript-rendered pages. Set BOODMO_CHROME to its executable path.")
}

/// Opens the page in a new browser with a profile of its own, waits until `ready_expression` is true, and returns the
/// string that `script` gives. The browser is stopped in every case, also when the future is dropped.
pub async fn run_script(
    url: &str,
    ready_expression: &str,
    script: &str,
    config: &BrowserConfig,
    profiles: &Path,
) -> Result<String, ScrapeError> {
    if !is_boodmo(url) {
        return Err(ScrapeError::new(
            ErrorCode::ScrapeFailed,
            "Only boodmo.com pages can be rendered",
        ));
    }
    let browser =
        find_browser(config).code(ErrorCode::BrowserStartFailed, "No browser can be used")?;
    static NUMBER: AtomicU64 = AtomicU64::new(0);
    let number = NUMBER.fetch_add(1, Ordering::Relaxed);
    let profile = profiles.join(format!("profile-{number}"));

    let command = launch_command(&browser, config, &profile, url);
    let mut process = BrowserProcess::start(command).code(
        ErrorCode::BrowserStartFailed,
        "Failed to start Chrome or Edge",
    )?;

    let result = use_browser(process.child(), &profile, ready_expression, script).await;
    process.stop(Duration::from_secs(3)).await;
    result
}

fn launch_command(browser: &Path, config: &BrowserConfig, profile: &Path, url: &str) -> Command {
    let mut command = Command::new(browser);
    if !config.headed {
        command.arg("--headless=new");
    }
    command
        .args([
            "--disable-gpu",
            "--no-first-run",
            "--no-default-browser-check",
            "--remote-debugging-port=0",
        ])
        .arg(format!("--user-data-dir={}", profile.display()))
        .args(proxy_argument(config))
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

/// Nothing when no proxy is configured.
fn proxy_argument(config: &BrowserConfig) -> Option<String> {
    config
        .tor_proxy
        .as_ref()
        .map(|proxy| format!("--proxy-server={proxy}"))
}

fn is_boodmo(url: &str) -> bool {
    Url::parse(url).is_ok_and(|url| {
        url.scheme() == "https"
            && url
                .host_str()
                .is_some_and(|host| host == "boodmo.com" || host.ends_with(".boodmo.com"))
    })
}

/// Deletes one folder of browser profiles. Windows can keep its files locked for a moment after the browser has stopped.
pub async fn remove_profiles(folder: &Path) -> std::io::Result<()> {
    let mut attempt = 0;
    loop {
        match tokio::fs::remove_dir_all(folder).await {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) if attempt == 9 => return Err(error),
            Err(_) => tokio::time::sleep(Duration::from_millis(300)).await,
        }
        attempt += 1;
    }
}

/// Deletes what an earlier start of this service left behind. Only folders that this service creates are touched, whatever
/// the configured folder is.
pub async fn remove_leftovers(profile_root: &Path) -> std::io::Result<()> {
    let mut entries = match tokio::fs::read_dir(profile_root).await {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    while let Some(entry) = entries.next_entry().await? {
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with(REQUEST_PREFIX)
        {
            remove_profiles(&entry.path()).await?;
        }
    }
    Ok(())
}

async fn use_browser(
    child: &mut Child,
    profile: &Path,
    ready_expression: &str,
    script: &str,
) -> Result<String, ScrapeError> {
    let port = debugging_port(child, profile).await?;
    let mut page = Page::connect(&port).await.map_err(|detail| ScrapeError {
        code: ErrorCode::BrowserStartFailed,
        detail,
    })?;
    page.wait_until_ready(ready_expression).await?;
    let result = page.evaluate(script, SCRIPT_TIMEOUT).await;
    page.close_browser().await;
    result
}

/// The browser writes the port it chose into its profile.
async fn debugging_port(child: &mut Child, profile: &Path) -> Result<String, ScrapeError> {
    let port_file = profile.join("DevToolsActivePort");
    let wait = async {
        loop {
            if let Ok(contents) = tokio::fs::read_to_string(&port_file).await
                && let Some(port) = contents.lines().next()
                && !port.trim().is_empty()
            {
                return Ok(port.trim().to_string());
            }
            if let Some(status) = child
                .try_wait()
                .context("Failed to inspect browser process")?
            {
                anyhow::bail!("Browser exited before starting its debugging endpoint ({status})");
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };
    tokio::time::timeout(START_TIMEOUT, wait)
        .await
        .context("Timed out waiting for Chrome or Edge to start")
        .and_then(|port| port)
        .code(ErrorCode::BrowserStartFailed, "The browser did not start")
}

/// What the page shows while it is not ready, to tell why.
#[derive(Debug, Default, Deserialize)]
struct PageState {
    ready: bool,
    url: String,
    /// The HTTP status of the page, 0 when it is not known.
    status: u16,
    text: String,
}

impl PageState {
    fn reason(&self) -> ErrorCode {
        const REFUSALS: [&str; 8] = [
            "access denied",
            "too many requests",
            "captcha",
            "just a moment",
            "attention required",
            "verify you are human",
            "unusual traffic",
            "you have been blocked",
        ];
        let text = self.text.to_lowercase();
        if self.url.starts_with("chrome-error:") {
            ErrorCode::NetworkError
        } else if matches!(self.status, 403 | 429) || REFUSALS.iter().any(|it| text.contains(it)) {
            ErrorCode::BoodmoBlocked
        } else {
            ErrorCode::RenderTimeout
        }
    }
}

/// The debugging connection to the browser's page.
struct Page {
    socket: DevToolsSocket,
    last_command: u64,
}

impl Page {
    async fn connect(port: &str) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .no_proxy()
            .build()
            .context("Failed to create local browser client")?;
        let targets: Vec<DevToolsTarget> = http
            .get(format!("http://127.0.0.1:{port}/json/list"))
            .send()
            .await
            .context("Failed to connect to the local browser")?
            .error_for_status()
            .context("Browser debugging endpoint returned an error")?
            .json()
            .await
            .context("Failed to read browser debugging targets")?;
        let target = targets
            .into_iter()
            .find(|target| target.target_type == "page")
            .context("Browser did not open a page target")?;
        let (socket, _) = connect_async(target.websocket_url)
            .await
            .context("Failed to connect to the browser page")?;
        Ok(Self {
            socket,
            last_command: 0,
        })
    }

    async fn wait_until_ready(&mut self, ready_expression: &str) -> Result<(), ScrapeError> {
        let expression = format!(
            "JSON.stringify({{
                ready: Boolean({ready_expression}),
                url: location.href,
                status: performance.getEntriesByType('navigation')[0]?.responseStatus || 0,
                text: document.title + ' ' + (document.body?.innerText || '').slice(0, 2000)
            }})"
        );
        let deadline = tokio::time::Instant::now() + RENDER_TIMEOUT;
        let mut state = PageState::default();
        let mut error_pages = 0;
        loop {
            match self.evaluate(&expression, RENDER_TIMEOUT).await {
                Ok(value) => state = serde_json::from_str(&value).unwrap_or_default(),
                // The page was replaced by the next one while the script ran.
                Err(error) if error.code == ErrorCode::ScrapeFailed => {}
                Err(error) => return Err(error),
            }
            if state.ready {
                return Ok(());
            }
            // The browser's own error page: it tries again by itself, so not at the first sight.
            error_pages = if state.url.starts_with("chrome-error:") {
                error_pages + 1
            } else {
                0
            };
            if error_pages >= 20 || tokio::time::Instant::now() >= deadline {
                return Err(ScrapeError::new(
                    state.reason(),
                    format!(
                        "Boodmo did not render {} (HTTP status {})",
                        state.url, state.status
                    ),
                ));
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }

    /// The string that the expression gives. ScrapeFailed means that only this script failed.
    async fn evaluate(
        &mut self,
        expression: &str,
        patience: Duration,
    ) -> Result<String, ScrapeError> {
        self.last_command += 1;
        let id = self.last_command;
        let request = serde_json::json!({
            "id": id,
            "method": "Runtime.evaluate",
            "params": {
                "expression": expression,
                "awaitPromise": true,
                "returnByValue": true,
                "userGesture": true
            }
        });
        self.socket
            .send(Message::Text(request.to_string().into()))
            .await
            .code(
                ErrorCode::BrowserCrashed,
                "Failed to send command to the browser",
            )?;
        let response = tokio::time::timeout(patience, self.response(id))
            .await
            .code(ErrorCode::RenderTimeout, "Timed out waiting for the page")??;
        if let Some(error) = response
            .pointer("/result/exceptionDetails/text")
            .or_else(|| response.pointer("/error/message"))
            .and_then(|value| value.as_str())
        {
            return Err(ScrapeError::new(
                ErrorCode::ScrapeFailed,
                format!("Browser script failed: {error}"),
            ));
        }
        response
            .pointer("/result/result/value")
            .and_then(|value| value.as_str())
            .map(str::to_string)
            .ok_or_else(|| {
                ScrapeError::new(
                    ErrorCode::ScrapeFailed,
                    "Browser script returned no string value",
                )
            })
    }

    async fn response(&mut self, id: u64) -> Result<serde_json::Value, ScrapeError> {
        loop {
            let message = self
                .socket
                .next()
                .await
                .context("Browser connection closed")
                .and_then(|message| message.context("Failed to read browser response"))
                .code(ErrorCode::BrowserCrashed, "The browser stopped answering")?;
            let Message::Text(text) = message else {
                continue;
            };
            let response: serde_json::Value = serde_json::from_str(&text)
                .code(ErrorCode::ScrapeFailed, "Invalid browser response")?;
            if response["id"].as_u64() == Some(id) {
                return Ok(response);
            }
        }
    }

    async fn close_browser(&mut self) {
        let command = serde_json::json!({ "id": self.last_command + 1, "method": "Browser.close" });
        if let Err(error) = self
            .socket
            .send(Message::Text(command.to_string().into()))
            .await
        {
            warn!("the browser could not be asked to close: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(url: &str, status: u16, text: &str) -> PageState {
        PageState {
            ready: false,
            url: url.into(),
            status,
            text: text.into(),
        }
    }

    #[test]
    fn a_page_that_does_not_render_tells_why() {
        let page = "https://boodmo.com/search/1/";
        for (state, reason) in [
            (
                state("chrome-error://chromewebdata/", 0, ""),
                ErrorCode::NetworkError,
            ),
            (state(page, 429, ""), ErrorCode::BoodmoBlocked),
            (state(page, 403, "Forbidden"), ErrorCode::BoodmoBlocked),
            (
                state(page, 200, "Just a moment..."),
                ErrorCode::BoodmoBlocked,
            ),
            (state(page, 200, "boodmo"), ErrorCode::RenderTimeout),
        ] {
            assert_eq!(state.reason(), reason, "{state:?}");
        }
    }

    #[test]
    fn only_boodmo_pages_are_opened() {
        assert!(is_boodmo("https://boodmo.com/search/1/"));
        assert!(!is_boodmo("https://boodmo.com.example.com/"));
        assert!(!is_boodmo("http://boodmo.com/"));
        assert!(!is_boodmo("file:///c:/"));
    }

    #[test]
    fn the_browser_gets_the_proxy_only_when_it_is_configured() {
        let url = "https://boodmo.com/search/1/";
        let common = [
            "--disable-gpu",
            "--no-first-run",
            "--no-default-browser-check",
            "--remote-debugging-port=0",
            "--user-data-dir=profile-0",
        ];
        let proxy = "--proxy-server=socks5://127.0.0.1:9050";
        for (headed, tor_proxy, before, after) in [
            (true, None, vec![], vec![url]),
            (false, None, vec!["--headless=new"], vec![url]),
            (
                true,
                Some("socks5://127.0.0.1:9050"),
                vec![],
                vec![proxy, url],
            ),
            (
                false,
                Some("socks5://127.0.0.1:9050"),
                vec!["--headless=new"],
                vec![proxy, url],
            ),
        ] {
            let config = BrowserConfig {
                executable: None,
                headed,
                profile_root: PathBuf::new(),
                tor_proxy: tor_proxy.map(str::to_string),
            };
            let command =
                launch_command(Path::new("browser"), &config, Path::new("profile-0"), url);
            let arguments: Vec<_> = command.as_std().get_args().collect();
            assert_eq!(arguments, [before, common.to_vec(), after].concat());
        }
    }

    /// A program that is no browser ends at once: the scrape fails instead of waiting, and leaves nothing behind.
    #[tokio::test]
    async fn a_browser_that_does_not_start_is_reported() {
        let program = if cfg!(windows) {
            r"C:\Windows\System32\whoami.exe"
        } else {
            "/bin/true"
        };
        let config = BrowserConfig {
            executable: Some(program.into()),
            headed: false,
            profile_root: std::env::temp_dir(),
            tor_proxy: None,
        };
        let error = run_script(
            "https://boodmo.com/",
            "true",
            "''",
            &config,
            &std::env::temp_dir(),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, ErrorCode::BrowserStartFailed, "{error}");
    }
}
