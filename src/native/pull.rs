//! A manual GitHub lookup for the branch chip. Like Tern's own lookup,
//! let gh resolve the checked-out branch, including forks, in the workspace.
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

#[derive(Clone, Debug, Default, PartialEq)]
pub enum State {
    #[default]
    Idle,
    Reading(Arc<()>),
    Ready(Pull),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Pull {
    pub number: u64,
    pub url: String,
    pub title: String,
    pub ci: &'static str,
    pub tone: &'static str,
}

pub fn read(dir: &Path) -> Result<Pull, &'static str> {
    let child = Command::new("gh")
        .current_dir(dir)
        .env_remove("GH_REPO")
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .args([
            "pr",
            "view",
            "--json",
            "number,url,title,state,isDraft,baseRefName,headRefName,reviewDecision,statusCheckRollup",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|_| "Install the GitHub CLI (gh) on the host to check pull requests")?;
    let out = crate::sbx::read_bounded(child, 1 << 20, Duration::from_secs(12), "gh")
        .map_err(|_| "Could not find a pull request. Check the branch and gh authentication on the host")?;
    parse(&out).ok_or("GitHub returned no usable pull request for this branch")
}

/// gh picks the pull request by what the checkout tracks, so its branch can
/// have another name than the local one.
fn parse(out: &[u8]) -> Option<Pull> {
    let data: Value = serde_json::from_slice(out).ok()?;
    let number = data["number"].as_u64()?;
    let url = data["url"].as_str()?;
    if number == 0
        || !url.starts_with("https://")
        || !url.ends_with(&format!("/pull/{number}"))
        || url.contains(['\\', '@'])
        || url.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    let mut passed = 0;
    let mut failed = 0;
    let mut pending = 0;
    let mut skipped = 0;
    for check in data["statusCheckRollup"].as_array().into_iter().flatten() {
        let outcome = check["state"].as_str().or_else(|| check["conclusion"].as_str()).unwrap_or_default();
        match outcome {
            "SUCCESS" => passed += 1,
            "NEUTRAL" | "SKIPPED" => skipped += 1,
            "FAILURE" | "ERROR" | "ACTION_REQUIRED" | "CANCELLED" | "TIMED_OUT" | "STARTUP_FAILURE" | "STALE" => {
                failed += 1
            }
            _ => pending += 1,
        }
    }
    let (ci, tone) = if failed > 0 {
        ("CI failed", "error")
    } else if pending > 0 {
        ("CI pending", "warning")
    } else if passed > 0 {
        ("CI passed", "success")
    } else if skipped > 0 {
        ("CI skipped", "muted")
    } else {
        ("No checks", "muted")
    };
    let review = match data["reviewDecision"].as_str() {
        Some("APPROVED") => "approved",
        Some("CHANGES_REQUESTED") => "changes requested",
        Some("REVIEW_REQUIRED") => "review required",
        _ => "no review decision",
    };
    let state = match data["state"].as_str()? {
        "CLOSED" => "closed",
        "MERGED" => "merged",
        "OPEN" if data["isDraft"] == true => "draft",
        "OPEN" => "open",
        _ => return None,
    };
    let title = data["title"].as_str()?;
    let head = data["headRefName"].as_str()?;
    let base = data["baseRefName"].as_str()?;
    Some(Pull {
        number,
        url: url.into(),
        ci,
        tone,
        title: format!(
            "#{number} {title}\n{head} → {base} · {state} · {review}\n{passed} passed · {failed} failed · {pending} pending · {skipped} skipped"
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn answer(checks: Value) -> Value {
        json!({"headRefName":"fix","baseRefName":"main","title":"Fix parser","number":23,
               "url":"https://github.com/o/r/pull/23","isDraft":true,"state":"OPEN",
               "reviewDecision":"CHANGES_REQUESTED","statusCheckRollup":checks})
    }

    #[test]
    fn checks_and_legacy_statuses_count_together() {
        for (checks, ci) in [
            (json!([]), "No checks"),
            (json!([{"conclusion":"SKIPPED"}]), "CI skipped"),
            (json!([{"conclusion":"SUCCESS"},{"state":"SUCCESS"}]), "CI passed"),
            (json!([{"status":"IN_PROGRESS","conclusion":""},{"state":"SUCCESS"}]), "CI pending"),
            (json!([{"conclusion":"CANCELLED"},{"state":"PENDING"}]), "CI failed"),
            (json!([{"state":"ERROR"},{"conclusion":"SUCCESS"}]), "CI failed"),
        ] {
            let pull = parse(answer(checks).to_string().as_bytes()).unwrap();
            assert_eq!(pull.ci, ci);
            assert!(pull.title.contains("fix → main · draft · changes requested"));
        }
    }

    #[test]
    fn rejects_incomplete_answers_and_invalid_links() {
        let mut data = answer(json!([]));
        assert!(parse(data.to_string().as_bytes()).is_some());
        assert!(parse(b"{}").is_none());
        for url in ["file:///tmp/pull/23", "https://github.com/o/r/pull/99", "https://github.com@other/pull/23"] {
            data["url"] = url.into();
            assert!(parse(data.to_string().as_bytes()).is_none());
        }
    }
}
