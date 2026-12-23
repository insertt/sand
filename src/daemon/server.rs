//! `sandd`: one process per data directory that coordinates every sand
//! session on the host.
//!
//! What a sandbox's sessions share happens here, once:
//!
//! - the agent's requests (`~/.sand-requests`) are read here and nowhere else,
//!   and each goes to the session whose agent filed it (the request names it),
//!   else to the sandbox's primary session; their outcomes are written here;
//! - what the agent does (`status` requests) goes straight to its session;
//! - sbx's pending network approvals are polled once per sandbox and sent to
//!   every session of it, and listed for the mod in `pending.json`;
//! - a question for the agent's own UI (`question.json`) names the session
//!   that asks, and its answer goes back to that session alone;
//! - the subscription limits are asked once per provider and login,
//!   cached, and backed off when the endpoint says so;
//! - the agents' activity (`crate::activity`) is read from every sandbox's
//!   history here, and only what the transcripts gained since is read again;
//! - the oldest session of a sandbox is its primary (it watches for newer
//!   images, and asks about approvals no UI shows); when it ends the next is.
//!
//! The daemon keeps nothing that matters only in memory: sessions say who
//! they are again whenever they reconnect, send outcomes until they are
//! written, and the agent's requests wait in their files. So it can end at
//! any time — idle, upgraded, crashed, `sand daemon restart` — and the next
//! one (started by the next session that needs it) carries on.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anyhow::Result;
use serde_json::{Value, json};

use super::proto::{
    self, Attached, DaemonStatus, Limits, MIN_PROTOCOL, PROTOCOL, Role, SessionInfo, ToClient, ToDaemon, Waiting,
};
use super::transport::{Endpoint, Identity, Listener, Stream};
use super::{LATEST_FILE, Latest, VERSION};
use crate::accounts::{self, Account, Secrets};
use crate::network;
use crate::paths::Dirs;
use crate::sbx::Sbx;
use crate::usage::{Fetched, Provider, Quota, Source};

/// How long the daemon stays without sessions before it ends.
const IDLE: Duration = Duration::from_secs(300);
/// How long a new daemon waits for the sessions of the last one to come back
/// before it picks each sandbox's primary: the oldest stays primary.
const GRACE: Duration = Duration::from_secs(1);
/// How long a client has to say hello.
const HELLO_WITHIN: Duration = Duration::from_secs(5);
/// A client that does not take a message in this long is gone.
const WRITE_WITHIN: Duration = Duration::from_secs(5);
/// How often a sandbox's requests are looked for.
const INTAKE_EVERY: Duration = Duration::from_millis(150);
/// How often sbx's pending approvals are listed.
const PENDING_EVERY: Duration = Duration::from_secs(3);
/// How often the MCP servers' status is refreshed for the status line.
const MCP_EVERY: Duration = Duration::from_secs(30);
/// How long a request routed to a session waits for it to come back after it
/// went away (a daemon restart, a hiccup) before it is answered as failed.
const ORPHANED_AFTER: Duration = Duration::from_secs(15);
/// How long a sandbox's service lingers after its last session, for outcomes still due.
const LINGER: Duration = Duration::from_secs(15);
/// How often the daemon looks at its executable (replaced: upgraded) and its data directory.
const LOOK_EVERY: Duration = Duration::from_secs(3);

/// How `usage.json` is written; what others wrote was read with the host's logins.
const USAGE_FORMAT: u64 = 2;
/// How often a login's limits are read, for all the sessions sharing it,
/// unless the provider names another wait or the person asks.
const USAGE_EVERY: Duration = Duration::from_secs(3 * 60);
/// How often banked resets are asked for: they seldom change.
const USAGE_BANKED: Duration = Duration::from_secs(30 * 60);
/// How soon running sandboxes are looked for again when there was none to ask.
const USAGE_IDLE: Duration = Duration::from_secs(20);
/// How many sandboxes are tried for one that is signed in.
const USAGE_TRIES: usize = 3;
/// How long a stopped sandbox may take to start before its quotas are given up.
const USAGE_START: Duration = Duration::from_secs(60);
const USAGE_STALE: Duration = Duration::from_secs(10 * 60);

/// How many days of activity a session is sent: a year of whole weeks, and today's.
const ACTIVITY_DAYS: i32 = 53 * 7;

/// The log is cut over to `sandd.log.1` beyond this.
const LOG_MAX: u64 = 1 << 20;

static LOG: Mutex<Option<(PathBuf, fs::File)>> = Mutex::new(None);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now() -> u64 {
    crate::state::now()
}

/// Writes a line to the daemon's log (`run/sandd.log`).
pub fn note(text: impl AsRef<str>) {
    let mut log = lock(&LOG);
    let Some((path, file)) = log.as_mut() else { return };
    let _ = writeln!(file, "{} [{}] {}", now(), std::process::id(), text.as_ref());
    if file.metadata().is_ok_and(|m| m.len() > LOG_MAX) {
        let old = path.with_extension("log.1");
        let _ = fs::rename(&*path, &old);
        if let Ok(fresh) = open_log(path) {
            *file = fresh;
        }
    }
}

fn open_log(path: &Path) -> std::io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

/// The log file of the daemon of `endpoint`.
pub fn log_file(endpoint: &Endpoint) -> PathBuf {
    endpoint.dir.join("sandd.log")
}

/// What identifies the executable on disk: replaced, it is another.
#[derive(Clone, Debug, PartialEq)]
struct Stamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    ino: u64,
}

fn stamp(path: &Path) -> Option<Stamp> {
    let meta = fs::metadata(path).ok()?;
    Some(Stamp {
        len: meta.len(),
        modified: meta.modified().ok(),
        #[cfg(unix)]
        ino: std::os::unix::fs::MetadataExt::ino(&meta),
    })
}

/// A connected client.
struct Conn {
    id: u64,
    writer: Mutex<Stream>,
    pid: u32,
    version: String,
    session: Option<SessionInfo>,
    /// Whether it has been told it is primary.
    primary: AtomicBool,
    /// It wants the limits of its agent's login: that of this provider.
    usage: Mutex<Option<Provider>>,
    /// It wants every account.
    accounts: AtomicBool,
}

impl Conn {
    /// Sends `message`; a client that cannot take it is cut off.
    fn send(&self, message: &ToClient) -> bool {
        let mut writer = lock(&self.writer);
        let sent = proto::write(&mut *writer, message).is_ok();
        if !sent {
            let _ = writer.shutdown(std::net::Shutdown::Both);
        }
        sent
    }

    fn sandbox(&self) -> Option<&str> {
        self.session.as_ref().map(|s| s.sandbox.as_str())
    }

    fn session_id(&self) -> Option<&str> {
        self.session.as_ref().map(|s| s.session.as_str())
    }

    fn bridge(&self) -> bool {
        self.session.as_ref().is_some_and(|s| s.bridge)
    }
}

/// A request routed to a session, until its outcome is written.
struct Inflight {
    session: String,
    /// Since when that session has been gone.
    orphaned: Option<Instant>,
    /// When it was handed over, its kind and what it asks for, for `sand daemon status`.
    since: Instant,
    kind: String,
    what: String,
    /// It named no session it could go to: the primary took it.
    fallback: bool,
}

impl Inflight {
    fn new(session: String, request: &Value, fallback: bool) -> Self {
        let text = |key: &str| request[key].as_str().map(str::trim).filter(|s| !s.is_empty());
        let kind = text("kind").unwrap_or("allow").to_string();
        let what = match kind.as_str() {
            "host_run" => text("command"),
            "mount" => text("path"),
            "host_capture" | "host_stop" => text("id").or(text("block")),
            _ => text("host").or(text("approval")),
        };
        // Agent text: kept to one short line.
        let mut what: String = what.unwrap_or_default().chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
        if what.chars().count() > 80 {
            what = what.chars().take(79).chain(['…']).collect();
        }
        Self { session, orphaned: None, since: Instant::now(), kind, what, fallback }
    }
}

/// A question shown in the agent's UI, for one session's agent.
#[derive(Clone)]
struct Question {
    id: String,
    session: String,
    question: String,
    yes: String,
    no: String,
}

/// What the daemon knows about one sandbox while sessions of it run.
#[derive(Default)]
struct Sandbox {
    inflight: HashMap<String, Inflight>,
    questions: Vec<Question>,
    /// sbx's pending approvals, as last sent (`None` before the first list).
    pending: Option<Value>,
    /// The service thread runs.
    serving: bool,
    /// Since when it has had no session.
    empty_since: Option<Instant>,
}

#[derive(Default)]
struct Usage {
    /// The logins, and their limits as last read.
    cached: HashMap<Source, Limits>,
    attempts: HashMap<Source, Attempt>,
    /// Why they are out of date, when the last ask did not get them.
    trouble: HashMap<Source, String>,
    /// When their banked resets were last asked for.
    banked: HashMap<Source, u64>,
    poked: HashSet<Source>,
    /// The person asked for them: at once, and a stopped sandbox may be started.
    wanted: HashSet<Source>,
    /// Being asked from a sandbox that has to start first.
    waking: HashSet<Source>,
    /// The logins and keys sbx has, once listed.
    secrets: Option<Secrets>,
    /// A usage panel opened: list the accounts anew and check them all.
    opened: bool,
    /// The person did that, not a session that reconnected.
    refresh: bool,
}

/// Persist unsuccessful attempts too, so restarting sandd respects Retry-After.
#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
struct Attempt {
    finished_at: u64,
    /// How long the provider asked to wait, in place of [`USAGE_EVERY`].
    #[serde(default)]
    retry_after: Option<Duration>,
}

impl Attempt {
    fn over(&self, at: u64) -> bool {
        at.saturating_sub(self.finished_at) >= self.retry_after.unwrap_or(USAGE_EVERY).as_secs()
    }
}

/// Those of one login.
struct Sandboxes {
    running: Vec<String>,
    /// To start one of; empty while one runs or is about to.
    stopped: Vec<String>,
}

impl Usage {
    /// The person's own request is always due. A burst of turns leaves one pending refresh. Consume
    /// it only when the request starts so a poke during the fetch is retained.
    fn take_due(&mut self, source: &Source, at: u64) -> bool {
        if self.waking.contains(source) {
            return false;
        }
        if !self.wanted.contains(source) && self.attempts.get(source).is_some_and(|last| !last.over(at)) {
            return false;
        }
        self.poked.remove(source);
        true
    }

    /// Whether it is time to ask for the banked resets too.
    fn take_banked(&mut self, source: &Source, at: u64) -> bool {
        let due = self.banked.get(source).is_none_or(|last| at.saturating_sub(*last) >= USAGE_BANKED.as_secs());
        if due {
            self.banked.insert(source.clone(), at);
        }
        due
    }
}

pub struct Daemon {
    dirs: Dirs,
    endpoint: Endpoint,
    sbx: Sbx,
    listener: Listener,
    started: u64,
    born: Instant,
    /// How long it waits for the last daemon's sessions before picking primaries.
    grace: Duration,
    exe: Option<(PathBuf, Option<Stamp>)>,
    /// The data directory it serves: one made again at the same path is another's.
    data: Option<Identity>,
    next_id: AtomicU64,
    conns: Mutex<HashMap<u64, Arc<Conn>>>,
    sandboxes: Mutex<HashMap<String, Sandbox>>,
    usage: Mutex<Usage>,
    /// The agents' activity read so far; held while it is read.
    activity: Arc<Mutex<crate::activity::Ledger>>,
    /// Set once the daemon is to end, with why.
    ending: Mutex<Option<String>>,
    outdated: AtomicBool,
    idle_since: Mutex<Option<Instant>>,
    idle: Duration,
}

/// Runs the daemon of `dirs` in this process until it ends. With `takeover`
/// it waits for a daemon still running to end first (an upgrade hands over).
pub fn run(dirs: &Dirs, takeover: bool) -> Result<i32> {
    let endpoint = Endpoint::of(dirs);
    endpoint.prepare()?;
    let lock_path = dirs.locks_dir().join("sandd.lock");
    let deadline = Instant::now() + Duration::from_secs(if takeover { 20 } else { 0 });
    let held = loop {
        if let Some(held) = crate::lock::try_hold(&lock_path)? {
            break held;
        }
        if Instant::now() >= deadline {
            // Another daemon runs: nothing to do.
            return Ok(0);
        }
        thread::sleep(Duration::from_millis(50));
    };
    let log = log_file(&endpoint);
    *lock(&LOG) = open_log(&log).ok().map(|file| (log.clone(), file));
    // What the code it shares with sessions logs goes to the daemon's log too.
    crate::log::set_sink(Some(Box::new(|line| note(format!("{line:?}")))));

    // A newer sand handed its executable over: that one serves.
    if let Some(latest) = super::latest(dirs)
        && proto::newer(&latest.version, VERSION) == Some(true)
        && Path::new(&latest.exe).is_file()
    {
        note(format!("sand {} is newer; handing over to {}", latest.version, latest.exe));
        drop(held);
        super::spawn_exe(Path::new(&latest.exe), dirs, true)?;
        return Ok(0);
    }

    let idle = std::env::var("SAND_DAEMON_IDLE_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .map(Duration::from_secs)
        .unwrap_or(IDLE);
    // Taking over, the last daemon's sessions are on their way back: the oldest stays primary.
    let grace = if takeover { GRACE } else { Duration::ZERO };
    let daemon = Daemon::start(dirs, Sbx::prepared(false).quiet(), idle, grace)?;
    daemon.main_loop();
    drop(held);
    Ok(0)
}

impl Daemon {
    /// Listens, and serves clients from now on; `main_loop` keeps it going.
    fn start(dirs: &Dirs, sbx: Sbx, idle: Duration, grace: Duration) -> Result<Arc<Self>> {
        let endpoint = Endpoint::of(dirs);
        let listener = Listener::bind(&endpoint)?;
        let exe = std::env::current_exe().ok().map(|path| {
            let stamp = stamp(&path);
            (path, stamp)
        });
        let daemon = Arc::new(Daemon {
            dirs: dirs.clone(),
            sbx,
            started: now(),
            born: Instant::now(),
            grace,
            exe,
            data: Identity::of(&dirs.data),
            next_id: AtomicU64::new(1),
            conns: Mutex::new(HashMap::new()),
            sandboxes: Mutex::new(HashMap::new()),
            usage: Mutex::new(Usage::default()),
            activity: Arc::default(),
            ending: Mutex::new(None),
            outdated: AtomicBool::new(false),
            idle_since: Mutex::new(Some(Instant::now())),
            idle,
            endpoint,
            listener,
        });
        daemon.load_usage();
        note(format!("sandd {VERSION} (protocol {PROTOCOL}) listening at {}", daemon.endpoint.describe()));
        {
            let daemon = Arc::clone(&daemon);
            thread::Builder::new().name("sandd-accept".into()).spawn(move || daemon.accept())?;
        }
        {
            let daemon = Arc::clone(&daemon);
            thread::Builder::new().name("sandd-usage".into()).spawn(move || daemon.watch_usage())?;
        }
        Ok(daemon)
    }

    /// Runs until the daemon is to end, then ends it.
    fn main_loop(&self) {
        let mut looked = Instant::now();
        loop {
            thread::sleep(Duration::from_millis(100));
            if let Some(reason) = lock(&self.ending).clone() {
                self.end(&reason);
                return;
            }
            self.check_idle();
            self.assign_primaries();
            if looked.elapsed() >= LOOK_EVERY {
                looked = Instant::now();
                self.look_around();
            }
        }
    }

    fn stop(&self, reason: &str) {
        let mut ending = lock(&self.ending);
        if ending.is_none() {
            *ending = Some(reason.to_string());
        }
    }

    /// Tells every client the daemon ends, and removes what says it runs.
    fn end(&self, reason: &str) {
        note(format!("ending: {reason}"));
        let conns: Vec<Arc<Conn>> = lock(&self.conns).values().cloned().collect();
        for conn in conns {
            conn.send(&ToClient::Restarting { reason: reason.to_string() });
            let _ = lock(&conn.writer).shutdown(std::net::Shutdown::Both);
        }
        let _ = self.listener.set_nonblocking(true);
        self.listener.unlink(&self.endpoint);
        // Not into a data directory made again since: it is another daemon's.
        if Identity::of(&self.dirs.data) == self.data {
            self.save_usage();
        }
    }

    fn check_idle(&self) {
        let sessions = lock(&self.conns).values().any(|c| c.session.is_some());
        let mut idle = lock(&self.idle_since);
        match (*idle, sessions) {
            (_, true) => *idle = None,
            (None, false) => *idle = Some(Instant::now()),
            (Some(since), false) if since.elapsed() >= self.idle => self.stop("idle"),
            _ => {}
        }
    }

    /// Ends when the data directory is gone, or hands over when the
    /// executable was replaced (an upgrade): the new one serves from now on.
    fn look_around(&self) {
        if !self.dirs.data.is_dir() || Identity::of(&self.dirs.data) != self.data {
            self.stop("the data directory is gone");
            return;
        }
        let Some((path, was)) = &self.exe else { return };
        let is = stamp(path);
        if is == *was || self.outdated.swap(true, Ordering::Relaxed) {
            return;
        }
        if is.is_some() {
            note(format!("{} was replaced; handing over to it", path.display()));
            if let Err(err) = super::spawn_exe(path, &self.dirs, true) {
                note(format!("could not start the new daemon: {err:#}"));
            }
        }
        self.stop("sand was upgraded");
    }

    fn accept(self: Arc<Self>) {
        loop {
            match self.listener.accept() {
                Ok(stream) => {
                    if lock(&self.ending).is_some() {
                        return;
                    }
                    let daemon = Arc::clone(&self);
                    let _ = thread::Builder::new().name("sandd-conn".into()).spawn(move || daemon.serve(stream));
                }
                Err(_) if lock(&self.ending).is_some() => return,
                Err(err) => {
                    note(format!("accept failed: {err}"));
                    thread::sleep(Duration::from_millis(200));
                }
            }
        }
    }

    /// Talks to one client until it goes.
    fn serve(self: Arc<Self>, stream: Stream) {
        let Ok(read_half) = stream.try_clone() else { return };
        let _ = stream.set_write_timeout(Some(WRITE_WITHIN));
        let _ = read_half.set_read_timeout(Some(HELLO_WITHIN));
        let mut reader = BufReader::new(read_half);
        let Ok(Some(ToDaemon::Hello { protocol, version, pid, role, session, token, exe })) = proto::read(&mut reader)
        else {
            return;
        };
        let refuse = |stream: &Stream, reason: String| {
            let mut stream = stream;
            let _ = proto::write(&mut stream, &ToClient::Refused { reason, protocol: PROTOCOL });
        };
        if !self.listener.admits(token.as_deref()) {
            note(format!("refused pid {pid}: wrong secret"));
            refuse(&stream, "not admitted".into());
            return;
        }
        // A newer sand: this daemon steps aside for it, and its sessions come back to the new one.
        if protocol > PROTOCOL || proto::newer(&version, VERSION) == Some(true) {
            note(format!("sand {version} (protocol {protocol}, pid {pid}) is newer; handing over"));
            if let Some(exe) = exe.filter(|e| Path::new(e).is_absolute()) {
                record_latest(&self.dirs, &Latest { version: version.clone(), exe });
            }
            let mut stream = &stream;
            let _ = proto::write(&mut stream, &ToClient::Restarting { reason: format!("sand {version} takes over") });
            self.stop(&format!("a newer sand ({version}) connected"));
            return;
        }
        if protocol < MIN_PROTOCOL {
            refuse(&stream, format!("sandd {VERSION} no longer speaks protocol {protocol}; restart this session"));
            return;
        }
        let session = match (role, session) {
            (Role::Session, Some(info)) => match valid(info) {
                Some(info) => Some(info),
                None => {
                    refuse(&stream, "that session is not valid".into());
                    return;
                }
            },
            (Role::Session, None) => {
                refuse(&stream, "a session says who it is".into());
                return;
            }
            (Role::Control, _) => None,
        };
        let _ = reader.get_ref().set_read_timeout(None);
        let conn = Arc::new(Conn {
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            writer: Mutex::new(stream),
            pid,
            version,
            session,
            primary: AtomicBool::new(false),
            usage: Mutex::new(None),
            accounts: AtomicBool::new(false),
        });
        self.join(&conn);
        while let Ok(Some(message)) = proto::read::<ToDaemon>(&mut reader) {
            if !self.handle(&conn, message) {
                break;
            }
        }
        self.leave(&conn);
    }

    fn join(self: &Arc<Self>, conn: &Arc<Conn>) {
        // A running inbox may send to this session as soon as it is visible.
        // The client must read Welcome first.
        conn.send(&ToClient::Welcome {
            protocol: PROTOCOL,
            version: VERSION.to_string(),
            pid: std::process::id(),
            primary: false,
        });
        lock(&self.conns).insert(conn.id, Arc::clone(conn));
        let Some(info) = &conn.session else { return };
        note(format!(
            "session {} of '{}' (pid {}, sand {}) attached",
            info.session, info.sandbox, conn.pid, conn.version
        ));
        let pending = {
            let mut sandboxes = lock(&self.sandboxes);
            let sandbox = sandboxes.entry(info.sandbox.clone()).or_default();
            sandbox.empty_since = None;
            // Back: what it was answering is its again.
            for inflight in sandbox.inflight.values_mut().filter(|i| i.session == info.session) {
                inflight.orphaned = None;
            }
            sandbox.pending.clone()
        };
        if let Some(approvals) = pending {
            conn.send(&ToClient::Pending { approvals });
        }
        self.serve_sandbox(&info.sandbox);
        self.assign_primaries();
    }

    fn leave(&self, conn: &Arc<Conn>) {
        lock(&self.conns).remove(&conn.id);
        let Some(info) = &conn.session else { return };
        note(format!("session {} of '{}' detached", info.session, info.sandbox));
        let still_here = self.session_conn(&info.sandbox, &info.session).is_some();
        let mut rewrite = false;
        {
            let mut sandboxes = lock(&self.sandboxes);
            if let Some(sandbox) = sandboxes.get_mut(&info.sandbox) {
                if !still_here {
                    for inflight in sandbox.inflight.values_mut().filter(|i| i.session == info.session) {
                        inflight.orphaned = Some(Instant::now());
                    }
                    let before = sandbox.questions.len();
                    sandbox.questions.retain(|q| q.session != info.session);
                    rewrite = sandbox.questions.len() != before;
                }
                if self.sessions_of(&info.sandbox).is_empty() {
                    sandbox.empty_since = Some(Instant::now());
                }
            }
        }
        if rewrite {
            self.write_question(&info.sandbox);
        }
        self.assign_primaries();
    }

    /// Answers one message; false to end the connection.
    fn handle(&self, conn: &Arc<Conn>, message: ToDaemon) -> bool {
        match message {
            ToDaemon::Hello { .. } => return false,
            ToDaemon::Ping => {
                conn.send(&ToClient::Pong);
            }
            ToDaemon::Status => {
                conn.send(&ToClient::Status { status: self.status() });
            }
            ToDaemon::Stop { reason } => {
                note(format!("asked to stop by pid {}: {reason}", conn.pid));
                self.stop(&reason);
                return false;
            }
            ToDaemon::Outcome { id, outcome } => self.outcome(conn, &id, &outcome),
            ToDaemon::Question { id, question, yes, no } => {
                let (Some(sandbox), Some(session)) = (conn.sandbox(), conn.session_id()) else { return true };
                if !network::valid_request_id(&id) {
                    return true;
                }
                {
                    let mut sandboxes = lock(&self.sandboxes);
                    let entry = sandboxes.entry(sandbox.to_string()).or_default();
                    entry.questions.retain(|q| q.id != id);
                    entry.questions.push(Question { id, session: session.to_string(), question, yes, no });
                }
                self.write_question(sandbox);
            }
            ToDaemon::Unquestion { id } => {
                let Some(sandbox) = conn.sandbox() else { return true };
                {
                    let mut sandboxes = lock(&self.sandboxes);
                    if let Some(entry) = sandboxes.get_mut(sandbox) {
                        entry.questions.retain(|q| !(q.id == id && Some(q.session.as_str()) == conn.session_id()));
                    }
                }
                self.write_question(sandbox);
            }
            ToDaemon::Usage { source } => {
                *lock(&conn.usage) = Some(source.provider);
                // Before the secrets are listed it is not known which login that is.
                if let Some(limits) = self.source_of(conn).and_then(|source| self.limits_of(&source)) {
                    conn.send(&ToClient::Limits { limits });
                }
            }
            ToDaemon::UsagePoke => {
                if let Some(source) = self.source_of(conn) {
                    lock(&self.usage).poked.insert(source);
                }
            }
            ToDaemon::Accounts { refresh } => {
                conn.accounts.store(true, Ordering::Relaxed);
                if lock(&self.usage).secrets.is_some() {
                    self.send_accounts();
                }
                let mut usage = lock(&self.usage);
                usage.opened = true;
                usage.refresh |= refresh;
            }
            ToDaemon::Activity => self.send_activity(conn),
        }
        true
    }

    fn status(&self) -> DaemonStatus {
        let conns: Vec<Arc<Conn>> = lock(&self.conns).values().cloned().collect();
        let mut sessions: Vec<Attached> = conns
            .iter()
            .filter_map(|c| {
                let info = c.session.as_ref()?;
                Some(Attached {
                    sandbox: info.sandbox.clone(),
                    session: info.session.clone(),
                    pid: c.pid,
                    description: info.description.clone(),
                    primary: c.primary.load(Ordering::Relaxed),
                    version: c.version.clone(),
                })
            })
            .collect();
        sessions.sort_by(|a, b| (&a.sandbox, a.pid).cmp(&(&b.sandbox, b.pid)));
        let mut requests: Vec<Waiting> = lock(&self.sandboxes)
            .iter()
            .flat_map(|(sandbox, entry)| {
                entry.inflight.iter().map(move |(id, i)| Waiting {
                    sandbox: sandbox.clone(),
                    id: id.clone(),
                    kind: i.kind.clone(),
                    what: i.what.clone(),
                    session: i.session.clone(),
                    fallback: i.fallback,
                    age: i.since.elapsed().as_secs(),
                    orphaned: i.orphaned.map(|t| t.elapsed().as_secs()),
                })
            })
            .collect();
        requests.sort_by(|a, b| b.age.cmp(&a.age).then_with(|| a.id.cmp(&b.id)));
        DaemonStatus {
            pid: std::process::id(),
            version: VERSION.to_string(),
            protocol: PROTOCOL,
            started: self.started,
            endpoint: self.endpoint.describe(),
            sessions,
            outdated: self.outdated.load(Ordering::Relaxed),
            requests,
            commit_time: super::commit_time(),
        }
    }

    /// The sessions of `sandbox`, oldest first.
    fn sessions_of(&self, sandbox: &str) -> Vec<Arc<Conn>> {
        let mut found: Vec<Arc<Conn>> =
            lock(&self.conns).values().filter(|c| c.sandbox() == Some(sandbox)).cloned().collect();
        found.sort_by_key(|c| (c.session.as_ref().map_or(0, |s| s.started), c.pid, c.id));
        found
    }

    fn session_conn(&self, sandbox: &str, session: &str) -> Option<Arc<Conn>> {
        self.sessions_of(sandbox).into_iter().find(|c| c.session_id() == Some(session))
    }

    /// Makes the oldest session of each sandbox (one that answers requests,
    /// if any does) its primary, telling those whose part changed. A new
    /// daemon first waits a moment for the last one's sessions to come back.
    fn assign_primaries(&self) {
        if self.born.elapsed() < self.grace {
            return;
        }
        let sandboxes: HashSet<String> =
            lock(&self.conns).values().filter_map(|c| c.sandbox().map(str::to_string)).collect();
        for sandbox in sandboxes {
            let sessions = self.sessions_of(&sandbox);
            let primary = sessions.iter().find(|c| c.bridge()).or(sessions.first()).map(|c| c.id);
            for conn in &sessions {
                let is = Some(conn.id) == primary;
                if conn.primary.swap(is, Ordering::Relaxed) != is {
                    conn.send(&ToClient::Primary { primary: is });
                }
            }
        }
    }

    /// The session that answers requests naming no session (or one not here).
    fn primary_of(&self, sandbox: &str) -> Option<Arc<Conn>> {
        // During takeover the first bridge back may not own the request.
        // Leave it in the inbox until its session returns or a primary is elected.
        self.sessions_of(sandbox).into_iter().find(|c| c.bridge() && c.primary.load(Ordering::Relaxed))
    }

    /// Starts the thread that serves `sandbox`'s requests, unless it runs.
    fn serve_sandbox(self: &Arc<Self>, sandbox: &str) {
        {
            let mut sandboxes = lock(&self.sandboxes);
            let entry = sandboxes.entry(sandbox.to_string()).or_default();
            if entry.serving {
                return;
            }
            entry.serving = true;
        }
        let service = Service { daemon: Arc::clone(self), sandbox: sandbox.to_string() };
        let _ = thread::Builder::new().name(format!("sandd-{sandbox}")).spawn(move || service.run());
    }

    /// Writes the outcome of request `id`, which `conn` answered, where the agent reads it.
    fn outcome(&self, conn: &Arc<Conn>, id: &str, outcome: &Value) {
        let (Some(sandbox), Some(session)) = (conn.sandbox(), conn.session_id()) else { return };
        if !network::valid_request_id(id) || !outcome.is_object() {
            return;
        }
        let results = self.dirs.policy_dir(sandbox).join("results");
        let file = results.join(format!("{id}.json"));
        let mine = {
            let mut sandboxes = lock(&self.sandboxes);
            let entry = sandboxes.entry(sandbox.to_string()).or_default();
            match entry.inflight.get(id) {
                Some(inflight) if inflight.session == session => {
                    entry.inflight.remove(id);
                    true
                }
                Some(_) => false,
                // Routed by the daemon before this one: written unless it already is.
                None => !file.exists(),
            }
        };
        if mine {
            let _ = fs::create_dir_all(&results);
            if let Err(err) = network::write_json(&file, outcome) {
                note(format!("could not write {}: {err}", file.display()));
                return;
            }
        }
        conn.send(&ToClient::Written { id: id.to_string() });
    }

    /// Puts the latest question for the agent's UI in `question.json`, naming
    /// the session whose agent should show it; removes it when none is asked.
    fn write_question(&self, sandbox: &str) {
        let latest = lock(&self.sandboxes).get(sandbox).and_then(|s| s.questions.last().cloned());
        let file = self.dirs.policy_dir(sandbox).join(network::QUESTION_FILE);
        match latest {
            Some(q) => {
                let _ = fs::create_dir_all(self.dirs.policy_dir(sandbox));
                let body = json!({"id": q.id, "question": q.question, "yes": q.yes, "no": q.no, "session": q.session});
                let _ = network::write_json(&file, &body);
            }
            None => {
                let _ = fs::remove_file(file);
            }
        }
    }

    // --- activity ----------------------------------------------------------------

    /// Reads what the agents' transcripts gained and sends `conn` the year's
    /// activity, on a thread of its own: the first read of a long history takes
    /// a while, and the connection's other messages do not wait for it. Asks
    /// that come meanwhile wait for the read before them and find little new.
    fn send_activity(&self, conn: &Arc<Conn>) {
        let (ledger, sandboxes, conn) = (Arc::clone(&self.activity), self.dirs.sandboxes_dir(), Arc::clone(conn));
        let spawned = thread::Builder::new().name("sandd-activity".into()).spawn(move || {
            let started = Instant::now();
            let activity = {
                let mut ledger = lock(&ledger);
                ledger.scan(&sandboxes);
                ledger.activity(crate::activity::today(), ACTIVITY_DAYS)
            };
            if started.elapsed() > Duration::from_secs(1) {
                note(format!("read the agents' activity in {:.1}s", started.elapsed().as_secs_f64()));
            }
            conn.send(&ToClient::Activity { activity });
        });
        if let Err(err) = spawned {
            note(format!("could not read the agents' activity: {err}"));
        }
    }

    // --- subscription limits -------------------------------------------------

    fn usage_file(&self) -> PathBuf {
        self.endpoint.dir.join("usage.json")
    }

    /// The limits the last daemon read, so that a restart neither shows
    /// nothing nor asks again at once. No credentials are kept.
    fn load_usage(&self) {
        let Some(saved) =
            fs::read_to_string(self.usage_file()).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok())
        else {
            return;
        };
        if saved["format"] != USAGE_FORMAT {
            return;
        }
        let mut usage = lock(&self.usage);
        if let Ok(cached) = serde_json::from_value::<Vec<(Source, Limits)>>(saved["cached"].clone()) {
            usage.cached = cached.into_iter().collect();
        }
        if let Ok(attempts) = serde_json::from_value::<Vec<(Source, Attempt)>>(saved["attempts"].clone()) {
            usage.attempts = attempts.into_iter().collect();
        }
    }

    fn save_usage(&self) {
        // Held while writing: two logins may have been read at once.
        let usage = lock(&self.usage);
        let saved = json!({
            "format": USAGE_FORMAT,
            "cached": usage.cached.iter().collect::<Vec<_>>(),
            "attempts": usage.attempts.iter().collect::<Vec<_>>(),
        });
        let _ = network::write_json(&self.usage_file(), &saved);
    }

    /// The limits of `source`, marked out of date when they are.
    fn limits_of(&self, source: &Source) -> Option<Limits> {
        let usage = lock(&self.usage);
        let mut limits = usage.cached.get(source)?.clone();
        let now = now();
        let age = Duration::from_secs(now.saturating_sub(limits.fetched_at));
        limits.stale = match usage.trouble.get(source) {
            Some(why) => Some(why.clone()),
            None if usage.attempts.get(source).is_some_and(|last| last.retry_after.is_some()) => {
                Some("waiting to retry the quota check".into())
            }
            None if age > USAGE_STALE => Some("not read for a while".into()),
            None => None,
        };
        if limits.stale.is_some() {
            // What was used of a window went with it.
            for window in limits.windows.iter_mut().filter(|w| w.resets_at.is_some_and(|at| at <= now)) {
                (window.used, window.resets_at) = (0.0, None);
            }
            limits.banked = limits.banked.filter(|b| b.expires_at.is_none_or(|at| at > now));
        }
        Some(limits)
    }

    /// The login the agent of `conn` uses; `None` while it wants no limits,
    /// or sbx's secrets are not listed yet.
    fn source_of(&self, conn: &Conn) -> Option<Source> {
        let provider = (*lock(&conn.usage))?;
        Some(lock(&self.usage).secrets.as_ref()?.source(provider, conn.sandbox()?))
    }

    /// Asks for the limits of each login a session uses, and of the others
    /// when a usage panel opens, as often as is polite, and sends them to the
    /// sessions that want them.
    fn watch_usage(self: Arc<Self>) {
        loop {
            thread::sleep(Duration::from_millis(500));
            if lock(&self.ending).is_some() {
                return;
            }
            let conns: Vec<Arc<Conn>> = lock(&self.conns).values().cloned().collect();
            let (opened, refresh) = {
                let mut usage = lock(&self.usage);
                (std::mem::take(&mut usage.opened), std::mem::take(&mut usage.refresh))
            };
            let asked = conns.iter().any(|c| lock(&c.usage).is_some());
            if opened || (asked && lock(&self.usage).secrets.is_none()) {
                self.list_secrets();
                // Known only now whose limits they are: what was read before is sent.
                for conn in &conns {
                    if let Some(limits) = self.source_of(conn).and_then(|source| self.limits_of(&source)) {
                        conn.send(&ToClient::Limits { limits });
                    }
                }
            }
            if opened {
                let sources: Vec<Source> = self.accounts().into_iter().filter_map(|(_, source)| source).collect();
                {
                    let mut usage = lock(&self.usage);
                    if refresh {
                        usage.wanted.extend(sources.iter().cloned());
                    }
                    usage.poked.extend(sources);
                }
                self.send_accounts();
            }
            let mut wanted: HashSet<Source> = conns.iter().filter_map(|c| self.source_of(c)).collect();
            wanted.extend(lock(&self.usage).poked.iter().cloned());
            for source in wanted {
                let due = lock(&self.usage).take_due(&source, now());
                if !due {
                    continue;
                }
                let stopped =
                    if lock(&self.usage).wanted.remove(&source) { self.sandboxes_of(&source).stopped } else { vec![] };
                if stopped.is_empty() {
                    self.note_usage(&source, self.fetch(&source));
                } else {
                    self.wake_usage(source, stopped);
                }
            }
        }
    }

    fn list_secrets(&self) {
        let listed = self.sbx.capture(crate::args!["secret", "ls", "--json"]).ok().flatten();
        let listed = listed.and_then(|text| Secrets::parse(&text));
        let mut usage = lock(&self.usage);
        // When sbx cannot say, what it said before stands.
        if listed.is_some() || usage.secrets.is_none() {
            usage.secrets = Some(listed.unwrap_or_default());
        }
    }

    /// Every account and the login its limits are read with, without the limits.
    fn accounts(&self) -> Vec<(Account, Option<Source>)> {
        let config = crate::config::Config::load(&self.dirs).ok();
        let conns: Vec<Arc<Conn>> = lock(&self.conns).values().cloned().collect();
        let mut used: Vec<Source> = conns.iter().filter_map(|c| self.source_of(c)).collect();
        let usage = lock(&self.usage);
        used.retain(|source| usage.cached.contains_key(source));
        accounts::list(usage.secrets.as_ref().unwrap_or(&Secrets::default()), config.as_ref(), &used)
    }

    /// Sends the accounts to the sessions that asked for them.
    fn send_accounts(&self) {
        let conns: Vec<Arc<Conn>> =
            lock(&self.conns).values().filter(|c| c.accounts.load(Ordering::Relaxed)).cloned().collect();
        if conns.is_empty() {
            return;
        }
        let mut listed = self.accounts();
        for (account, source) in &mut listed {
            let Some(source) = source else { continue };
            account.limits = self.limits_of(source);
            if account.limits.is_none() {
                account.why = lock(&self.usage).trouble.get(source).cloned();
            }
        }
        for conn in conns {
            let own = self.source_of(&conn);
            let accounts = listed
                .iter()
                .map(|(account, source)| Account { current: source.is_some() && *source == own, ..account.clone() });
            conn.send(&ToClient::Accounts { accounts: accounts.collect() });
        }
    }

    /// The sandboxes that sign in with `source`, those with sessions first.
    fn sandboxes_of(&self, source: &Source) -> Sandboxes {
        let conns: Vec<Arc<Conn>> = lock(&self.conns).values().cloned().collect();
        let attached = conns.iter().filter(|c| self.source_of(c).as_ref() == Some(source));
        let mut names: Vec<String> = attached.filter_map(|c| c.sandbox().map(str::to_string)).collect();
        names.sort();
        let (running, mut stopped) = self.sbx.of_agent(source.provider.agent()).unwrap_or_default();
        {
            let usage = lock(&self.usage);
            let same =
                |name: &String| usage.secrets.as_ref().is_some_and(|s| s.source(source.provider, name) == *source);
            stopped.retain(same);
            // One with a session is starting: it is asked once it runs.
            if stopped.iter().any(|name| names.contains(name)) {
                stopped.clear();
            }
            names.extend(running.iter().filter(|name| same(name)).cloned());
        }
        let mut seen = HashSet::new();
        // An attached session's sandbox may still be starting, or run another agent than its harness's name says.
        names.retain(|name| seen.insert(name.clone()) && running.contains(name));
        if !names.is_empty() {
            stopped.clear();
        }
        Sandboxes { running: names, stopped }
    }

    /// Asks from one of the `stopped` sandboxes, on a thread of its own: it
    /// has to start first. sbx stops it again when nothing uses it.
    fn wake_usage(self: &Arc<Self>, source: Source, stopped: Vec<String>) {
        lock(&self.usage).waking.insert(source.clone());
        let daemon = Arc::clone(self);
        let asking = source.clone();
        let spawned = thread::Builder::new().name("sandd-wake".into()).spawn(move || {
            let fetched = daemon.fetch_stopped(&asking, &stopped);
            {
                // Asked for again meanwhile: this is the answer to that too.
                let mut usage = lock(&daemon.usage);
                usage.poked.remove(&asking);
                usage.wanted.remove(&asking);
            }
            daemon.note_usage(&asking, fetched);
            lock(&daemon.usage).waking.remove(&asking);
        });
        if spawned.is_err() {
            lock(&self.usage).waking.remove(&source);
        }
    }

    /// Starts the first of `stopped` that will, and asks from there.
    fn fetch_stopped(&self, source: &Source, stopped: &[String]) -> Option<Fetched> {
        let mut last = None;
        for sandbox in stopped.iter().take(USAGE_TRIES) {
            let ready = self.sbx.keep_alive(sandbox).and_then(|awake| {
                self.sbx.capture_bounded(crate::args!["exec", sandbox, "true"], 1, USAGE_START)?;
                Ok(awake)
            });
            let _awake = match ready {
                Ok(awake) => awake,
                Err(err) => {
                    last = Some(Fetched::Failed(err.context(format!("starting '{sandbox}'"))));
                    continue;
                }
            };
            let banked = lock(&self.usage).take_banked(source, now());
            return Some(source.fetch(&self.sbx, sandbox, self.managed(source), banked));
        }
        last
    }

    /// Whether sbx has the login, and not the sandbox itself.
    fn managed(&self, source: &Source) -> bool {
        lock(&self.usage).secrets.as_ref().is_some_and(|s| s.has_oauth(source))
    }

    /// Asks from the first running sandbox whose login is taken.
    fn fetch(&self, source: &Source) -> Option<Fetched> {
        let mut last = None;
        let managed = self.managed(source);
        let running = self.sandboxes_of(source).running;
        let banked = !running.is_empty() && lock(&self.usage).take_banked(source, now());
        for sandbox in running.iter().take(USAGE_TRIES) {
            let fetched = source.fetch(&self.sbx, sandbox, managed, banked);
            // One made before the sign-in stays signed out: another may not be.
            if !matches!(fetched, Fetched::Expired | Fetched::NoLogin | Fetched::Failed(_)) {
                return Some(fetched);
            }
            last = Some(fetched);
        }
        last
    }

    /// Takes in what asking for the limits of `source` came to.
    fn note_usage(&self, source: &Source, fetched: Option<Fetched>) {
        let agent = crate::tern::product_name(source.provider.agent());
        let mut cleared = false;
        {
            let mut usage = lock(&self.usage);
            let mut attempt = Attempt { finished_at: now(), retry_after: None };
            let trouble = match fetched {
                Some(Fetched::Quota(mut quota)) => {
                    if quota.banked_unknown {
                        // Those read before stand until they run out.
                        let before = usage.cached.get(source).and_then(|limits| limits.banked.clone());
                        quota.banked = before.filter(|b| b.expires_at.is_none_or(|at| at > now()));
                    }
                    usage.cached.insert(source.clone(), Limits::new(quota, now()));
                    None
                }
                None => {
                    // Nothing was asked: a provider's wait stands, or else a sandbox started soon is asked soon.
                    match usage.attempts.get(source).filter(|last| last.retry_after.is_some() && !last.over(now())) {
                        Some(last) => attempt = *last,
                        None => attempt.finished_at -= (USAGE_EVERY - USAGE_IDLE).as_secs(),
                    }
                    Some(format!("no {agent} sandbox runs with this login"))
                }
                Some(Fetched::NoLogin) => {
                    // Clear a previous subscription after sign-out or a switch to an API key.
                    cleared = usage.cached.remove(source).is_some();
                    None
                }
                Some(Fetched::Expired) => {
                    note(format!("usage endpoint: {agent}'s login was turned down"));
                    Some(format!("{agent}'s login was turned down; sign in again in a sandbox"))
                }
                Some(Fetched::RateLimited(retry)) => {
                    // Anthropic says 0 while it keeps refusing: that names no wait.
                    attempt.retry_after = retry.filter(|wait| !wait.is_zero());
                    let wait = attempt.retry_after.unwrap_or(USAGE_EVERY);
                    note(format!("usage endpoint: {agent} asked too often; waiting {}s", wait.as_secs()));
                    Some("the provider asked sand to ask for the limits less often".to_string())
                }
                Some(Fetched::Failed(err)) => {
                    note(format!("usage endpoint: {err:#}"));
                    Some("sand could not read the limits lately".to_string())
                }
            };
            usage.attempts.insert(source.clone(), attempt);
            match trouble {
                Some(why) => usage.trouble.insert(source.clone(), why),
                None => usage.trouble.remove(source),
            };
        }
        self.save_usage();
        self.send_accounts();
        let limits = match self.limits_of(source) {
            Some(limits) => limits,
            None if cleared => Limits::new(Quota::default(), now()),
            None => return,
        };
        let conns: Vec<Arc<Conn>> = lock(&self.conns).values().cloned().collect();
        for conn in conns.iter().filter(|c| self.source_of(c).as_ref() == Some(source)) {
            conn.send(&ToClient::Limits { limits: limits.clone() });
        }
    }
}

/// Checks a session's hello: everything in it becomes a path or a log line.
fn valid(mut info: SessionInfo) -> Option<SessionInfo> {
    let name_ok = info.sandbox.len() >= 2
        && info.sandbox.len() <= 128
        && info.sandbox.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && info.sandbox.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.');
    if !name_ok || !crate::attention::valid_session(&info.session) {
        return None;
    }
    if info.pane.as_ref().is_some_and(|p| p.len() > 20 || !p.bytes().all(|b| b.is_ascii_digit())) {
        info.pane = None;
    }
    info.description = info.description.chars().filter(|c| !c.is_control()).take(500).collect();
    info.statusline_mcp.retain(|s| crate::mcp::valid_name(s));
    Some(info)
}

/// The thread that serves one sandbox: its requests, sbx's approvals for it,
/// and its status line's MCP servers. It ends a while after its last session.
struct Service {
    daemon: Arc<Daemon>,
    sandbox: String,
}

impl Service {
    fn daemon(&self) -> &Arc<Daemon> {
        &self.daemon
    }

    fn run(self) {
        let d = self.daemon();
        let (inbox, policy) = (d.dirs.requests_dir(&self.sandbox), d.dirs.policy_dir(&self.sandbox));
        let _ = fs::create_dir_all(&inbox);
        let _ = fs::create_dir_all(policy.join("results"));
        self.clear_dead_runs();
        let (mut pending_at, mut mcp_at, mut expired_at) = (None::<Instant>, Instant::now(), Instant::now());
        note(format!("serving sandbox '{}'", self.sandbox));
        loop {
            if lock(&d.ending).is_some() {
                return;
            }
            let empty_for = lock(&d.sandboxes).get(&self.sandbox).and_then(|s| s.empty_since).map(|t| t.elapsed());
            if empty_for.is_some_and(|e| e >= LINGER) {
                break;
            }
            self.intake(&inbox, &policy);
            self.answer_orphans(&policy);
            if pending_at.is_none_or(|t| t.elapsed() >= PENDING_EVERY) {
                pending_at = Some(Instant::now());
                self.list_pending(&policy);
            }
            if mcp_at.elapsed() >= MCP_EVERY {
                mcp_at = Instant::now();
                self.refresh_mcp();
            }
            if expired_at.elapsed() >= Duration::from_secs(60) {
                expired_at = Instant::now();
                network::expire_results(&policy.join("results"));
            }
            thread::sleep(INTAKE_EVERY);
        }
        note(format!("sandbox '{}' has no sessions left", self.sandbox));
        // What the sandbox reads would be stale with nobody to answer it.
        let _ = fs::remove_file(policy.join("pending.json"));
        let _ = fs::remove_file(policy.join(network::QUESTION_FILE));
        let mut sandboxes = lock(&d.sandboxes);
        // A session that came back meanwhile keeps it served.
        if d.sessions_of(&self.sandbox).is_empty() {
            sandboxes.remove(&self.sandbox);
        } else if let Some(entry) = sandboxes.get_mut(&self.sandbox) {
            entry.serving = false;
            drop(sandboxes);
            d.serve_sandbox(&self.sandbox);
        }
    }

    /// Takes the requests the agent filed, each to the session it is for.
    fn intake(&self, inbox: &Path, policy: &Path) {
        let d = self.daemon();
        for (id, path) in network::inbox_entries(inbox).into_iter().take(20) {
            if lock(&d.sandboxes).get(&self.sandbox).is_some_and(|s| s.inflight.contains_key(&id)) {
                // Sent already, and not yet removed: removed now.
                let _ = fs::remove_file(&path);
                continue;
            }
            let request = match network::read_request_file(&path) {
                network::Intake::NotYet => continue,
                network::Intake::Unreadable => {
                    let _ = fs::remove_file(&path);
                    let failed = json!({"ok": false, "allowed": false, "message": "sand could not read the request"});
                    let _ = network::write_json(&policy.join("results").join(format!("{id}.json")), &failed);
                    continue;
                }
                network::Intake::Request(request) => request,
            };
            let session =
                request["session"].as_str().filter(|s| crate::attention::valid_session(s)).map(str::to_string);
            match request["kind"].as_str() {
                Some("status") => {
                    let _ = fs::remove_file(&path);
                    if let Some(conn) = session.and_then(|s| d.session_conn(&self.sandbox, &s)) {
                        conn.send(&ToClient::AgentStatus { report: request });
                    }
                }
                Some("answer") => {
                    let _ = fs::remove_file(&path);
                    self.pass_answer(policy, &id, &request);
                }
                _ => {
                    let named =
                        session.as_deref().and_then(|s| d.session_conn(&self.sandbox, s)).filter(|c| c.bridge());
                    let fallback = named.is_none();
                    let target = named.or_else(|| d.primary_of(&self.sandbox));
                    // Nobody answers requests now: it waits for a session that does.
                    let Some(conn) = target else { continue };
                    let Some(session) = conn.session_id().map(str::to_string) else { continue };
                    lock(&d.sandboxes)
                        .entry(self.sandbox.clone())
                        .or_default()
                        .inflight
                        .insert(id.clone(), Inflight::new(session, &request, fallback));
                    if conn.send(&ToClient::Request { id: id.clone(), request }) {
                        let _ = fs::remove_file(&path);
                    } else if let Some(s) = lock(&d.sandboxes).get_mut(&self.sandbox) {
                        // Sent next time, perhaps elsewhere.
                        s.inflight.remove(&id);
                    }
                }
            }
        }
    }

    /// The agent's UI answered a question: to the session that asks it.
    fn pass_answer(&self, policy: &Path, id: &str, request: &Value) {
        let d = self.daemon();
        let said = match request["said"].as_str() {
            Some("yes") => Some(true),
            Some("no") => Some(false),
            _ => None,
        };
        let question = request["question"].as_str().unwrap_or_default();
        let asker = lock(&d.sandboxes)
            .get(&self.sandbox)
            .and_then(|s| s.questions.iter().find(|q| q.id == question).map(|q| q.session.clone()));
        let delivered = match (said, asker.and_then(|s| d.session_conn(&self.sandbox, &s))) {
            (Some(said), Some(conn)) => conn.send(&ToClient::Answer { question: question.to_string(), said }),
            _ => false,
        };
        let outcome = match (said, delivered) {
            (None, _) => json!({"ok": false, "allowed": false, "message": "an answer says yes or no"}),
            (_, true) => json!({"ok": true, "allowed": false, "message": "answered"}),
            (_, false) => json!({"ok": false, "allowed": false, "message": "sand no longer asks that question"}),
        };
        let _ = network::write_json(&policy.join("results").join(format!("{id}.json")), &outcome);
    }

    /// Requests whose session went away and did not come back are answered as failed.
    fn answer_orphans(&self, policy: &Path) {
        let d = self.daemon();
        let orphans: Vec<String> = {
            let mut sandboxes = lock(&d.sandboxes);
            let Some(entry) = sandboxes.get_mut(&self.sandbox) else { return };
            let gone: Vec<String> = entry
                .inflight
                .iter()
                .filter(|(_, i)| i.orphaned.is_some_and(|t| t.elapsed() >= ORPHANED_AFTER))
                .map(|(id, _)| id.clone())
                .collect();
            for id in &gone {
                entry.inflight.remove(id);
            }
            gone
        };
        for id in orphans {
            let failed =
                json!({"ok": false, "allowed": false, "message": "the sand session answering this request ended"});
            let _ = network::write_json(&policy.join("results").join(format!("{id}.json")), &failed);
        }
    }

    /// Lists sbx's pending approvals for the sandbox: for the mod, and for every session.
    fn list_pending(&self, policy: &Path) {
        let d = self.daemon();
        if !d.sessions_of(&self.sandbox).iter().any(|c| c.bridge()) {
            return;
        }
        let listed = d.sbx.capture(crate::args!["policy", "approval", "ls", "--json"]).ok().flatten();
        // An sbx without approvals leaves the list out: the mod then offers allow rules alone.
        let Some(approvals) = listed.and_then(|json| network::parse_approvals(&json, &self.sandbox)) else { return };
        let approvals = serde_json::to_value(approvals).unwrap_or_default();
        let changed = {
            let mut sandboxes = lock(&d.sandboxes);
            let entry = sandboxes.entry(self.sandbox.clone()).or_default();
            let changed = entry.pending.as_ref() != Some(&approvals);
            entry.pending = Some(approvals.clone());
            changed
        };
        if !changed {
            return;
        }
        let _ = network::write_json(&policy.join("pending.json"), &json!({ "approvals": approvals }));
        for conn in d.sessions_of(&self.sandbox) {
            conn.send(&ToClient::Pending { approvals: approvals.clone() });
        }
    }

    /// Keeps `runtime/mcp-status` fresh while a session's status line shows it.
    fn refresh_mcp(&self) {
        let d = self.daemon();
        let mut servers: Vec<String> = d
            .sessions_of(&self.sandbox)
            .iter()
            .flat_map(|c| c.session.iter().flat_map(|s| s.statusline_mcp.clone()))
            .collect();
        servers.sort();
        servers.dedup();
        if servers.is_empty() {
            return;
        }
        let status = crate::mcp::status(&d.sbx, &servers);
        let _ = crate::runtime::write_mcp_status(&d.dirs.runtime_dir(&self.sandbox), &status);
    }

    /// Removes the output of host commands of sessions that are gone (their
    /// files are named after the session's process); a live session's stay.
    fn clear_dead_runs(&self) {
        let d = self.daemon();
        let runs = d.dirs.sandbox_dir(&self.sandbox).join("runs");
        let Ok(entries) = fs::read_dir(&runs) else { return };
        let alive: HashSet<String> = crate::lock::session_pids(&d.dirs, &self.sandbox).into_iter().collect();
        for path in entries.flatten().map(|e| e.path()) {
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let pid = name.split('-').next().unwrap_or_default().to_string();
            if !alive.contains(&pid) {
                let _ = fs::remove_file(path);
            }
        }
    }
}

/// Records that sand `version` at `exe` is the newest seen, for whoever
/// starts the next daemon: the newest always serves.
pub fn record_latest(dirs: &Dirs, latest: &Latest) {
    let file = Endpoint::of(dirs).dir.join(LATEST_FILE);
    let newer = super::latest(dirs).is_none_or(|known| proto::newer(&latest.version, &known.version) != Some(false));
    if newer {
        let _ = network::write_json(&file, latest);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::client::{Link, tests::info};

    /// Waits up to five seconds for `what`.
    fn until(why: &str, what: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !what() {
            assert!(Instant::now() < deadline, "{why}");
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn daemon(dirs: &Dirs) -> (Arc<Daemon>, thread::JoinHandle<()>) {
        let daemon = Daemon::start(dirs, Sbx::with_bin("/nonexistent/sbx"), Duration::from_secs(60), GRACE).unwrap();
        let main = {
            let daemon = Arc::clone(&daemon);
            thread::spawn(move || daemon.main_loop())
        };
        (daemon, main)
    }

    fn put(dir: &Path, id: &str, request: Value) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join(format!("{id}.json")), request.to_string()).unwrap();
    }

    fn result(dirs: &Dirs, id: &str) -> Option<Value> {
        let text = fs::read_to_string(dirs.policy_dir("claude-proj").join(format!("results/{id}.json"))).ok()?;
        serde_json::from_str(&text).ok()
    }

    #[test]
    fn a_reconnecting_session_keeps_its_requests_until_it_returns() {
        let tmp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(tmp.path()).unwrap();
        let dirs = Dirs { home: root.join("home"), data: root.join("data"), config_file: root.join("c.toml") };
        let inbox = dirs.requests_dir("claude-proj");
        // Keep the election pending while the two sessions reconnect in a known order.
        let daemon = Daemon::start(&dirs, Sbx::with_bin("/nonexistent/sbx"), IDLE, Duration::MAX).unwrap();
        put(&inbox, "r1", json!({"host": "a.com", "session": "200"}));
        put(&inbox, "r2", json!({"host": "b.com", "session": "100"}));
        let next = |session| {
            let info = info("claude-proj", session);
            let mut conn = crate::daemon::connect(&dirs, Role::Session, Some(info), false).unwrap();
            conn.reader.get_ref().set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let Some(ToClient::Request { id, .. }) = proto::read(&mut conn.reader).unwrap() else {
                panic!("expected a request for {session}");
            };
            (conn, id)
        };
        let (_first, id) = next("100");
        assert_eq!(id, "r2");
        let (_second, id) = next("200");
        assert_eq!(id, "r1");
        daemon.stop("done");
        daemon.main_loop();
    }

    #[test]
    fn the_status_lists_requests_waiting_and_those_the_primary_took_for_naming_no_session() {
        let tmp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(tmp.path()).unwrap();
        let dirs = Dirs { home: root.join("home"), data: root.join("data"), config_file: root.join("c.toml") };
        let inbox = dirs.requests_dir("claude-proj");
        let (daemon, main) = daemon(&dirs);
        let older = Link::start(&dirs, info("claude-proj", "100"));
        let newer = Link::start(&dirs, info("claude-proj", "200"));
        let (to_older, to_newer) = (older.handle().requests(), newer.handle().requests());
        until("the oldest session is primary", || older.handle().primary());

        put(&inbox, "r1", json!({"kind": "host_run", "command": "docker\nps", "session": "200"}));
        assert_eq!(to_newer.recv_timeout(Duration::from_secs(5)).unwrap().0, "r1");
        put(&inbox, "r2", json!({"kind": "host_run", "command": "make test"}));
        assert_eq!(to_older.recv_timeout(Duration::from_secs(5)).unwrap().0, "r2");

        let mut listed = daemon.status().requests;
        listed.sort_by(|a, b| a.id.cmp(&b.id));
        let seen: Vec<_> = listed
            .iter()
            .map(|r| (r.id.as_str(), r.kind.as_str(), r.what.as_str(), r.session.as_str(), r.fallback))
            .collect();
        assert_eq!(seen, [("r1", "host_run", "docker ps", "200", false), ("r2", "host_run", "make test", "100", true)]);

        newer.handle().outcome("r1", json!({"ok": true, "allowed": true, "message": "ran"}));
        until("r1 written", || result(&dirs, "r1").is_some());
        assert_eq!(daemon.status().requests.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["r2"]);
        daemon.stop("done");
        main.join().unwrap();
    }

    #[test]
    fn requests_go_to_the_session_that_filed_them_and_survive_a_daemon_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(tmp.path()).unwrap();
        let dirs = Dirs { home: root.join("home"), data: root.join("data"), config_file: root.join("c.toml") };
        let inbox = dirs.requests_dir("claude-proj");
        let (first, main) = daemon(&dirs);

        let older = Link::start(&dirs, info("claude-proj", "100"));
        let newer = Link::start(&dirs, info("claude-proj", "200"));
        let (to_older, to_newer) = (older.handle().requests(), newer.handle().requests());
        let (status_tx, statuses) = std::sync::mpsc::channel();
        newer.on_agent_status(move |report| {
            let _ = status_tx.send(report);
        });
        until("the oldest session is primary", || older.handle().primary() && !newer.handle().primary());

        // Each request reaches the session it names; one naming none reaches the primary.
        put(&inbox, "r1", json!({"host": "a.com", "session": "200"}));
        let (id, request) = to_newer.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!((id.as_str(), request["host"].as_str()), ("r1", Some("a.com")));
        put(&inbox, "r2", json!({"host": "b.com"}));
        assert_eq!(to_older.recv_timeout(Duration::from_secs(5)).unwrap().0, "r2");
        put(&inbox, "r3", json!({"kind": "status", "status": "busy", "session": "200", "seq": 1}));
        assert_eq!(statuses.recv_timeout(Duration::from_secs(5)).unwrap()["status"], "busy");
        until("taken", || fs::read_dir(&inbox).unwrap().count() == 0);
        assert!(to_older.try_recv().is_err() && to_newer.try_recv().is_err(), "each went to one session only");

        newer.handle().outcome("r1", json!({"ok": true, "allowed": true, "message": "a.com allowed"}));
        until("r1 written", || result(&dirs, "r1").is_some());

        // A question in the agent's UI names the session that asks, and its answer goes back there.
        let answers = older.handle().ask_inline("q1", "Restart sand on it now?", "Restart now", "Later");
        let question = dirs.policy_dir("claude-proj").join(network::QUESTION_FILE);
        until("question put", || question.exists());
        let shown: Value = serde_json::from_str(&fs::read_to_string(&question).unwrap()).unwrap();
        assert_eq!(shown["session"], "100");
        put(&inbox, "a1", json!({"kind": "answer", "question": "q1", "said": "yes"}));
        assert!(answers.recv_timeout(Duration::from_secs(5)).unwrap());
        until("answer acknowledged", || result(&dirs, "a1").is_some());
        assert_eq!(result(&dirs, "a1").unwrap()["ok"], true);
        put(&inbox, "a2", json!({"kind": "answer", "question": "q-gone", "said": "no"}));
        until("stale answer refused", || result(&dirs, "a2").is_some());
        assert_eq!(result(&dirs, "a2").unwrap()["ok"], false);

        // The daemon ends (an upgrade, a restart): nothing is lost.
        first.stop("test restart");
        main.join().unwrap();
        // An outcome due meanwhile, and a request filed meanwhile.
        older.handle().outcome("r2", json!({"ok": true, "allowed": true, "message": "b.com allowed"}));
        put(&inbox, "r4", json!({"host": "c.com", "session": "200"}));
        let (second, main) = daemon(&dirs);
        until("r2 written by the next daemon", || result(&dirs, "r2").is_some());
        assert_eq!(to_newer.recv_timeout(Duration::from_secs(5)).unwrap().0, "r4");
        until("the question is put again", || question.exists());
        until("the oldest is primary again", || older.handle().primary() && !newer.handle().primary());

        // The primary ends: the next oldest takes over, and the requests naming nobody go to it.
        drop(older);
        until("the next is primary", || newer.handle().primary());
        until("its question went with it", || !question.exists());
        put(&inbox, "r5", json!({"host": "d.com"}));
        assert_eq!(to_newer.recv_timeout(Duration::from_secs(5)).unwrap().0, "r5");
        let status = second.status();
        assert_eq!(status.sessions.len(), 1);
        assert!(status.sessions[0].primary);
        second.stop("done");
        main.join().unwrap();
    }

    #[test]
    fn a_request_whose_session_ended_is_answered_as_failed() {
        let tmp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(tmp.path()).unwrap();
        let dirs = Dirs { home: root.join("home"), data: root.join("data"), config_file: root.join("c.toml") };
        let (daemon, main) = daemon(&dirs);
        let session = Link::start(&dirs, info("claude-proj", "300"));
        let requests = session.handle().requests();
        put(&dirs.requests_dir("claude-proj"), "r1", json!({"host": "a.com", "session": "300"}));
        assert_eq!(requests.recv_timeout(Duration::from_secs(5)).unwrap().0, "r1");
        drop(session);
        // Back-dated, rather than waiting the whole while.
        until("orphaned", || {
            let mut sandboxes = lock(&daemon.sandboxes);
            let inflight = sandboxes.get_mut("claude-proj").and_then(|s| s.inflight.get_mut("r1"));
            match inflight {
                Some(i) if i.orphaned.is_some() => {
                    i.orphaned = Instant::now().checked_sub(ORPHANED_AFTER);
                    true
                }
                _ => false,
            }
        });
        until("answered", || result(&dirs, "r1").is_some());
        assert!(result(&dirs, "r1").unwrap()["message"].as_str().unwrap().contains("ended"));
        daemon.stop("done");
        main.join().unwrap();
    }

    #[test]
    fn quota_pokes_coalesce_until_the_login_is_due() {
        let mut usage = Usage::default();
        let source = Source::of("codex").unwrap();
        let other = Source::of("claude").unwrap();
        assert!(usage.take_due(&source, 1000));
        usage.attempts.insert(source.clone(), Attempt { finished_at: 1000, retry_after: None });
        for at in [1001, 1002, 1179] {
            usage.poked.insert(source.clone());
            assert!(!usage.take_due(&source, at));
        }
        assert!(usage.take_due(&other, 1179));
        assert!(usage.take_due(&source, 1180));
        usage.attempts.insert(source.clone(), Attempt { finished_at: 1180, retry_after: None });
        assert!(!usage.take_due(&source, 1359));
        assert!(usage.take_due(&source, 1360));
        // Nor is it asked twice at once, even for the person.
        usage.waking.insert(source.clone());
        usage.wanted.insert(source.clone());
        assert!(!usage.take_due(&source, 9000));
    }

    #[test]
    fn a_refresh_is_due_at_once_whatever_the_wait() {
        let mut usage = Usage::default();
        let source = Source::of("claude").unwrap();
        let wait = Some(Duration::from_secs(3600));
        usage.attempts.insert(source.clone(), Attempt { finished_at: 1000, retry_after: wait });
        usage.poked.insert(source.clone());
        assert!(!usage.take_due(&source, 1000));
        usage.wanted.insert(source.clone());
        assert!(usage.take_due(&source, 1000));
    }

    #[test]
    fn banked_resets_are_asked_for_seldom_and_kept_in_between() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = Dirs { home: tmp.path().into(), data: tmp.path().join("data"), config_file: tmp.path().join("c") };
        let (daemon, main) = daemon(&dirs);
        let source = Source::of("claude").unwrap();
        {
            let mut usage = lock(&daemon.usage);
            assert!(usage.take_banked(&source, 1000) && !usage.take_banked(&source, 2799));
            assert!(usage.take_banked(&source, 2800));
        }
        let read = |used, count: Option<u64>, banked_unknown, expires_at| {
            let windows = vec![crate::usage::Window { seconds: 18_000, used, resets_at: None }];
            let banked = count.map(|count| crate::usage::Banked { count, expires_at });
            daemon.note_usage(&source, Some(Fetched::Quota(Quota { windows, banked, banked_unknown })));
            let limits = daemon.limits_of(&source).unwrap();
            (limits.windows[0].used, limits.banked.map(|b| b.count))
        };
        assert_eq!(read(10.0, Some(1), false, None), (10.0, Some(1)));
        assert_eq!(read(20.0, None, true, None), (20.0, Some(1)));
        assert_eq!(read(30.0, None, false, None), (30.0, None));
        assert_eq!(read(40.0, Some(1), false, Some(now() - 1)), (40.0, Some(1)));
        assert_eq!(read(50.0, None, true, None), (50.0, None), "they ran out");
        daemon.stop("done");
        main.join().unwrap();
    }

    /// A daemon with a stand-in for sbx: OAuth logins for both providers, a
    /// running Claude sandbox signed out, one signed in, and a stopped Codex one.
    #[cfg(unix)]
    #[test]
    fn quotas_are_asked_for_every_account_and_a_stopped_sandbox_is_started_only_on_request() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(tmp.path()).unwrap();
        let dirs = Dirs { home: root.join("home"), data: root.join("data"), config_file: root.join("c.toml") };
        fs::create_dir_all(&dirs.home).unwrap();
        let (bin, log, list) = (root.join("sbx"), root.join("log"), root.join("ls.json"));
        let sandboxes = |codex: &str| {
            json!([
                {"name": "claude-old", "agent": "claude", "status": "running"},
                {"name": "claude-proj", "agent": "claude", "status": "running"},
                {"name": "claude-off", "agent": "claude", "status": "stopped"},
                {"name": "codex-proj", "agent": "codex", "status": codex},
            ])
            .to_string()
        };
        fs::write(&list, sandboxes("stopped")).unwrap();
        let script = r#"#!/bin/sh
echo "$1 $2" >> LOG
[ "$1 $2 $3 $4" = "exec -i codex-proj sh" ] && { read _; exit 0; }
[ "$1 $3" = "exec true" ] && exit 0
if [ "$1" = exec ] && [ "$7" != sbx ]; then exit 1; fi
case "$1 $2" in
  "secret ls") echo '{"secrets": [{"scope": "global", "type": "service", "name": "anthropic", "secret": "(oauth configured)"},
    {"scope": "global", "type": "service", "name": "openai", "secret": "(oauth configured)"}]}' ;;
  "ls --json") cat LIST ;;
  "exec claude-old") printf '{}\n401 \n' ;;
  "exec claude-proj") printf '%s\n200 \n' '{"five_hour": {"utilization": 70, "resets_at": null},
    "cedar_ember": {"grants": [{"resets_left": 1, "ends_at": null}]}}' ;;
  "exec codex-proj") printf '%s\n200 \n' '{"rate_limit": {"primary_window": {"used_percent": 5, "limit_window_seconds": 18000}}}' ;;
esac"#;
        let script = script.replace("LOG", log.to_str().unwrap()).replace("LIST", list.to_str().unwrap());
        fs::write(&bin, script).unwrap();
        fs::set_permissions(&bin, PermissionsExt::from_mode(0o755)).unwrap();
        let sbx = Sbx::with_bin(bin.to_str().unwrap()).quiet();
        let daemon = Daemon::start(&dirs, sbx, Duration::from_secs(60), GRACE).unwrap();
        let main = {
            let daemon = Arc::clone(&daemon);
            thread::spawn(move || daemon.main_loop())
        };

        let link = Link::start(&dirs, info("claude-old", "100"));
        let (limits_tx, limits) = std::sync::mpsc::channel();
        let (accounts_tx, accounts) = std::sync::mpsc::channel();
        link.on_accounts(move |list| drop(accounts_tx.send(list)));
        link.watch_limits(Source::of("claude").unwrap(), move |l| drop(limits_tx.send(l)));
        // Its own sandbox is signed out: another one of the same login answers.
        let own = limits.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!((own.windows[0].used, own.banked.unwrap().count), (70.0, 1));
        let asked = fs::read_to_string(&log).unwrap();
        assert!(!asked.contains("codex-proj") && !asked.contains("claude-off"), "{asked}");

        let next = |ready: &dyn Fn(&Account) -> bool| loop {
            let list = accounts.recv_timeout(Duration::from_secs(10)).unwrap();
            assert_eq!(
                list.iter().map(|a| (a.id.as_str(), a.current)).collect::<Vec<_>>(),
                [("anthropic", true), ("openai", false)]
            );
            if ready(&list[1]) {
                return list;
            }
        };
        let codex = Source::of("codex").unwrap();
        let used = |account: &Account| account.limits.as_ref().map(|l| l.windows[0].used);
        // Asked again, as for a session that reconnected: none is started.
        let again = || {
            let mut usage = lock(&daemon.usage);
            usage.attempts.remove(&codex);
            usage.opened = true;
        };
        for conn in lock(&daemon.conns).values() {
            conn.accounts.store(true, Ordering::Relaxed);
        }
        again();
        let listed = next(&|codex| codex.why.is_some());
        assert_eq!(listed[1].why.as_deref(), Some("no Codex sandbox runs with this login"));
        assert_eq!(used(&listed[0]), Some(70.0));
        assert!(!fs::read_to_string(&log).unwrap().contains("exec -i"));

        // The person opens the panel: a stopped sandbox is started and asked.
        lock(&daemon.usage).attempts.remove(&codex);
        link.handle().ask_accounts();
        next(&|codex| used(codex) == Some(5.0));
        let asked = fs::read_to_string(&log).unwrap();
        assert!(!asked.contains("claude-off"), "a running one of its login answers: {asked}");
        while lock(&daemon.usage).waking.contains(&codex) {
            thread::sleep(Duration::from_millis(10));
        }

        // Once one runs it is asked itself.
        let started = || fs::read_to_string(&log).unwrap().matches("exec -i").count();
        let before = started();
        fs::write(&list, sandboxes("running")).unwrap();
        lock(&daemon.usage).cached.remove(&codex);
        lock(&daemon.usage).attempts.remove(&codex);
        link.handle().ask_accounts();
        next(&|codex| used(codex) == Some(5.0));
        assert_eq!(started(), before);

        // Stopped again, the last reading stays, marked stale.
        fs::write(&list, sandboxes("stopped")).unwrap();
        again();
        let listed = next(&|codex| codex.limits.as_ref().is_some_and(|l| l.stale.is_some()));
        assert_eq!(used(&listed[1]), Some(5.0));
        assert_eq!(started(), before);
        daemon.stop("done");
        main.join().unwrap();
    }

    #[test]
    fn an_old_reading_forgets_what_has_reset_since() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = Dirs { home: tmp.path().into(), data: tmp.path().join("data"), config_file: tmp.path().join("c") };
        let (daemon, main) = daemon(&dirs);
        let source = Source::of("codex").unwrap();
        let window = |seconds, resets_at| crate::usage::Window { seconds, used: 60.0, resets_at };
        let later = now() + 9000;
        let windows = vec![window(18_000, Some(now() - 10)), window(604_800, Some(later))];
        let banked = Some(crate::usage::Banked { count: 1, expires_at: Some(now() - 10) });
        lock(&daemon.usage)
            .cached
            .insert(source.clone(), Limits::new(Quota { windows, banked, ..Default::default() }, now() - 7200));
        let limits = daemon.limits_of(&source).unwrap();
        assert!(limits.stale.is_some() && limits.banked.is_none());
        let left: Vec<_> = limits.windows.iter().map(|w| (w.used, w.resets_at)).collect();
        assert_eq!(left, [(0.0, None), (60.0, Some(later))]);
        daemon.stop("done");
        main.join().unwrap();
    }

    #[test]
    fn provider_wait_survives_restart_even_without_a_cached_quota() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = Dirs { home: tmp.path().into(), data: tmp.path().join("data"), config_file: tmp.path().join("c") };
        let (daemon, main) = daemon(&dirs);
        let source = Source::of("codex").unwrap();
        let retry = Duration::from_secs(3600);
        lock(&daemon.usage).attempts.insert(source.clone(), Attempt { finished_at: 1000, retry_after: Some(retry) });
        daemon.save_usage();
        *lock(&daemon.usage) = Usage::default();
        daemon.load_usage();
        {
            let mut usage = lock(&daemon.usage);
            usage.poked.insert(source.clone());
            assert!(!usage.take_due(&source, 4599));
            assert!(usage.take_due(&source, 4600));
        }
        daemon.stop("done");
        main.join().unwrap();
    }

    #[test]
    fn asked_too_often_the_limits_wait_as_long_as_the_provider_says() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = Dirs { home: tmp.path().into(), data: tmp.path().join("data"), config_file: tmp.path().join("c") };
        let (daemon, main) = daemon(&dirs);
        let source = Source::of("claude").unwrap();
        let waited = |fetched| {
            daemon.note_usage(&source, fetched);
            let last = lock(&daemon.usage).attempts[&source];
            (0..).find(|after| last.over(last.finished_at + after)).unwrap()
        };
        let limited = |seconds: Option<u64>| Some(Fetched::RateLimited(seconds.map(Duration::from_secs)));
        // Refused again and again, it waits no longer.
        for _ in 0..3 {
            assert_eq!(waited(limited(None)), 180);
        }
        assert_eq!(waited(limited(Some(0))), 180);
        assert_eq!(waited(limited(Some(60))), 60);
        assert_eq!(waited(limited(Some(900))), 900);
        assert_eq!(waited(None), 900, "nothing was asked: the wait stands");
        assert_eq!(waited(Some(Fetched::Expired)), 180);
        // The waits an older sandd made up are not kept.
        let old: Attempt = serde_json::from_str(r#"{"finished_at":1,"backoff":{"secs":900,"nanos":0}}"#).unwrap();
        assert!(old.over(181));
        daemon.stop("done");
        main.join().unwrap();
    }

    #[test]
    fn only_the_output_of_sessions_that_are_gone_is_cleared() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = Dirs { home: tmp.path().into(), data: tmp.path().join("data"), config_file: tmp.path().join("c") };
        let (daemon, main) = daemon(&dirs);
        let runs = dirs.sandbox_dir("claude-proj").join("runs");
        fs::create_dir_all(&runs).unwrap();
        let alive = crate::lock::attach(&dirs, "claude-proj", "here").unwrap();
        let pid = std::process::id();
        for name in [format!("{pid}-1.out"), format!("{pid}-2.done"), "1-1.out".into(), "1-2.done".into()] {
            fs::write(runs.join(name), "x").unwrap();
        }
        Service { daemon: Arc::clone(&daemon), sandbox: "claude-proj".into() }.clear_dead_runs();
        let mut left: Vec<String> =
            fs::read_dir(&runs).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        assert_eq!(left, [format!("{pid}-1.out"), format!("{pid}-2.done")]);
        drop(alive);
        daemon.stop("done");
        main.join().unwrap();
    }

    #[test]
    fn hellos_are_checked_before_they_name_anything() {
        let info = |sandbox: &str, session: &str| SessionInfo {
            sandbox: sandbox.into(),
            session: session.into(),
            started: 0,
            description: "in /p\u{1b}[31m".into(),
            pane: Some("12".into()),
            bridge: true,
            statusline_mcp: vec!["gitlab".into(), "../x".into()],
        };
        let ok = valid(info("claude-proj", "4242")).unwrap();
        assert_eq!(ok.description, "in /p[31m");
        assert_eq!(ok.statusline_mcp, ["gitlab"]);
        assert!(valid(info("../etc", "4242")).is_none());
        assert!(valid(info("claude-proj", "../1")).is_none());
        assert!(valid(info("x", "1")).is_none());
        let mut odd_pane = info("claude-proj", "1");
        odd_pane.pane = Some("1; rm".into());
        assert_eq!(valid(odd_pane).unwrap().pane, None);
    }
}
