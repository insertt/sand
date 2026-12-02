//! Sessions of a sandbox. Several agents may run in one sandbox at once; these
//! locks keep what has to happen once per sandbox from happening twice:
//!
//! - **setup**: held while a session brings the sandbox up to its setup, so
//!   that two never change it at once. What removes the sandbox (recreating
//!   it, a switch to a newer image) happens under it, and only while no other
//!   session is attached.
//! - **session**: one per attached session, held for as long as it runs;
//!   listing them says who is attached.
//! - **leader**: held by the one attached session that answers the sandbox's
//!   network prompts and looks for newer images; another takes over when it ends.
//!
//! All are OS file locks, released automatically if sand crashes or is killed.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::log;
use crate::paths::Dirs;
use crate::state;

/// How often a session that does not lead tries to take over.
const TAKE_OVER_EVERY: Duration = Duration::from_secs(2);

fn open(path: &Path) -> Result<File> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))
}

/// Held while this session sets the sandbox up.
pub struct Setup {
    _file: File,
}

/// Takes the setup lock of `sandbox`, waiting for another session's setup to end.
pub fn setup(dirs: &Dirs, sandbox: &str) -> Result<Setup> {
    let path = dirs.locks_dir().join(format!("{sandbox}.setup"));
    let file = open(&path)?;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            log::info(format!("another session is setting sandbox '{sandbox}' up; waiting for it"));
            file.lock().with_context(|| format!("locking {}", path.display()))?;
        }
        Err(TryLockError::Error(e)) => return Err(e).with_context(|| format!("locking {}", path.display())),
    }
    Ok(Setup { _file: file })
}

/// One attached session. Its description sits in a file of its own next to
/// the lock, where others can read it while the lock is held (Windows locks
/// are mandatory).
pub struct SessionLock {
    file: Option<File>,
    lock: PathBuf,
    info: PathBuf,
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        drop(self.file.take());
        let _ = fs::remove_file(&self.info);
        let _ = fs::remove_file(&self.lock);
    }
}

fn sessions_dir(dirs: &Dirs, sandbox: &str) -> PathBuf {
    dirs.locks_dir().join(format!("{sandbox}.sessions"))
}

/// Registers this process as a session attached to `sandbox`. `description`
/// is what others are shown.
pub fn attach(dirs: &Dirs, sandbox: &str, description: &str) -> Result<SessionLock> {
    let dir = sessions_dir(dirs, sandbox);
    let pid = std::process::id();
    let lock = dir.join(format!("{pid}.lock"));
    let info = dir.join(format!("{pid}.info"));
    let file = open(&lock)?;
    file.try_lock().with_context(|| format!("locking {}", lock.display()))?;
    let _ = fs::write(&info, format!("pid {pid}, started at unix time {}, {description}", state::now()));
    Ok(SessionLock { file: Some(file), lock, info })
}

/// The sessions attached to `sandbox`, described. Files left by sessions that
/// died are removed on the way.
pub fn sessions(dirs: &Dirs, sandbox: &str) -> Vec<String> {
    let Ok(entries) = fs::read_dir(sessions_dir(dirs, sandbox)) else { return Vec::new() };
    let mut out: Vec<(u64, String)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "lock") {
            continue;
        }
        let info = path.with_extension("info");
        if is_held(&path) {
            let started = fs::metadata(&path).and_then(|m| m.modified()).ok();
            let order = started.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
            out.push((order, read_holder(&info)));
        } else {
            let _ = fs::remove_file(&info);
            let _ = fs::remove_file(&path);
        }
    }
    out.sort();
    out.into_iter().map(|(_, holder)| holder).collect()
}

/// Fails unless no session is attached to `sandbox`: `what` would pull it out
/// from under them. Called under the setup lock, so that none attaches meanwhile.
pub fn ensure_alone(dirs: &Dirs, sandbox: &str, what: &str) -> Result<()> {
    let mut attached = sessions(dirs, sandbox);
    if handed_over(dirs, sandbox) {
        attached.push("a session handing over to Tern's chat".to_string());
    }
    match attached.len() {
        0 => Ok(()),
        1 => bail!("cannot {what}: sandbox '{sandbox}' has a session attached ({}). Close it first.", attached[0]),
        n => bail!(
            "cannot {what}: sandbox '{sandbox}' has {n} sessions attached:\n  {}\nClose them first.",
            attached.join("\n  ")
        ),
    }
}

/// Held by the session that runs the sandbox's helpers.
pub struct Leader {
    _file: File,
}

/// Takes the lead of `sandbox`, unless another session has it.
pub fn try_lead(dirs: &Dirs, sandbox: &str) -> Option<Leader> {
    let file = open(&dirs.locks_dir().join(format!("{sandbox}.leader"))).ok()?;
    file.try_lock().ok()?;
    Some(Leader { _file: file })
}

/// What a session runs while it leads: started at once when it gets the lead,
/// or later, once the session that leads ends.
pub struct Leadership<T: Send + 'static> {
    stop: Arc<AtomicBool>,
    held: Arc<Mutex<Option<(T, Leader)>>>,
    thread: Option<JoinHandle<()>>,
}

impl<T: Send + 'static> Leadership<T> {
    /// Calls `begin` as soon as this session leads `sandbox`.
    pub fn start(dirs: &Dirs, sandbox: &str, begin: impl FnOnce() -> T + Send + 'static) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let held = Arc::new(Mutex::new(None));
        if let Some(leader) = try_lead(dirs, sandbox) {
            *held.lock().unwrap_or_else(PoisonError::into_inner) = Some((begin(), leader));
            return Self { stop, held, thread: None };
        }
        log::info(
            "another session of this sandbox answers its network prompts; this one takes over when that one ends",
        );
        let (dirs, sandbox) = (dirs.clone(), sandbox.to_string());
        let (flag, slot) = (Arc::clone(&stop), Arc::clone(&held));
        let thread = thread::spawn(move || {
            loop {
                let mut waited = Duration::ZERO;
                while waited < TAKE_OVER_EVERY {
                    if flag.load(Ordering::Relaxed) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(250));
                    waited += Duration::from_millis(250);
                }
                if let Some(leader) = try_lead(&dirs, &sandbox) {
                    let mut slot = slot.lock().unwrap_or_else(PoisonError::into_inner);
                    if !flag.load(Ordering::Relaxed) {
                        *slot = Some((begin(), leader));
                    }
                    return;
                }
            }
        });
        Self { stop, held, thread: Some(thread) }
    }

    /// Stops trying to take over and hands what was started to `end`, if
    /// anything was; the lead is let go once `end` returns.
    pub fn finish<R>(mut self, end: impl FnOnce(T) -> R) -> Option<R> {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let (helpers, leader) = self.held.lock().unwrap_or_else(PoisonError::into_inner).take()?;
        let out = end(helpers);
        drop(leader);
        Some(out)
    }
}

impl<T: Send + 'static> Drop for Leadership<T> {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Held by a session that set `sandbox` up and handed it to Tern's chat, for
/// as long as the chat is open. Its own keep-alive keeps the sandbox running
/// meanwhile, so the `--acp` session Tern starts can skip the setup.
pub struct Handoff {
    _file: File,
}

pub fn hand_over(dirs: &Dirs, sandbox: &str) -> Result<Handoff> {
    let path = dirs.locks_dir().join(format!("{sandbox}.handoff"));
    let file = open(&path)?;
    file.lock().with_context(|| format!("locking {}", path.display()))?;
    Ok(Handoff { _file: file })
}

/// Whether a session that set `sandbox` up is waiting on Tern's chat.
pub fn handed_over(dirs: &Dirs, sandbox: &str) -> bool {
    is_held(&dirs.locks_dir().join(format!("{sandbox}.handoff")))
}

/// Holds `path` for as long as the returned file is open, or `None` when
/// another process holds it.
pub fn try_hold(path: &Path) -> Result<Option<File>> {
    let file = open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e).with_context(|| format!("locking {}", path.display())),
    }
}

/// Holds `path` for as long as the returned file is open, waiting for it.
pub fn hold(path: &Path) -> Result<File> {
    let file = open(path)?;
    file.lock().with_context(|| format!("locking {}", path.display()))?;
    Ok(file)
}

pub fn is_held(path: &Path) -> bool {
    let Ok(file) = OpenOptions::new().write(true).open(path) else { return false };
    matches!(file.try_lock(), Err(TryLockError::WouldBlock))
}

fn read_holder(info: &Path) -> String {
    let holder = fs::read_to_string(info).unwrap_or_default();
    if holder.trim().is_empty() { "another sand process".to_string() } else { holder.trim().to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dirs(tmp: &Path) -> Dirs {
        Dirs { home: tmp.into(), data: tmp.join("data"), config_file: tmp.join("c.toml") }
    }

    // flock locks belong to the open file, so one process can stand in for several.
    #[test]
    fn sessions_attach_side_by_side_and_block_removal() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = dirs(tmp.path());
        assert!(sessions(&dirs, "claude-proj").is_empty());
        ensure_alone(&dirs, "claude-proj", "recreate it").unwrap();
        let first = attach(&dirs, "claude-proj", "in /x/proj").unwrap();
        // Another process would have another pid; this one stands in for it.
        let second = {
            let dir = sessions_dir(&dirs, "claude-proj");
            let (lock, info) = (dir.join("1.lock"), dir.join("1.info"));
            let file = open(&lock).unwrap();
            file.try_lock().unwrap();
            fs::write(&info, "the other one").unwrap();
            SessionLock { file: Some(file), lock, info }
        };
        let attached = sessions(&dirs, "claude-proj");
        assert_eq!(attached.len(), 2, "{attached:?}");
        assert!(attached.iter().any(|h| h.ends_with("in /x/proj")));
        let err = ensure_alone(&dirs, "claude-proj", "recreate it").unwrap_err().to_string();
        assert!(err.contains("2 sessions attached") && err.contains("the other one"), "{err}");
        // A different sandbox is unaffected.
        ensure_alone(&dirs, "codex-proj", "recreate it").unwrap();
        drop(first);
        let err = ensure_alone(&dirs, "claude-proj", "recreate it").unwrap_err().to_string();
        assert!(err.contains("has a session attached (the other one)"), "{err}");
        drop(second);
        ensure_alone(&dirs, "claude-proj", "recreate it").unwrap();
    }

    #[test]
    fn files_of_dead_sessions_are_cleared() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = dirs(tmp.path());
        let dir = sessions_dir(&dirs, "s");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("42.lock"), "").unwrap();
        fs::write(dir.join("42.info"), "gone").unwrap();
        assert!(sessions(&dirs, "s").is_empty());
        assert!(!dir.join("42.lock").exists() && !dir.join("42.info").exists());
    }

    #[test]
    fn setup_is_one_at_a_time() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = dirs(tmp.path());
        let first = setup(&dirs, "s").unwrap();
        let path = dirs.locks_dir().join("s.setup");
        assert!(is_held(&path));
        let waiter = {
            let dirs = dirs.clone();
            thread::spawn(move || setup(&dirs, "s").map(|_| ()))
        };
        thread::sleep(Duration::from_millis(200));
        assert!(!waiter.is_finished());
        drop(first);
        waiter.join().unwrap().unwrap();
    }

    #[test]
    fn the_lead_passes_on_when_the_leader_ends() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = dirs(tmp.path());
        let first = Leadership::start(&dirs, "s", || "first");
        let second = Leadership::start(&dirs, "s", || "second");
        assert_eq!(first.finish(|h| h), Some("first"));
        thread::sleep(TAKE_OVER_EVERY + Duration::from_millis(600));
        assert_eq!(second.finish(|h| h), Some("second"));
        // Nobody leads now, and one that never got the lead has nothing to finish.
        let third = Leadership::start(&dirs, "s", || 3);
        let fourth = Leadership::start(&dirs, "s", || 4);
        assert_eq!(fourth.finish(|h| h), None);
        assert_eq!(third.finish(|h| h), Some(3));
    }

    #[test]
    fn handoff_is_seen_only_while_held() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = dirs(tmp.path());
        assert!(!handed_over(&dirs, "claude-proj"));
        let handoff = hand_over(&dirs, "claude-proj").unwrap();
        assert!(handed_over(&dirs, "claude-proj") && !handed_over(&dirs, "codex-proj"));
        let err = ensure_alone(&dirs, "claude-proj", "recreate it").unwrap_err().to_string();
        assert!(err.contains("Tern's chat"), "{err}");
        drop(handoff);
        assert!(!handed_over(&dirs, "claude-proj"));
    }
}
