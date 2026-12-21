//! Claude subscription limits, asked of Anthropic from the host.
//!
//! Claude Code over ACP reports a rate limit's state but not how much of it is
//! spent, so sand reads the person's Claude login on the host and asks the
//! usage endpoint itself. The token never leaves this process: it is read for
//! each request, sent to Anthropic over HTTPS from the host (not through the
//! sandbox's proxy), and dropped. It is not logged, cached or passed to the
//! sandbox, which gets only the percentages.
//!
//! The access token lasts a few hours and Claude Code renews it only while it
//! runs on the host, which it may not when the agent runs in a sandbox. So
//! once it has expired sand renews it as Claude Code does, and writes the new
//! tokens back to the same file (the refresh token changes with each renewal:
//! keeping the old one would sign Claude Code on the host out).

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use super::{Answer, Fetched, Window, Windows, agent, fetched, read_usage};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
const URL: &str = "https://api.anthropic.com/api/oauth/usage";
const BETA: &str = "oauth-2025-04-20";
/// Where Claude Code renews its login, and the client it renews it as.
const TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
const CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
/// The keychain item Claude Code keeps its login in on macOS.
#[cfg(target_os = "macos")]
const KEYCHAIN_SERVICE: &str = "Claude Code-credentials";

/// Where Claude Code keeps the person's login on the host.
#[derive(Clone, Debug)]
struct Credentials {
    /// `.credentials.json` in Claude Code's config directory.
    file: PathBuf,
}

impl Credentials {
    fn new(config_dir: &Path) -> Self {
        Self { file: config_dir.join(".credentials.json") }
    }

    /// The OAuth access token, unless there is none or it has expired.
    fn token(&self) -> Token {
        let Some(text) = std::fs::read_to_string(&self.file).ok().or_else(keychain) else { return Token::Missing };
        access_token(&text, now_ms())
    }

    /// Renews the login with its refresh token, writes it back, and gives
    /// the new access token. Only a login kept in the file is renewed: the
    /// Keychain's is left to Claude Code.
    fn renew(&self) -> Result<String> {
        let text = std::fs::read_to_string(&self.file)
            .context("the login is not in .credentials.json (the Keychain's is left to Claude Code)")?;
        let mut login: Value = serde_json::from_str(&text).context("reading the Claude login")?;
        let refresh = login["claudeAiOauth"]["refreshToken"]
            .as_str()
            .filter(|t| !t.is_empty())
            .context("the Claude login has no refresh token")?
            .to_string();
        let renewed = match ask_renewal(&refresh) {
            Ok(renewed) => renewed,
            Err(err) => {
                // Claude Code may have renewed it meanwhile, spending this refresh token.
                return match self.token() {
                    Token::Valid(token) => Ok(token),
                    _ => Err(err),
                };
            }
        };
        let access = renewed_login(&mut login, &renewed, now_ms()).context("the renewal gave no access token")?;
        // Claude Code renewed it too while sand asked: its tokens stay.
        if std::fs::read_to_string(&self.file).is_ok_and(|now| now != text) {
            return Ok(access);
        }
        write_private(&self.file, &serde_json::to_string(&login)?).context("saving the renewed Claude login")?;
        Ok(access)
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

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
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

/// Asks the endpoint for the limits with the host login,
/// renewing the login first when it has expired, or when it is turned down.
pub(super) fn fetch(dir: &Path) -> Fetched {
    let credentials = Credentials::new(dir);
    let token = match credentials.token() {
        Token::Missing => return Fetched::NoLogin,
        Token::Valid(token) => token,
        Token::Expired => match credentials.renew() {
            Ok(token) => token,
            Err(err) => return Fetched::Expired(err),
        },
    };
    match ask(&token) {
        Ok(Answer::Unauthorized) => match credentials.renew() {
            Ok(token) => match ask(&token) {
                Ok(Answer::Unauthorized) => Fetched::Expired(anyhow::anyhow!("the renewed login was turned down")),
                answer => fetched(answer),
            },
            Err(err) => Fetched::Expired(err),
        },
        answer => fetched(answer),
    }
}

fn ask(token: &str) -> Result<Answer> {
    let mut response = agent()
        .get(URL)
        .header("Authorization", format!("Bearer {token}"))
        .header("anthropic-beta", BETA)
        .header("Accept", "application/json")
        .call()
        .context("asking Anthropic for the subscription usage")?;
    read_usage(&mut response, parse)
}

/// Asks for new tokens with `refresh`, as Claude Code does.
fn ask_renewal(refresh: &str) -> Result<Value> {
    let body = json!({"grant_type": "refresh_token", "refresh_token": refresh, "client_id": CLIENT_ID});
    let mut response = agent()
        .post(TOKEN_URL)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .send(body.to_string())
        .context("asking Anthropic to renew the Claude login")?;
    let status = response.status();
    if !status.is_success() {
        bail!("renewing the Claude login was answered {status}");
    }
    let text = response.body_mut().read_to_string().context("reading the renewed login")?;
    serde_json::from_str(&text).context("reading the renewed login")
}

/// Puts the renewal's tokens into Claude Code's `login`, keeping all else,
/// and gives the new access token.
fn renewed_login(login: &mut Value, renewed: &Value, now_ms: u64) -> Option<String> {
    let access = renewed["access_token"].as_str().filter(|t| !t.is_empty())?.to_string();
    let oauth = login["claudeAiOauth"].as_object_mut()?;
    oauth.insert("accessToken".into(), access.clone().into());
    if let Some(refresh) = renewed["refresh_token"].as_str().filter(|t| !t.is_empty()) {
        oauth.insert("refreshToken".into(), refresh.into());
    }
    if let Some(secs) = renewed["expires_in"].as_u64() {
        oauth.insert("expiresAt".into(), (now_ms + secs * 1000).into());
    }
    Some(access)
}

/// Replaces `path` with `text` at once, readable by its owner only.
fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("json.sand-tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let written = options.open(&tmp).and_then(|mut file| {
        use std::io::Write;
        file.write_all(text.as_bytes())?;
        file.sync_all()
    });
    match written.and_then(|()| std::fs::rename(&tmp, path)) {
        Ok(()) => Ok(()),
        Err(err) => {
            let _ = std::fs::remove_file(&tmp);
            Err(err)
        }
    }
}

/// The 5-hour and weekly windows' utilization, which the endpoint gives in percent.
fn parse(body: &Value) -> Windows {
    [("five_hour", 18_000), ("seven_day", 604_800)]
        .into_iter()
        .filter_map(|(name, seconds)| {
            let window = &body[name];
            let resets_at = window["resets_at"]
                .as_str()
                .and_then(crate::activity::parse_timestamp)
                .and_then(|at| u64::try_from(at).ok());
            Window::new(seconds, window["utilization"].as_f64()?, resets_at)
        })
        .collect()
}

/// Claude ACP reports one window at a time, as a fraction.
pub fn acp_window(meta: &Value) -> Option<Window> {
    let info = &meta["_claude/rateLimit"];
    let seconds = match info["rateLimitType"].as_str()? {
        "five_hour" => 18_000,
        "seven_day" => 604_800,
        _ => return None,
    };
    Window::new(seconds, info["utilization"].as_f64()? * 100.0, info["resetsAt"].as_u64())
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
        assert!(matches!(fetch(tmp.path()), Fetched::NoLogin) || cfg!(target_os = "macos"));
    }

    #[test]
    fn a_renewal_replaces_the_tokens_and_keeps_the_rest_of_the_login() {
        let mut login = json!({
            "claudeAiOauth": {"accessToken": "old", "refreshToken": "r1", "expiresAt": 5, "subscriptionType": "max"},
            "other": 1,
        });
        let renewed = json!({"access_token": "new", "refresh_token": "r2", "expires_in": 3600});
        assert_eq!(renewed_login(&mut login, &renewed, 1_000), Some("new".into()));
        assert_eq!(
            login,
            json!({
                "claudeAiOauth": {"accessToken": "new", "refreshToken": "r2", "expiresAt": 3_601_000, "subscriptionType": "max"},
                "other": 1,
            })
        );
        // Without a new refresh token, the old one stays.
        assert_eq!(renewed_login(&mut login, &json!({"access_token": "newer"}), 0), Some("newer".into()));
        assert_eq!(login["claudeAiOauth"]["refreshToken"], "r2");
        assert_eq!(renewed_login(&mut login, &json!({"error": "invalid_grant"}), 0), None);
    }

    #[test]
    fn the_login_is_rewritten_whole_and_private() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join(".credentials.json");
        std::fs::write(&file, "old").unwrap();
        write_private(&file, "{\"new\": true}").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{\"new\": true}");
        assert!(!tmp.path().join(".credentials.json.sand-tmp").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn the_windows_are_read_in_percent() {
        let body = json!({
            "five_hour": {"utilization": 23.0, "resets_at": "2026-11-02T18:00:00Z"},
            "seven_day": {"utilization": 41.5, "resets_at": "2026-11-06T09:00:00Z"},
            "seven_day_opus": {"utilization": 3.0, "resets_at": null},
        });
        assert_eq!(
            parse(&body),
            [
                Window { seconds: 18_000, used: 23.0, resets_at: Some(1793642400) },
                Window { seconds: 604_800, used: 41.5, resets_at: Some(1793955600) }
            ]
        );
        let body = json!({"five_hour": null, "seven_day": {"utilization": 120, "resets_at": null}});
        assert_eq!(parse(&body), [Window { seconds: 604_800, used: 100.0, resets_at: None }]);
        assert!(parse(&json!({"five_hour": null, "seven_day": null})).is_empty());
    }
}
