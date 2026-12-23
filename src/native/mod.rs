//! Native sessions in Tern: when the terminal speaks the Tern Surface
//! Protocol, sand draws the whole session itself, from the first step of
//! setup to the end of the chat, instead of printing its log and handing the
//! terminal to the agent's own UI. Setup's progress and questions show on an
//! inline Tern surface; then sand starts the harness's ACP server in the
//! sandbox, speaks ACP to it as the client and draws the conversation on the
//! same surface. Tern lays it out, animates it and takes the pointer; keys
//! still reach sand on the pty.
//!
//! The surface lives on a thread of its own, since setup runs blocking `sbx`
//! commands on the main thread: setup talks to it through [`start`],
//! [`ask`], [`update`], [`chat`] and [`shutdown`], and sand's log reaches it
//! through a log sink.

mod client;
mod clipboard;
mod commands;
mod composer;
pub mod context;
pub mod demo;
mod describe;
mod driver;
mod files;
mod git;
mod images;
mod inspector;
mod model;
pub mod models;
mod paste;
pub mod prompts;
mod pull;
mod servers;
mod settings;
mod view;

use std::env;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};

use anyhow::{Result, anyhow};
use tern_sdk::{Options, Session, Waker, wire::feature};

use crate::acp::PathMap;
use crate::harness::Profile;
use crate::log::{self, Line};
use crate::mcp::McpStatus;
use crate::runtime::ApiState;
use crate::sbx::Sbx;
use driver::Driver;
pub use model::{Confirm, ConfirmAnswer, Limits};
pub use view::Info;
use view::Msg;

/// Turns native sessions off (`0`) or on (anything else), to keep the agent's
/// own terminal UI or override `tern_native` in the config.
const OPT_OUT: &str = "SAND_TERN_NATIVE";

/// What setup tells the surface thread.
pub enum Command {
    /// Discard late approvals and status reports after changing sandboxes.
    Scoped(std::sync::Weak<()>, Box<Command>),
    Log(Line),
    Inspector(inspector::Snapshot),
    /// A question; the answer (`None`: abort) goes to `reply`.
    Ask {
        question: String,
        options: Vec<String>,
        reply: Sender<Option<usize>>,
    },
    Update(Update),
    /// Setup is done: start the agent.
    Chat(Box<ChatSpec>),
    /// Setup failed. Keep the surface open until the person closes the dialog.
    Failed(String),
    /// Setup ended without a chat: close the surface.
    Close,
    /// End the chat as if the person quit (sand restarts on a new image).
    Quit,
    /// Something only the person may allow (a mount, a network host): the
    /// answer goes to `reply`.
    Confirm {
        ask: Confirm,
        reply: Sender<ConfirmAnswer>,
    },
    /// Where answers to sbx's pending network approvals, and to hosts seen
    /// blocked, go.
    Approvals(Sender<crate::network::Answered>),
    /// How an answer given on the surface, or a mount the agent asked for, turned out.
    Told(crate::network::Asked, crate::network::Outcome),
    /// What a paste found on the clipboard: an image or text, or why nothing.
    Pasted(std::result::Result<clipboard::Clip, String>),
    /// The workspace's files, listed for `@` mentions.
    Files(Vec<String>),
    /// What the sandbox has in a directory above the workspace (`../`),
    /// listed for an `@` mention, and the host directories it mounts.
    Above(String, Vec<String>, Vec<PathBuf>),
    /// The sessions of every harness, found for the session picker.
    Discovered(Vec<model::SessionEntry>, Vec<crate::transcript::Session>, std::collections::HashSet<String>),
    Recent(Option<String>, Vec<model::SessionEntry>, Vec<crate::transcript::Session>),
    /// The sessions of every harness, found for `/resume <id>` (the id).
    ResumeId(String, Vec<crate::transcript::Session>),
    AllSessions(Vec<model::SessionEntry>),
    SplitSession(std::result::Result<(), String>),
    Models(Result<(Box<driver::Candidate>, model::ConfigOption), String>),
    Switched(Result<Box<driver::Candidate>, String>),
    /// A session opened in its own harness, ready to show.
    Reopened(Result<Box<driver::Reopened>, String>),
    /// Talk to this agent (tests stand one in for `sbx exec`).
    #[cfg(test)]
    Agent(client::Client, Receiver<client::Incoming>),
}

/// What the status shows, as it changes.
pub enum Update {
    Api(ApiState),
    /// The limits of the login the agent uses, as the provider reports them.
    Limits(Limits),
    /// Every account, with the limits of those that have any.
    Accounts(Vec<crate::accounts::Account>),
    /// The agents' activity, as sandd read it from every sandbox's history.
    Activity(crate::activity::Activity),
    Mcp(Vec<McpStatus>),
    /// The workspace's branch and changes, `None` outside a repository.
    Git(Option<git::Git>),
    Pull(Arc<()>, Result<pull::Pull, &'static str>),
    /// What fills the context of a session (its id), `None` when that could not be read.
    Context(String, Option<context::Breakdown>),
    /// The changes' diffs the changes sheet asked for.
    Diffs(Vec<git::FileDiff>),
    Mounts(crate::mounts::MountSet),
    /// The network approvals sbx has pending for the sandbox.
    Pending(Vec<crate::network::Approval>),
    /// How a newer image's download goes, or that it is ready; `None` once there is nothing to show.
    Image(Option<crate::update::Status>),
    /// The link that opens the changes in Tern, beside sand's pane, through sand's plugin.
    TernReview(Option<String>),
}

/// How to start the agent, and what to keep looking at while it runs.
pub struct ChatSpec {
    pub sbx: Sbx,
    /// The `sbx exec` of the harness's ACP command.
    pub launch: Vec<OsString>,
    /// The `sbx exec` that reads what fills a session's context, its id to be
    /// added; `None` for a harness that cannot say.
    pub context: Option<Vec<OsString>>,
    /// The `sbx exec` of a login shell in the session's working directory.
    pub shell: Vec<OsString>,
    /// Where the agent's stderr goes.
    pub log: PathBuf,
    pub paths: Option<PathMap>,
    /// The session's working directory, in the sandbox.
    pub cwd: String,
    pub profile: Profile,
    pub sandbox: String,
    pub mcp: Vec<String>,
    /// MCP servers of sand's own for the agent, as ACP's `session/new` takes them.
    pub servers: serde_json::Value,
    /// The primary workspace on the host, for the git branch.
    pub workspace: Option<PathBuf>,
    pub mode: crate::mounts::Mode,
    /// The host directories the sandbox mounts now, for `@` mentions above the workspace.
    pub mounts: Mounts,
    /// Start provider-specific services only once the connection is committed.
    pub activate: Box<dyn FnOnce() -> crate::session::Services + Send>,
    pub from: Option<crate::transcript::Session>,
    /// `sand open` must resume this session or stop without creating a new one.
    pub exact: bool,
    /// The sessions of the other harnesses, for the session picker.
    pub others: Option<Others>,
}

/// Where the session picker finds the other harnesses' sessions, and where it
/// stages one's transcript for this agent to continue.
#[derive(Clone, Debug)]
pub struct Others {
    pub finder: crate::transcript::Finder,
    /// The sandbox's runtime directory, `~/.sand` in it.
    pub runtime: PathBuf,
    pub sandbox_home: String,
}

/// Where a chat that moved to another harness ended, for sand to start there again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    pub harness: String,
    pub sandbox: String,
    /// The conversation (`codex:<id>`); `None` before anything was said.
    pub session: Option<String>,
    /// The primary workspace on the host.
    pub workspace: Option<PathBuf>,
}

impl Place {
    /// The command line that opens it: the sandbox as it is, without questions.
    pub fn args(&self) -> Vec<String> {
        let mut args = vec![self.harness.clone(), "--name".into(), self.sandbox.clone()];
        args.extend(["--resume".to_string(), "--native".to_string()]);
        args.extend(self.session.iter().flat_map(|s| ["--from".to_string(), s.clone()]));
        args
    }
}

static MOVED: Mutex<Option<Place>> = Mutex::new(None);

/// Where the chat ended, if that is not the harness sand was started with.
pub fn moved_to() -> Option<Place> {
    MOVED.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

/// Reads the host directories a sandbox mounts, as they are at the time.
pub type Mounts = Arc<dyn Fn() -> Vec<PathBuf> + Send + Sync>;

struct Host {
    services: Arc<()>,
    tx: Sender<Command>,
    waker: Waker,
    thread: Option<JoinHandle<Result<i32>>>,
    /// Everything setup logged, to print it again once the surface is gone.
    lines: Arc<Mutex<Vec<Line>>>,
}

impl Host {
    fn send(&self, command: Command) -> bool {
        let sent = self.tx.send(command).is_ok();
        self.waker.wake();
        sent
    }
}

static HOST: Mutex<Option<Host>> = Mutex::new(None);

fn host() -> std::sync::MutexGuard<'static, Option<Host>> {
    HOST.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether this session may be drawn natively; the terminal decides in
/// [`start`]. Agent arguments are for the terminal UI, which ACP has no
/// place for. `forced` is `--native`/`--no-native`, which wins over
/// `SAND_TERN_NATIVE`, which wins over `configured` (`tern_native`).
pub fn eligible(
    acp: bool,
    no_attach: bool,
    profile: &Profile,
    agent_args: &[String],
    forced: Option<bool>,
    configured: bool,
) -> bool {
    !acp && !no_attach && !profile.acp_command.is_empty() && agent_args.is_empty() && enabled(forced, configured)
}

pub fn enabled(forced: Option<bool>, configured: bool) -> bool {
    forced.unwrap_or_else(|| env::var(OPT_OUT).map_or(configured, |v| v != "0"))
}

/// Asks the terminal whether it speaks TSP; `None` when it does not (or TSP
/// is off with `TERN_TSP=0`, or sand runs inside screen, zellij or a tmux
/// session Tern does not draw).
fn connect() -> Option<Session<Msg>> {
    let options = Options::new()
        .app("sand")
        .version(env!("CARGO_PKG_VERSION"))
        .feature(feature::SEND)
        .feature(feature::EDIT)
        .feature(feature::UNDO);
    Session::connect(options).ok().flatten()
}

/// Opens the native surface if the terminal speaks TSP, and from then on
/// shows sand's log there. False when it does not; nothing changed then.
pub fn start(info: Info) -> bool {
    let (tx, rx) = mpsc::channel();
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    let lines = Arc::new(Mutex::new(Vec::new()));
    let thread = {
        let (tx, lines) = (tx.clone(), Arc::clone(&lines));
        thread::spawn(move || surface(info, rx, tx, ready_tx, lines))
    };
    let Ok(Some(waker)) = ready_rx.recv() else {
        let _ = thread.join();
        return false;
    };
    {
        let (tx, waker, lines) = (tx.clone(), waker.clone(), Arc::clone(&lines));
        log::set_sink(Some(Box::new(move |line| {
            lines.lock().unwrap_or_else(PoisonError::into_inner).push(line.clone());
            let _ = tx.send(Command::Log(line));
            waker.wake();
        })));
    }
    *host() = Some(Host { tx, waker, thread: Some(thread), lines, services: Arc::new(()) });
    true
}

/// Tells Tern the pane works in `dir`, as a shell does after a `cd` (OSC 7):
/// the directory chip in the composer then names the workspace. The
/// shell says its own again at its next prompt.
fn report_dir(dir: &std::path::Path) -> std::io::Result<()> {
    use std::io::Write;
    #[cfg(unix)]
    let host = hostname();
    #[cfg(windows)]
    let host = env::var("COMPUTERNAME")
        .ok()
        .filter(|s| s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_')))
        .unwrap_or_default();
    let mut out = std::io::stdout().lock();
    write!(out, "\x1b]7;file://{host}{}\x1b\\", file_url_path(dir))?;
    out.flush()
}

#[cfg(unix)]
fn hostname() -> String {
    let mut name = [0u8; 256];
    // SAFETY: the buffer is writable for its whole length, which is passed.
    if unsafe { libc::gethostname(name.as_mut_ptr().cast(), name.len()) } == 0 {
        let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
        String::from_utf8_lossy(&name[..end]).into_owned()
    } else {
        String::new()
    }
}

/// A path as a `file://` URL's: `/` kept, every byte but the unreserved ones percent-encoded.
fn file_url_path(dir: &std::path::Path) -> String {
    let bytes = dir.as_os_str().as_encoded_bytes();
    let mut path = String::new();
    // Tern accepts /C:/dir for drives and //server/share for UNC paths.
    if cfg!(windows) && bytes.get(1) == Some(&b':') {
        path.push('/');
    }
    for &b in bytes {
        match b {
            b'\\' if cfg!(windows) => path.push('/'),
            b'/' | b'-' | b'.' | b'_' | b'~' | b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' => path.push(b as char),
            _ => path.push_str(&format!("%{b:02X}")),
        }
    }
    path
}

/// The surface thread: connects, then draws until the chat ends or setup closes it.
fn surface(
    info: Info,
    rx: Receiver<Command>,
    tx: Sender<Command>,
    ready: SyncSender<Option<Waker>>,
    lines: Arc<Mutex<Vec<Line>>>,
) -> Result<i32> {
    let Some(mut session) = connect() else {
        let _ = ready.send(None);
        return Ok(0);
    };
    let Some(waker) = session.waker() else {
        let _ = session.close();
        let _ = ready.send(None);
        return Ok(0);
    };
    let mut info = info;
    if let Some(dir) = &info.workspace_dir {
        info.tern_chips = report_dir(dir).is_ok();
    }
    let sf = driver::open(&mut session, &info)?;
    let _ = ready.send(Some(waker.clone()));
    let mut driver = Driver::new(info, tx, Some(waker));
    let code = driver.run(&mut session, sf, &rx);
    // They end once the surface is gone, so that what they log reaches the terminal.
    *ENDED.lock().unwrap_or_else(PoisonError::into_inner) = driver.services.take();
    *MOVED.lock().unwrap_or_else(PoisonError::into_inner) = driver.moved_to();
    let closed = session.close();
    if driver.interrupted {
        log::set_sink(None);
        for line in lines.lock().unwrap_or_else(PoisonError::into_inner).iter() {
            log::replay(line);
        }
        eprintln!();
        log::error("interrupted");
        crate::session::dispose();
        std::process::exit(130);
    }
    let code = code?;
    closed?;
    Ok(code)
}

fn service_sender() -> Option<impl Fn(Command) -> bool + Clone + Send + 'static> {
    let host = host();
    let host = host.as_ref()?;
    let (tx, waker, scope) = (host.tx.clone(), host.waker.clone(), Arc::downgrade(&host.services));
    Some(move |command| {
        let sent = scope.upgrade().is_some() && tx.send(Command::Scoped(scope.clone(), Box::new(command))).is_ok();
        waker.wake();
        sent
    })
}

fn retire_services() {
    if let Some(host) = host().as_mut() {
        host.services = Arc::new(());
    }
}

/// How long a question to the person waits before it counts as declined.
const CONFIRM_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// The network bridge's hooks into the native surface: its questions become
/// cards there instead of host dialogs, and sbx's pending network approvals
/// show there with their options. `None` without a native surface.
pub fn bridge_hooks() -> Option<crate::network::Hooks> {
    let send = service_sender()?;
    let (answers_tx, answers) = mpsc::channel();
    if !send(Command::Approvals(answers_tx)) {
        return None;
    }
    let confirm = confirm_hook()?;
    let watch = send.clone();
    let pending = Box::new(move |approvals: &[crate::network::Approval]| {
        watch(Command::Update(Update::Pending(approvals.to_vec())));
    });
    let told = Box::new(move |asked: &crate::network::Asked, outcome: &crate::network::Outcome| {
        send(Command::Told(asked.clone(), outcome.clone()));
    });
    Some(crate::network::Hooks { confirm, pending, answers, told })
}

/// Asks the person a question as a card on the native surface; `None`
/// without one. Questions for this session that another session sharing the
/// sandbox answers come here too (`relay`).
pub fn confirm_hook() -> Option<crate::network::Confirm> {
    use crate::network::Answer;

    let send = service_sender()?;
    Some(Box::new(move |question: &str| {
        let (reply, answer) = mpsc::channel();
        if !send(Command::Confirm { ask: question.into(), reply }) {
            return Answer::Unavailable("the native session has ended".to_string());
        }
        match answer.recv_timeout(CONFIRM_TIMEOUT) {
            Ok(ConfirmAnswer::Allow | ConfirmAnswer::AllowAll) => Answer::Allow,
            Ok(ConfirmAnswer::AllowInPane | ConfirmAnswer::AllowAllInPane) => Answer::AllowInPane,
            Ok(ConfirmAnswer::Deny) | Err(mpsc::RecvTimeoutError::Timeout) => Answer::Deny,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Answer::Unavailable("the native session has ended".to_string())
            }
        }
    }))
}

/// The updater's way to the person on the native surface: its questions are
/// cards there, the download shows in the status, and a restart ends the
/// chat. `None` without a native surface.
pub fn update_ui() -> Option<crate::update::Ui> {
    let send = service_sender()?;
    let (ask, status) = (send.clone(), send.clone());
    Some(crate::update::Ui {
        ask: Box::new(move |question, yes, no| {
            let (reply, answer) = mpsc::channel();
            // Unanswered, the card stays; the chat's end drops it.
            ask(Command::Confirm { ask: Confirm::new(question, yes, no), reply })
                .then(|| answer.recv().ok())
                .flatten()
                .map(|said| !matches!(said, ConfirmAnswer::Deny))
        }),
        status: Box::new(move |image| {
            status(Command::Update(Update::Image(image)));
        }),
        end: Box::new(move || {
            send(Command::Quit);
        }),
    })
}

/// Whether a native surface shows the session (setup has not handed it over yet).
pub fn active() -> bool {
    host().as_ref().is_some_and(|h| h.thread.is_some())
}

/// Asks `question` on the native surface: `Some(answer)` when it is active,
/// the answer being the option picked (`None`: abort).
pub fn ask(question: &str, options: &[&str]) -> Option<Option<usize>> {
    let (reply, answer) = mpsc::channel();
    let asked = {
        let host = host();
        let host = host.as_ref()?;
        let options = options.iter().map(|o| o.to_string()).collect();
        host.send(Command::Ask { question: question.to_string(), options, reply })
    };
    // Asked outside the lock: logging while waiting still works.
    Some(if asked { answer.recv().ok().flatten() } else { None })
}

/// Shows `update` on the native surface; false when there is none.
pub fn update(update: Update) -> bool {
    host().as_ref().is_some_and(|h| h.send(Command::Update(update)))
}

/// A way to show updates that keeps working once the chat has started, for
/// work that ends after setup hands over. `None` without a native surface.
pub fn updates() -> Option<impl Fn(Update) -> bool + Send + 'static> {
    let send = service_sender()?;
    Some(move |update| send(Command::Update(update)))
}

/// Starts the chat on the native surface and waits for it to end; `None`
/// when there is no native surface. Answers the exit code.
pub fn chat(spec: ChatSpec) -> Option<Result<i32>> {
    // Retain the output channel so another sandbox can bind its own bridge
    // and usage subscriptions without taking ownership of the surface.
    let thread = {
        let mut guard = host();
        let host = guard.as_mut()?;
        host.send(Command::Chat(Box::new(spec)));
        host.thread.take()?
    };
    let result = thread.join().map_err(|_| anyhow!("the native session failed")).and_then(|r| r);
    host().take();
    log::set_sink(None);
    // The session's services end here: their summary shows in the terminal.
    drop(ENDED.lock().unwrap_or_else(PoisonError::into_inner).take());
    if let Ok(code) = &result {
        log::step(format!("Session ended (exit code {code})"));
    }
    Some(result)
}

/// The services of the provider the chat ended with, for [`chat`] to end
/// once the surface is gone.
static ENDED: Mutex<Option<crate::session::Services>> = Mutex::new(None);

/// Finish setup without a chat. A successfully displayed failure replaces
/// terminal replay. If the surface disappeared, keep the stderr fallback.
pub fn shutdown(error: Option<&str>) -> bool {
    let Some(host) = host().take() else { return false };
    log::set_sink(None);
    let sent = host.send(error.map_or(Command::Close, |text| Command::Failed(text.into())));
    let shown = matches!(host.thread.map(|t| t.join()), Some(Ok(Ok(1))));
    if error.is_some() && sent && shown {
        return true;
    }
    for line in host.lines.lock().unwrap_or_else(PoisonError::into_inner).iter() {
        log::replay(line);
    }
    false
}

/// Errors before setup (for example an invalid config or missing sbx) have
/// no session, sandbox or composer yet. Use the same card on its own.
pub fn early_error(message: &str) -> Result<bool> {
    use tern_sdk::{Event, Input, SurfaceOptions, ui};
    let Some(mut session) = connect() else { return Ok(false) };
    let sf = session.open(SurfaceOptions::inline().title("Sand").role("sand.error"))?;
    session.stylesheet(sf, "sand", Some(view::STYLE))?;
    let failure = model::Failure { message: message.into(), detail: None };
    session.render(sf, ui::View::new().main(ui::col().child(view::failure_card(&failure, true))))?;
    loop {
        match session.next(None)? {
            Some(Input::Key(key)) if key.is("enter") || key.is("escape") || key.is("ctrl+c") || key.is("ctrl+d") => {
                break;
            }
            Some(Input::Msg(Msg::DismissFailure, _)) => break,
            Some(Input::Event(Event::Gone(_) | Event::Error(_))) => return Ok(false),
            _ => {}
        }
    }
    session.close()?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::io::{self, BufRead, Write};
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};
    use tern_sdk::term::Terminal;

    use super::*;

    /// A Tern pane: answers the hello, acks every frame, and plays the person
    /// once what each step waits for has been drawn.
    struct Pane {
        input: Rc<RefCell<VecDeque<Vec<u8>>>>,
        output: Rc<RefCell<String>>,
        frames: u64,
        /// The person's steps: each looks at what was drawn since the last
        /// step and answers with input once what it waits for is there.
        script: VecDeque<Step>,
        mark: usize,
        deadline: Instant,
        waker: Waker,
    }

    type Step = Box<dyn Fn(&str) -> Option<Vec<u8>>>;

    /// A step that types `input` once `seen` was drawn.
    fn after(seen: &'static str, input: impl Into<Vec<u8>>) -> Step {
        let input = input.into();
        Box::new(move |since: &str| since.contains(seen).then(|| input.clone()))
    }

    impl Pane {
        fn new(output: &Rc<RefCell<String>>, script: Vec<Step>) -> Self {
            Self {
                input: Rc::default(),
                output: Rc::clone(output),
                frames: 0,
                script: script.into(),
                mark: 0,
                deadline: Instant::now() + Duration::from_secs(20),
                waker: Waker::new().unwrap(),
            }
        }
    }

    fn session(pane: Pane) -> Session<Msg> {
        // `TERN_TSP_RECORD=<file>` keeps the frames, for Tern's `surface-play`.
        let record = env::var_os("TERN_TSP_RECORD").map(PathBuf::from);
        let options = Options::new().app("sand").record(record).timeout(Duration::from_secs(5));
        Session::<Msg>::with_terminal(pane, options).unwrap().expect("TSP answers")
    }

    fn event(body: Value) -> Vec<u8> {
        format!("\x1b_tsp;e;{body}\x1b\\").into_bytes()
    }

    impl Pane {
        fn play(&mut self) {
            let out = self.output.borrow().clone();
            let since = &out[self.mark.min(out.len())..];
            let Some(input) = self.script.front().and_then(|step| step(since)) else { return };
            self.script.pop_front();
            self.input.borrow_mut().push_back(input);
            self.mark = out.len();
        }
    }

    impl Terminal for Pane {
        fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
            let text = String::from_utf8_lossy(bytes).into_owned();
            if text.contains("tsp;q;{") {
                let hello = json!({"r": "hello", "v": 1, "term": "tern", "ver": "0.4.3", "kinds": [],
                    "features": ["flow", "font"], "apc": 65536, "credits": 2, "cols": 100});
                self.input.borrow_mut().push_back(format!("\x1b_tsp;r;{hello}\x1b\\").into_bytes());
            }
            for _ in 0..text.matches("tsp;f;").count() {
                self.frames += 1;
                let ack = event(json!({"ev": "ack", "sf": "s1", "s": self.frames}));
                self.input.borrow_mut().push_back(ack);
            }
            self.output.borrow_mut().push_str(&text);
            self.play();
            Ok(())
        }

        fn read(&mut self, buf: &mut [u8], timeout: Option<Duration>) -> io::Result<Option<usize>> {
            if Instant::now() > self.deadline {
                // A stuck session still ends.
                self.input.borrow_mut().push_back(vec![0x04, 0x04]);
            }
            let Some(chunk) = self.input.borrow_mut().pop_front() else {
                thread::sleep(timeout.unwrap_or(Duration::ZERO).min(Duration::from_millis(1)));
                return Ok(None);
            };
            buf[..chunk.len()].copy_from_slice(&chunk);
            Ok(Some(chunk.len()))
        }

        fn waker(&self) -> Option<Waker> {
            Some(self.waker.clone())
        }
    }

    /// An ACP agent that answers a prompt with two chunks and a tool that
    /// needs permission; returns every message sand sent it.
    fn agent(from_sand: io::PipeReader, mut to_sand: io::PipeWriter) -> JoinHandle<Vec<Value>> {
        thread::spawn(move || {
            let mut lines = io::BufReader::new(from_sand).lines();
            let mut seen = Vec::new();
            let mut answer = to_sand.try_clone().unwrap();
            let mut next = |seen: &mut Vec<Value>| -> Option<Value> {
                loop {
                    let message: Value = serde_json::from_str(&lines.next()?.ok()?).ok()?;
                    // The welcome card's quiet lookup: no earlier sessions here.
                    if message["method"] == "session/list" {
                        writeln!(
                            answer,
                            "{}",
                            json!({"jsonrpc": "2.0", "id": message["id"], "result": {"sessions": []}})
                        )
                        .unwrap();
                        continue;
                    }
                    seen.push(message.clone());
                    return Some(message);
                }
            };
            let mut say = |message: Value| {
                writeln!(to_sand, "{message}").unwrap();
            };
            let update = |update: Value| {
                json!({"jsonrpc": "2.0", "method": "session/update",
                "params": {"sessionId": "S", "update": update}})
            };
            let chunk = |text: &str| {
                update(json!({"sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": text}}))
            };

            let init = next(&mut seen).unwrap();
            say(json!({"jsonrpc": "2.0", "id": init["id"], "result": {"protocolVersion": 1}}));
            let new = next(&mut seen).unwrap();
            let options = |current: &str, effort: &str| {
                json!([
                {"id": "model", "name": "Model", "category": "model", "type": "select", "currentValue": current,
                 "options": [{"value": "opus", "name": "Opus 5.5", "description": "Complex tasks"}, {"value": "haiku", "name": "Haiku 5.5", "description": "Quick tasks"}]},
                {"id": "effort", "name": "Effort", "category": "thought_level", "type": "select", "currentValue": effort,
                 "options": [{"value": "low", "name": "low"}, {"value": "high", "name": "high"}]}])
            };
            say(
                json!({"jsonrpc": "2.0", "id": new["id"], "result": {"sessionId": "S", "configOptions": options("opus","high"),
                "modes": {"currentModeId": "default", "availableModes": [{"id": "default", "name": "Default"}]}}}),
            );
            for (model, effort) in [("opus", "low"), ("haiku", "low")] {
                let set = next(&mut seen).unwrap();
                say(json!({"jsonrpc": "2.0", "id": set["id"], "result": {"configOptions": options(model, effort)}}));
            }
            let prompt = next(&mut seen).unwrap();
            say(chunk("Hel"));
            thread::sleep(Duration::from_millis(300));
            say(chunk("lo"));
            thread::sleep(Duration::from_millis(100));
            say(update(json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "rm", "kind": "execute",
                "status": "pending", "rawInput": {"command": "rm -rf build"}})));
            say(json!({"jsonrpc": "2.0", "id": "perm", "method": "session/request_permission", "params": {
                "sessionId": "S", "toolCall": {"toolCallId": "t1"},
                "options": [{"optionId": "allow-1", "name": "Allow", "kind": "allow_once"},
                            {"optionId": "reject-1", "name": "Reject", "kind": "reject_once"}]}}));
            next(&mut seen).unwrap();
            say(update(json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed"})));
            say(update(json!({"sessionUpdate": "usage_update", "used": 50000, "size": 200000,
                "cost": {"amount": 0.12, "currency": "USD"}})));
            say(json!({"jsonrpc": "2.0", "id": prompt["id"], "result": {"stopReason": "end_turn"}}));
            while next(&mut seen).is_some() {}
            seen
        })
    }

    #[cfg(windows)]
    #[test]
    fn windows_workspaces_use_file_url_drives_and_shares() {
        use std::path::Path;
        assert_eq!(file_url_path(Path::new(r"C:\Users\me\My Repo")), "/C%3A/Users/me/My%20Repo");
        assert_eq!(file_url_path(Path::new(r"\\server\share\dir")), "//server/share/dir");
    }

    #[test]
    fn the_workspace_goes_to_tern_as_a_file_url_path() {
        assert_eq!(file_url_path(std::path::Path::new("/home/me/dev/sand")), "/home/me/dev/sand");
        assert_eq!(file_url_path(std::path::Path::new("/home/me/my app/ü#1")), "/home/me/my%20app/%C3%BC%231");
    }

    #[test]
    fn the_command_line_forces_native_sessions_on_or_off() {
        let profile = Profile::resolve("claude", &crate::config::Config::default()).unwrap();
        assert!(eligible(false, false, &profile, &[], Some(true), false));
        assert!(!eligible(false, false, &profile, &[], Some(false), true));
        // What ACP cannot carry still opens the terminal UI.
        assert!(!eligible(false, false, &profile, &["--continue".into()], Some(true), true));
        assert!(!eligible(true, false, &profile, &[], Some(true), true));
    }
    #[test]
    fn setup_failure_waits_for_dismissal_and_exits_unsuccessfully() {
        let output = Rc::new(RefCell::new(String::new()));
        let pane = Pane::new(&output, vec![after("Directory missing", "\r")]);
        let mut session = session(pane);
        let info = Info { product: "Codex".into(), sandbox: "demo".into(), ..Info::default() };
        let sf = driver::open(&mut session, &info).unwrap();
        let (tx, rx) = mpsc::channel();
        tx.send(Command::Log(Line::Step("Starting the sandbox".into()))).unwrap();
        tx.send(Command::Log(Line::Output("Directory missing\n".into()))).unwrap();
        tx.send(Command::Failed("Sandbox failed to start".into())).unwrap();
        let mut driver = Driver::new(info, tx, session.waker());
        assert_eq!(driver.run(&mut session, sf, &rx).unwrap(), 1);
        let frames = output.borrow();
        assert!(frames.contains("Sandbox failed to start"));
        assert!(frames.contains("x-circle"));
        assert!(!frames.contains(r#""k":"code""#));
    }

    #[test]
    fn a_native_session_shows_setup_asks_then_chats() {
        chat_with_approval(Box::new(|frame| {
            let suffix = frame.split_once(r#""id":"dock.composer.approval"#)?.1;
            let serial = suffix.split_once('"')?.0.parse::<u64>().ok()?;
            let id = format!("dock.composer.approval{serial}.actions.approve0");
            Some(event(json!({"ev":"action","sf":"s1","id":id,"act":"click"})))
        }));
    }

    #[test]
    fn a_notification_answers_the_asking_tool() {
        // Tern's needs-attention card sends an action to the asking tool.
        chat_with_approval(Box::new(|frame| {
            let suffix = frame.split_once(r#""id":"main.ask"#)?.1;
            let serial = suffix.split_once('"')?.0.parse::<u64>().ok()?;
            Some(event(json!({"ev":"action","sf":"s1","id":format!("main.ask{serial}"),"act":"allow"})))
        }));
    }

    fn chat_with_approval(approval: Step) {
        let output = Rc::new(RefCell::new(String::new()));
        let pane = Pane::new(
            &output,
            vec![
                // Setup asks; the second answer is picked with its key.
                after("How do you want to continue?", "2"),
                // The model chip is a picker of the agent's models.
                after(
                    r#""sendable":true"#,
                    event(json!({"ev":"action","sf":"s1","id":"dock.composer.bar.model.pick","act":"click"})),
                ),
                after(
                    "sand.models.slider",
                    event(json!({"ev":"change","sf":"s1","id":"layer.models.frame.body.reasoning.slider","value":0})),
                ),
                after(
                    r#""level":"low""#,
                    event(
                        json!({"ev":"select","sf":"s1","id":"layer.models.frame.body.list","item":"layer.models.frame.body.list.m1"}),
                    ),
                ),
                after("Haiku 5.5", "hi\r"),
                approval,
                // Ctrl+D twice in a row quits.
                after("this turn", [0x04, 0x04]),
            ],
        );
        let mut session = session(pane);
        let info = Info {
            harness: "claude".into(),
            product: "Claude Code".into(),
            sandbox: "claude-w".into(),
            // Setup's log shows only with `--verbose`.
            verbose: true,
            ..Info::default()
        };
        let sf = driver::open(&mut session, &info).unwrap();
        let waker = session.waker().unwrap();
        let (tx, rx) = mpsc::channel();

        // Setup, on its own thread as in sand: two steps, a question, then the agent.
        let (from_sand, client_out) = io::pipe().unwrap();
        let (agent_in, to_sand) = io::pipe().unwrap();
        let fake = agent(from_sand, to_sand);
        let setup = {
            let (tx, waker) = (tx.clone(), waker.clone());
            thread::spawn(move || {
                let send = |command| {
                    tx.send(command).unwrap();
                    waker.wake();
                };
                send(Command::Log(Line::Step("Looking for an existing sandbox".into())));
                send(Command::Log(Line::Info("found 'claude-w'".into())));
                send(Command::Log(Line::Step("Sandbox 'claude-w' exists with a different setup".into())));
                let (reply, answer) = mpsc::channel();
                let options = vec!["Replace — make it match".to_string(), "Merge — add what is missing".to_string()];
                send(Command::Ask { question: "How do you want to continue?".into(), options, reply });
                let answer = answer.recv().unwrap();
                send(Command::Log(Line::Step("Starting the sandbox".into())));
                let (agent_tx, agent_rx) = mpsc::channel();
                let wake = waker.clone();
                client::read(io::BufReader::new(agent_in), None, agent_tx, move || wake.wake());
                send(Command::Agent(client::Client::new(Box::new(client_out), None), agent_rx));
                answer
            })
        };

        let mut driver = Driver::new(info, tx, Some(waker));
        let code = driver.run(&mut session, sf, &rx).unwrap();
        session.close().unwrap();
        let answer = setup.join().unwrap();
        let seen = fake.join().unwrap();

        assert_eq!(answer, Some(1), "the second answer was picked with 2");
        assert_eq!(code, 0, "the person quit with Ctrl+D");
        let methods: Vec<&str> = seen.iter().map(|m| m["method"].as_str().unwrap_or("(response)")).collect();
        assert_eq!(
            methods,
            [
                "initialize",
                "session/new",
                "session/set_config_option",
                "session/set_config_option",
                "session/prompt",
                "(response)"
            ]
        );
        assert_eq!(seen[1]["params"]["cwd"], "/w");
        assert_eq!(seen[2]["params"], json!({"sessionId":"S","configId":"effort","value":"low"}));
        assert_eq!(seen[3]["params"], json!({"sessionId": "S", "configId": "model", "value": "haiku"}));
        assert_eq!(seen[4]["params"]["prompt"], json!([{"type": "text", "text": "hi"}]));
        assert_eq!(
            seen[5],
            json!({"jsonrpc": "2.0", "id": "perm",
            "result": {"outcome": {"outcome": "selected", "optionId": "allow-1"}}})
        );

        let output = output.borrow();
        let has = |text: &str| assert!(output.contains(text), "{text} in {output}");
        has(r#""role":"sand.session""#);
        has("tsp;s;");
        has(r#""role":"sand.composer""#);
        assert!(!output.contains("omp.editor"), "Tern folds omp's composer when the pane is not typed in");
        has("Looking for an existing sandbox");
        has(r#""variant":"summary""#);
        has(r#""append","lo"]"#);
        has(r#""approved":"once""#);
        has(r#""target":"Delete build""#);
        has(r#""text":"rm -rf build""#);
        has("Haiku 5.5");
        has(r#""label":"25%""#);
        has("$0.12");
    }

    #[test]
    fn commands_complete_and_sessions_resume() {
        let output = Rc::new(RefCell::new(String::new()));
        let pane = Pane::new(
            &output,
            vec![
                // `/he` completes to `/help` with Tab; Enter runs it.
                after(r#""sendable":true"#, "/he"),
                after(r#""role":"omp.autocomplete""#, "\t\r"),
                after("/sessions — Browse", "/sessions\r"),
                // The second session, with the arrow keys.
                after("Fix the build", "\x1b[B\r"),
                after("Resumed · Add a parser", [0x03, 0x03]),
            ],
        );
        let mut session = session(pane);
        let info = Info { product: "Claude Code".into(), sandbox: "claude-w".into(), ..Info::default() };
        let sf = driver::open(&mut session, &info).unwrap();
        let waker = session.waker().unwrap();
        let (tx, rx) = mpsc::channel();

        let (from_sand, client_out) = io::pipe().unwrap();
        let (agent_in, mut to_sand) = io::pipe().unwrap();
        let fake = thread::spawn(move || {
            let mut lines = io::BufReader::new(from_sand).lines();
            let mut seen: Vec<Value> = Vec::new();
            let mut next = || -> Option<Value> { serde_json::from_str(&lines.next()?.ok()?).ok() };
            let mut say = |message: Value| writeln!(to_sand, "{message}").unwrap();
            let answer = |id: &Value, result: Value| json!({"jsonrpc": "2.0", "id": id, "result": result});
            let update = |update: Value| {
                json!({"jsonrpc": "2.0", "method": "session/update",
                "params": {"sessionId": "S2", "update": update}})
            };
            while let Some(message) = next() {
                let id = &message["id"];
                match message["method"].as_str() {
                    Some("initialize") => {
                        say(answer(id, json!({"protocolVersion": 1, "agentCapabilities": {"loadSession": true}})))
                    }
                    Some("session/new") => {
                        say(answer(id, json!({"sessionId": "S1"})));
                        say(json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "S1",
                            "update": {"sessionUpdate": "available_commands_update",
                                "availableCommands": [{"name": "init", "description": "Write CLAUDE.md"}]}}}));
                    }
                    Some("session/list") => say(answer(
                        id,
                        json!({"sessions": [
                        {"sessionId": "S9", "cwd": "/w", "title": "Fix the build", "updatedAt": "2026-11-02T10:00:00Z"},
                        {"sessionId": "S2", "cwd": "/w", "title": "Add a parser", "updatedAt": "2026-11-01T09:00:00Z"}]}),
                    )),
                    Some("session/load") => {
                        say(update(
                            json!({"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "parse it"}}),
                        ));
                        say(update(
                            json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Parsed."}}),
                        ));
                        say(answer(id, json!({})));
                    }
                    _ => {}
                }
                seen.push(message);
            }
            seen
        });
        let (agent_tx, agent_rx) = mpsc::channel();
        let wake = waker.clone();
        client::read(io::BufReader::new(agent_in), None, agent_tx, move || wake.wake());
        tx.send(Command::Agent(client::Client::new(Box::new(client_out), None), agent_rx)).unwrap();

        let mut driver = Driver::new(info, tx, Some(waker));
        let code = driver.run(&mut session, sf, &rx).unwrap();
        session.close().unwrap();
        let seen = fake.join().unwrap();

        assert_eq!(code, 0);
        let methods: Vec<&str> = seen.iter().filter_map(|m| m["method"].as_str()).collect();
        // The first list is the welcome card's quiet lookup, the second the picker's.
        assert_eq!(methods, ["initialize", "session/new", "session/list", "session/list", "session/load"]);
        assert_eq!(seen[3]["params"], json!({"cwd": "/w"}));
        assert_eq!(seen[4]["params"], json!({"sessionId": "S2", "cwd": "/w", "mcpServers": []}));
        assert!(!seen.iter().any(|m| m["method"] == "session/prompt"), "sand's commands never reach the agent");

        let output = output.borrow();
        let has = |text: &str| assert!(output.contains(text), "{text} in {output}");
        has("/sessions — Browse this project");
        has("Write CLAUDE.md");
        has(r#""role":"sand.sessions""#);
        has("Continue “Fix the build”");
        has("parse it");
        has("Parsed.");
    }
}
