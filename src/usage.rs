//! Host-side quota providers. Only window durations, percentages and reset times reach the UI.
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use ureq::Agent;
use ureq::tls::{RootCerts, TlsConfig};

mod claude;
mod codex;
pub use claude::acp_window;

/// A subscription to poll and cache. Protocols 1 and 2 only sent a Claude directory.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct Source {
    #[serde(default)]
    provider: Provider,
    config_dir: String,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Provider {
    #[default]
    Claude,
    Codex,
}

impl Source {
    pub fn new(harness: &str, dir: &Path) -> Option<Self> {
        let provider = match harness {
            "claude" => Provider::Claude,
            "codex" => Provider::Codex,
            _ => return None,
        };
        Some(Self { provider, config_dir: dir.to_string_lossy().into_owned() })
    }

    pub fn fetch(&self) -> Fetched {
        let dir = Path::new(&self.config_dir);
        match self.provider {
            Provider::Claude => claude::fetch(dir),
            Provider::Codex => codex::fetch(dir),
        }
    }
}

pub type Windows = Vec<Window>;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Window {
    pub seconds: u64,
    pub used: f64,
    /// Unix seconds, so cached windows keep the original deadline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<u64>,
}

impl Window {
    fn new(seconds: u64, used: f64, resets_at: Option<u64>) -> Option<Self> {
        (seconds > 0 && used.is_finite()).then(|| Self { seconds, used: used.clamp(0.0, 100.0), resets_at })
    }
}

/// What asking for the limits came to.
#[derive(Debug)]
pub enum Fetched {
    Limits(Windows),
    /// There is no login to ask with.
    NoLogin,
    /// The login has expired or was rejected, for this reason.
    Expired(anyhow::Error),
    /// Asked too often: not again before this long (when the endpoint says).
    RateLimited(Option<Duration>),
    Failed(anyhow::Error),
}

const TIMEOUT: Duration = Duration::from_secs(8);
fn fetched(answer: Result<Answer>) -> Fetched {
    match answer {
        Ok(Answer::Limits(limits)) => Fetched::Limits(limits),
        Ok(Answer::Retry(retry)) => Fetched::RateLimited(retry),
        Ok(Answer::Unauthorized) => Fetched::Expired(anyhow::anyhow!("the login was turned down")),
        Err(err) => Fetched::Failed(err),
    }
}

/// What the usage endpoint answered.
enum Answer {
    Limits(Windows),
    /// Asked too often: wait this long (when it says).
    Retry(Option<Duration>),
    /// The token was turned down (revoked, or expired early).
    Unauthorized,
}

fn agent() -> Agent {
    Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .http_status_as_error(false)
        .max_redirects(0)
        .tls_config(TlsConfig::builder().root_certs(RootCerts::PlatformVerifier).build())
        .build()
        .into()
}

fn read_usage(response: &mut ureq::http::Response<ureq::Body>, parse: fn(&Value) -> Windows) -> Result<Answer> {
    let status = response.status();
    if status.as_u16() == 429 {
        let retry = response.headers().get("retry-after").and_then(|v| v.to_str().ok()).and_then(retry_after);
        return Ok(Answer::Retry(retry));
    }
    if status.as_u16() == 401 {
        return Ok(Answer::Unauthorized);
    }
    if !status.is_success() {
        bail!("the usage endpoint answered {status}");
    }
    let text = response.body_mut().read_to_string().context("reading the subscription usage")?;
    let body: Value = serde_json::from_str(&text).context("reading the subscription usage")?;
    let windows = parse(&body);
    if windows.is_empty() {
        bail!("the usage endpoint reported no limits");
    }
    Ok(Answer::Limits(windows))
}

/// A `Retry-After` given in seconds (the date form is not worth reading here).
fn retry_after(value: &str) -> Option<Duration> {
    value.trim().parse::<u64>().ok().map(Duration::from_secs)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn windows_from_older_daemons_have_no_reset_time() {
        let window: Window = serde_json::from_str(r#"{"seconds":18000,"used":42}"#).unwrap();
        assert_eq!(window.resets_at, None);
    }

    #[test]
    fn retry_after_is_read_in_seconds() {
        assert_eq!(retry_after(" 120 "), Some(Duration::from_secs(120)));
        assert_eq!(retry_after("Wed, 21 Oct 2026 07:28:00 GMT"), None);
    }
}
