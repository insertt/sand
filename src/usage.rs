//! Subscription quotas, asked through the sandboxes.
//!
//! sbx keeps each login on the host and its proxy adds it to the agent's
//! requests; the sandbox itself holds a placeholder. So the quotas are asked
//! from inside a sandbox of the provider's agent, with that
//! placeholder: they are those of the login the agents use, which need not be
//! the one the person's own Claude Code or Codex has on the host, and sand
//! never touches a token.
//!
//! A sandbox's files are its agent's to change, so an answer can be made up:
//! it is bounded, and only percentages, times and a count are taken from it.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::args;
use crate::sbx::Sbx;

mod claude;
mod codex;
pub use claude::acp_window;

/// A login to ask with: a provider's, as sbx has it for every sandbox or for
/// one of them. (Protocols 1 to 3 sent a login directory of the host too,
/// which is ignored.)
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct Source {
    #[serde(default)]
    pub provider: Provider,
    /// The sandbox sbx has a login of its own for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    #[default]
    Claude,
    Codex,
}

impl Provider {
    pub const ALL: [Self; 2] = [Self::Claude, Self::Codex];

    /// The sbx agent whose sandboxes hold this provider's login.
    pub fn agent(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }

    /// The sbx service the login is a secret of.
    pub fn service(self) -> &'static str {
        match self {
            Self::Claude => "anthropic",
            Self::Codex => "openai",
        }
    }
}

impl Source {
    /// The login sandboxes of `agent` share, when it is one with quotas.
    pub fn of(agent: &str) -> Option<Self> {
        let provider = Provider::ALL.into_iter().find(|p| p.agent() == agent)?;
        Some(Self { provider, sandbox: None })
    }

    /// Asks for the quotas from inside `sandbox`. `sbx exec` starts a stopped
    /// one, so whether it may is the caller's to decide. `banked` asks for the
    /// banked resets too, where that is a request of its own.
    pub fn fetch(&self, sbx: &Sbx, sandbox: &str, managed: bool, banked: bool) -> Fetched {
        let (script, parse): (&str, fn(&Value) -> Quota) = match self.provider {
            Provider::Claude => (claude::SCRIPT, claude::parse),
            Provider::Codex => (codex::SCRIPT, codex::parse),
        };
        let login = if managed { "sbx" } else { "local" };
        let args = args!["exec", sandbox, "sh", "-c", script, "sand", login, if banked { "banked" } else { "windows" }];
        match sbx.capture_bounded(args, MAX_ANSWER, TIMEOUT) {
            Ok(out) => fetched(&String::from_utf8_lossy(&out), parse),
            Err(err) => Fetched::Failed(err.context(format!("asking from '{sandbox}'"))),
        }
    }
}

/// What the script prints in place of an answer without a subscription login.
const NO_LOGIN: &str = "no-login";
/// The scripts give curl 16 seconds at most; the rest is sbx's and Claude Code's.
const TIMEOUT: Duration = Duration::from_secs(25);
const MAX_ANSWER: usize = 1 << 20;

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

/// Resets of the limits the provider keeps for the person to use when they like.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Banked {
    pub count: u64,
    /// When the first of them is lost (unix seconds), when the provider says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
}

/// What a provider reports of a subscription.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Quota {
    pub windows: Windows,
    pub banked: Option<Banked>,
    /// The answer does not say whether resets are banked.
    pub banked_unknown: bool,
}

/// What asking for the limits came to.
#[derive(Debug)]
pub enum Fetched {
    Quota(Quota),
    /// There is no subscription login to ask with.
    NoLogin,
    /// The login has expired or was rejected.
    Expired,
    /// Asked too often: not again before this long (when the endpoint says).
    RateLimited(Option<Duration>),
    Failed(anyhow::Error),
}

/// Reads what a script printed: the answer, then a line with its status and
/// `Retry-After`.
fn fetched(out: &str, parse: fn(&Value) -> Quota) -> Fetched {
    let out = out.trim_end();
    if out == NO_LOGIN {
        return Fetched::NoLogin;
    }
    let (body, status) = out.rsplit_once('\n').unwrap_or(("", out));
    let mut status = status.split_whitespace();
    match status.next() {
        Some("200") => read(body, parse).map_or_else(Fetched::Failed, Fetched::Quota),
        Some("401") => Fetched::Expired,
        Some("429") => Fetched::RateLimited(status.next().and_then(retry_after)),
        Some("000") => Fetched::Failed(anyhow!("the usage endpoint could not be reached")),
        Some(code) if code.len() == 3 && code.bytes().all(|b| b.is_ascii_digit()) => {
            Fetched::Failed(anyhow!("the usage endpoint answered {code}"))
        }
        _ => Fetched::Failed(anyhow!("the usage endpoint gave no answer (is curl in the sandbox?)")),
    }
}

fn read(body: &str, parse: fn(&Value) -> Quota) -> Result<Quota> {
    let quota = parse(&serde_json::from_str(body).context("reading the subscription usage")?);
    if quota.windows.is_empty() {
        bail!("the usage endpoint reported no limits");
    }
    Ok(quota)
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
    fn older_clients_name_a_host_directory_that_is_ignored() {
        let source: Source = serde_json::from_str(r#"{"provider":"codex","config_dir":"/home/me/.codex"}"#).unwrap();
        assert_eq!(Some(source), Source::of("codex"));
        let source: Source = serde_json::from_str(r#"{"config_dir":"/home/me/.claude"}"#).unwrap();
        assert_eq!(Some(source), Source::of("claude"));
        assert_eq!(Source::of("opencode"), None);
    }

    #[test]
    fn the_status_line_tells_what_an_answer_is() {
        let fetch = |out: &str| fetched(out, codex::parse);
        let body = r#"{"rate_limit":{"primary_window":{"used_percent":5,"limit_window_seconds":18000}}}"#;
        assert!(matches!(fetch(&format!("{body}\n200 \n")), Fetched::Quota(q) if q.windows[0].used == 5.0));
        assert!(matches!(fetch("no-login\n"), Fetched::NoLogin));
        assert!(matches!(fetch("{}\n401 "), Fetched::Expired));
        assert!(matches!(fetch("{}\n429 120"), Fetched::RateLimited(Some(wait)) if wait.as_secs() == 120));
        // An older curl prints its format as it is.
        assert!(matches!(fetch("{}\n429 %header{retry-after}"), Fetched::RateLimited(None)));
        for out in ["{}\n200 ", "not json\n200 ", "\n000 ", "{}\n500 ", "", "sh: curl: not found"] {
            assert!(matches!(fetch(out), Fetched::Failed(_)), "{out:?}: missing windows are not zero usage");
        }
    }

    #[test]
    fn retry_after_is_read_in_seconds() {
        assert_eq!(retry_after(" 120 "), Some(Duration::from_secs(120)));
        assert_eq!(retry_after("Wed, 21 Oct 2026 07:28:00 GMT"), None);
    }

    /// Runs a provider's script with a stand-in for curl that prints its arguments.
    #[cfg(unix)]
    fn script(script: &str, home: &std::path::Path, mode: Option<&str>) -> String {
        run_script(script, home, mode, &["local"])
    }

    #[cfg(unix)]
    fn run_script(script: &str, home: &std::path::Path, mode: Option<&str>, args: &[&str]) -> String {
        use std::os::unix::fs::PermissionsExt;
        let bin = home.join(".local/bin");
        std::fs::create_dir_all(&bin).unwrap();
        for (name, text) in [("curl", "printf '%s|' \"$@\"; echo"), ("claude", "echo '2.1.348 (Claude Code)'")] {
            std::fs::write(bin.join(name), format!("#!/bin/sh\n{text}\n")).unwrap();
            std::fs::set_permissions(bin.join(name), PermissionsExt::from_mode(0o755)).unwrap();
        }
        let mut command = std::process::Command::new("sh");
        command
            .args(["-c", script, "sand"])
            .args(args)
            .env("HOME", home)
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CODEX_HOME");
        match mode {
            Some(mode) => command.env("SBX_CRED_OPENAI_MODE", mode),
            None => command.env_remove("SBX_CRED_OPENAI_MODE"),
        };
        String::from_utf8(command.output().unwrap().stdout).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn claude_is_asked_as_claude_code_with_the_sandboxs_placeholder() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(script(claude::SCRIPT, tmp.path(), None).trim(), NO_LOGIN);
        std::fs::create_dir(tmp.path().join(".claude")).unwrap();
        // The login's own token, not one of an MCP server beside it.
        std::fs::write(
            tmp.path().join(".claude/.credentials.json"),
            "{\"claudeAiOauth\": {\n \"scopes\": [\"a\"],\n \"accessToken\": \"placeholder\"},\n \
             \"mcpOAuth\": {\"x\": {\"accessToken\": \"other\"}}}",
        )
        .unwrap();
        let asked = script(claude::SCRIPT, tmp.path(), None);
        assert!(asked.contains("|Authorization: Bearer placeholder|"), "{asked}");
        let managed = run_script(claude::SCRIPT, tmp.path(), None, &["sbx", "windows"]);
        assert!(managed.contains("|Authorization: Bearer sk-ant-oat01-proxy-managed|"), "{managed}");
        assert!(asked.contains("|claude-cli/2.1.348 (external, cli)|"), "{asked}");
        assert!(asked.contains("/api/oauth/usage?skip_spend=1|"), "{asked}");
        assert!(!managed.contains("cedar_ember"), "{managed}");
    }

    #[cfg(unix)]
    #[test]
    fn the_windows_are_read_when_asking_for_banked_resets_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join(".local/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let ask = |refused: &str| {
            // The URL is the last argument.
            let curl = format!(
                r#"#!/bin/sh
for url; do :; done
case "$url" in
  *cedar_ember*) printf '%s' '{refused}' ;;
  *) printf '%s\n200 \n' '{{"five_hour": {{"utilization": 7}}, "cedar_ember": null}}' ;;
esac"#
            );
            for (name, text) in [("curl", curl.as_str()), ("claude", "#!/bin/sh\necho 2.1.348")] {
                std::fs::write(bin.join(name), text).unwrap();
                std::fs::set_permissions(bin.join(name), PermissionsExt::from_mode(0o755)).unwrap();
            }
            let out = std::process::Command::new("sh")
                .args(["-c", claude::SCRIPT, "sand", "sbx", "banked"])
                .env("HOME", tmp.path())
                .output()
                .unwrap();
            match fetched(&String::from_utf8(out.stdout).unwrap(), claude::parse) {
                Fetched::Quota(quota) => quota,
                other => panic!("{other:?}"),
            }
        };
        let quota = ask("{\"error\": {}}\n429 0\n");
        assert_eq!((quota.windows[0].used, quota.banked_unknown), (7.0, true));
        let quota =
            ask("{\"five_hour\": {\"utilization\": 9}, \"cedar_ember\": {\"grants\": [{\"resets_left\": 1}]}}\n200 \n");
        assert_eq!((quota.windows[0].used, quota.banked.unwrap().count), (9.0, 1));
    }

    #[cfg(unix)]
    #[test]
    fn codex_is_asked_with_a_chatgpt_login_only() {
        let tmp = tempfile::tempdir().unwrap();
        let asked = script(codex::SCRIPT, tmp.path(), Some("oauth"));
        assert!(asked.contains("|Authorization: Bearer proxy-managed|"), "{asked}");
        assert_eq!(script(codex::SCRIPT, tmp.path(), Some("apikey")).trim(), NO_LOGIN);
        assert_eq!(script(codex::SCRIPT, tmp.path(), Some("none")).trim(), NO_LOGIN);
        // Signed in inside the sandbox.
        std::fs::create_dir(tmp.path().join(".codex")).unwrap();
        std::fs::write(tmp.path().join(".codex/auth.json"), r#"{"tokens": {"access_token": "inside"}}"#).unwrap();
        let asked = script(codex::SCRIPT, tmp.path(), Some("none"));
        assert!(asked.contains("|Authorization: Bearer inside|"), "{asked}");
        let managed = run_script(codex::SCRIPT, tmp.path(), None, &["sbx", "windows"]);
        assert!(managed.contains("|Authorization: Bearer proxy-managed|"), "{managed}");
    }
}
