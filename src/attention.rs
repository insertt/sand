//! Tells Tern what the session is doing, so that it can say when the session
//! needs the person: OSC 7501, the Program Status Protocol. Tern puts a pane
//! that reports `blocked` in its needs-attention inbox and, while its window is
//! in the background, raises a system notification (Settings › Agents ›
//! Notifications); `done` is a finished turn the person has not seen yet.
//!
//! Inside the sandbox the agent cannot write to the host terminal on its own
//! terms, and Tern sees only sand running in the pane. So the `sand` mod
//! reports what Claude Code does (`session.state`) through the bridge, and the
//! session that leads the sandbox puts it in `status/<session>.json` in sand's
//! own directory for the sandbox, which the sandbox cannot reach; each session
//! watches its own file, since several can share a sandbox. sand's own
//! questions, its cards in the pane, report `blocked` while they wait.
//!
//! The pane carries one record, the root one: an open card wins over what the
//! agent does. Only a session in a Tern pane reports (`SAND_PROGRAM_STATUS=0`
//! turns it off); other terminals raise the agent's own notifications.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use base64::Engine as _;
use serde::{Deserialize, Serialize};

/// The variable by which the agent's mod names the session it reports for,
/// and files its requests under.
pub const SESSION_ENV: &str = "SAND_SESSION";

/// `0` when the session does not report what the agent does (it is not in Tern).
pub const REPORT_ENV: &str = "SAND_REPORT_STATUS";

/// How often a session looks at its status file.
const WATCH_EVERY: Duration = Duration::from_millis(300);

/// A message is one line; Tern shows a short one.
const MAX_MSG: usize = 200;

/// What the agent waits on, as the protocol's `kind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Permission,
    Question,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Permission => "permission",
            Kind::Question => "question",
        }
    }
}

/// What the agent does, as its mod reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Agent {
    Busy,
    Waiting(Kind),
    Idle,
}

/// The report the mod files, and the leader passes on to the session it names.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct Report {
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<String>,
    /// Increasing within one run of the mod: a report older than the last is dropped.
    #[serde(default)]
    pub seq: u64,
}

impl Report {
    /// What the agent does; `None` for a report sand does not know.
    pub fn agent(&self) -> Option<Agent> {
        Some(match self.status.as_str() {
            "busy" => Agent::Busy,
            "idle" => Agent::Idle,
            "waiting" => Agent::Waiting(match self.waiting.as_deref() {
                Some("permission prompt" | "sandbox request" | "worker request") => Kind::Permission,
                _ => Kind::Question,
            }),
            _ => return None,
        })
    }
}

/// A question sand asks in a card in the pane.
#[derive(Clone, Debug, PartialEq)]
struct Ask {
    n: u64,
    kind: Kind,
    title: String,
    msg: String,
}

#[derive(Debug, Default)]
struct Pane {
    /// The agent's name as the protocol's `app` (`claude-code`), while reporting.
    app: Option<String>,
    /// The agent's name as the person knows it (`Claude Code`).
    product: String,
    agent: Option<Agent>,
    /// The agent finished a turn since it was last busy.
    unseen: bool,
    asks: Vec<Ask>,
    /// The last report written: only a change is written again.
    last: Option<String>,
    seq: u64,
    tty: Option<fs::File>,
    file: Option<PathBuf>,
    watching: Option<Arc<AtomicBool>>,
}

static PANE: Mutex<Pane> = Mutex::new(Pane {
    app: None,
    product: String::new(),
    agent: None,
    unseen: false,
    asks: Vec::new(),
    last: None,
    seq: 0,
    tty: None,
    file: None,
    watching: None,
});

fn pane() -> std::sync::MutexGuard<'static, Pane> {
    PANE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether this session reports its status: it runs in a Tern pane.
pub fn wanted() -> bool {
    crate::panes::own_pane().is_some() && !std::env::var("SAND_PROGRAM_STATUS").is_ok_and(|v| v == "0")
}

/// This session's name for the mod, which it files its reports under.
pub fn session_id() -> String {
    std::process::id().to_string()
}

/// Where the leader puts the reports for session `id` of the sandbox in `sandbox_dir`.
pub fn status_file(sandbox_dir: &Path, id: &str) -> PathBuf {
    sandbox_dir.join("status").join(format!("{id}.json"))
}

/// A session id as the mod gives it: sand's process id, nothing that could name another file.
pub fn valid_session(id: &str) -> bool {
    !id.is_empty() && id.len() <= 10 && id.bytes().all(|b| b.is_ascii_digit())
}

/// Starts reporting for this session of `harness`, with the agent's reports
/// read from `file`. Does nothing outside Tern.
pub fn begin(harness: &str, file: PathBuf) {
    if !wanted() || !cfg!(unix) {
        return;
    }
    let Ok(tty) = fs::OpenOptions::new().write(true).open("/dev/tty") else { return };
    let _ = fs::remove_file(&file);
    let stop = Arc::new(AtomicBool::new(false));
    {
        let mut pane = pane();
        *pane = Pane {
            app: Some(app_name(harness)),
            product: crate::tern::product_name(harness).to_string(),
            tty: Some(tty),
            file: Some(file.clone()),
            watching: Some(Arc::clone(&stop)),
            ..Pane::default()
        };
    }
    let _ = thread::Builder::new().name("sand-status".into()).spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            if let Some(report) = fs::read_to_string(&file).ok().and_then(|t| serde_json::from_str::<Report>(&t).ok()) {
                apply(&report);
            }
            thread::sleep(WATCH_EVERY);
        }
    });
}

/// Ends reporting: the pane's record is cleared, so that the shell after sand carries none.
pub fn end() {
    let mut pane = pane();
    if let Some(stop) = pane.watching.take() {
        stop.store(true, Ordering::Relaxed);
    }
    if let Some(file) = pane.file.take() {
        let _ = fs::remove_file(file);
    }
    if pane.last.is_some()
        && let Some(tty) = pane.tty.as_mut()
    {
        let _ = write(tty, "state=clear");
    }
    *pane = Pane::default();
}

/// Takes the agent's report, unless an equal or later one came first.
fn apply(report: &Report) {
    let Some(agent) = report.agent() else { return };
    let mut pane = pane();
    if pane.app.is_none() || report.seq <= pane.seq {
        return;
    }
    pane.seq = report.seq;
    match agent {
        Agent::Busy => pane.unseen = false,
        Agent::Idle if matches!(pane.agent, Some(Agent::Busy | Agent::Waiting(_))) => pane.unseen = true,
        _ => {}
    }
    pane.agent = Some(agent);
    flush(&mut pane);
}

/// Card `n` asks `question` in the pane; `kind` says what it waits on.
pub fn asking(n: u64, kind: Kind, title: &str, question: &str) {
    let mut pane = pane();
    if pane.app.is_none() {
        return;
    }
    pane.asks.push(Ask { n, kind, title: title.to_string(), msg: summary(question) });
    flush(&mut pane);
}

/// Card `n` has its answer, or gave up waiting.
pub fn answered(n: u64) {
    let mut pane = pane();
    let before = pane.asks.len();
    pane.asks.retain(|a| a.n != n);
    if pane.asks.len() != before {
        flush(&mut pane);
    }
}

fn flush(pane: &mut Pane) {
    let Some(body) = body(pane) else { return };
    if pane.last.as_deref() == Some(body.as_str()) {
        return;
    }
    // Nothing reported yet: nothing to clear.
    if pane.last.is_none() && body == "state=clear" {
        return;
    }
    if let Some(tty) = pane.tty.as_mut()
        && write(tty, &body)
    {
        pane.last = Some(body);
    }
}

/// The pane's record: the latest open card, else what the agent does.
fn body(pane: &Pane) -> Option<String> {
    let app = pane.app.as_deref()?;
    let field = |key: &str, value: &str| format!(":{key}={}", base64::engine::general_purpose::STANDARD.encode(value));
    if let Some(ask) = pane.asks.last() {
        return Some(format!(
            "state=blocked:kind={}:app={app}{}{}",
            ask.kind.as_str(),
            field("title", &ask.title),
            field("msg", &ask.msg)
        ));
    }
    let product = &pane.product;
    Some(match pane.agent {
        None => "state=clear".to_string(),
        Some(Agent::Busy) => format!("state=working:app={app}"),
        Some(Agent::Waiting(kind)) => {
            let msg = match kind {
                Kind::Permission => format!("{product} asks for your permission"),
                Kind::Question => format!("{product} waits for your answer"),
            };
            format!("state=blocked:kind={}:app={app}{}", kind.as_str(), field("msg", &msg))
        }
        Some(Agent::Idle) if pane.unseen => {
            format!("state=done:app={app}{}", field("msg", &format!("{product} finished")))
        }
        Some(Agent::Idle) => format!("state=idle:app={app}"),
    })
}

fn write(tty: &mut fs::File, body: &str) -> bool {
    tty.write_all(format!("\x1b]7501;{body}\x1b\\").as_bytes()).and_then(|()| tty.flush()).is_ok()
}

/// The protocol's `app`: a stable machine name.
fn app_name(harness: &str) -> String {
    match harness {
        "claude" => "claude-code".to_string(),
        other => other.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')).collect(),
    }
}

/// A question as one short line: its first paragraph, with the next when that
/// one ends in a colon (`asks to mount a directory: /path`).
fn summary(question: &str) -> String {
    let mut paragraphs = question.split("\n\n").map(str::trim).filter(|p| !p.is_empty());
    let mut line = paragraphs.next().unwrap_or_default().to_string();
    if line.ends_with(':')
        && let Some(next) = paragraphs.next()
    {
        line.push(' ');
        line.push_str(next);
    }
    let line: String = line.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(MAX_MSG) {
        Some((cut, _)) => format!("{}…", &line[..cut]),
        None => line,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b64(s: &str) -> String {
        base64::engine::general_purpose::STANDARD.encode(s)
    }

    fn reporting() -> Pane {
        Pane { app: Some("claude-code".into()), product: "Claude Code".into(), ..Pane::default() }
    }

    #[test]
    fn reports_map_to_agent_states() {
        let r = |status: &str, waiting: Option<&str>| {
            Report { status: status.into(), waiting: waiting.map(str::to_string), seq: 1 }.agent()
        };
        assert_eq!(r("busy", None), Some(Agent::Busy));
        assert_eq!(r("idle", None), Some(Agent::Idle));
        assert_eq!(r("waiting", Some("permission prompt")), Some(Agent::Waiting(Kind::Permission)));
        assert_eq!(r("waiting", Some("sandbox request")), Some(Agent::Waiting(Kind::Permission)));
        assert_eq!(r("waiting", Some("input needed")), Some(Agent::Waiting(Kind::Question)));
        assert_eq!(r("waiting", None), Some(Agent::Waiting(Kind::Question)));
        assert_eq!(r("asleep", None), None);
    }

    #[test]
    fn the_record_follows_the_agent() {
        let mut pane = reporting();
        assert_eq!(body(&pane).as_deref(), Some("state=clear"));
        pane.agent = Some(Agent::Busy);
        assert_eq!(body(&pane).as_deref(), Some("state=working:app=claude-code"));
        pane.agent = Some(Agent::Waiting(Kind::Permission));
        assert_eq!(
            body(&pane).unwrap(),
            format!(
                "state=blocked:kind=permission:app=claude-code:msg={}",
                b64("Claude Code asks for your permission")
            )
        );
        pane.agent = Some(Agent::Idle);
        assert_eq!(body(&pane).as_deref(), Some("state=idle:app=claude-code"));
        pane.unseen = true;
        assert_eq!(body(&pane).unwrap(), format!("state=done:app=claude-code:msg={}", b64("Claude Code finished")));
        assert_eq!(body(&Pane::default()), None, "not reporting");
    }

    #[test]
    fn an_open_card_wins_and_the_latest_shows() {
        let mut pane = reporting();
        pane.agent = Some(Agent::Busy);
        let ask = |n, kind, title: &str| Ask { n, kind, title: title.into(), msg: format!("question {n}") };
        pane.asks.push(ask(1, Kind::Permission, "claude-sand: Mount a directory"));
        pane.asks.push(ask(2, Kind::Question, "New sandbox image"));
        assert_eq!(
            body(&pane).unwrap(),
            format!(
                "state=blocked:kind=question:app=claude-code:title={}:msg={}",
                b64("New sandbox image"),
                b64("question 2")
            )
        );
        pane.asks.pop();
        assert!(body(&pane).unwrap().starts_with("state=blocked:kind=permission:"));
        pane.asks.clear();
        assert_eq!(body(&pane).as_deref(), Some("state=working:app=claude-code"));
    }

    #[test]
    fn questions_become_one_short_line() {
        let q = "Sandbox 'claude-sand' asks to mount a directory of this computer:\n\n/Users/me/notes\n\nread-only\n\nMount it?";
        assert_eq!(summary(q), "Sandbox 'claude-sand' asks to mount a directory of this computer: /Users/me/notes");
        assert_eq!(summary("A new nightly image\nis out.\n\nDownload it?"), "A new nightly image is out.");
        let long = "x".repeat(500);
        assert_eq!(summary(&long).chars().count(), MAX_MSG + 1);
    }

    #[test]
    fn names_are_safe() {
        assert_eq!(app_name("claude"), "claude-code");
        assert_eq!(app_name("my agent:x"), "myagentx");
        assert!(valid_session("4242"));
        assert!(!valid_session("../x") && !valid_session("") && !valid_session("12345678901"));
    }
}
