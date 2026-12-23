//! What the end-to-end tests share: an environment of the test's own with a
//! fake `sbx`, the agents behind it, a plain terminal, and one that speaks
//! Tern's Surface Protocol.
#![allow(dead_code, reason = "each test program uses a part of it")]

pub mod agent;
pub mod terminal;
pub mod tern;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// How long anything a test waits for may take, on a busy CI machine too.
pub const LIMIT: Duration = Duration::from_secs(30);

/// Waits until `ready` answers something; fails with `what` after [`LIMIT`].
pub fn until<T>(what: &str, mut ready: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + LIMIT;
    loop {
        if let Some(found) = ready() {
            return found;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Writes an executable script. A shell writes it, not the test: a process
/// another test starts meanwhile would inherit the open file, and running the
/// script then fails with "Text file busy".
pub fn script(path: &Path, text: &str) {
    let mut sh = Command::new("sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    sh.stdin.take().unwrap().write_all(text.as_bytes()).unwrap();
    assert!(sh.wait().unwrap().success(), "writing {}", path.display());
}

/// A home, a project and a data directory of the test's own, and a fake `sbx`.
pub struct Env {
    _tmp: tempfile::TempDir,
    pub root: PathBuf,
    pub home: PathBuf,
    pub data: PathBuf,
    pub fake: PathBuf,
    pub proj: PathBuf,
    pub other: PathBuf,
}

impl Env {
    pub fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let env = Self {
            home: root.join("home"),
            data: root.join("data"),
            fake: root.join("fake"),
            proj: root.join("work/proj"),
            other: root.join("work/other"),
            root,
            _tmp: tmp,
        };
        for dir in [&env.home, &env.fake, &env.proj, &env.other] {
            fs::create_dir_all(dir).unwrap();
        }
        // Linked, not copied: a file being written cannot be run, and another
        // test's child process can hold it open for a moment ("Text file busy").
        symlink(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake_sbx.sh"), env.root.join("sbx")).unwrap();
        env
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_sand"));
        cmd.args(args)
            .current_dir(&self.proj)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("SAND_DATA_DIR", &self.data)
            .env("SAND_CONFIG", self.root.join("config.toml"))
            .env("SAND_SBX", self.root.join("sbx"))
            .env("FAKE_SBX_DIR", &self.fake)
            // Nothing listens here: tests never ask a real registry.
            .env("SAND_REGISTRY", "http://127.0.0.1:9")
            // The daemon a session leaves behind would otherwise stay for minutes.
            .env("SAND_DAEMON_IDLE_SECS", "5")
            .env_remove("VISUAL")
            .env_remove("EDITOR")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("HTTP_PROXY")
            .env_remove("http_proxy")
            .env_remove("ALL_PROXY")
            .env_remove("all_proxy")
            .env_remove("CODEX_HOME")
            .env_remove("SAND_CONFIRM")
            // A Tern pane running the tests is not the session sand starts in.
            .env_remove("TERN_PANE")
            .env_remove("SAND_TERN_DIALOG")
            .env("TERM", "xterm-256color")
            .env_remove("TERM_PROGRAM")
            .env_remove("TERM_PROGRAM_VERSION")
            .env_remove("LC_TERMINAL")
            .env_remove("LC_TERMINAL_VERSION")
            .env_remove("ITERM_SESSION_ID")
            .env_remove("KITTY_WINDOW_ID")
            .env_remove("WT_SESSION")
            .env_remove("TERN_ACP")
            .env_remove("TERN_TSP")
            .env_remove("SAND_TERN_NATIVE")
            .env_remove("TMUX")
            .env_remove("STY")
            .env_remove("ZELLIJ")
            .env("TERN_CONFIG_DIR", self.home.join("tern"))
            .stdin(Stdio::null());
        cmd
    }

    pub fn sand(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// Runs sand and asserts it succeeded.
    pub fn ok(&self, args: &[&str]) -> Output {
        let out = self.sand(args);
        assert!(out.status.success(), "sand {args:?} failed:\n{}", String::from_utf8_lossy(&out.stderr));
        out
    }

    /// Runs sand, asserts it failed, and returns stderr.
    pub fn fails(&self, args: &[&str]) -> String {
        let out = self.sand(args);
        assert!(!out.status.success(), "sand {args:?} unexpectedly succeeded");
        String::from_utf8_lossy(&out.stderr).into_owned()
    }

    /// sbx invocations recorded since the last call, without the ones sand makes
    /// in the background, which come at any point: the approval list the
    /// network-prompt bridge polls, and the keep-alive session.
    pub fn take_log(&self) -> Vec<String> {
        let path = self.fake.join("log");
        let text = fs::read_to_string(&path).unwrap_or_default();
        let _ = fs::remove_file(&path);
        text.lines()
            .filter(|line| *line != "policy approval ls --json" && !line.contains("read _"))
            .map(String::from)
            .collect()
    }

    pub fn register_mcp(&self, names: &[&str]) {
        fs::write(self.fake.join("mcp"), names.join("\n") + "\n").unwrap();
    }

    pub fn config(&self, text: &str) {
        fs::write(self.root.join("config.toml"), text).unwrap();
    }

    /// What sand recorded about a sandbox.
    pub fn state(&self, name: &str) -> serde_json::Value {
        serde_json::from_str(&fs::read_to_string(self.sandbox_dir(name).join("state.json")).unwrap()).unwrap()
    }

    pub fn p(&self, path: &Path) -> String {
        path.to_string_lossy().into_owned()
    }

    pub fn sandbox_dir(&self, name: &str) -> PathBuf {
        self.data.join("sandboxes").join(name)
    }
}

/// Plays the daemon of an older build of this version, until it is asked to
/// stop. It holds the daemon's lock, as the real one does.
pub fn old_daemon(env: &Env) -> std::thread::JoinHandle<()> {
    // "sandd does not run; the next session starts it (<socket>)"
    let status = String::from_utf8(env.sand(&["daemon", "status"]).stdout).unwrap();
    let socket = PathBuf::from(status.trim().rsplit_once('(').unwrap().1.trim_end_matches(')'));
    let locks = env.data.join("locks");
    for dir in [socket.parent().unwrap(), &locks] {
        fs::create_dir_all(dir).unwrap();
    }
    let held = fs::File::create(locks.join("sandd.lock")).unwrap();
    held.lock().unwrap();
    let listener = UnixListener::bind(&socket).unwrap();
    let version = concat!(env!("CARGO_PKG_VERSION"), " (0000000000)");
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
            let mut protocol = serde_json::Value::Null;
            while let Some(Ok(line)) = lines.next() {
                let asked: serde_json::Value = serde_json::from_str(&line).unwrap();
                let answer = match asked["op"].as_str().unwrap() {
                    "hello" => {
                        protocol = asked["protocol"].clone();
                        serde_json::json!({"op": "welcome", "protocol": protocol, "version": version, "pid": 1, "primary": false})
                    }
                    "status" => serde_json::json!({"op": "status", "status": {"pid": 1, "version": version,
                        "protocol": protocol, "started": 0, "endpoint": "", "sessions": []}}),
                    "stop" => {
                        let _ = fs::remove_file(&socket);
                        drop(held);
                        return;
                    }
                    _ => continue,
                };
                if writeln!(stream, "{answer}").is_err() {
                    break;
                }
            }
        }
    })
}
