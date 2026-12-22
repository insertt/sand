//! What fills the context window. ACP only reports how much of it is used, so
//! for Claude Code sand asks a second `claude` in the sandbox: it opens a copy
//! of the session, which it never saves, and answers Claude Code's own
//! `get_context_usage` from the last response's usage and local estimates,
//! without a request to the model. It loads no MCP servers and runs no hooks,
//! so what the servers' tools take counts as messages.

use std::ffi::OsString;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use serde_json::Value;

use crate::sbx::Sbx;

/// Run by `bash -lc` in the session's directory, with the session as `$1` and
/// its model, if known, as `$2`. A session nothing was said in is not saved
/// yet: a new one then stands in for it, as it starts with the same.
pub const SCRIPT: &str = r#"
model=$2
errors=$(mktemp) || exit 1
trap 'rm -f "$errors"' EXIT
ask() {
  printf '%s\n' '{"type":"control_request","request_id":"sand","request":{"subtype":"get_context_usage","detail":"summary"}}' |
    timeout 14 claude -p --input-format stream-json --output-format stream-json --verbose \
      --no-session-persistence --strict-mcp-config --settings '{"disableAllHooks":true}' \
      ${model:+--model "$model"} "$@" 2>"$errors" | grep -m1 '"control_response"'
}
ask --resume "$1" --fork-session || { grep -q 'No conversation found' "$errors" && ask; }
"#;

const WAIT: Duration = Duration::from_secs(30);
const MAX_BYTES: usize = 4 * 1024 * 1024;

/// One kind of content in the window, by Claude Code's estimate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Category {
    /// Claude Code's id for it (`system_prompt`), empty from one too old to send it.
    pub id: String,
    pub name: String,
    pub tokens: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Breakdown {
    /// What takes room in the window, in Claude Code's order.
    pub categories: Vec<Category>,
    pub window: u64,
    /// Where the conversation gets compacted, in tokens; `None` with that off.
    pub threshold: Option<u64>,
}

impl Breakdown {
    /// The tokens it adds up to, by the estimate.
    pub fn used(&self) -> u64 {
        self.categories.iter().map(|c| c.tokens).sum()
    }

    /// The compaction threshold in a window of `size` tokens. None for another
    /// model's window: the threshold came with the model the copy ran.
    pub fn threshold(&self, size: u64) -> Option<u64> {
        // Claude Code and its adapter can differ a little on the same window (967k, 1M).
        let same = self.window.abs_diff(size) <= size / 10;
        self.threshold.filter(|at| same && *at > 0 && *at < size)
    }

    /// Splits `used` by the categories' estimated shares, the parts adding up
    /// to it: the estimates are a little off what the agent reports.
    pub fn split(&self, used: u64) -> Vec<(&Category, u64)> {
        let total: u128 = self.categories.iter().map(|c| u128::from(c.tokens)).sum();
        if total == 0 {
            return Vec::new();
        }
        let (mut seen, mut given) = (0u128, 0u64);
        self.categories
            .iter()
            .map(|c| {
                seen += u128::from(c.tokens);
                let upto = u64::try_from(u128::from(used) * seen / total).unwrap_or(used);
                let part = upto - given;
                given = upto;
                (c, part)
            })
            .collect()
    }
}

/// Asks for the breakdown of `session`, running `model`, with `launch`, the `sbx exec` of
/// [`SCRIPT`]. Blocks for a second or so.
pub fn read(sbx: &Sbx, mut launch: Vec<OsString>, session: &str, model: &str) -> Result<Breakdown> {
    launch.extend([session.into(), model.into()]);
    let out = sbx.capture_bounded(launch, MAX_BYTES, WAIT)?;
    parse(&String::from_utf8_lossy(&out))
}

fn parse(line: &str) -> Result<Breakdown> {
    let message: Value = serde_json::from_str(line.trim()).context("reading Claude Code's context usage")?;
    let usage = &message["response"]["response"];
    let (Some(rows), Some(window)) = (usage["categories"].as_array(), usage["rawMaxTokens"].as_u64()) else {
        bail!("Claude Code sent no context usage");
    };
    let categories = rows
        .iter()
        // The rest is free room, the compaction's reserve and tools not loaded yet.
        .filter(|c| c["kind"] == "used")
        .map(|c| Category {
            id: c["id"].as_str().unwrap_or_default().to_string(),
            name: c["name"].as_str().unwrap_or("Other").to_string(),
            tokens: c["tokens"].as_u64().unwrap_or(0),
        })
        .filter(|c| c.tokens > 0)
        .collect();
    let compacts = usage["isAutoCompactEnabled"] == true;
    Ok(Breakdown { categories, window, threshold: usage["autoCompactThreshold"].as_u64().filter(|_| compacts) })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn answer(compacts: bool) -> String {
        json!({"type": "control_response", "response": {"subtype": "success", "request_id": "sand", "response": {
            "categories": [
                {"id": "system_prompt", "name": "System prompt", "tokens": 3000, "kind": "used"},
                {"id": "system_tools_deferred", "name": "System tools (deferred)", "tokens": 9000, "kind": "deferred"},
                {"id": "skills", "name": "Skills", "tokens": 0, "kind": "used"},
                {"id": "messages", "name": "Messages", "tokens": 7000, "kind": "used"},
                {"id": "autocompact_buffer", "name": "Autocompact buffer", "tokens": 33000, "kind": "buffer"},
                {"id": "free_space", "name": "Free space", "tokens": 157000, "kind": "free"}],
            "rawMaxTokens": 200000, "autoCompactThreshold": 167000, "isAutoCompactEnabled": compacts}}})
        .to_string()
    }

    #[test]
    fn only_what_takes_room_in_the_window_is_a_category() {
        let b = parse(&answer(true)).unwrap();
        let ids: Vec<&str> = b.categories.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["system_prompt", "messages"]);
        assert_eq!((b.window, b.threshold), (200_000, Some(167_000)));
        assert_eq!(parse(&answer(false)).unwrap().threshold, None, "no compaction, no threshold");
        assert_eq!(b.used(), 10_000);
        assert!(parse("").is_err());
        assert!(parse(r#"{"response":{"subtype":"error","error":"unknown"}}"#).is_err());
    }

    #[test]
    fn the_split_adds_up_to_what_the_agent_reports() {
        let b = parse(&answer(true)).unwrap();
        let parts: Vec<u64> = b.split(10_001).iter().map(|(_, n)| *n).collect();
        assert_eq!(parts, [3000, 7001]);
        assert!(Breakdown::default().split(5).is_empty());
    }

    #[test]
    fn another_models_window_has_no_known_threshold() {
        let b = parse(&answer(true)).unwrap();
        assert_eq!(b.threshold(200_000), Some(167_000));
        assert_eq!(b.threshold(1_000_000), None);
        let mut long = b;
        (long.window, long.threshold) = (967_000, Some(934_000));
        assert_eq!(long.threshold(1_000_000), Some(934_000));
    }
}
