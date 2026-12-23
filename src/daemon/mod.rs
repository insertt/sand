//! `sandd`, the host daemon that coordinates sand's sessions (see `server`),
//! and the way sessions and `sand daemon` reach it.
//!
//! Nobody installs or starts it: the first session that needs it starts it
//! (`sand daemon run`, detached, from the same executable), and it ends on
//! its own a while after the last session. `sand daemon status|start|stop|restart`
//! looks at it and starts or ends it by hand.
//!
//! Upgrades: whichever sand is newer serves. A daemon whose executable was
//! replaced hands over to the new one; one that a newer sand connects to
//! steps aside, noting that sand's executable for the next start; and a
//! session that finds the daemon gone starts the newest one it knows. Since a
//! daemon keeps nothing only in memory (see `server`), handing over loses
//! nothing: sessions reconnect within a moment.

pub mod client;
pub mod proto;
pub mod server;
pub mod transport;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use console::style;
use serde::{Deserialize, Serialize};

use crate::cli::DaemonCommand;
use crate::log;
use crate::paths::Dirs;
use proto::{DaemonStatus, PROTOCOL, Role, ToClient, ToDaemon};
use transport::{Endpoint, Stream};

/// This build's version, as `sand --version` shows it.
pub const VERSION: &str = env!("SAND_VERSION");

/// When the commit this build is from was made; `None` when it was built
/// outside a checkout.
pub fn commit_time() -> Option<u64> {
    option_env!("SAND_COMMIT_TIME")?.parse().ok()
}

/// Where the newest sand seen is noted, in the daemon's directory.
const LATEST_FILE: &str = "latest.json";

/// How long a new daemon may take to answer.
const START_WITHIN: Duration = Duration::from_secs(10);

/// The newest sand that has talked to a daemon of this data directory.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Latest {
    pub version: String,
    pub exe: String,
}

fn latest(dirs: &Dirs) -> Option<Latest> {
    let text = std::fs::read_to_string(Endpoint::of(dirs).dir.join(LATEST_FILE)).ok()?;
    serde_json::from_str(&text).ok()
}

/// Variables that tie a process to the terminal or Tern pane it started in:
/// the daemon serves every session, so it takes none of them.
const SESSION_ENV: &[&str] = &[
    "SAND_SESSION",
    "SAND_REPORT_STATUS",
    "SAND_ASK_ON_HOST",
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
    "LC_TERMINAL",
    "LC_TERMINAL_VERSION",
    "ITERM_SESSION_ID",
    "KITTY_WINDOW_ID",
    "WT_SESSION",
];

/// Starts `exe daemon run` for `dirs`, detached from this terminal and
/// process: it outlives the session that starts it. With `takeover` it waits
/// for the daemon running now to end.
pub fn spawn_exe(exe: &Path, dirs: &Dirs, takeover: bool) -> Result<()> {
    // The test binary is no sand: started as one it would run the tests again.
    if cfg!(test) {
        bail!("tests start no daemon");
    }
    let mut cmd = Command::new(exe);
    cmd.args(["daemon", "run"]);
    if takeover {
        cmd.arg("--takeover");
    }
    cmd.env("SAND_DATA_DIR", &dirs.data).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    for (name, _) in std::env::vars_os() {
        let name = name.to_string_lossy();
        if name.starts_with("TERN_") || SESSION_ENV.contains(&name.as_ref()) {
            cmd.env_remove(name.as_ref());
        }
    }
    detach(&mut cmd);
    let mut child = cmd.spawn().with_context(|| format!("starting {} daemon run", exe.display()))?;
    // Reaped here while this process lives; after that the system adopts it.
    thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// A session of its own, without the terminal: closing the terminal, or
/// Ctrl+C in it, does not reach the daemon.
#[cfg(unix)]
fn detach(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: setsid is async-signal-safe and touches nothing of this process.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
}

#[cfg(windows)]
fn detach(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
}

/// The executable the next daemon runs: the newest sand noted, when it is
/// newer than this one and still there, else this one.
fn daemon_exe(dirs: &Dirs) -> Result<PathBuf> {
    let own = std::env::current_exe().context("finding sand's executable")?;
    if let Some(latest) = latest(dirs)
        && proto::newer(&latest.version, VERSION) == Some(true)
        && Path::new(&latest.exe).is_file()
    {
        return Ok(PathBuf::from(latest.exe));
    }
    Ok(own)
}

/// Starts a daemon for `dirs`.
pub fn spawn(dirs: &Dirs) -> Result<()> {
    spawn_exe(&daemon_exe(dirs)?, dirs, false)
}

/// A connection to the daemon, after a hello it answered.
pub struct Connection {
    pub stream: Stream,
    pub reader: std::io::BufReader<Stream>,
    pub welcome: ToClient,
}

/// Connects and says hello as `role`; with `start`, starts a daemon when none
/// answers and waits for it.
pub fn connect(dirs: &Dirs, role: Role, session: Option<proto::SessionInfo>, start: bool) -> Result<Connection> {
    let endpoint = Endpoint::of(dirs);
    let mut started: Option<Instant> = None;
    loop {
        match transport::connect(&endpoint) {
            Ok((stream, token)) => return hello(stream, token, role, session),
            Err(err) => {
                if !start {
                    return Err(err).context("sandd does not run");
                }
                match started {
                    None => {
                        spawn(dirs)?;
                        started = Some(Instant::now());
                    }
                    Some(at) if at.elapsed() >= START_WITHIN => {
                        return Err(err)
                            .context(format!("sandd did not start (see {})", server::log_file(&endpoint).display()));
                    }
                    Some(_) => {}
                }
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

fn hello(stream: Stream, token: Option<String>, role: Role, session: Option<proto::SessionInfo>) -> Result<Connection> {
    let mut writer = stream.try_clone()?;
    let read_half = stream.try_clone()?;
    read_half.set_read_timeout(Some(Duration::from_secs(10)))?;
    let exe = std::env::current_exe().ok().map(|p| p.to_string_lossy().into_owned());
    let message = ToDaemon::Hello {
        protocol: PROTOCOL,
        version: VERSION.to_string(),
        pid: std::process::id(),
        role,
        session,
        token,
        exe,
    };
    proto::write(&mut writer, &message)?;
    let mut reader = std::io::BufReader::new(read_half);
    let welcome: ToClient = proto::read(&mut reader)?.context("sandd closed the connection")?;
    reader.get_ref().set_read_timeout(None)?;
    Ok(Connection { stream, reader, welcome })
}

/// `sand daemon …`.
pub fn command(action: DaemonCommand, dirs: &Dirs) -> Result<i32> {
    match action {
        DaemonCommand::Run { takeover } => server::run(dirs, takeover),
        DaemonCommand::Status { json } => status(dirs, json),
        DaemonCommand::Start => {
            let status = start(dirs)?;
            log::ok(format!("sandd {} runs (pid {})", status.version, status.pid));
            Ok(0)
        }
        DaemonCommand::Stop => {
            match stop(dirs, "sand daemon stop")? {
                Some(sessions) if sessions > 0 => log::ok(format!(
                    "sandd stopped; the {sessions} session(s) attached start it again when they next need it"
                )),
                Some(_) => log::ok("sandd stopped"),
                None => log::info("sandd does not run"),
            }
            Ok(0)
        }
        DaemonCommand::Restart => {
            let status = restart(dirs, "sand daemon restart")?;
            log::ok(format!("sandd {} runs again (pid {})", status.version, status.pid));
            Ok(0)
        }
    }
}

/// Asks the daemon how it is; `None` when none runs.
fn ask_status(dirs: &Dirs, start: bool) -> Result<Option<DaemonStatus>> {
    if !start && transport::connect(&Endpoint::of(dirs)).is_err() {
        return Ok(None);
    }
    let mut conn = connect(dirs, Role::Control, None, start)?;
    match conn.welcome {
        ToClient::Welcome { .. } => {}
        ToClient::Refused { reason, protocol } => bail!("sandd (protocol {protocol}) refused: {reason}"),
        // A newer sand is here: the daemon steps aside for it.
        ToClient::Restarting { .. } => {
            thread::sleep(Duration::from_millis(300));
            return ask_status(dirs, true);
        }
        other => bail!("sandd answered {other:?}"),
    }
    proto::write(&mut conn.stream, &ToDaemon::Status)?;
    conn.reader.get_ref().set_read_timeout(Some(Duration::from_secs(5)))?;
    loop {
        match proto::read::<ToClient>(&mut conn.reader)? {
            Some(ToClient::Status { status }) => return Ok(Some(status)),
            Some(_) => continue,
            None => bail!("sandd closed the connection"),
        }
    }
}

fn start(dirs: &Dirs) -> Result<DaemonStatus> {
    ask_status(dirs, true)?.context("sandd did not start")
}

/// Replaces the daemon with this sand's (or the newest seen).
pub fn restart(dirs: &Dirs, reason: &str) -> Result<DaemonStatus> {
    if ask_status(dirs, false)?.is_some() {
        // It waits for the old one to end: a session of an older sand that
        // reconnects sooner would start a daemon of its own again.
        spawn_exe(&daemon_exe(dirs)?, dirs, true)?;
        stop(dirs, reason)?;
    }
    start(dirs)
}

/// The daemon that runs, when it is of an older build than this sand. One of
/// an older version steps aside by itself; this is for builds of the same.
pub fn older(dirs: &Dirs) -> Result<Option<DaemonStatus>> {
    Ok(ask_status(dirs, false)?.filter(|status| !status.outdated && is_older(status, VERSION, commit_time())))
}

fn is_older(daemon: &DaemonStatus, version: &str, commit_time: Option<u64>) -> bool {
    if daemon.version == version || proto::newer(&daemon.version, version) == Some(true) {
        return false;
    }
    // One that does not say is from before daemons did.
    commit_time.is_some_and(|own| daemon.commit_time.is_none_or(|its| its < own))
}

/// Asks the daemon to end and waits until it has; the number of sessions it
/// had, or `None` when none ran.
fn stop(dirs: &Dirs, reason: &str) -> Result<Option<usize>> {
    let Some(status) = ask_status(dirs, false)? else { return Ok(None) };
    let mut conn = connect(dirs, Role::Control, None, false)?;
    proto::write(&mut conn.stream, &ToDaemon::Stop { reason: reason.to_string() })?;
    let lock = dirs.locks_dir().join("sandd.lock");
    let deadline = Instant::now() + Duration::from_secs(10);
    while crate::lock::is_held(&lock) {
        if Instant::now() >= deadline {
            bail!("sandd (pid {}) did not stop", status.pid);
        }
        thread::sleep(Duration::from_millis(50));
    }
    Ok(Some(status.sessions.len()))
}

fn status(dirs: &Dirs, json: bool) -> Result<i32> {
    let endpoint = Endpoint::of(dirs);
    let status = ask_status(dirs, false)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&status)?);
        return Ok(if status.is_some() { 0 } else { 1 });
    }
    let Some(status) = status else {
        println!("sandd does not run; the next session starts it ({})", endpoint.describe());
        return Ok(1);
    };
    let label = |text: &str| style(format!("{text:<9}")).dim();
    println!("  {} {} (protocol {}, pid {})", label("sandd"), status.version, status.protocol, status.pid);
    if status.version != VERSION {
        println!("  {} this sand is {VERSION}; `sand daemon restart` switches to it", label(""));
    }
    if status.outdated {
        println!("  {} its executable was replaced: it hands over to the new one", label(""));
    }
    println!("  {} {}", label("listening"), status.endpoint);
    println!("  {} {}", label("log"), server::log_file(&endpoint).display());
    let up = crate::state::now().saturating_sub(status.started);
    println!("  {} {}", label("up"), uptime(up));
    if status.sessions.is_empty() {
        println!("  {} none", label("sessions"));
    }
    for (i, s) in status.sessions.iter().enumerate() {
        let primary = if s.primary { ", primary" } else { "" };
        println!(
            "  {} {} — pid {}, sand {}{primary}: {}",
            label(if i == 0 { "sessions" } else { "" }),
            s.sandbox,
            s.pid,
            s.version,
            s.description
        );
    }
    for (i, r) in status.requests.iter().enumerate() {
        println!("  {} {}", label(if i == 0 { "waiting" } else { "" }), waiting_line(r, &status.sessions));
    }
    Ok(0)
}

/// `claude-proj host_run `docker ps` — 42s, session 1234 (primary: named no session)`.
fn waiting_line(r: &proto::Waiting, sessions: &[proto::Attached]) -> String {
    let what = if r.what.is_empty() { String::new() } else { format!(" `{}`", r.what) };
    let primary = sessions.iter().any(|s| s.sandbox == r.sandbox && s.session == r.session && s.primary);
    let routed = match (r.fallback, primary) {
        (true, true) => " (primary: named no session)",
        (true, false) => " (named no session)",
        _ => "",
    };
    let gone = r.orphaned.map(|g| format!(", its session gone {}", uptime(g))).unwrap_or_default();
    format!("{} {}{what} — {}, session {}{routed}{gone}", r.sandbox, r.kind, uptime(r.age), r.session)
}

/// `3d 4h`, `2h 5m`, `7m`, `12s`.
fn uptime(secs: u64) -> String {
    let (d, h, m) = (secs / 86_400, secs / 3600 % 24, secs / 60 % 60);
    match (d, h, m) {
        (0, 0, 0) => format!("{secs}s"),
        (0, 0, m) => format!("{m}m"),
        (0, h, m) => format!("{h}h {m}m"),
        (d, h, _) => format!("{d}d {h}h"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uptime_reads_short() {
        assert_eq!(uptime(12), "12s");
        assert_eq!(uptime(7 * 60 + 3), "7m");
        assert_eq!(uptime(2 * 3600 + 5 * 60), "2h 5m");
        assert_eq!(uptime(3 * 86_400 + 4 * 3600 + 59), "3d 4h");
    }

    #[test]
    fn a_daemon_of_an_older_build_is_told_by_its_commit() {
        let daemon = |version: &str, commit_time| DaemonStatus {
            pid: 1,
            version: version.into(),
            protocol: PROTOCOL,
            started: 0,
            endpoint: String::new(),
            sessions: vec![],
            outdated: false,
            requests: vec![],
            commit_time,
        };
        let own = |daemon: DaemonStatus| is_older(&daemon, "0.1.1 (bbb)", Some(200));
        assert!(own(daemon("0.1.1 (aaa)", Some(100))));
        assert!(own(daemon("0.1.1 (aaa)", None)), "from before daemons said");
        assert!(!own(daemon("0.1.1 (bbb)", Some(200))));
        assert!(!own(daemon("0.1.1 (ccc)", Some(300))), "an older sand leaves a newer daemon alone");
        assert!(!own(daemon("0.2.0 (ccc)", None)));
        assert!(!is_older(&daemon("0.1.1 (aaa)", Some(100)), "0.1.1", None), "it cannot tell");
    }

    #[test]
    fn waiting_requests_say_where_they_went_and_for_how_long() {
        let session = |session: &str, primary| proto::Attached {
            sandbox: "claude-proj".into(),
            session: session.into(),
            pid: 1,
            description: String::new(),
            primary,
            version: VERSION.into(),
        };
        let sessions = [session("100", true), session("200", false)];
        let request = |session: &str, fallback| proto::Waiting {
            sandbox: "claude-proj".into(),
            id: "r1".into(),
            kind: "host_run".into(),
            what: "docker ps".into(),
            session: session.into(),
            fallback,
            age: 42,
            orphaned: None,
        };
        assert_eq!(
            waiting_line(&request("100", true), &sessions),
            "claude-proj host_run `docker ps` — 42s, session 100 (primary: named no session)"
        );
        assert_eq!(
            waiting_line(&request("200", false), &sessions),
            "claude-proj host_run `docker ps` — 42s, session 200"
        );
    }
}
