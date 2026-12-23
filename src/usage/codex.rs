//! Codex's ChatGPT usage endpoint.
use serde_json::Value;

use super::{Banked, Quota, Window};

/// The proxy swaps `proxy-managed` for the ChatGPT login; an API key has no
/// quotas. Someone may also have signed in inside the sandbox.
pub(super) const SCRIPT: &str = r#"PATH="$HOME/.local/bin:$PATH"
if [ "$1" = sbx ]; then
  token=proxy-managed
else
  token=$(tr -d '\n' 2>/dev/null < "${CODEX_HOME:-$HOME/.codex}/auth.json" |
    sed -nE 's/.*"access_token" *: *"([^"]+)".*/\1/p')
  if [ -z "$token" ]; then
    case "${SBX_CRED_OPENAI_MODE:-oauth}" in oauth) token=proxy-managed ;; *) echo no-login; exit 0 ;; esac
  fi
fi
curl -s -m 10 -w '\n%{http_code} %header{retry-after}\n' \
  -H "Authorization: Bearer $token" -H 'Accept: application/json' \
  https://chatgpt.com/backend-api/wham/usage
exit 0"#;

pub(super) fn parse(body: &Value) -> Quota {
    let windows = ["primary_window", "secondary_window"]
        .into_iter()
        .filter_map(|key| {
            let window = &body["rate_limit"][key];
            let resets_at = window["reset_at"]
                .as_u64()
                .or_else(|| crate::state::now().checked_add(window["reset_after_seconds"].as_u64()?));
            Window::new(window["limit_window_seconds"].as_u64()?, window["used_percent"].as_f64()?, resets_at)
        })
        .collect();
    let banked = body["rate_limit_reset_credits"]["available_count"].as_u64().filter(|count| *count > 0);
    Quota { windows, banked: banked.map(|count| Banked { count, expires_at: None }), banked_unknown: false }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn relative_reset_is_anchored_when_fetched() {
        let before = crate::state::now();
        let body = json!({"rate_limit":{"primary_window":{
            "used_percent":55,"limit_window_seconds":18000,"reset_after_seconds":120
        }}});
        let reset = parse(&body).windows[0].resets_at.unwrap();
        assert!((before + 120..=crate::state::now() + 120).contains(&reset));
    }

    #[test]
    fn windows_follow_reported_durations_even_on_a_weekly_only_plan() {
        let mut body = json!({"rate_limit":{
            "primary_window":{"used_percent":12.5,"limit_window_seconds":18000,"reset_at":1793642400,"reset_after_seconds":120},
            "secondary_window":{"used_percent":101,"limit_window_seconds":604800}
        }});
        assert_eq!(
            parse(&body).windows,
            [
                Window { seconds: 18000, used: 12.5, resets_at: Some(1793642400) },
                Window { seconds: 604800, used: 100.0, resets_at: None }
            ]
        );
        body["rate_limit"]["primary_window"] = body["rate_limit"]["secondary_window"].take();
        assert_eq!(parse(&body).windows, [Window { seconds: 604800, used: 100.0, resets_at: None }]);
        assert!(
            parse(&json!({"rate_limit":{"primary_window":{"used_percent":55},"secondary_window":null}}))
                .windows
                .is_empty()
        );
    }

    #[test]
    fn banked_resets_are_counted() {
        let banked = |count: Value| parse(&json!({"rate_limit_reset_credits": {"available_count": count}})).banked;
        assert_eq!(banked(json!(2)), Some(Banked { count: 2, expires_at: None }));
        assert_eq!(banked(json!(0)), None);
        assert_eq!(parse(&json!({"rate_limit_reset_credits": null})).banked, None);
    }
}
