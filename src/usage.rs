//! Subscription limits for the native surface, asked of Anthropic from the host.
//!
//! Claude Code over ACP reports a rate limit's state but not how much of it is
//! spent, so sand reads the person's Claude login on the host and asks the
//! usage endpoint itself. The token never leaves this process: it is read for
//! each request, sent to Anthropic over HTTPS from the host (not through the
//! sandbox's proxy), and dropped. It is not logged, cached, written anywhere
//! or passed to the sandbox, which gets only the percentages.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde_json::Value;
use ureq::Agent;
use ureq::tls::{RootCerts, TlsConfig};

use crate::native::Limits;

/// What asking for the limits came to.
#[derive(Debug)]
pub enum Fetched {
    Limits(Limits),
    /// There is no login to ask with.
    NoLogin,
    /// The login has expired; Claude Code on the host renews it when it runs.
    Expired,
    /// Asked too often: not again before this long (when the endpoint says).
    RateLimited(Option<Duration>),
    Failed(anyhow::Error),
}

const URL: &str = "https://api.anthropic.com/api/oauth/usage";
const BETA: &str = "oauth-2025-04-20";
const TIMEOUT: Duration = Duration::from_secs(8);
/// The keychain item Claude Code keeps its login in on macOS.
#[cfg(target_os = "macos")]
const KEYCHAIN_SERVICE: &str = "Claude Code-credentials";

/// Where Claude Code keeps the person's login on the host.
#[derive(Clone, Debug)]
pub struct Credentials {
    /// `.credentials.json` in Claude Code's config directory.
    file: PathBuf,
}

impl Credentials {
    pub fn new(config_dir: &Path) -> Self {
        Self { file: config_dir.join(".credentials.json") }
    }

    /// The OAuth access token, unless there is none or it has expired. Sand
    /// does not refresh it: that would write the person's login; Claude Code
    /// on the host does whenever it runs.
    fn token(&self) -> Token {
        let Some(text) = std::fs::read_to_string(&self.file).ok().or_else(keychain) else { return Token::Missing };
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
        access_token(&text, now)
    }

    /// The directory the login is read from.
    pub fn config_dir(&self) -> &Path {
        self.file.parent().unwrap_or(Path::new("."))
    }
}

#[derive(Debug, PartialEq)]
enum Token {
    Missing,
    Expired,
    Valid(String),
}

impl Token {
    #[cfg(test)]
    fn valid(&self) -> Option<&str> {
        match self {
            Token::Valid(t) => Some(t),
            _ => None,
        }
    }
}

#[cfg(target_os = "macos")]
fn keychain() -> Option<String> {
    let out = std::process::Command::new("security")
        .args(["find-generic-password", "-s", KEYCHAIN_SERVICE, "-w"])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[cfg(not(target_os = "macos"))]
fn keychain() -> Option<String> {
    None
}

/// The subscription's access token in Claude Code's credentials, unless it
/// expires within a minute of `now_ms`.
fn access_token(credentials: &str, now_ms: u64) -> Token {
    let Ok(value) = serde_json::from_str::<Value>(credentials) else { return Token::Missing };
    let oauth = &value["claudeAiOauth"];
    let Some(token) = oauth["accessToken"].as_str().filter(|t| !t.is_empty()) else { return Token::Missing };
    match oauth["expiresAt"].as_u64() {
        Some(expires) if expires <= now_ms + 60_000 => Token::Expired,
        _ => Token::Valid(token.to_string()),
    }
}

/// Asks the endpoint for the limits with the login in `credentials`.
pub fn fetch(credentials: &Credentials) -> Fetched {
    match credentials.token() {
        Token::Missing => Fetched::NoLogin,
        Token::Expired => Fetched::Expired,
        Token::Valid(token) => request(&token),
    }
}

fn request(token: &str) -> Fetched {
    match ask(token) {
        Ok(Ok(limits)) => Fetched::Limits(limits),
        Ok(Err(retry)) => Fetched::RateLimited(retry),
        Err(err) => Fetched::Failed(err),
    }
}

/// The limits, or how long to wait when asked too often.
fn ask(token: &str) -> Result<std::result::Result<Limits, Option<Duration>>> {
    let agent: Agent = Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .http_status_as_error(false)
        .tls_config(TlsConfig::builder().root_certs(RootCerts::PlatformVerifier).build())
        .build()
        .into();
    let mut response = agent
        .get(URL)
        .header("Authorization", format!("Bearer {token}"))
        .header("anthropic-beta", BETA)
        .header("Accept", "application/json")
        .call()
        .context("asking Anthropic for the subscription usage")?;
    let status = response.status();
    if status.as_u16() == 429 {
        let retry = response.headers().get("retry-after").and_then(|v| v.to_str().ok()).and_then(retry_after);
        return Ok(Err(retry));
    }
    if !status.is_success() {
        bail!("the usage endpoint answered {status}");
    }
    let text = response.body_mut().read_to_string().context("reading the subscription usage")?;
    let body: Value = serde_json::from_str(&text).context("reading the subscription usage")?;
    parse(&body).map(Ok).context("the usage endpoint reported no limits")
}

/// A `Retry-After` given in seconds (the date form is not worth reading here).
fn retry_after(value: &str) -> Option<Duration> {
    value.trim().parse::<u64>().ok().map(Duration::from_secs)
}

/// The 5-hour and weekly windows' utilization, which the endpoint gives in percent.
fn parse(body: &Value) -> Option<Limits> {
    let percent = |window: &str| body[window]["utilization"].as_f64().map(|p| p.clamp(0.0, 100.0));
    let limits = Limits { five_hour: percent("five_hour"), seven_day: percent("seven_day"), stale: false };
    (limits.five_hour.is_some() || limits.seven_day.is_some()).then_some(limits)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_token_comes_from_the_subscription_login_until_it_expires() {
        let creds = r#"{"claudeAiOauth": {"accessToken": "sk-ant-oat", "refreshToken": "r", "expiresAt": 2000000}}"#;
        assert_eq!(access_token(creds, 1_000_000).valid(), Some("sk-ant-oat"));
        assert_eq!(access_token(creds, 1_950_000), Token::Expired, "expires within a minute");
        assert_eq!(access_token(r#"{"claudeAiOauth": {"accessToken": "t"}}"#, 5).valid(), Some("t"));
        assert_eq!(access_token(r#"{"other": {}}"#, 0), Token::Missing);
        assert_eq!(access_token("not json", 0), Token::Missing);
    }

    #[test]
    fn missing_credentials_mean_no_request() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(Credentials::new(tmp.path()).token() == Token::Missing || cfg!(target_os = "macos"));
        assert!(matches!(fetch(&Credentials::new(tmp.path())), Fetched::NoLogin) || cfg!(target_os = "macos"));
    }

    #[test]
    fn retry_after_is_read_in_seconds() {
        assert_eq!(retry_after(" 120 "), Some(Duration::from_secs(120)));
        assert_eq!(retry_after("Wed, 21 Oct 2026 07:28:00 GMT"), None);
    }

    #[test]
    fn the_windows_are_read_in_percent() {
        let body = json!({
            "five_hour": {"utilization": 23.0, "resets_at": "2026-11-02T18:00:00Z"},
            "seven_day": {"utilization": 41.5, "resets_at": "2026-11-06T09:00:00Z"},
            "seven_day_opus": {"utilization": 3.0, "resets_at": null},
        });
        assert_eq!(parse(&body), Some(Limits { five_hour: Some(23.0), seven_day: Some(41.5), stale: false }));
        let body = json!({"five_hour": null, "seven_day": {"utilization": 120, "resets_at": null}});
        assert_eq!(parse(&body), Some(Limits { five_hour: None, seven_day: Some(100.0), stale: false }));
        assert_eq!(parse(&json!({"five_hour": null, "seven_day": null})), None);
    }
}
