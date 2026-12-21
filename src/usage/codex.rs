//! Codex's ChatGPT usage endpoint. Codex owns credential renewal.
use std::path::Path;

use anyhow::{Context, Result};
use serde_json::Value;

use super::{Answer, Fetched, Window, Windows, agent, fetched, read_usage};

pub(super) fn fetch(dir: &Path) -> Fetched {
    let Ok(text) = std::fs::read_to_string(dir.join("auth.json")) else { return Fetched::NoLogin };
    let Ok(auth) = serde_json::from_str::<Value>(&text) else { return Fetched::NoLogin };
    let Some((token, account)) = login(&auth) else { return Fetched::NoLogin };
    fetched(ask(token, account))
}

fn login(auth: &Value) -> Option<(&str, Option<&str>)> {
    if let Some(mode) = auth["auth_mode"].as_str()
        && mode != "chatgpt"
    {
        return None;
    }
    let tokens = &auth["tokens"];
    let token = tokens["access_token"].as_str()?.trim();
    let account = tokens["account_id"].as_str().filter(|id| !id.is_empty());
    (!token.is_empty()).then_some((token, account))
}

fn ask(token: &str, account: Option<&str>) -> Result<Answer> {
    let mut request = agent()
        .get("https://chatgpt.com/backend-api/wham/usage")
        .header("Authorization", format!("Bearer {token}"))
        .header("Accept", "application/json");
    if let Some(id) = account {
        request = request.header("ChatGPT-Account-Id", id);
    }
    let mut response = request.call().context("asking ChatGPT for Codex usage")?;
    read_usage(&mut response, parse)
}

fn parse(body: &Value) -> Windows {
    ["primary_window", "secondary_window"]
        .into_iter()
        .filter_map(|key| {
            let window = &body["rate_limit"][key];
            let resets_at = window["reset_at"]
                .as_u64()
                .or_else(|| crate::state::now().checked_add(window["reset_after_seconds"].as_u64()?));
            Window::new(window["limit_window_seconds"].as_u64()?, window["used_percent"].as_f64()?, resets_at)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_a_chatgpt_login_supplies_credentials() {
        let mut auth = json!({"auth_mode":"chatgpt","tokens":{"access_token":"token","account_id":"workspace"}});
        assert_eq!(login(&auth), Some(("token", Some("workspace"))));
        auth["auth_mode"] = json!("apikey");
        assert_eq!(login(&auth), None);
        assert_eq!(login(&json!({"tokens":{"access_token":"token"}})), Some(("token", None)));
        assert_eq!(login(&json!({"tokens":{"access_token":" "}})), None);
        let tmp = tempfile::tempdir().unwrap();
        for text in ["proxy-managed", r#"{"OPENAI_API_KEY":"key"}"#, "{}"] {
            std::fs::write(tmp.path().join("auth.json"), text).unwrap();
            assert!(matches!(fetch(tmp.path()), Fetched::NoLogin));
        }
    }

    #[test]
    fn usage_errors_keep_auth_and_retry_outcomes_distinct() {
        let response = |status| {
            ureq::http::Response::builder()
                .status(status)
                .header("retry-after", "120")
                .body(ureq::Body::builder().data("{}"))
                .unwrap()
        };
        let fetch = |status| fetched(read_usage(&mut response(status), parse));
        assert!(matches!(fetch(401), Fetched::Expired(_)));
        assert!(matches!(fetch(429), Fetched::RateLimited(Some(wait)) if wait.as_secs() == 120));
        assert!(matches!(fetch(500), Fetched::Failed(_)));
        assert!(matches!(fetch(200), Fetched::Failed(_)), "missing windows are not zero usage");
    }

    #[test]
    fn relative_reset_is_anchored_when_fetched() {
        let before = crate::state::now();
        let body = json!({"rate_limit":{"primary_window":{
            "used_percent":55,"limit_window_seconds":18000,"reset_after_seconds":120
        }}});
        let reset = parse(&body)[0].resets_at.unwrap();
        assert!((before + 120..=crate::state::now() + 120).contains(&reset));
    }

    #[test]
    fn windows_follow_reported_durations_even_on_a_weekly_only_plan() {
        let mut body = json!({"rate_limit":{
            "primary_window":{"used_percent":12.5,"limit_window_seconds":18000,"reset_at":1793642400,"reset_after_seconds":120},
            "secondary_window":{"used_percent":101,"limit_window_seconds":604800}
        }});
        assert_eq!(
            parse(&body),
            [
                Window { seconds: 18000, used: 12.5, resets_at: Some(1793642400) },
                Window { seconds: 604800, used: 100.0, resets_at: None }
            ]
        );
        body["rate_limit"]["primary_window"] = body["rate_limit"]["secondary_window"].take();
        assert_eq!(parse(&body), [Window { seconds: 604800, used: 100.0, resets_at: None }]);
        assert!(
            parse(&json!({"rate_limit":{"primary_window":{"used_percent":55},"secondary_window":null}})).is_empty()
        );
    }
}
