//! Looks for a newer nightly image while a session runs, instead of asking the
//! registry before every launch. When the sandbox's image has a new build, a
//! card asks whether to download it (or, with `nightly_updates = "auto"`, it
//! downloads right away), the download runs in the background, and once the
//! image is loaded a card asks whether to restart sand on it. Restarting ends
//! the session and runs sand again, which recreates the sandbox from the new
//! image, keeping its mounts, MCP servers and conversation history.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};

use crate::config::NightlyUpdates;
use crate::paths::Dirs;
use crate::sbx::Sbx;
use crate::{image, registry, state};

/// Set by sand for the sand it restarts: the build of the nightly image to
/// recreate the sandbox from, which the session downloaded and the person
/// chose to switch to.
const SWITCH_ENV: &str = "SAND_SWITCH_IMAGE";

/// How long a session runs before the first look, so that setup's own
/// requests come first.
const FIRST_LOOK: Duration = Duration::from_secs(20);
/// How often a long session looks again.
const LOOK_EVERY: Duration = Duration::from_secs(3 * 60 * 60);
/// A look that failed (no network) is tried again sooner.
const RETRY_AFTER: Duration = Duration::from_secs(15 * 60);

/// The build the person chose to restart on, once they have.
static RESTART: Mutex<Option<String>> = Mutex::new(None);

/// Set when the person asks to be offered the restart again (the status's
/// "new image ready" clicked after "Later").
static AGAIN: AtomicBool = AtomicBool::new(false);

/// What the status shows of the newer image: how its download goes, or that it is ready.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub text: String,
    /// Downloaded and loaded: clicking it offers the restart again ([`offer_again`]).
    pub ready: bool,
}

impl Status {
    fn busy(text: impl Into<String>) -> Option<Self> {
        Some(Self { text: text.into(), ready: false })
    }

    fn ready(text: impl Into<String>) -> Option<Self> {
        Some(Self { text: text.into(), ready: true })
    }
}

/// Asks the updater to offer the restart on the image it has ready again,
/// even after "Later"; nothing happens when no image is ready.
pub fn offer_again() {
    AGAIN.store(true, Ordering::SeqCst);
}

/// Asks a question with buttons that say yes and no: `Some(true)` for yes.
pub type Ask = Box<dyn Fn(&str, &str, &str) -> Option<bool> + Send>;

/// How the updater talks to the person: the session's own cards.
pub struct Ui {
    /// Asks `question` with buttons that say `yes` and `no`; `None` when
    /// nobody can be asked (the session ended, or there is no way to ask).
    pub ask: Ask,
    /// Shows how the download goes, or that the image is ready (`None`: nothing to show).
    pub status: Box<dyn Fn(Option<Status>) + Send>,
    /// Ends the session, for sand to restart on the new image.
    pub end: Box<dyn Fn() + Send>,
}

/// The updater's way to the person while the agent's terminal UI owns the
/// terminal: a card at the top of sand's Tern pane; in another terminal a row
/// in the agent's own UI (`inline`, when its mod runs), else the system dialog.
/// `SAND_CONFIRM`, which replaces the system dialog, replaces the row too.
/// Nothing is printed. A restart sets `end`, which the attached session watches.
pub fn terminal_ui(end: Arc<AtomicBool>, inline: Option<crate::network::Inline>) -> Ui {
    let inline = inline.filter(|_| env::var_os("SAND_CONFIRM").is_none_or(|c| c.is_empty()));
    Ui {
        ask: Box::new(move |question, yes, no| match crate::panes::ask_in_tern_with(question, yes, no) {
            Some(said) => said,
            // Forging this answer gives the agent nothing: an update, or none.
            None if inline.is_some() => inline.as_ref().and_then(|i| i.ask(question, yes, no)),
            None => match crate::network::confirm(question) {
                crate::network::Answer::Allow | crate::network::Answer::AllowInPane => Some(true),
                // The dialog's own timeout says Deny too: that is "not now", never "skip".
                crate::network::Answer::Deny | crate::network::Answer::Unavailable(_) => None,
            },
        }),
        status: Box::new(|_| {}),
        end: Box::new(move || end.store(true, Ordering::SeqCst)),
    }
}

/// The sandbox whose image the updater watches.
#[derive(Clone)]
pub struct Watch {
    pub dirs: Dirs,
    pub sbx: Sbx,
    pub sandbox: String,
    pub image: String,
    /// The agent's name, as the person knows it (`Claude Code`).
    pub product: String,
    pub mode: NightlyUpdates,
}

/// The updater's thread; dropping it stops the looking. A download still
/// under way ends with sand; the next one removes what it left behind.
pub struct Updater {
    stop: Arc<AtomicBool>,
}

impl Drop for Updater {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Makes the updater's [`Ui`]; `None` while there is no way to ask yet.
pub type MakeUi = Box<dyn FnMut() -> Option<Ui> + Send>;

/// Starts looking for newer builds of `watch.image`; `None` when the config turns it off.
pub fn start(watch: Watch, ui: Ui) -> Option<Updater> {
    let mut ui = Some(ui);
    start_with(watch, Box::new(move || ui.take()))
}

/// Like [`start`], with a UI made on the updater's thread when it first
/// looks, and made again a little later for as long as it cannot be: the
/// native surface may not be ready when the session becomes primary.
pub fn start_with(watch: Watch, make_ui: MakeUi) -> Option<Updater> {
    if watch.mode == NightlyUpdates::Off {
        return None;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = Arc::clone(&stop);
    thread::Builder::new().name("sand-update".into()).spawn(move || run(&watch, make_ui, &stopped)).ok()?;
    Some(Updater { stop })
}

/// How soon the updater tries again to make its UI.
const UI_RETRY: Duration = Duration::from_secs(5);

/// Waits until `until`, then makes the UI, trying again every `retry` while
/// it cannot be made (said once with `waiting`); `None` once the session ends.
fn make(
    make_ui: &mut MakeUi,
    mut until: Instant,
    retry: Duration,
    stop: &AtomicBool,
    waiting: &dyn Fn(),
) -> Option<Ui> {
    let mut said = false;
    loop {
        if sleep(until, stop) == Woke::Stopped {
            return None;
        }
        if let Some(ui) = make_ui() {
            return Some(ui);
        }
        if !said {
            said = true;
            waiting();
        }
        until = Instant::now() + retry;
    }
}

fn run(watch: &Watch, mut make_ui: MakeUi, stop: &AtomicBool) {
    let mut offered = None;
    // The build downloaded and loaded, which the person may ask to be offered again.
    let mut ready = None;
    // `$SAND_UPDATE_DELAY`: seconds before the first look.
    let first = env::var("SAND_UPDATE_DELAY").ok().and_then(|s| s.parse().ok()).map_or(FIRST_LOOK, Duration::from_secs);
    let waiting = || note(watch, "nowhere to ask yet; trying again shortly");
    let Some(ui) = make(&mut make_ui, Instant::now() + first, UI_RETRY, stop, &waiting) else { return };
    let ui = &ui;
    // Made: the first look is due.
    let mut until = Instant::now();
    loop {
        let looked = match sleep(until, stop) {
            Woke::Stopped => return,
            Woke::Again => match ready.clone() {
                // Asked again: the time left to the next look stays as it was.
                Some(latest) => {
                    offered = None;
                    offer(watch, ui, latest, &mut offered)
                }
                None => continue,
            },
            Woke::Due => match look(watch, ui, stop, &mut offered, &mut ready) {
                Err(err) => {
                    note(watch, &format!("failed: {err:#}"));
                    // An image still ready stays offered.
                    (ui.status)(ready.as_ref().and(Status::ready("new image ready")));
                    until = Instant::now() + RETRY_AFTER;
                    continue;
                }
                looked => {
                    until = Instant::now() + LOOK_EVERY;
                    looked
                }
            },
        };
        match looked {
            Ok(Looked::Restart) => return,
            Ok(Looked::Done) => {}
            Err(err) => note(watch, &format!("failed: {err:#}")),
        }
    }
}

/// Why [`sleep`] returned.
#[derive(Debug, PartialEq, Eq)]
enum Woke {
    /// The session ended.
    Stopped,
    /// The person asked to be offered the restart again.
    Again,
    /// Time for the next look.
    Due,
}

/// Sleeps until `until`, unless the session ends or the person asks to be
/// offered the restart again first.
fn sleep(until: Instant, stop: &AtomicBool) -> Woke {
    loop {
        if stop.load(Ordering::Relaxed) {
            return Woke::Stopped;
        }
        if AGAIN.swap(false, Ordering::SeqCst) {
            return Woke::Again;
        }
        if Instant::now() >= until {
            return Woke::Due;
        }
        thread::sleep(Duration::from_millis(250));
    }
}

enum Looked {
    Done,
    Restart,
}

/// What the sandbox runs, against what the registry has.
#[derive(Debug, PartialEq, Eq)]
enum Behind {
    /// The sandbox runs the latest build, or the person skipped it.
    No,
    /// The sandbox runs an older build (or a sandbox image other than the nightly one).
    Yes { running: String },
}

fn behind(sandbox: &state::SandboxState, image: &str, latest: &str) -> Behind {
    let on_nightly = sandbox.template.as_deref() == Some(image);
    // A sandbox created from a template of its own stays on it.
    if sandbox.template.is_some() && !on_nightly {
        return Behind::No;
    }
    if on_nightly && sandbox.image_digest.as_deref() == Some(latest) {
        return Behind::No;
    }
    if sandbox.declined_digest.as_deref() == Some(latest) {
        return Behind::No;
    }
    let running = match (&sandbox.image_digest, on_nightly) {
        (Some(digest), true) => registry::short(digest).to_string(),
        (None, true) => "an unknown build".to_string(),
        (_, false) => "sbx's default image".to_string(),
    };
    Behind::Yes { running }
}

fn look(
    watch: &Watch,
    ui: &Ui,
    stop: &AtomicBool,
    offered: &mut Option<String>,
    ready: &mut Option<String>,
) -> Result<Looked> {
    let Watch { dirs, sbx, sandbox, image, product, mode } = watch;
    let current = state::load(dirs, sandbox)?.ok_or_else(|| anyhow!("sand has no record of '{sandbox}'"))?;
    let mut latest = registry::digest(image)?;
    let Behind::Yes { running } = behind(&current, image, &latest) else { return Ok(Looked::Done) };
    note(watch, &format!("{image} has build {latest}; the sandbox runs {running}"));

    if image::loaded(dirs, image).as_deref() != Some(latest.as_str()) {
        if *mode == NightlyUpdates::Ask {
            let question = format!(
                "A newer nightly image is available for sandbox '{sandbox}'\n\n\
                 {image} has a new build ({}); the sandbox runs {running}.\n\n\
                 Download it in the background? {product} keeps running, and sand asks again before it switches.",
                registry::short(&latest)
            );
            match (ui.ask)(&question, "Download", "Skip this build") {
                Some(true) => {}
                Some(false) => {
                    decline(dirs, sandbox, &latest)?;
                    return Ok(Looked::Done);
                }
                None => return Ok(Looked::Done),
            }
        }
        if stop.load(Ordering::Relaxed) {
            return Ok(Looked::Done);
        }
        note(watch, "downloading");
        let mut shown = None;
        let archive = image::download(dirs, image, &mut |done, total| {
            let percent = done.checked_mul(100).and_then(|d| d.checked_div(total)).unwrap_or(0);
            if shown != Some(percent) {
                shown = Some(percent);
                (ui.status)(Status::busy(format!("new image {percent}%")));
            }
        })?;
        note(watch, "downloaded; loading it with `sbx template load`");
        (ui.status)(Status::busy("new image: loading"));
        image::load(sbx, dirs, &archive)?;
        note(watch, "loaded");
        latest = archive.digest.clone();
    }
    *ready = Some(latest.clone());
    (ui.status)(Status::ready("new image ready"));
    offer(watch, ui, latest, offered)
}

/// Offers the restart on the build `latest`, downloaded and loaded.
fn offer(watch: &Watch, ui: &Ui, latest: String, offered: &mut Option<String>) -> Result<Looked> {
    let Watch { dirs, sandbox, image, product, .. } = watch;
    // "Later" holds for the rest of the session; the next one asks again.
    if offered.as_deref() == Some(latest.as_str()) {
        return Ok(Looked::Done);
    }
    // The restart recreates the sandbox, which waits for the other sessions;
    // asked again once this one is alone.
    if crate::lock::sessions(dirs, sandbox).len() > 1 {
        (ui.status)(Status::ready("new image ready: restart once the other sessions end"));
        return Ok(Looked::Done);
    }
    let question = format!(
        "The new nightly image is ready for sandbox '{sandbox}'\n\n\
         {image} ({}) is downloaded.\n\n\
         Restart sand on it now? {product} stops and the sandbox is recreated from the new image: \
         its mounts, MCP servers and conversation history are kept; anything installed in it by hand is lost.",
        registry::short(&latest)
    );
    let said = (ui.ask)(&question, "Restart now", "Later");
    // A click while the card was up asked for what it showed.
    AGAIN.store(false, Ordering::SeqCst);
    note(
        watch,
        &format!(
            "asked to restart: {}",
            match said {
                Some(true) => "now",
                Some(false) => "later",
                None => "no answer",
            }
        ),
    );
    match said {
        Some(true) => {
            *RESTART.lock().unwrap_or_else(PoisonError::into_inner) = Some(latest);
            (ui.end)();
            Ok(Looked::Restart)
        }
        _ => {
            *offered = Some(latest);
            Ok(Looked::Done)
        }
    }
}

/// Adds a line to `update.log` in the sandbox's directory: the updater runs
/// unseen, and a failure is otherwise only retried.
fn note(watch: &Watch, what: &str) {
    let file = watch.dirs.sandbox_dir(&watch.sandbox).join("update.log");
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(file) {
        let _ = writeln!(file, "{} {what}", state::now());
    }
}

/// Remembers that the person skipped this build: it is not offered again.
fn decline(dirs: &Dirs, sandbox: &str, digest: &str) -> Result<()> {
    state::update(dirs, sandbox, |current| current.declined_digest = Some(digest.to_string()))?;
    Ok(())
}

/// The build the person chose to restart on in this session.
pub fn restart_requested() -> Option<String> {
    RESTART.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

/// The build this sand was restarted to switch to.
pub fn switch_requested() -> Option<String> {
    env::var(SWITCH_ENV).ok().filter(|d| d.starts_with("sha256:"))
}

/// The command line again, for the restart: without what would recreate the
/// sandbox a second time, or ask what to keep of it.
fn restart_args(args: impl Iterator<Item = OsString>) -> Vec<OsString> {
    args.filter(|a| a != "--recreate" && a != "--force-recreate").collect()
}

/// Runs sand again with the same arguments, to recreate the sandbox from the
/// build `digest`, and answers its exit code. A chat that `moved` to another
/// harness since it started goes on there: the build is that sandbox's.
pub fn restart(digest: &str, moved: Option<crate::native::Place>) -> Result<i32> {
    let mut command = Command::new(env::current_exe()?);
    match moved {
        Some(place) => {
            command.args(place.args());
            if let Some(dir) = &place.workspace {
                command.current_dir(dir);
            }
        }
        None => {
            command.args(restart_args(env::args_os().skip(1)));
        }
    }
    crate::log::step("Restarting sand on the new nightly image");
    // Ctrl+C is the new sand's to handle.
    crate::session::IN_SESSION.store(true, Ordering::SeqCst);
    let status = command.env(SWITCH_ENV, digest).status()?;
    Ok(status.code().unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mounts::MountSet;
    use crate::state::{Kind, SandboxState};

    const IMAGE: &str = "docker.io/sbx/claude-image:latest";

    fn sandbox(template: Option<&str>, digest: Option<&str>, declined: Option<&str>) -> SandboxState {
        SandboxState {
            name: "s".into(),
            harness: "claude".into(),
            agent: "claude".into(),
            kind: Kind::Project,
            mounts: MountSet::default(),
            mcp: Vec::new(),
            template: template.map(str::to_string),
            image_digest: digest.map(str::to_string),
            declined_digest: declined.map(str::to_string),
            internal_mounts: Vec::new(),
            vertex_secret: None,
            created_at: 0,
            host_actions: None,
        }
    }

    #[test]
    fn a_sandbox_is_behind_only_on_an_older_nightly_build() {
        let new = "sha256:2222222222222222222222";
        let old = "sha256:1111111111111111111111";
        assert_eq!(behind(&sandbox(Some(IMAGE), Some(new), None), IMAGE, new), Behind::No);
        assert_eq!(
            behind(&sandbox(Some(IMAGE), Some(old), None), IMAGE, new),
            Behind::Yes { running: "sha256:111111111111".into() }
        );
        assert_eq!(behind(&sandbox(Some(IMAGE), Some(old), Some(new)), IMAGE, new), Behind::No, "skipped");
        assert_eq!(behind(&sandbox(Some("rust"), None, None), IMAGE, new), Behind::No, "own template");
        assert_eq!(
            behind(&sandbox(None, None, None), IMAGE, new),
            Behind::Yes { running: "sbx's default image".into() }
        );
    }

    #[test]
    fn the_restart_does_not_recreate_twice() {
        let args = ["--recreate", "--name", "x", "--force-recreate", "-v"].map(OsString::from);
        assert_eq!(restart_args(args.into_iter()), ["--name", "x", "-v"].map(OsString::from));
    }

    #[test]
    fn the_updater_makes_its_ui_again_until_it_can() {
        let tries = Arc::new(Mutex::new(0));
        let counted = Arc::clone(&tries);
        let mut make_ui: MakeUi = Box::new(move || {
            let mut n = counted.lock().unwrap();
            *n += 1;
            (*n >= 3).then(|| Ui { ask: Box::new(|_, _, _| None), status: Box::new(|_| {}), end: Box::new(|| {}) })
        });
        let (stop, said) = (AtomicBool::new(false), std::cell::Cell::new(0));
        let waiting = || said.set(said.get() + 1);
        let ui = make(&mut make_ui, Instant::now(), Duration::from_millis(1), &stop, &waiting);
        assert!(ui.is_some());
        assert_eq!((*tries.lock().unwrap(), said.get()), (3, 1), "tried until made, said once");

        let mut never: MakeUi = Box::new(|| None);
        stop.store(true, Ordering::Relaxed);
        assert!(make(&mut never, Instant::now(), Duration::from_millis(1), &stop, &waiting).is_none(), "ended");
    }

    #[test]
    fn asking_again_wakes_the_updater_before_its_next_look() {
        let (stop, later) = (AtomicBool::new(false), Instant::now() + Duration::from_secs(3600));
        offer_again();
        assert_eq!(sleep(later, &stop), Woke::Again);
        assert_eq!(sleep(Instant::now(), &stop), Woke::Due, "asked once, woken once");
        stop.store(true, Ordering::Relaxed);
        assert_eq!(sleep(later, &stop), Woke::Stopped);
    }
}
