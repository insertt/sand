//! The accounts the agents' models are paid with, all in one list.
//!
//! sand keeps no credentials and has nothing to register: sbx holds the
//! logins and API keys (`sbx secret ls`), and Vertex AI is set up in
//! config.toml. This is what those two come to.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{Auth, Config};
use crate::daemon::proto::Limits;
use crate::usage::{Provider, Source};

/// The id of the Vertex AI account.
pub const VERTEX: &str = "vertex";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// A login with quotas.
    Subscription,
    /// An API key, or a service sand reads no quotas of.
    Connected,
    /// Billed by Google Cloud.
    Vertex,
}

/// An account, and what is known of its use, as sandd sends it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Account {
    pub id: String,
    pub name: String,
    /// What tells it from others of its name: its sandbox, the project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub kind: Kind,
    /// The session's own agent signs in with it.
    #[serde(default)]
    pub current: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<Limits>,
    /// Why there are no limits, when there could be.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

/// The model services sbx keeps secrets for (`sbx secret set --help`), by the
/// names people know. Others it keeps, `github` say, pay for no model.
const SERVICES: &[(&str, &str)] = &[
    ("anthropic", "Anthropic"),
    ("openai", "OpenAI"),
    ("copilot", "GitHub Copilot"),
    ("cursor", "Cursor"),
    ("devin", "Devin"),
    ("droid", "Droid"),
    ("google", "Google"),
    ("groq", "Groq"),
    ("mistral", "Mistral"),
    ("nebius", "Nebius"),
    ("openrouter", "OpenRouter"),
    ("xai", "xAI"),
];

pub fn provider_name(provider: Provider) -> &'static str {
    SERVICES.iter().find(|(service, _)| *service == provider.service()).map_or("", |(_, name)| name)
}

/// The logins and keys sbx has, from `sbx secret ls --json`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Secrets(Vec<Secret>);

#[derive(Clone, Debug, PartialEq)]
struct Secret {
    service: String,
    /// The sandbox it is for; `None` for all.
    sandbox: Option<String>,
    oauth: bool,
}

impl Secrets {
    pub fn parse(listed: &str) -> Option<Self> {
        let listed: Value = serde_json::from_str(listed).ok()?;
        let secrets = listed["secrets"].as_array()?.iter().filter(|s| s["type"] == "service").filter_map(|s| {
            Some(Secret {
                service: s["name"].as_str()?.to_string(),
                sandbox: sandbox_of(s["scope"].as_str()?),
                oauth: s["secret"].as_str().is_some_and(|shown| shown.contains("oauth")),
            })
        });
        Some(Self(secrets.collect()))
    }

    pub fn has_oauth(&self, source: &Source) -> bool {
        self.0.iter().any(|s| s.service == source.provider.service() && s.sandbox == source.sandbox && s.oauth)
    }

    /// The login sandboxes of `provider` named `sandbox` use: their own, or the shared one.
    pub fn source(&self, provider: Provider, sandbox: &str) -> Source {
        let own = self.0.iter().any(|s| s.service == provider.service() && s.sandbox.as_deref() == Some(sandbox));
        Source { provider, sandbox: own.then(|| sandbox.to_string()) }
    }
}

/// `global`, or the scope's last word: the sandbox.
fn sandbox_of(scope: &str) -> Option<String> {
    let name = scope.rsplit(|c: char| !(c.is_alphanumeric() || "-_.".contains(c))).find(|word| !word.is_empty())?;
    (name != "global").then(|| name.to_string())
}

/// Every account there is, with the login to ask its quotas with. `used` are
/// the logins of the attached sessions that have quotas: one made inside a
/// sandbox may not be among sbx's secrets.
pub fn list(secrets: &Secrets, config: Option<&Config>, used: &[Source]) -> Vec<(Account, Option<Source>)> {
    let account = |id: String, name: &str, detail: Option<String>, kind| Account {
        id,
        name: name.to_string(),
        detail,
        kind,
        current: false,
        limits: None,
        why: None,
    };
    let subscription = |source: &Source| {
        let id = match &source.sandbox {
            Some(sandbox) => format!("{}:{sandbox}", source.provider.service()),
            None => source.provider.service().to_string(),
        };
        (account(id, provider_name(source.provider), source.sandbox.clone(), Kind::Subscription), Some(source.clone()))
    };
    let mut accounts: Vec<(Account, Option<Source>)> = Vec::new();
    for (service, name) in SERVICES {
        let provider = Provider::ALL.into_iter().find(|p| p.service() == *service);
        for secret in secrets.0.iter().filter(|s| s.service == *service) {
            accounts.push(match provider {
                Some(provider) if secret.oauth => subscription(&Source { provider, sandbox: secret.sandbox.clone() }),
                _ => {
                    let id = format!("{service}:{}:key", secret.sandbox.as_deref().unwrap_or_default());
                    (account(id, name, secret.sandbox.clone(), Kind::Connected), None)
                }
            });
        }
    }
    for source in used {
        if !accounts.iter().any(|(_, s)| s.as_ref() == Some(source)) {
            accounts.push(subscription(source));
        }
    }
    if let Some(config) = config
        && config.harness.values().any(|h| h.auth == Some(Auth::Vertex))
    {
        accounts.push((account(VERTEX.into(), "Vertex AI", config.vertex.project.clone(), Kind::Vertex), None));
    }
    accounts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_accounts_are_sbxs_logins_and_keys_and_vertex() {
        let secrets = Secrets::parse(
            r#"{"secrets": [
                {"scope": "global", "type": "service", "name": "openai", "secret": "(oauth configured)"},
                {"scope": "global", "type": "service", "name": "anthropic", "secret": "(oauth configured)"},
                {"scope": "sandbox:claude-work", "type": "service", "name": "anthropic", "secret": "(oauth configured)"},
                {"scope": "global", "type": "service", "name": "openrouter", "secret": "sk-or-****"},
                {"scope": "global", "type": "service", "name": "github", "secret": "gho_****"},
                {"scope": "global", "type": "registry", "name": "openai", "secret": "****"}
            ]}"#,
        )
        .unwrap();
        let config: Config = toml::from_str("[harness.claude]\nauth = 'vertex'\n[vertex]\nproject = 'acme'").unwrap();
        let used = [Source::of("claude").unwrap()];
        let listed = list(&secrets, Some(&config), &used);
        let rows: Vec<(&str, &str, Option<&str>, Kind, bool)> = listed
            .iter()
            .map(|(a, s)| (a.id.as_str(), a.name.as_str(), a.detail.as_deref(), a.kind, s.is_some()))
            .collect();
        assert_eq!(
            rows,
            [
                ("anthropic", "Anthropic", None, Kind::Subscription, true),
                ("anthropic:claude-work", "Anthropic", Some("claude-work"), Kind::Subscription, true),
                ("openai", "OpenAI", None, Kind::Subscription, true),
                ("openrouter::key", "OpenRouter", None, Kind::Connected, false),
                ("vertex", "Vertex AI", Some("acme"), Kind::Vertex, false),
            ]
        );
        assert!(secrets.has_oauth(&secrets.source(Provider::Claude, "claude-work")));
        assert!(secrets.has_oauth(&secrets.source(Provider::Claude, "claude-proj")));
        assert_eq!(secrets.source(Provider::Claude, "claude-work").sandbox.as_deref(), Some("claude-work"));
        assert_eq!(secrets.source(Provider::Claude, "claude-proj").sandbox, None);
        assert_eq!(secrets.source(Provider::Codex, "claude-work").sandbox, None);
    }

    #[test]
    fn an_api_key_has_no_quotas_and_a_login_made_in_a_sandbox_still_counts() {
        let key = r#"{"secrets": [{"scope": "global", "type": "service", "name": "anthropic", "secret": "sk-****"}]}"#;
        let secrets = Secrets::parse(key).unwrap();
        let listed = list(&secrets, None, &[]);
        assert_eq!((listed.len(), listed[0].0.kind, &listed[0].1), (1, Kind::Connected, &None));
        let listed = list(&Secrets::default(), Some(&Config::default()), &[Source::of("codex").unwrap()]);
        assert_eq!((listed.len(), listed[0].0.name.as_str()), (1, "OpenAI"));
        assert_eq!(Secrets::parse("nope"), None);
    }
}
