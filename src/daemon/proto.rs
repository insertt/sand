//! What sand sessions and `sandd` say to each other: one JSON object per line.
//!
//! The protocol is versioned. A daemon serves every client whose protocol lies
//! in `MIN_PROTOCOL..=PROTOCOL`; a client sees the daemon's protocol in its
//! welcome. Two messages never change, whatever the version, so that any
//! client can always ask any daemon to step aside for a newer one:
//! `{"op": "hello", ...}` and `{"op": "stop", ...}`.

use std::io::{self, BufRead, Write};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The protocol this build speaks (3: quota providers and arbitrary
/// windows; 4: every account, and banked resets).
pub const PROTOCOL: u32 = 4;
/// The oldest protocol of a client this build's daemon still serves.
pub const MIN_PROTOCOL: u32 = 1;

/// A line longer than this ends the connection: nothing either side sends
/// comes near it, and a peer that does is broken or hostile.
pub const MAX_LINE: usize = 4 << 20;

/// What a client is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// A session attached to a sandbox: it answers its agent's requests.
    Session,
    /// `sand daemon status|stop|restart`: asks, and goes.
    Control,
}

/// Who a session is, sent with its hello and again after each reconnect.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub sandbox: String,
    /// `attention::session_id`: the name the agent's mod files requests under.
    pub session: String,
    /// When the session started (unix seconds): the oldest session of a
    /// sandbox is its primary, which stays so across daemon restarts.
    pub started: u64,
    /// What `sand status` shows about it.
    pub description: String,
    /// Its Tern pane, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane: Option<String>,
    /// It answers its agent's requests (it runs a bridge).
    #[serde(default)]
    pub bridge: bool,
    /// MCP servers whose status the in-sandbox status line shows: the daemon
    /// keeps `runtime/mcp-status` fresh while a session wants it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub statusline_mcp: Vec<String>,
}

/// Client to daemon.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ToDaemon {
    Hello {
        protocol: u32,
        version: String,
        pid: u32,
        role: Role,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<SessionInfo>,
        /// Windows only: the secret from the daemon's token file.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token: Option<String>,
        /// The client's executable: a newer one serves the next daemon.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exe: Option<String>,
    },
    /// The outcome of request `id`, for the daemon to write where the agent reads it.
    Outcome {
        id: String,
        outcome: Value,
    },
    /// A question to show in the agent's own UI (`network::Inline`), for this session's agent.
    Question {
        id: String,
        question: String,
        yes: String,
        no: String,
    },
    /// That question is no longer asked.
    Unquestion {
        id: String,
    },
    /// Send the limits of the login this session's agent uses.
    Usage {
        #[serde(flatten)]
        source: crate::usage::Source,
    },
    /// A turn ended: the limits may have moved.
    UsagePoke,
    /// Send the agents' activity of the past year, read afresh.
    Activity,
    /// Send every account, now and as their limits are read.
    Accounts {
        /// The person opened or refreshed the usage panel, so a stopped
        /// sandbox may be started to ask from. Not so when a session that
        /// reconnects asks again, or an older one.
        #[serde(default)]
        refresh: bool,
    },
    /// `Control`: who is attached, and how the daemon is.
    Status,
    /// `Control` (or a newer client): the daemon ends; sessions reconnect to the next one.
    Stop {
        reason: String,
    },
    Ping,
}

/// One attached session, as `Status` lists it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Attached {
    pub sandbox: String,
    pub session: String,
    pub pid: u32,
    pub description: String,
    pub primary: bool,
    pub version: String,
}

/// How the daemon is, for `sand daemon status`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub pid: u32,
    pub version: String,
    pub protocol: u32,
    pub started: u64,
    pub endpoint: String,
    pub sessions: Vec<Attached>,
    /// Set once the daemon's executable was replaced: it hands over to the new one.
    #[serde(default)]
    pub outdated: bool,
    /// Requests the agents filed that wait for an outcome, oldest first.
    #[serde(default)]
    pub requests: Vec<Waiting>,
    /// When the commit it was built from was made (unix seconds). Daemons
    /// from before this was reported leave it out.
    #[serde(default)]
    pub commit_time: Option<u64>,
}

/// A request handed to a session that has not answered it yet, as `Status` lists it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Waiting {
    pub sandbox: String,
    pub id: String,
    /// `host_run`, `mount`, `host_capture`, …; `allow` for a network request.
    pub kind: String,
    /// What it asks for, on one line: the command, the path, the pane or the host.
    pub what: String,
    /// The session that answers it.
    pub session: String,
    /// The request named no session it could go to, so the primary took it.
    pub fallback: bool,
    /// Seconds since it was handed over.
    pub age: u64,
    /// Seconds since its session went away, when it did.
    pub orphaned: Option<u64>,
}

/// The subscription limits, as the daemon last read them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Limits {
    pub windows: crate::usage::Windows,
    // Older clients read these two fields and ignore windows.
    pub five_hour: Option<f64>,
    pub seven_day: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub banked: Option<crate::usage::Banked>,
    /// When they were read (unix seconds).
    pub fetched_at: u64,
    /// Why they may be out of date, when they may.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale: Option<String>,
}

impl Limits {
    pub fn new(quota: crate::usage::Quota, fetched_at: u64) -> Self {
        let crate::usage::Quota { windows, banked, .. } = quota;
        Self {
            five_hour: windows.iter().find(|w| w.seconds == 18_000).map(|w| w.used),
            seven_day: windows.iter().find(|w| w.seconds == 604_800).map(|w| w.used),
            windows,
            banked,
            fetched_at,
            stale: None,
        }
    }
}

/// Daemon to client.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ToClient {
    Welcome {
        protocol: u32,
        version: String,
        pid: u32,
        /// Whether this session is its sandbox's primary.
        primary: bool,
    },
    /// Not served: why, and the daemon's protocol.
    Refused {
        reason: String,
        protocol: u32,
    },
    /// A request the agent filed, for this session to answer.
    Request {
        id: String,
        request: Value,
    },
    /// The outcome of request `id` is written: it need not be sent again.
    Written {
        id: String,
    },
    /// What the agent of this session does (`attention::Report`).
    AgentStatus {
        report: Value,
    },
    /// The agent's UI answered this session's question.
    Answer {
        question: String,
        said: bool,
    },
    /// The approvals sbx has pending for the sandbox, whenever they change.
    Pending {
        approvals: Value,
    },
    /// This session became (or stopped being) its sandbox's primary.
    Primary {
        primary: bool,
    },
    Limits {
        limits: Limits,
    },
    /// The agents' activity of the past year, as asked.
    Activity {
        activity: crate::activity::Activity,
    },
    Accounts {
        accounts: Vec<crate::accounts::Account>,
    },
    Status {
        status: DaemonStatus,
    },
    /// The daemon ends: reconnect, which starts the next one.
    Restarting {
        reason: String,
    },
    Pong,
}

/// Reads one message; `Ok(None)` at the end of the stream. A line that is
/// too long, or no message, is an error: the connection is not to be trusted.
pub fn read<T: for<'de> Deserialize<'de>>(reader: &mut impl BufRead) -> io::Result<Option<T>> {
    let mut line = Vec::new();
    loop {
        let buf = match reader.fill_buf() {
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if buf.is_empty() {
            return if line.is_empty() { Ok(None) } else { Err(io::Error::from(io::ErrorKind::UnexpectedEof)) };
        }
        let (take, done) = match buf.iter().position(|&b| b == b'\n') {
            Some(at) => (at + 1, true),
            None => (buf.len(), false),
        };
        if line.len() + take > MAX_LINE {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "message too long"));
        }
        line.extend_from_slice(&buf[..take]);
        reader.consume(take);
        if done {
            break;
        }
    }
    serde_json::from_slice(&line).map(Some).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

/// Writes one message, whole.
pub fn write<T: Serialize>(writer: &mut impl Write, message: &T) -> io::Result<()> {
    let mut line = serde_json::to_vec(message).map_err(io::Error::other)?;
    line.push(b'\n');
    writer.write_all(&line)?;
    writer.flush()
}

/// Orders sand versions (`0.1.2 (abc123)`) by their numbers; `None` when one does not read.
pub fn newer(a: &str, b: &str) -> Option<bool> {
    let parse = |v: &str| -> Option<Vec<u64>> {
        let numbers = v.split_whitespace().next()?;
        let numbers = numbers.split(['-', '+']).next()?;
        numbers.split('.').map(|n| n.parse().ok()).collect()
    };
    Some(parse(a)? > parse(b)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;

    #[test]
    fn usage_routes_by_provider_and_accepts_older_claude_clients() {
        use crate::usage::Source;
        let claude = Source::of("claude").unwrap();
        let codex = Source::of("codex").unwrap();
        assert_ne!(claude, codex);
        let old: ToDaemon = serde_json::from_str(r#"{"op":"usage","config_dir":"shared"}"#).unwrap();
        assert_eq!(old, ToDaemon::Usage { source: claude });
        let old: ToDaemon = serde_json::from_str(r#"{"op":"accounts"}"#).unwrap();
        assert_eq!(old, ToDaemon::Accounts { refresh: false });
        let request = ToDaemon::Usage { source: codex };
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["provider"], "codex");
        assert_eq!(serde_json::from_value::<ToDaemon>(json).unwrap(), request);
    }

    #[test]
    fn an_interrupted_read_keeps_the_partial_message() {
        struct InterruptedOnce(bool);

        impl io::Read for InterruptedOnce {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                if std::mem::take(&mut self.0) { Err(io::ErrorKind::Interrupted.into()) } else { Ok(0) }
            }
        }

        use std::io::Read;
        let stream = b"12".as_slice().chain(InterruptedOnce(true)).chain(b"34\n".as_slice());
        assert_eq!(read::<u32>(&mut BufReader::new(stream)).unwrap(), Some(1234));
    }

    #[test]
    fn messages_round_trip_one_per_line() {
        let mut out = Vec::new();
        let hello = ToDaemon::Hello {
            protocol: PROTOCOL,
            version: "0.1.1".into(),
            pid: 7,
            role: Role::Session,
            session: Some(SessionInfo {
                sandbox: "claude-proj".into(),
                session: "42".into(),
                started: 1,
                description: "in /p".into(),
                pane: None,
                bridge: true,
                statusline_mcp: vec![],
            }),
            token: None,
            exe: None,
        };
        write(&mut out, &hello).unwrap();
        write(&mut out, &ToDaemon::Ping).unwrap();
        assert_eq!(out.iter().filter(|&&b| b == b'\n').count(), 2);
        let mut reader = BufReader::new(out.as_slice());
        assert_eq!(read::<ToDaemon>(&mut reader).unwrap(), Some(hello));
        assert_eq!(read::<ToDaemon>(&mut reader).unwrap(), Some(ToDaemon::Ping));
        assert_eq!(read::<ToDaemon>(&mut reader).unwrap(), None);
    }

    #[test]
    fn the_stable_messages_keep_their_shape() {
        // Any daemon, old or new, must read these.
        let stop: ToDaemon = serde_json::from_str(r#"{"op": "stop", "reason": "upgrade"}"#).unwrap();
        assert_eq!(stop, ToDaemon::Stop { reason: "upgrade".into() });
        let hello: ToDaemon =
            serde_json::from_str(r#"{"op": "hello", "protocol": 9, "version": "9.0.0", "pid": 1, "role": "control"}"#)
                .unwrap();
        assert!(matches!(hello, ToDaemon::Hello { protocol: 9, .. }));
    }

    #[test]
    fn long_or_broken_lines_end_the_connection() {
        let long = vec![b'x'; MAX_LINE + 10];
        assert!(read::<ToDaemon>(&mut BufReader::new(long.as_slice())).is_err());
        assert!(read::<ToDaemon>(&mut BufReader::new(&b"{\"op\": \"nope\"}\n"[..])).is_err());
        assert!(read::<ToDaemon>(&mut BufReader::new(&b"{\"op\": \"ping\"}"[..])).is_err(), "cut short");
    }

    #[test]
    fn versions_are_ordered_by_their_numbers() {
        assert_eq!(newer("0.1.2 (abc)", "0.1.1 (def)"), Some(true));
        assert_eq!(newer("0.1.10", "0.1.9"), Some(true));
        assert_eq!(newer("0.1.1 (abc)", "0.1.1 (def)"), Some(false));
        assert_eq!(newer("0.1.1", "0.2.0"), Some(false));
        assert_eq!(newer("x", "0.1.0"), None);
    }
}
