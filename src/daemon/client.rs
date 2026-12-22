//! A session's link to `sandd`.
//!
//! The link connects in the background, starting the daemon when none runs,
//! and stays connected for as long as the session runs: when the daemon ends
//! (idle elsewhere, upgraded, restarted, crashed) it reconnects — starting the
//! next one — and says again who the session is, what it asks in the agent's
//! UI, whose limits it wants, and which outcomes are not written yet. Nothing
//! a session does waits on the daemon: requests the agent files meanwhile
//! wait in their files.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use serde_json::Value;

use super::proto::{self, Limits, Role, SessionInfo, ToClient, ToDaemon};
use super::transport::Stream;
use crate::log;
use crate::paths::Dirs;

/// How many request ids are remembered, so that one sent twice (by a daemon
/// that ended before it removed the file) is answered once.
const SEEN: usize = 512;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

type Handler<T> = Box<dyn Fn(T) + Send>;

/// A question shown in the agent's UI (question, yes, no), and where its answer goes.
type Asked = (String, String, String, Sender<bool>);

#[derive(Default)]
struct Handlers {
    requests: Option<Sender<(String, Value)>>,
    pending: Option<Handler<Value>>,
    status: Option<Handler<Value>>,
    limits: Option<Handler<Limits>>,
    activity: Option<Handler<crate::activity::Activity>>,
    accounts: Option<Handler<Vec<crate::accounts::Account>>>,
    primary: Vec<Handler<bool>>,
}

struct Shared {
    dirs: Dirs,
    info: SessionInfo,
    /// The connection's writing end, while connected.
    writer: Mutex<Option<Stream>>,
    stop: AtomicBool,
    primary: AtomicBool,
    handlers: Mutex<Handlers>,
    /// Outcomes not yet written by the daemon.
    outbox: Mutex<Vec<(String, Value)>>,
    /// Questions shown in the agent's UI, and where their answers go.
    questions: Mutex<HashMap<String, Asked>>,
    usage: Mutex<Option<crate::usage::Source>>,
    /// The activity was asked for and has not come: asked again on reconnecting.
    activity: AtomicBool,
    /// The accounts were asked for: the daemon keeps sending them, so the next one is asked too.
    accounts: AtomicBool,
    seen: Mutex<VecDeque<String>>,
    warned: AtomicBool,
}

impl Shared {
    fn send(&self, message: &ToDaemon) -> bool {
        let mut writer = lock(&self.writer);
        let Some(stream) = writer.as_mut() else { return false };
        if proto::write(stream, message).is_ok() {
            return true;
        }
        let _ = stream.shutdown(std::net::Shutdown::Both);
        *writer = None;
        false
    }

    fn set_primary(&self, primary: bool) {
        if self.primary.swap(primary, Ordering::SeqCst) != primary {
            for handler in &lock(&self.handlers).primary {
                handler(primary);
            }
        }
    }
}

/// The link of one session; it ends with the session (or when dropped).
pub struct Link {
    shared: Arc<Shared>,
}

/// A handle on the link for what answers through it (the bridge, a question
/// in the agent's UI); it does not keep the link open.
#[derive(Clone)]
pub struct Handle {
    shared: Arc<Shared>,
}

impl Link {
    /// Links session `info` with the daemon of `dirs`, from now on.
    pub fn start(dirs: &Dirs, info: SessionInfo) -> Self {
        let shared = Arc::new(Shared {
            dirs: dirs.clone(),
            info,
            writer: Mutex::new(None),
            stop: AtomicBool::new(false),
            primary: AtomicBool::new(false),
            handlers: Mutex::new(Handlers::default()),
            outbox: Mutex::new(Vec::new()),
            questions: Mutex::new(HashMap::new()),
            usage: Mutex::new(None),
            activity: AtomicBool::new(false),
            accounts: AtomicBool::new(false),
            seen: Mutex::new(VecDeque::new()),
            warned: AtomicBool::new(false),
        });
        let worker = Arc::clone(&shared);
        let _ = thread::Builder::new().name("sand-link".into()).spawn(move || run(&worker));
        Self { shared }
    }

    pub fn handle(&self) -> Handle {
        Handle { shared: Arc::clone(&self.shared) }
    }

    /// Runs `f` with whether this session is primary, now and whenever that changes.
    /// Calls `f` as this session becomes the primary or stops being it, and
    /// at once if it is. Read and registered under the handlers' lock, so a
    /// change that comes meanwhile is not missed (it may be told twice).
    pub fn on_primary(&self, f: impl Fn(bool) + Send + 'static) {
        let mut handlers = lock(&self.shared.handlers);
        if self.shared.primary.load(Ordering::SeqCst) {
            f(true);
        }
        handlers.primary.push(Box::new(f));
    }

    /// What the agent of this session does, as its mod reports it.
    pub fn on_agent_status(&self, f: impl Fn(Value) + Send + 'static) {
        lock(&self.shared.handlers).status = Some(Box::new(f));
    }

    /// Asks for the subscription limits of the login this session's agent uses.
    pub fn watch_limits(&self, source: crate::usage::Source, f: impl Fn(Limits) + Send + 'static) {
        lock(&self.shared.handlers).limits = Some(Box::new(f));
        self.shared.send(&ToDaemon::Usage { source: source.clone() });
        *lock(&self.shared.usage) = Some(source);
    }
}

impl Link {
    /// The agents' activity, whenever [`Handle::ask_activity`] gets it.
    pub fn on_activity(&self, f: impl Fn(crate::activity::Activity) + Send + 'static) {
        lock(&self.shared.handlers).activity = Some(Box::new(f));
    }

    /// Every account, once [`Handle::ask_accounts`] asked and whenever they change.
    pub fn on_accounts(&self, f: impl Fn(Vec<crate::accounts::Account>) + Send + 'static) {
        lock(&self.shared.handlers).accounts = Some(Box::new(f));
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(stream) = lock(&self.shared.writer).take() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
}

impl Handle {
    /// The requests the daemon hands this session, from now on.
    pub fn requests(&self) -> Receiver<(String, Value)> {
        let (tx, rx) = mpsc::channel();
        lock(&self.shared.handlers).requests = Some(tx);
        rx
    }

    /// sbx's pending approvals for the sandbox, whenever they change.
    pub fn on_pending(&self, f: impl Fn(Value) + Send + 'static) {
        lock(&self.shared.handlers).pending = Some(Box::new(f));
    }

    /// The outcome of request `id`; sent again after a reconnect until it is written.
    pub fn outcome(&self, id: &str, outcome: Value) {
        lock(&self.shared.outbox).push((id.to_string(), outcome.clone()));
        self.shared.send(&ToDaemon::Outcome { id: id.to_string(), outcome });
    }

    /// A turn ended: the limits may have moved.
    pub fn poke_limits(&self) {
        self.shared.send(&ToDaemon::UsagePoke);
    }

    /// Asks for the agents' activity of the past year; it comes to
    /// [`Link::on_activity`]. Not connected (yet), it is asked once connected.
    pub fn ask_activity(&self) {
        self.shared.activity.store(true, Ordering::SeqCst);
        self.shared.send(&ToDaemon::Activity);
    }

    /// Asks for every account and its limits, read afresh when they are due.
    pub fn ask_accounts(&self) {
        self.shared.accounts.store(true, Ordering::SeqCst);
        self.shared.send(&ToDaemon::Accounts { refresh: true });
    }

    /// Whether this session is its sandbox's primary.
    pub fn primary(&self) -> bool {
        self.shared.primary.load(Ordering::SeqCst)
    }

    /// Shows `question` in this session's agent's UI; the answer comes on the receiver.
    pub fn ask_inline(&self, id: &str, question: &str, yes: &str, no: &str) -> Receiver<bool> {
        let (tx, rx) = mpsc::channel();
        lock(&self.shared.questions)
            .insert(id.to_string(), (question.to_string(), yes.to_string(), no.to_string(), tx));
        self.shared.send(&ToDaemon::Question {
            id: id.to_string(),
            question: question.to_string(),
            yes: yes.to_string(),
            no: no.to_string(),
        });
        rx
    }

    /// Takes question `id` down.
    pub fn unask(&self, id: &str) {
        lock(&self.shared.questions).remove(id);
        self.shared.send(&ToDaemon::Unquestion { id: id.to_string() });
    }
}

/// Connects, and reconnects, until the session ends.
fn run(shared: &Arc<Shared>) {
    let mut backoff = Duration::from_millis(50);
    while !shared.stop.load(Ordering::SeqCst) {
        match super::connect(&shared.dirs, Role::Session, Some(shared.info.clone()), true) {
            Ok(conn) => {
                backoff = Duration::from_millis(50);
                serve(shared, conn);
            }
            Err(err) => {
                if !shared.warned.swap(true, Ordering::SeqCst) {
                    log::warn(format!(
                        "sand's daemon is not reachable ({err:#}); requests from the agent wait until it is"
                    ));
                }
            }
        }
        if shared.stop.load(Ordering::SeqCst) {
            return;
        }
        thread::sleep(backoff);
        backoff = (backoff * 2).min(Duration::from_secs(2));
    }
}

/// One connection, until it ends.
fn serve(shared: &Arc<Shared>, conn: super::Connection) {
    let super::Connection { stream, mut reader, welcome } = conn;
    match welcome {
        ToClient::Welcome { primary, .. } => shared.set_primary(primary),
        ToClient::Refused { reason, .. } => {
            if !shared.warned.swap(true, Ordering::SeqCst) {
                log::warn(format!("sand's daemon does not serve this session: {reason}"));
            }
            // Perhaps a daemon that does comes along.
            thread::sleep(Duration::from_secs(30));
            return;
        }
        // It steps aside for this newer sand: the next connection starts the new one.
        ToClient::Restarting { .. } => {
            thread::sleep(Duration::from_millis(200));
            return;
        }
        _ => return,
    }
    if shared.warned.swap(false, Ordering::SeqCst) {
        log::ok("sand's daemon is reachable again");
    }
    *lock(&shared.writer) = Some(stream);
    // Who it is the daemon knows from the hello; the rest it is told again.
    if let Some(source) = lock(&shared.usage).clone() {
        shared.send(&ToDaemon::Usage { source });
    }
    if shared.activity.load(Ordering::SeqCst) {
        shared.send(&ToDaemon::Activity);
    }
    if shared.accounts.load(Ordering::SeqCst) {
        shared.send(&ToDaemon::Accounts { refresh: false });
    }
    let questions: Vec<(String, String, String, String)> = lock(&shared.questions)
        .iter()
        .map(|(id, (q, yes, no, _))| (id.clone(), q.clone(), yes.clone(), no.clone()))
        .collect();
    for (id, question, yes, no) in questions {
        shared.send(&ToDaemon::Question { id, question, yes, no });
    }
    let outbox = lock(&shared.outbox).clone();
    for (id, outcome) in outbox {
        shared.send(&ToDaemon::Outcome { id, outcome });
    }
    while let Ok(Some(message)) = proto::read::<ToClient>(&mut reader) {
        if shared.stop.load(Ordering::SeqCst) {
            break;
        }
        dispatch(shared, message);
    }
    if let Some(stream) = lock(&shared.writer).take() {
        let _ = stream.shutdown(std::net::Shutdown::Both);
    }
}

fn dispatch(shared: &Arc<Shared>, message: ToClient) {
    match message {
        ToClient::Request { id, request } => {
            {
                let mut seen = lock(&shared.seen);
                if seen.contains(&id) {
                    return;
                }
                seen.push_back(id.clone());
                if seen.len() > SEEN {
                    seen.pop_front();
                }
            }
            let sent =
                lock(&shared.handlers).requests.as_ref().is_some_and(|tx| tx.send((id.clone(), request)).is_ok());
            if !sent {
                let outcome = serde_json::json!({"ok": false, "allowed": false, "message": "this sand session does not answer requests"});
                Handle { shared: Arc::clone(shared) }.outcome(&id, outcome);
            }
        }
        ToClient::Written { id } => lock(&shared.outbox).retain(|(i, _)| *i != id),
        ToClient::AgentStatus { report } => {
            if let Some(f) = &lock(&shared.handlers).status {
                f(report);
            }
        }
        ToClient::Answer { question, said } => {
            if let Some((_, _, _, tx)) = lock(&shared.questions).get(&question) {
                let _ = tx.send(said);
            }
        }
        ToClient::Pending { approvals } => {
            if let Some(f) = &lock(&shared.handlers).pending {
                f(approvals);
            }
        }
        ToClient::Primary { primary } => shared.set_primary(primary),
        ToClient::Limits { limits } => {
            if let Some(f) = &lock(&shared.handlers).limits {
                f(limits);
            }
        }
        ToClient::Accounts { accounts } => {
            if let Some(f) = &lock(&shared.handlers).accounts {
                f(accounts);
            }
        }
        ToClient::Activity { activity } => {
            shared.activity.store(false, Ordering::SeqCst);
            if let Some(f) = &lock(&shared.handlers).activity {
                f(activity);
            }
        }
        ToClient::Restarting { reason } => log::info(format!("sand's daemon restarts ({reason}); reconnecting")),
        ToClient::Welcome { .. } | ToClient::Refused { .. } | ToClient::Status { .. } | ToClient::Pong => {}
    }
}

/// What a session runs while it is its sandbox's primary: started when it
/// becomes primary (at once, or when the primary before it ends), dropped if
/// it stops being primary.
pub struct Primary<T: Send + 'static> {
    held: Arc<Mutex<Option<T>>>,
    ended: Arc<AtomicBool>,
}

impl<T: Send + 'static> Primary<T> {
    pub fn start(link: &Link, begin: impl Fn() -> Option<T> + Send + 'static) -> Self {
        let held = Arc::new(Mutex::new(None));
        let ended = Arc::new(AtomicBool::new(false));
        let (slot, done) = (Arc::clone(&held), Arc::clone(&ended));
        link.on_primary(move |primary| {
            let mut slot = lock(&slot);
            if done.load(Ordering::SeqCst) {
                return;
            }
            if primary && slot.is_none() {
                *slot = begin();
            } else if !primary {
                slot.take();
            }
        });
        Self { held, ended }
    }

    /// Stops starting it, and hands over what runs, if anything does.
    pub fn finish(self) -> Option<T> {
        self.ended.store(true, Ordering::SeqCst);
        lock(&self.held).take()
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A session of `sandbox` named `session`, started at `session`'s number.
    pub fn info(sandbox: &str, session: &str) -> SessionInfo {
        SessionInfo {
            sandbox: sandbox.into(),
            session: session.into(),
            started: session.parse().unwrap_or(0),
            description: format!("session {session}"),
            pane: None,
            bridge: true,
            statusline_mcp: Vec::new(),
        }
    }
}
