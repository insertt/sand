//! Signing the agent in through sbx.
//!
//! sbx keeps the agent's model credential on the host (`sbx secret set
//! <service>`, or `--oauth` for a ChatGPT sign-in) and its proxy adds it to
//! the agent's requests. The agent's kit reads which kind of credential there
//! is when the sandbox is created, so one made
//! before the sign-in stays signed out until it is created again.

use std::io::IsTerminal;

use anyhow::Result;
use serde_json::Value;

use crate::harness::Profile;
use crate::sbx::Sbx;
use crate::{args, log, native};

/// What the session should do about the sandbox after the sign-in check.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing: signed in, or left as it is.
    Keep,
    /// Create the sandbox again (history kept) so that it picks the sign-in up.
    Recreate,
}

/// Offers to sign the agent in when sbx has no credential for it, and to
/// recreate `existing` (the sandbox's name, when there is one) when it was
/// created without one. `select` asks the person to pick an option.
pub fn ensure(
    sbx: &Sbx,
    profile: &Profile,
    existing: Option<&str>,
    select: impl Fn(&str, &[&str]) -> Result<Option<usize>>,
) -> Result<Outcome> {
    let Some(service) = profile.sign_in.as_deref() else { return Ok(Outcome::Keep) };
    if profile.vertex.is_some() {
        return Ok(Outcome::Keep);
    }
    let native = native::active();
    let can_ask = native || (std::io::stdin().is_terminal() && std::io::stderr().is_terminal());
    let set = format!("sbx secret set {service}");
    let oauth = service == "openai";
    let hint = if oauth { format!("`{set} --oauth` (ChatGPT) or `{set}` (API key)") } else { format!("`{set}`") };

    let mut signed_in = has_secret(sbx, service, existing);
    if !signed_in {
        if !can_ask {
            log::warn(format!(
                "{} is not signed in: sbx has no {service} credential; run {hint} on this computer",
                profile.name
            ));
            return Ok(Outcome::Keep);
        }
        // An API key is typed into sbx's prompt, which needs the terminal.
        let mut options: Vec<(Choice, &str)> = Vec::new();
        if oauth {
            options.push((Choice::OAuth, "Sign in with ChatGPT (opens a browser on this computer)"));
        }
        if !native {
            options.push((Choice::Key, "Enter an API key"));
        }
        options.push((Choice::Skip, "Continue without signing in"));
        let labels: Vec<&str> = options.iter().map(|(_, l)| *l).collect();
        let question = format!("{} is not signed in: sbx has no {service} credential", profile.name);
        let choice = select(&question, &labels)?.map_or(Choice::Skip, |i| options[i].0);
        let mut command = args!["secret", "set", service];
        match choice {
            Choice::Skip => {
                log::info(format!("continuing without a sign-in; {hint} signs in later"));
                return Ok(Outcome::Keep);
            }
            Choice::OAuth => command.push("--oauth".into()),
            Choice::Key => {}
        }
        log::step(format!("Signing {} in through sbx", profile.name));
        let ok = if native {
            // No terminal to give sbx: what it prints goes to the log.
            let out = sbx.output(command)?;
            for line in String::from_utf8_lossy(&out.stdout).lines().chain(String::from_utf8_lossy(&out.stderr).lines())
            {
                if !line.trim().is_empty() {
                    log::info(line);
                }
            }
            out.status.success()
        } else {
            sbx.interact(command)?.success()
        };
        signed_in = ok && has_secret(sbx, service, existing);
        if !signed_in {
            log::warn(format!("the sign-in did not finish; continuing without it (retry with {hint})"));
            return Ok(Outcome::Keep);
        }
        log::ok(format!("sbx has a {service} credential for {}", profile.name));
    }

    let Some(name) = existing else { return Ok(Outcome::Keep) };
    if auth_mode(sbx, name).is_none_or(|mode| mode != "none") {
        return Ok(Outcome::Keep);
    }
    let question = format!(
        "'{name}' was created before sbx had a credential for {service}, so {} stays signed out in it",
        profile.name
    );
    if !can_ask {
        log::warn(format!("{question}; `sand {} --recreate` creates it again", profile.name));
        return Ok(Outcome::Keep);
    }
    let labels = ["Recreate it now (history, mounts and MCP servers are kept)", "Not now"];
    Ok(match select(&question, &labels)? {
        Some(0) => Outcome::Recreate,
        _ => {
            log::info(format!("keeping '{name}'; `sand {} --recreate` creates it again later", profile.name));
            Outcome::Keep
        }
    })
}

#[derive(Clone, Copy)]
enum Choice {
    OAuth,
    Key,
    Skip,
}

/// Whether sbx has a credential for `service`, global or for `sandbox`.
fn has_secret(sbx: &Sbx, service: &str, sandbox: Option<&str>) -> bool {
    let listed = sbx.capture(args!["secret", "ls", "--json", "--service", service]).ok().flatten();
    // When sbx cannot say, nothing is asked: the agent reports a missing sign-in itself.
    listed.and_then(|text| serde_json::from_str::<Value>(&text).ok()).is_none_or(|v| lists_secret(&v, service, sandbox))
}

fn lists_secret(listed: &Value, service: &str, sandbox: Option<&str>) -> bool {
    listed["secrets"].as_array().into_iter().flatten().any(|s| {
        let scope = s["scope"].as_str().unwrap_or_default();
        s["type"].as_str() == Some("service")
            && s["name"].as_str() == Some(service)
            && (scope == "global"
                || sandbox.is_some_and(|name| {
                    scope.split(|c: char| !(c.is_alphanumeric() || c == '-' || c == '_')).any(|w| w == name)
                }))
    })
}

/// The kind of credential the sandbox was created with (`none`, `oauth`, …).
fn auth_mode(sbx: &Sbx, name: &str) -> Option<String> {
    // sbx 0.55.2 can report the host's current OAuth mode in inspect even
    // when the existing Codex kit was initialized without credentials.
    // Ask only for the mode, never the API key or the full environment.
    if let Ok(Some(mode)) = sbx.capture(args!["exec", name, "printenv", "SBX_CRED_OPENAI_MODE"])
        && !mode.trim().is_empty()
    {
        return Some(mode.trim().to_owned());
    }
    // Older kits may not expose the mode.
    let text = sbx.capture(args!["inspect", name, "--format", "json"]).ok()??;
    mode_of(&serde_json::from_str(&text).ok()?)
}

/// `"none · openai"` → `none`.
fn mode_of(inspected: &Value) -> Option<String> {
    let mode = inspected["auth_mode"].as_str()?.split('·').next()?.trim();
    (!mode.is_empty()).then(|| mode.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn secrets_count_when_global_or_for_this_sandbox() {
        let global = json!({"secrets": [{"scope": "global", "type": "service", "name": "openai", "secret": "(oauth configured)"}]});
        assert!(lists_secret(&global, "openai", None));
        assert!(!lists_secret(&global, "anthropic", None));
        let scoped = json!({"secrets": [{"scope": "codex-sand", "type": "service", "name": "openai"}]});
        assert!(lists_secret(&scoped, "openai", Some("codex-sand")));
        assert!(!lists_secret(&scoped, "openai", Some("codex")));
        assert!(!lists_secret(&scoped, "openai", None));
        let registry = json!({"secrets": [{"scope": "global", "type": "registry", "name": "openai"}]});
        assert!(!lists_secret(&registry, "openai", None));
        assert!(!lists_secret(&json!({"secrets": []}), "openai", None));
    }

    #[test]
    fn auth_mode_is_the_part_before_the_service() {
        assert_eq!(mode_of(&json!({"auth_mode": "none · openai"})).as_deref(), Some("none"));
        assert_eq!(mode_of(&json!({"auth_mode": "oauth · anthropic"})).as_deref(), Some("oauth"));
        assert_eq!(mode_of(&json!({})), None);
    }
}
