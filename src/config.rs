//! Settings, all from environment variables (.env.example lists them).

use anyhow::{Context, Result, ensure};
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;
use url::Url;

/// No Debug on purpose: it holds the secrets.
#[derive(Clone)]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub api_secret: String,
    pub queue_capacity: usize,
    pub max_concurrent_scrapes: usize,
    pub min_scrape_delay: Duration,
    pub max_scrape_delay: Duration,
    pub scrape_timeout: Duration,
    pub shutdown_grace: Duration,
    pub callback: CallbackConfig,
    pub browser: BrowserConfig,
}

#[derive(Clone)]
pub struct CallbackConfig {
    pub secret: String,
    /// Lower case.
    pub allowed_hosts: Vec<String>,
    pub timeout: Duration,
    pub max_attempts: u32,
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
}

#[derive(Debug, Clone)]
pub struct BrowserConfig {
    /// None: the first Edge or Chrome that is found.
    pub executable: Option<PathBuf>,
    pub headed: bool,
    /// The folder of the temporary browser profiles. Used by this service alone.
    pub profile_root: PathBuf,
    /// The Tor SOCKS5 proxy of the browser. None: the browser connects as it does by default.
    pub tor_proxy: Option<String>,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        Self::from(|name| std::env::var(name).ok())
    }

    pub fn from(read: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let read = |name: &str| {
            read(name)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };
        let seconds = |name: &str, default: u64| -> Result<Duration> {
            Ok(Duration::from_secs(positive(name, read(name), default)?))
        };
        let millis = |name: &str, default: u64| -> Result<Duration> {
            Ok(Duration::from_millis(positive(name, read(name), default)?))
        };
        let secret = |name: &str| -> Result<String> {
            let value = read(name).with_context(|| format!("{name} is required"))?;
            ensure!(
                !value.starts_with("replace-with-"),
                "{name} still has the example value"
            );
            Ok(value)
        };

        let api_secret = secret("BOODMO_API_SECRET")?;
        let callback_secret = secret("BOODMO_CALLBACK_SECRET")?;
        ensure!(
            api_secret != callback_secret,
            "BOODMO_API_SECRET and BOODMO_CALLBACK_SECRET must be different"
        );
        let min_scrape_delay =
            Duration::from_millis(parse("BOODMO_MIN_DELAY_MS", read("BOODMO_MIN_DELAY_MS"), 3_000)?);
        let max_scrape_delay =
            Duration::from_millis(parse("BOODMO_MAX_DELAY_MS", read("BOODMO_MAX_DELAY_MS"), 8_000)?);
        ensure!(
            min_scrape_delay <= max_scrape_delay,
            "BOODMO_MIN_DELAY_MS must be less than or equal to BOODMO_MAX_DELAY_MS"
        );
        let executable = read("BOODMO_CHROME").map(PathBuf::from);
        if let Some(path) = &executable {
            ensure!(
                path.is_file(),
                "BOODMO_CHROME does not point to a browser executable"
            );
        }
        let tor_proxy = read("BOODMO_TOR_PROXY");
        if let Some(proxy) = &tor_proxy {
            ensure!(
                is_socks5_address(proxy),
                "BOODMO_TOR_PROXY must look like socks5://127.0.0.1:9050"
            );
        }

        Ok(Self {
            host: read("BOODMO_API_HOST").unwrap_or_else(|| "127.0.0.1".into()),
            port: parse("BOODMO_API_PORT", read("BOODMO_API_PORT"), 8090)?,
            api_secret,
            queue_capacity: positive("BOODMO_QUEUE_CAPACITY", read("BOODMO_QUEUE_CAPACITY"), 50)?
                as usize,
            max_concurrent_scrapes: positive(
                "BOODMO_MAX_CONCURRENT_SCRAPES",
                read("BOODMO_MAX_CONCURRENT_SCRAPES"),
                2,
            )? as usize,
            min_scrape_delay,
            max_scrape_delay,
            scrape_timeout: seconds("BOODMO_SCRAPE_TIMEOUT_SECONDS", 300)?,
            shutdown_grace: seconds("BOODMO_SHUTDOWN_GRACE_SECONDS", 30)?,
            callback: CallbackConfig {
                secret: callback_secret,
                allowed_hosts: read("BOODMO_CALLBACK_ALLOWED_HOSTS")
                    .unwrap_or_else(|| "localhost,127.0.0.1".into())
                    .split(',')
                    .map(|host| host.trim().to_ascii_lowercase())
                    .filter(|host| !host.is_empty())
                    .collect(),
                timeout: seconds("BOODMO_CALLBACK_TIMEOUT_SECONDS", 120)?,
                max_attempts: positive(
                    "BOODMO_CALLBACK_MAX_ATTEMPTS",
                    read("BOODMO_CALLBACK_MAX_ATTEMPTS"),
                    8,
                )? as u32,
                initial_backoff: millis("BOODMO_CALLBACK_INITIAL_BACKOFF_MS", 2_000)?,
                max_backoff: millis("BOODMO_CALLBACK_MAX_BACKOFF_MS", 60_000)?,
            },
            browser: BrowserConfig {
                executable,
                headed: parse("BOODMO_HEADED", read("BOODMO_HEADED"), true)?,
                profile_root: read("BOODMO_PROFILE_DIR")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| std::env::temp_dir().join("d2w-boodmo-profiles")),
                tor_proxy,
            },
        })
    }
}

/// Only socks5://host:port. The browser cannot use an address with anything more, such as a user name or a path.
fn is_socks5_address(value: &str) -> bool {
    let Ok(url) = Url::parse(value) else {
        return false;
    };
    let (Some(host), Some(port)) = (url.host_str(), url.port()) else {
        return false;
    };
    let known_characters = |c: char| c.is_ascii_alphanumeric() || ".-_:[]".contains(c);
    port != 0
        && !host.is_empty()
        && host.chars().all(known_characters)
        && value.eq_ignore_ascii_case(&format!("socks5://{host}:{port}"))
}

fn parse<T: FromStr>(name: &str, value: Option<String>, default: T) -> Result<T> {
    match value {
        None => Ok(default),
        Some(value) => value
            .parse()
            .map_err(|_| anyhow::anyhow!("{name} has an invalid value")),
    }
}

/// Between 1 and one million, so that no setting can switch a limit off.
fn positive(name: &str, value: Option<String>, default: u64) -> Result<u64> {
    let number = parse(name, value, default)?;
    ensure!(
        (1..=1_000_000).contains(&number),
        "{name} must be between 1 and 1000000"
    );
    Ok(number)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(name: &'static str, value: &'static str) -> Result<Config> {
        Config::from(move |asked| match asked {
            _ if asked == name => Some(value.to_string()),
            "BOODMO_API_SECRET" => Some("a".repeat(32)),
            "BOODMO_CALLBACK_SECRET" => Some("b".repeat(32)),
            _ => None,
        })
    }

    #[test]
    fn defaults_are_bounded_and_secrets_are_required() {
        let config = with("", "").unwrap();
        assert_eq!(config.port, 8090);
        assert_eq!(config.max_concurrent_scrapes, 2);
        assert_eq!(config.queue_capacity, 50);
        assert!(Config::from(|_| None).is_err());
        assert!(with("BOODMO_API_SECRET", "short").is_ok());
        for name in ["BOODMO_API_SECRET", "BOODMO_CALLBACK_SECRET"] {
            assert!(with(name, "").is_err());
            assert!(with(name, "   ").is_err());
        }
        assert!(with("BOODMO_API_SECRET", "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb").is_err());
        assert!(with("BOODMO_MAX_CONCURRENT_SCRAPES", "0").is_err());
        assert!(with("BOODMO_QUEUE_CAPACITY", "many").is_err());
        assert!(with("BOODMO_CHROME", "/no/such/browser").is_err());
    }

    #[test]
    fn the_tor_proxy_is_optional_and_must_be_a_socks5_address() {
        let proxy = |value| with("BOODMO_TOR_PROXY", value).map(|config| config.browser.tor_proxy);
        assert_eq!(with("", "").unwrap().browser.tor_proxy, None);
        assert_eq!(proxy("  ").unwrap(), None);
        for value in [
            "socks5://127.0.0.1:9050",
            "SOCKS5://127.0.0.1:9050",
            "socks5://localhost:9050",
            "socks5://tor-proxy:9050",
            "socks5://[::1]:9050",
        ] {
            assert_eq!(proxy(value).unwrap().as_deref(), Some(value));
        }
        for value in [
            "127.0.0.1:9050",
            "http://127.0.0.1:9050",
            "socks5h://127.0.0.1:9050",
            "socks5://127.0.0.1",
            "socks5://:9050",
            "socks5://127.0.0.1:0",
            "socks5://127.0.0.1:65536",
            "socks5://user:password@127.0.0.1:9050",
            "socks5://user@127.0.0.1:9050",
            "socks5://127.0.0.1:9050/",
            "socks5://127.0.0.1:9050/path",
            "socks5://127.0.0.1:9050?query",
            "socks5://127.0.0.1:9050#fragment",
            "socks5://127.0.0.1:9050,direct://",
            "socks5://first,second:9050",
            "socks5://127.0.0.1:90\t50",
        ] {
            assert!(proxy(value).is_err(), "{value}");
        }
    }
}
