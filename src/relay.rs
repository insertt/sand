//! Questions for the session they are about. Sessions sharing a sandbox file
//! their requests in one directory, and only the one that leads answers them
//! (`lock::Leadership`), but each question belongs in the pane of the session
//! whose agent asked: the request names it (`SAND_SESSION`). So the leader
//! hands a question for another session to that session, which asks in its
//! own pane (its Tern card, its native surface, or the system dialog) and
//! hands the answer back; what the answer allows the leader then does.
//!
//! Everything goes through files in sand's own directory for the sandbox,
//! which the sandbox cannot reach, so the agent can neither forge an answer
//! nor see a question:
//!
//! ```text
//! asks/<session>/alive        the session: touched while it answers; its Tern pane id, if any
//! asks/<session>/<n>.ask      the leader: {"question": ..., "host_action": ...}
//! asks/<session>/<n>.taken    the session: the same, renamed once it asks
//! asks/<session>/<n>.answer   the session: {"answer": "allow"|"pane"|"deny"|"unavailable", "why": ...}
//! ```
//!
//! A session that does not take a question in a moment, or stops answering
//! while it asks, is taken as gone: the leader asks in its own pane instead.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

use crate::network::{Answer, Confirm};

/// How often a session says it still answers, and how old that may be.
const ALIVE_EVERY: Duration = Duration::from_secs(1);
const ALIVE_FOR: Duration = Duration::from_secs(5);
/// How long the leader waits for a session to take its question.
const TAKE_WITHIN: Duration = Duration::from_secs(3);
/// How often both sides look at the files.
const POLL: Duration = Duration::from_millis(150);

#[derive(Serialize, Deserialize)]
struct Asked {
    question: String,
    /// A command on the host or a pane to read, which the session's Allow all covers.
    #[serde(default)]
    host_action: bool,
}

#[derive(Serialize, Deserialize)]
struct Said {
    answer: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    why: Option<String>,
}

fn dir(sandbox_dir: &Path, session: &str) -> PathBuf {
    sandbox_dir.join("asks").join(session)
}

/// Writes `text` to `path` whole: through a file beside it, renamed.
fn put(path: &Path, text: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, text)?;
    fs::rename(&tmp, path)
}

/// Whether session `session` of the sandbox in `sandbox_dir` answers questions now.
pub fn alive(sandbox_dir: &Path, session: &str) -> bool {
    fs::metadata(dir(sandbox_dir, session).join("alive"))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age < ALIVE_FOR)
}

/// The Tern pane session `session` runs in, while it answers questions.
pub fn pane(sandbox_dir: &Path, session: &str) -> Option<String> {
    if !alive(sandbox_dir, session) {
        return None;
    }
    let id = fs::read_to_string(dir(sandbox_dir, session).join("alive")).ok()?;
    let id = id.trim();
    (!id.is_empty() && id.len() <= 20 && id.bytes().all(|b| b.is_ascii_digit())).then(|| id.to_string())
}

/// Asks `question` in the pane of session `session` and waits for the answer;
/// `None` when that session does not answer, for the caller to ask itself.
pub fn ask(sandbox_dir: &Path, session: &str, question: &str, host_action: bool) -> Option<Answer> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    if !alive(sandbox_dir, session) {
        return None;
    }
    let dir = dir(sandbox_dir, session);
    let stamp = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_millis());
    let name = format!("{}-{stamp}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
    let (ask, taken, answer) =
        (dir.join(format!("{name}.ask")), dir.join(format!("{name}.taken")), dir.join(format!("{name}.answer")));
    let asked = serde_json::to_string(&Asked { question: question.to_string(), host_action }).ok()?;
    put(&ask, &asked).ok()?;
    let started = Instant::now();
    let said = loop {
        if let Some(said) = fs::read_to_string(&answer).ok().and_then(|t| serde_json::from_str::<Said>(&t).ok()) {
            break Some(said);
        }
        let waiting = ask.exists();
        if waiting && started.elapsed() >= TAKE_WITHIN {
            // Not taken: gone, or stuck. Taken back unless it was taken just now.
            if fs::remove_file(&ask).is_ok() {
                break None;
            }
        }
        if !waiting && !taken.exists() && !answer.exists() {
            break None;
        }
        if !waiting && !alive(sandbox_dir, session) {
            break None;
        }
        thread::sleep(POLL);
    };
    for file in [&ask, &taken, &answer] {
        let _ = fs::remove_file(file);
    }
    let said = said?;
    Some(match said.answer.as_str() {
        "allow" => Answer::Allow,
        "pane" => Answer::AllowInPane,
        "unavailable" => Answer::Unavailable(said.why.unwrap_or_else(|| "the session could not ask".into())),
        _ => Answer::Deny,
    })
}

/// Answers the questions the leader hands this session, while the session runs.
pub struct Relay {
    stop: Arc<AtomicBool>,
}

impl Relay {
    /// Answers questions for session `session` of the sandbox in `sandbox_dir`,
    /// asking them with `confirm`. A host action is allowed without asking
    /// while this session approves them all (`network::auto_approve`), a
    /// command in a pane when that was chosen (`network::auto_in_pane`).
    pub fn start(sandbox_dir: &Path, session: &str, pane: Option<String>, confirm: Confirm) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let dir = dir(sandbox_dir, session);
        if fs::create_dir_all(&dir).is_err() {
            return Self { stop };
        }
        // Questions a session of the same id left: nobody waits for them.
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let _ = fs::remove_file(entry.path());
            }
        }
        let confirm = Arc::new(Mutex::new(confirm));
        let flag = stop.clone();
        thread::spawn(move || {
            let mut touched: Option<Instant> = None;
            while !flag.load(Ordering::Relaxed) {
                if touched.is_none_or(|at| at.elapsed() >= ALIVE_EVERY) {
                    let _ = put(&dir.join("alive"), pane.as_deref().unwrap_or_default());
                    touched = Some(Instant::now());
                }
                for ask in pending(&dir) {
                    let taken = ask.with_extension("taken");
                    // Taken back by the leader first: nothing to ask.
                    if fs::rename(&ask, &taken).is_err() {
                        continue;
                    }
                    let confirm = confirm.clone();
                    // Off this thread, which keeps saying the session is alive while the person decides.
                    thread::spawn(move || answer(&taken, &confirm));
                }
                thread::sleep(POLL);
            }
            let _ = fs::remove_dir_all(&dir);
        });
        Self { stop }
    }

    /// Stops answering: the session ended.
    pub fn finish(self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn pending(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else { return Vec::new() };
    let mut asks: Vec<PathBuf> =
        entries.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "ask")).collect();
    asks.sort();
    asks
}

fn answer(taken: &Path, confirm: &Mutex<Confirm>) {
    let Some(asked) = fs::read_to_string(taken).ok().and_then(|t| serde_json::from_str::<Asked>(&t).ok()) else {
        let _ = fs::remove_file(taken);
        return;
    };
    let answer = if asked.host_action && crate::network::auto_approve() {
        // A pane to read takes "pane" as allowed; a command opens in one.
        if crate::network::auto_in_pane() { Answer::AllowInPane } else { Answer::Allow }
    } else {
        // One at a time, as the leader asks them: it waits for each answer.
        let confirm = confirm.lock().unwrap_or_else(PoisonError::into_inner);
        confirm(&asked.question)
    };
    let (word, why) = match answer {
        Answer::Allow => ("allow", None),
        Answer::AllowInPane => ("pane", None),
        Answer::Deny => ("deny", None),
        Answer::Unavailable(why) => ("unavailable", Some(why)),
    };
    let said = serde_json::to_string(&Said { answer: word.into(), why }).unwrap_or_default();
    let _ = put(&taken.with_extension("answer"), &said);
    let _ = fs::remove_file(taken);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_question_is_asked_in_the_session_it_is_for() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(ask(tmp.path(), "42", "q?", false), None, "no such session: the caller asks");
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = asked.clone();
        let relay = Relay::start(
            tmp.path(),
            "42",
            Some("17".into()),
            Box::new(move |q| {
                seen.lock().unwrap().push(q.to_string());
                if q.contains("run") { Answer::AllowInPane } else { Answer::Deny }
            }),
        );
        let start = Instant::now();
        while !alive(tmp.path(), "42") {
            assert!(start.elapsed() < Duration::from_secs(3));
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(pane(tmp.path(), "42").as_deref(), Some("17"));
        assert_eq!(ask(tmp.path(), "42", "run it?", true), Some(Answer::AllowInPane));
        assert_eq!(ask(tmp.path(), "42", "mount it?", false), Some(Answer::Deny));
        assert_eq!(*asked.lock().unwrap(), ["run it?", "mount it?"]);
        relay.finish();
        let start = Instant::now();
        while dir(tmp.path(), "42").exists() {
            assert!(start.elapsed() < Duration::from_secs(3));
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(ask(tmp.path(), "42", "q?", false), None, "ended: the caller asks");
    }

    #[test]
    fn a_session_that_does_not_take_the_question_is_gone() {
        let tmp = tempfile::tempdir().unwrap();
        // Says it is alive, but nothing takes questions.
        fs::create_dir_all(dir(tmp.path(), "7")).unwrap();
        put(&dir(tmp.path(), "7").join("alive"), "").unwrap();
        let start = Instant::now();
        assert_eq!(ask(tmp.path(), "7", "q?", false), None);
        assert!(start.elapsed() >= TAKE_WITHIN);
        assert!(pending(&dir(tmp.path(), "7")).is_empty(), "the question was taken back");
    }
}
