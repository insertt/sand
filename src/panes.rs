//! Tern panes for the agent, and Tern's own dialog for sand's questions.
//!
//! When sand runs in a Tern pane, the agent can ask for the panes of that
//! window (`tern_ls`) and for the text one of them shows (`tern_capture`).
//! sand runs the `tern` command line on the host for it; the sandbox has
//! neither `tern` nor Tern's socket. Listing shows names alone; reading a
//! pane is asked about first, once per pane for the session.
//!
//! sand's questions (a host to allow, a directory to mount, a pane to read)
//! are asked in Tern itself when it can: a small block floats over sand's
//! pane, drawn natively by `sand tern-dialog`, and its answer comes back
//! through a file only the host can reach.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::network::Answer;

/// Runs `tern` on the host with these arguments; answers its standard output.
pub type Tern = Box<dyn Fn(&[&str]) -> Result<String, String> + Send>;

/// At most this much of a pane's text goes to the agent: the end of it, where
/// the latest output is.
pub const MAX_CAPTURE: usize = 256 * 1024;

/// How long a question in Tern waits for an answer before it counts as declined.
const DIALOG_TIMEOUT: Duration = Duration::from_secs(300);

/// The block sand runs in, when sand runs in a Tern pane.
pub fn own_pane() -> Option<String> {
    std::env::var("TERN_PANE").ok().filter(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
}

/// `tern` on the host, when sand runs in a Tern pane: commands then work on
/// that pane's window.
pub fn host_tern() -> Option<Tern> {
    own_pane()?;
    let bin = std::env::var_os("SAND_TERN").filter(|b| !b.is_empty()).unwrap_or_else(|| OsString::from("tern"));
    Some(Box::new(move |args: &[&str]| run_tern(&bin, args)))
}

fn run_tern(bin: &OsString, args: &[&str]) -> Result<String, String> {
    let out = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|err| format!("tern: {err}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let said = String::from_utf8_lossy(&out.stderr);
        let said = said.trim();
        Err(if said.is_empty() { format!("tern {} failed ({})", args.join(" "), out.status) } else { said.into() })
    }
}

/// One block of the window, as `tern ls --json` lists it.
#[derive(Clone, Debug, PartialEq)]
pub struct Pane {
    pub id: u64,
    pub session: String,
    pub tab: u64,
    pub title: String,
    pub cwd: Option<String>,
    pub program: Option<String>,
    pub focused: bool,
    pub live: bool,
    /// Its program has ended (Tern keeps a block whose program failed open to read).
    pub exited: bool,
}

impl Pane {
    /// How the pane is named to the person and the agent.
    pub fn label(&self) -> String {
        let title = one_line(&self.title, 120);
        let title = if title.is_empty() { "untitled".to_string() } else { title };
        format!("\u{201c}{title}\u{201d} (session {}, tab {})", one_line(&self.session, 60), self.tab)
    }
}

/// The blocks of the window's sessions in `tern ls --json`; `None` when it
/// does not read as such a listing.
pub fn parse_ls(json: &str) -> Option<Vec<Pane>> {
    let parsed: Value = serde_json::from_str(json).ok()?;
    let text = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
    let mut panes = Vec::new();
    for session in parsed.get("sessions")?.as_array()? {
        let name =
            text(session, "name").or_else(|| session.get("id").map(|id| id.to_string())).unwrap_or_else(|| "?".into());
        for tab in session.get("tabs").and_then(Value::as_array).into_iter().flatten() {
            let number = tab.get("number").and_then(Value::as_u64).unwrap_or(0);
            for block in tab.get("blocks").and_then(Value::as_array).into_iter().flatten() {
                let Some(id) = block.get("id").and_then(Value::as_u64) else { continue };
                panes.push(Pane {
                    id,
                    session: name.clone(),
                    tab: number,
                    title: text(block, "title").unwrap_or_default(),
                    cwd: text(block, "cwd"),
                    program: text(block, "command").or_else(|| text(block, "program")),
                    focused: block.get("focused").and_then(Value::as_bool).unwrap_or(false),
                    live: block.get("live").and_then(Value::as_bool).unwrap_or(true),
                    exited: block.get("exited").is_some_and(|e| !e.is_null()),
                });
            }
        }
    }
    Some(panes)
}

/// The listing the agent reads: one pane a line, its id first.
pub fn listing(panes: &[Pane], own: Option<&str>) -> String {
    if panes.is_empty() {
        return "Tern shows no panes in this window.".into();
    }
    let mut out = String::from(
        "Panes of the Tern window sand runs in. Read one with tern_capture and its id; the user is asked first.\n",
    );
    for pane in panes {
        let mut notes = Vec::new();
        if own == Some(pane.id.to_string().as_str()) {
            notes.push("this agent's own pane".to_string());
        }
        if pane.focused {
            notes.push("focused".into());
        }
        if !pane.live || pane.exited {
            notes.push("exited".into());
        }
        if let Some(program) = &pane.program {
            notes.push(format!("runs {}", one_line(program, 80)));
        }
        if let Some(cwd) = &pane.cwd {
            notes.push(format!("in {}", one_line(cwd, 120)));
        }
        out.push_str(&format!("- {}: {}", pane.id, pane.label()));
        if !notes.is_empty() {
            out.push_str(&format!(" [{}]", notes.join(", ")));
        }
        out.push('\n');
    }
    out
}

/// The last `max` bytes of `text`, cut at a line start where one is near,
/// and whether anything was cut.
pub fn tail(text: &str, max: usize) -> (&str, bool) {
    if text.len() <= max {
        return (text, false);
    }
    let mut start = text.len() - max;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    let rest = &text[start..];
    match rest.find('\n') {
        Some(at) if at < 4096 => (&rest[at + 1..], true),
        _ => (rest, true),
    }
}

fn one_line(text: &str, max: usize) -> String {
    let flat: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let words = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    match words.char_indices().nth(max) {
        Some((at, _)) => format!("{}…", &words[..at]),
        None => words,
    }
}

/// Asks `question` in Tern, in a block floating over sand's pane; `None` when
/// sand does not run in Tern or the block could not be shown, so that the
/// caller asks another way.
pub fn ask_in_tern(question: &str) -> Option<Answer> {
    let own = own_pane()?;
    if std::env::var("SAND_TERN_DIALOG").is_ok_and(|v| v == "0") {
        return None;
    }
    let tern = host_tern()?;
    let exe = std::env::current_exe().ok()?;
    let answer = answer_file();
    let _ = fs::remove_file(&answer);
    let shown = (|| {
        let split = tern(&[
            "split",
            &own,
            "down",
            "--json",
            "--",
            exe.to_str()?,
            "tern-dialog",
            "--answer",
            answer.to_str()?,
            "--",
            question,
        ])
        .ok()?;
        let parsed: Value = serde_json::from_str(&split).ok()?;
        let block = parsed.get("block").map(|b| b.as_str().map_or_else(|| b.to_string(), str::to_string))?;
        Some(block)
    })();
    let Some(block) = shown else {
        let _ = fs::remove_file(&answer);
        return None;
    };
    // Floating over the agent's pane, with the keys, so that it is seen and answered there.
    let _ = tern(&["pip", &block, "--over", &own]);
    let _ = tern(&["focus", &block]);
    let started = Instant::now();
    let said = loop {
        if let Some(said) = fs::read_to_string(&answer).ok().filter(|s| s.ends_with('\n')) {
            break Some(said);
        }
        if started.elapsed() >= DIALOG_TIMEOUT {
            break None;
        }
        // `tern wait` returns once the block's program exits, or within the second.
        let exited = tern(&["wait", &block, "--until", "exit", "--timeout", "1"]).is_ok();
        let gone = exited || !listed(&tern, &block);
        if gone {
            // Its program wrote the answer before exiting, or the block was closed by hand.
            std::thread::sleep(Duration::from_millis(100));
            break fs::read_to_string(&answer).ok();
        }
    };
    let _ = fs::remove_file(&answer);
    if said.is_none() {
        let _ = tern(&["close", &block]);
    }
    let _ = tern(&["focus", &own]);
    match said.as_deref().map(str::trim) {
        Some("allow") => Some(Answer::Allow),
        Some("unsupported") => None,
        _ => Some(Answer::Deny),
    }
}

/// Whether the window still has `block` with its program running; true when
/// that cannot be told, so that only the timeout ends the wait then.
fn listed(tern: &Tern, block: &str) -> bool {
    match tern(&["ls", "--json"]).ok().as_deref().and_then(parse_ls) {
        Some(panes) => panes.iter().any(|p| p.id.to_string() == block && !p.exited),
        None => true,
    }
}

/// A file of the host's own, never one a sandbox mounts.
fn answer_file() -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("sand-dialog-{}-{n}.answer", std::process::id()))
}

/// `sand tern-dialog`: draws `question` with Allow and Deny in this Tern
/// pane and writes `allow`, `deny` or `unsupported` to `answer`. Escape,
/// Ctrl+C and closing the block deny.
pub fn dialog(question: &str, answer: &Path) -> anyhow::Result<i32> {
    use tern_sdk::ui::{self, Actions, Bound, Extent, View, html};
    use tern_sdk::{AskOptions, Font};

    let mut paragraphs = question.split("\n\n");
    let head = paragraphs.next().unwrap_or_default().to_string();
    let body: Vec<&str> = paragraphs.collect();
    let icon = if head.contains("mount") {
        "folder-plus"
    } else if head.contains("pane") {
        "terminal"
    } else {
        "globe"
    };
    let mut card = ui::card()
        .key("card")
        .role("agent.request")
        .tone("warning")
        .icon(icon)
        .head(head)
        .max(Bound::w(Extent::Ch(72.0)));
    for (i, paragraph) in body.iter().enumerate() {
        card = card.child(ui::text(paragraph.to_string()).key(format!("p{i}")));
    }
    let card = card.child(
        ui::row()
            .key("answers")
            .gap("sm")
            .child(ui::button("Allow").key("allow").variant("primary").actions(Actions::new().click("submit")))
            .child(ui::button("Deny").key("deny").actions(Actions::new().click("submit"))),
    );
    let view: View<()> = View::new().main([html::form().key("sand").child(card)]);
    let said = match tern_sdk::ask(view, AskOptions::new().font(Font::Sans))? {
        tern_sdk::Answer::Submitted(s) if s.id == "allow" || s.id.ends_with(".allow") => "allow",
        tern_sdk::Answer::Unsupported => "unsupported",
        _ => "deny",
    };
    // Through a temporary file, so the host never reads half an answer.
    let tmp = answer.with_extension("tmp");
    fs::write(&tmp, format!("{said}\n"))?;
    fs::rename(&tmp, answer)?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LS: &str = r#"{"sessions":[{"id":4,"name":"Default","tabs":[{"id":1,"number":1,"blocks":[
        {"id":35,"title":"me@host:~/w","cwd":"/w","program":"/bin/zsh","command":null,"focused":false,"live":true},
        {"id":43,"title":"tail -F eko.log","cwd":"/w/logs","program":"/bin/sh","command":"tail -F eko.log","focused":true,"live":true,"exited":null}
        ]}]},{"id":5,"name":"eko-logs","tabs":[{"number":2,"blocks":[{"id":7,"title":"","live":true,"exited":3}]}]}],"detached":[]}"#;

    #[test]
    fn the_window_listing_is_read() {
        let panes = parse_ls(LS).unwrap();
        assert_eq!(panes.iter().map(|p| p.id).collect::<Vec<_>>(), [35, 43, 7]);
        assert_eq!(panes[1].program.as_deref(), Some("tail -F eko.log"), "the command over the shell");
        assert_eq!(panes[0].program.as_deref(), Some("/bin/zsh"));
        assert_eq!(panes[2].session, "eko-logs");
        assert_eq!(panes.iter().map(|p| p.exited).collect::<Vec<_>>(), [false, false, true]);
        assert_eq!(panes[2].label(), "\u{201c}untitled\u{201d} (session eko-logs, tab 2)");
        assert!(parse_ls("[]").is_none());
        assert!(parse_ls("not json").is_none());
    }

    #[test]
    fn the_agent_reads_ids_and_names() {
        let text = listing(&parse_ls(LS).unwrap(), Some("35"));
        assert!(
            text.contains("- 35: \u{201c}me@host:~/w\u{201d} (session Default, tab 1) [this agent's own pane"),
            "{text}"
        );
        assert!(text.contains("- 43: ") && text.contains("focused, runs tail -F eko.log, in /w/logs]"), "{text}");
        assert!(text.contains("- 7: ") && text.contains("[exited]"), "{text}");
        assert_eq!(listing(&[], None), "Tern shows no panes in this window.");
    }

    #[test]
    fn long_captures_keep_their_end_from_a_line_start() {
        assert_eq!(tail("short", 10), ("short", false));
        let text = format!("{}\nlast line\n", "x".repeat(100));
        assert_eq!(tail(&text, 15), ("last line\n", true));
        // Never cut inside a character.
        let (cut, _) = tail("ééééé", 3);
        assert_eq!(cut, "é");
    }
}
