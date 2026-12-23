//! Claude's subscription limits and banked resets.
//!
//! Claude Code over ACP reports a rate limit's state but not how much of it
//! is spent, so the usage endpoint is asked itself.
use serde_json::Value;

use super::{Banked, Quota, Window, Windows};

/// Asks as Claude Code does, by its name: Anthropic tells other clients that
/// they are not eligible for banked resets (`cedar_ember`). The version is
/// the sandbox's own Claude Code's.
///
/// The banked resets are asked for only when `$2` says so, and the windows by
/// themselves when that is refused: the one must not cost the other.
pub(super) const SCRIPT: &str = r#"PATH="$HOME/.local/bin:$PATH"
if [ "$1" = sbx ]; then
  token=sk-ant-oat01-proxy-managed
else
  login="${CLAUDE_CONFIG_DIR:-$HOME/.claude}/.credentials.json"
  token=$(tr -d '\n' 2>/dev/null < "$login" |
    sed -nE 's/.*"claudeAiOauth" *: *\{[^}]*"accessToken" *: *"([^"]+)".*/\1/p')
  [ -n "$token" ] || { echo no-login; exit 0; }
fi
version=$(claude --version 2>/dev/null | sed -nE 's/^([0-9]+\.[0-9]+\.[0-9]+).*/\1/p' | head -n 1)
ask() {
  curl -s -m 8 -w '\n%{http_code} %header{retry-after}\n' \
    -A "claude-cli/${version:-2.1.336} (external, cli)" \
    -H "Authorization: Bearer $token" -H 'anthropic-beta: oauth-2025-04-20' \
    -H 'Accept: application/json' -H 'Content-Type: application/json' \
    "https://api.anthropic.com/api/oauth/usage?$1"
}
if [ "$2" = banked ]; then
  answer=$(ask 'cedar_ember=1&skip_spend=1')
  case "$(printf '%s\n' "$answer" | tail -n 1)" in
    200*) printf '%s\n' "$answer"; exit 0 ;;
  esac
fi
ask 'skip_spend=1'
exit 0"#;

/// The 5-hour and weekly windows' utilization, which the endpoint gives in
/// percent, and the resets not used yet.
pub(super) fn parse(body: &Value) -> Quota {
    let windows: Windows = [("five_hour", 18_000), ("seven_day", 604_800)]
        .into_iter()
        .filter_map(|(name, seconds)| {
            let window = &body[name];
            Window::new(seconds, window["utilization"].as_f64()?, time(&window["resets_at"]))
        })
        .collect();
    let program = &body["cedar_ember"];
    Quota { windows, banked: banked(program, crate::state::now()), banked_unknown: program.is_null() }
}

fn time(value: &Value) -> Option<u64> {
    value.as_str().and_then(crate::activity::parse_timestamp).and_then(|at| u64::try_from(at).ok())
}

/// The grants that have resets left and have not run out.
fn banked(program: &Value, now: u64) -> Option<Banked> {
    let left: Vec<(u64, Option<u64>)> = program["grants"]
        .as_array()?
        .iter()
        .map(|grant| (grant["resets_left"].as_u64().unwrap_or(0), time(&grant["ends_at"])))
        .filter(|(count, ends)| *count > 0 && ends.is_none_or(|at| at > now))
        .collect();
    let count = left.iter().fold(0u64, |sum, (count, _)| sum.saturating_add(*count));
    (count > 0).then(|| Banked { count, expires_at: left.iter().filter_map(|(_, ends)| *ends).min() })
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
    fn the_windows_are_read_in_percent() {
        let body = json!({
            "five_hour": {"utilization": 23.0, "resets_at": "2026-11-02T18:00:00Z"},
            "seven_day": {"utilization": 41.5, "resets_at": "2026-11-06T09:00:00Z"},
            "seven_day_opus": {"utilization": 3.0, "resets_at": null},
        });
        assert_eq!(
            parse(&body).windows,
            [
                Window { seconds: 18_000, used: 23.0, resets_at: Some(1793642400) },
                Window { seconds: 604_800, used: 41.5, resets_at: Some(1793955600) }
            ]
        );
        let body = json!({"five_hour": null, "seven_day": {"utilization": 120, "resets_at": null}});
        assert_eq!(parse(&body).windows, [Window { seconds: 604_800, used: 100.0, resets_at: None }]);
        assert!(parse(&json!({"five_hour": null, "seven_day": null})).windows.is_empty());
    }

    #[test]
    fn an_answer_without_the_program_does_not_say_there_are_no_banked_resets() {
        let answer = |program: Value| parse(&json!({"five_hour": {"utilization": 1}, "cedar_ember": program}));
        assert!(answer(json!(null)).banked_unknown);
        let none = answer(json!({"eligible": true, "grants": []}));
        assert!(!none.banked_unknown && none.banked.is_none());
    }

    #[test]
    fn banked_resets_are_those_left_and_not_expired() {
        // As Anthropic answers, cut to what is read.
        let grant =
            |left: u64, ends: Value| json!({"id": "g", "resets_total": 2, "resets_left": left, "ends_at": ends});
        let program = |grants: Value| json!({"eligible": true, "grants": grants});
        let now = 1793642400; // 2026-11-02T18:00:00Z
        let (soon, later, past) =
            (json!("2026-11-02T19:00:00+00:00"), json!("2026-11-06T09:00:00+00:00"), json!("2026-11-02T18:00:00Z"));
        assert_eq!(
            banked(&program(json!([grant(1, later.clone()), grant(2, soon), grant(1, past), grant(0, later)])), now),
            Some(Banked { count: 3, expires_at: Some(now + 3600) })
        );
        assert_eq!(banked(&program(json!([grant(1, json!(null))])), now), Some(Banked { count: 1, expires_at: None }));
        assert_eq!(banked(&program(json!([])), now), None);
        assert_eq!(banked(&json!({"eligible": false, "ineligible_reason": "surface", "grants": []}), now), None);
        assert_eq!(banked(&json!(null), now), None);
    }
}
