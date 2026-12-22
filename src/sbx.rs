//! Thin wrapper around the `sbx` CLI. With `--verbose` every invocation is
//! echoed and its output shown; otherwise sbx is only heard when it fails.

use std::env;
use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, IsTerminal, Write};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;

use crate::log;

#[derive(Clone, Debug)]
pub struct Sbx {
    bin: OsString,
    /// Whether setup commands may read the terminal (false in ACP mode, where
    /// stdin carries the protocol stream).
    interactive: bool,
}

/// Builds an argument vector from anything that converts to `OsString`.
#[macro_export]
macro_rules! args {
    ($($arg:expr),* $(,)?) => {
        vec![$(::std::ffi::OsString::from($arg)),*]
    };
}

fn display(args: &[OsString]) -> String {
    args.iter()
        .map(|a| {
            let s = a.to_string_lossy();
            if s.is_empty() || s.contains(char::is_whitespace) { format!("'{s}'") } else { s.into_owned() }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Quotes `word` for a POSIX shell, leaving plain words as they are.
pub fn shell_quote(word: &str) -> String {
    if !word.is_empty() && word.chars().all(|c| c.is_ascii_alphanumeric() || "-_./:@=+".contains(c)) {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

/// Sandbox names, one per line, as `sbx ls -q` prints them.
fn parse_list(out: &str) -> Vec<String> {
    out.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect()
}

/// Copies lines from one stream to another through `filter`, until either end closes.
fn pump(mut from: impl BufRead, mut to: impl Write, filter: impl Fn(&str) -> String) {
    let mut line = String::new();
    while matches!(from.read_line(&mut line), Ok(n) if n > 0) {
        let message = filter(line.trim_end_matches(['\r', '\n']));
        if to.write_all(message.as_bytes()).and_then(|_| to.write_all(b"\n")).and_then(|_| to.flush()).is_err() {
            break;
        }
        line.clear();
    }
}

impl Sbx {
    fn new(interactive: bool) -> Self {
        let bin = env::var_os("SAND_SBX").unwrap_or_else(|| OsString::from("sbx"));
        Self { bin, interactive }
    }

    #[cfg(test)]
    pub fn with_bin(bin: &str) -> Self {
        Self { bin: OsString::from(bin), interactive: false }
    }

    /// The CLI that owns the session, also used to attach in another terminal.
    pub fn program(&self) -> &std::ffi::OsStr {
        &self.bin
    }

    /// Handle pending sbx restarts and expired logins before running a command.
    pub fn connect(interactive: bool) -> Result<Self> {
        Ok(Self::connect_listing(interactive)?.0)
    }

    /// Like `connect`, also returning the sandboxes the initial probe listed
    /// (`None` when it did not succeed), which saves a second `sbx ls`.
    pub fn connect_listing(interactive: bool) -> Result<(Self, Option<Vec<String>>)> {
        let sbx = Self::new(interactive);
        let listed = sbx.ensure_ready()?;
        Ok((sbx, listed))
    }

    /// The same sbx, never handing the terminal to a command: while a native
    /// session draws the pane, sand reads its input.
    pub fn quiet(&self) -> Self {
        Self { bin: self.bin.clone(), interactive: false }
    }

    /// For a session whose sandbox another sand session has just set up, and
    /// so signed in for: it skips the initial probe.
    pub fn prepared(interactive: bool) -> Self {
        Self::new(interactive)
    }

    /// Probe with `sbx ls` and reuse its listing. Leave unrelated failures to
    /// the command that runs into them.
    fn ensure_ready(&self) -> Result<Option<Vec<String>>> {
        let mut output = self.output(args!["ls", "-q"])?;
        if needs_restart(&output) {
            // Bare sbx opens its dashboard after a restart. Ask here so we can
            // restart just the daemon and return to the original sand command.
            let warning = "Docker Sandboxes needs a daemon restart. Restarting stops all running sandboxes.";
            if !self.can_prompt() {
                bail!("{warning} Run `sbx daemon restart` in a terminal, then retry sand.");
            }
            eprint!("{warning} Restart now? (y/N) ");
            io::stderr().flush()?;
            let mut answer = String::new();
            io::stdin().read_line(&mut answer)?;
            if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                bail!("Docker Sandboxes restart cancelled");
            }
            self.run_slow(args!["daemon", "restart"], "Restarting Docker Sandboxes")?;
            output = self.output(args!["ls", "-q"])?;
            if needs_restart(&output) {
                bail!("Docker Sandboxes still requires a restart after `sbx daemon restart`");
            }
        }
        if output.status.success() {
            return Ok(Some(parse_list(&String::from_utf8_lossy(&output.stdout))));
        }
        if !needs_login(&output) {
            return Ok(None);
        }
        if !self.can_prompt() {
            let mut err = io::stderr().lock();
            let _ = err.write_all(&output.stderr);
            drop(err);
            bail!(
                "sbx is not signed in (or the login expired) and there is no terminal to sign in on; run `sbx login`"
            );
        }
        log::step("sbx is not signed in (or the login expired); running `sbx login`");
        if !self.interact(args!["login"])?.success() {
            bail!("`sbx login` failed; sign in with `sbx login` and try again");
        }
        Ok(None)
    }

    /// Whether a setup command may prompt the user.
    fn can_prompt(&self) -> bool {
        self.interactive && io::stdin().is_terminal() && io::stderr().is_terminal()
    }

    fn command(&self, args: &[OsString]) -> Command {
        let mut cmd = Command::new(&self.bin);
        cmd.args(args);
        cmd
    }

    fn spawn_error(&self, err: io::Error) -> anyhow::Error {
        if err.kind() == io::ErrorKind::NotFound {
            anyhow!(
                "`{}` was not found on PATH. Install Docker Sandboxes (https://docs.docker.com/ai/sandboxes/install/) \
                 or point SAND_SBX at the binary.",
                self.bin.to_string_lossy()
            )
        } else {
            anyhow!(err).context(format!("running `{}`", self.bin.to_string_lossy()))
        }
    }

    /// Runs a setup command. Its output goes to stderr: as it comes with
    /// `--verbose`, otherwise only when the command fails.
    pub fn run(&self, args: Vec<OsString>) -> Result<()> {
        let status = self.status(args.clone())?;
        if !status.success() {
            bail!("`sbx {}` failed ({status})", display(&args));
        }
        Ok(())
    }

    /// Like [`Sbx::run`], for a command that can take minutes: a spinner with
    /// `waiting` and the elapsed time shows that sand is not stuck.
    pub fn run_slow(&self, args: Vec<OsString>, waiting: &str) -> Result<()> {
        let status = self.status_while(args.clone(), Some(waiting))?;
        if !status.success() {
            bail!("`sbx {}` failed ({status})", display(&args));
        }
        Ok(())
    }

    /// Like [`Sbx::run`] but hands back the exit status instead of failing.
    pub fn status(&self, args: Vec<OsString>) -> Result<ExitStatus> {
        self.status_while(args, None)
    }

    fn status_while(&self, args: Vec<OsString>, waiting: Option<&str>) -> Result<ExitStatus> {
        log::command(format!("sbx {}", display(&args)));
        let mut cmd = self.command(&args);
        if log::verbose() {
            cmd.stdin(if self.interactive { Stdio::inherit() } else { Stdio::null() });
            cmd.stdout(io::stderr()).stderr(Stdio::inherit());
            return cmd.status().map_err(|e| self.spawn_error(e));
        }
        // No terminal on stdin: a prompt nobody can see would hang, this way it fails and is shown.
        let spinner = waiting.map(log::spinner);
        let output = cmd.stdin(Stdio::null()).output();
        // Gone before anything else is printed, so that it cannot garble the output of a failure.
        drop(spinner);
        let output = output.map_err(|e| self.spawn_error(e))?;
        if !output.status.success() {
            let printed = [output.stdout.as_slice(), output.stderr.as_slice()].concat();
            log::output(&String::from_utf8_lossy(&printed));
        }
        Ok(output.status)
    }

    /// Runs a command that may talk to the user: it gets the terminal, with its
    /// stdout on stderr like every other setup command.
    pub fn interact(&self, args: Vec<OsString>) -> Result<ExitStatus> {
        log::command(format!("sbx {}", display(&args)));
        self.command(&args).stdout(io::stderr()).status().map_err(|e| self.spawn_error(e))
    }

    /// Runs a command silently and returns its stdout when it succeeds.
    pub fn capture(&self, args: Vec<OsString>) -> Result<Option<String>> {
        let output =
            self.command(&args).stdin(Stdio::null()).stderr(Stdio::null()).output().map_err(|e| self.spawn_error(e))?;
        Ok(output.status.success().then(|| String::from_utf8_lossy(&output.stdout).into_owned()))
    }

    /// Runs a command without a word on the terminal and hands back what it printed.
    pub fn output(&self, args: Vec<OsString>) -> Result<Output> {
        self.command(&args).stdin(Stdio::null()).output().map_err(|e| self.spawn_error(e))
    }

    /// Runs a command without a word on the terminal; a failure carries the
    /// last line sbx printed.
    pub fn run_quiet(&self, args: Vec<OsString>) -> Result<()> {
        let out = self.output(args.clone())?;
        if out.status.success() {
            return Ok(());
        }
        let text = String::from_utf8_lossy(&out.stderr);
        let text = if text.trim().is_empty() { String::from_utf8_lossy(&out.stdout) } else { text };
        bail!("{}", text.trim().lines().last().unwrap_or(&format!("`sbx {}` failed", display(&args))))
    }

    /// Runs a command with the terminal (or ACP stream) fully attached.
    pub fn attach(&self, args: Vec<OsString>) -> Result<ExitStatus> {
        log::command(format!("sbx {}", display(&args)));
        self.command(&args).status().map_err(|e| self.spawn_error(e))
    }

    /// Like [`Sbx::attach`], but ended early once `end` is set: sbx is asked
    /// to stop, as a closed terminal would, and the terminal is put back the
    /// way the agent's UI found it.
    pub fn attach_until(&self, args: Vec<OsString>, end: &AtomicBool) -> Result<ExitStatus> {
        log::command(format!("sbx {}", display(&args)));
        let mut child = self.command(&args).spawn().map_err(|e| self.spawn_error(e))?;
        loop {
            if let Some(status) = child.try_wait().context("waiting for sbx")? {
                return Ok(status);
            }
            if end.load(Ordering::SeqCst) {
                let status = terminate(&mut child)?;
                restore_terminal();
                return Ok(status);
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    /// Like [`Sbx::attach`], but every line on stdin and stdout goes through a filter.
    pub fn attach_filtered<I, O>(&self, args: Vec<OsString>, input: I, output: O) -> Result<ExitStatus>
    where
        I: Fn(&str) -> String + Send + 'static,
        O: Fn(&str) -> String + Send + 'static,
    {
        log::command(format!("sbx {}", display(&args)));
        let mut child = self
            .command(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| self.spawn_error(e))?;
        let (child_in, child_out) = (child.stdin.take().expect("piped"), child.stdout.take().expect("piped"));
        // Not joined: it blocks on our stdin, which the editor may keep open after the agent exits.
        thread::spawn(move || pump(io::stdin().lock(), child_in, input));
        let out = thread::spawn(move || pump(BufReader::new(child_out), io::stdout().lock(), output));
        let status = child.wait().context("waiting for sbx")?;
        let _ = out.join();
        Ok(status)
    }

    /// Starts a command with its stdin and stdout piped to sand and its stderr
    /// written to `stderr`.
    pub fn spawn_piped(&self, args: Vec<OsString>, stderr: std::fs::File) -> Result<Child> {
        log::command(format!("sbx {}", display(&args)));
        self.command(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(stderr)
            .spawn()
            .map_err(|e| self.spawn_error(e))
    }

    pub fn version(&self) -> Result<String> {
        self.capture(args!["version"])?
            .map(|v| v.trim().to_string())
            .ok_or_else(|| anyhow!("`sbx version` failed; is Docker Sandboxes installed and working?"))
    }

    pub fn list(&self) -> Result<Vec<String>> {
        let out = self.capture(args!["ls", "-q"])?.ok_or_else(|| {
            anyhow!("`sbx ls` failed; is the sandbox daemon running and are you signed in (`sbx login`)?")
        })?;
        Ok(parse_list(&out))
    }

    /// What sbx reports a sandbox is doing (running, stopped, …); `None` when
    /// `sbx ls --json` fails or does not say.
    pub fn sandbox_state(&self, name: &str) -> Result<Option<String>> {
        Ok(self.capture(args!["ls", "--json"])?.and_then(|json| parse_ls_state(&json, name)))
    }

    /// The running and the stopped sandboxes of sbx agent `agent`.
    pub fn of_agent(&self, agent: &str) -> Result<(Vec<String>, Vec<String>)> {
        let listed = self.capture(args!["ls", "--json"])?.unwrap_or_default();
        Ok((parse_in_state(&listed, agent, "running"), parse_in_state(&listed, agent, "stopped")))
    }

    pub fn exists(&self, name: &str) -> Result<bool> {
        Ok(self.list()?.iter().any(|n| n == name))
    }

    /// Runs `sh -c script` inside the sandbox, streaming output to stderr.
    pub fn exec_sh(&self, sandbox: &str, script: &str) -> Result<()> {
        self.run(args!["exec", sandbox, "sh", "-c", script])
    }

    /// Reads a file from inside the sandbox; `None` when it does not exist.
    pub fn read_file(&self, sandbox: &str, path: &str) -> Result<Option<String>> {
        self.capture(args!["exec", sandbox, "cat", path])
    }

    /// A bounded binary read inside the sandbox. Never interpolate a path
    /// from a reply into a shell script or open it on the host.
    pub fn read_bytes(&self, sandbox: &str, path: &str, limit: usize) -> Result<Vec<u8>> {
        let args = args![
            "exec",
            sandbox,
            "timeout",
            "10",
            "sh",
            "-c",
            r#"test -f "$1" && exec head -c "$2" -- "$1""#,
            "sand",
            path,
            limit.to_string()
        ];
        self.capture_bounded(args, limit, Duration::from_secs(15))
    }

    /// Runs a command silently for at most `wait` and returns the first
    /// `limit` bytes of its stdout: the host's own bounds, for what a sandbox
    /// answers.
    pub fn capture_bounded(&self, args: Vec<OsString>, limit: usize, wait: Duration) -> Result<Vec<u8>> {
        let child = self
            .command(&args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| self.spawn_error(e))?;
        read_bounded(child, limit, wait, "sandbox")
    }

    /// Holds a session open so the sandbox keeps running while sand mounts
    /// directories and copies configuration into it.
    pub fn keep_alive(&self, sandbox: &str) -> Result<KeepAlive> {
        let args = args!["exec", "-i", sandbox, "sh", "-c", "read _ || true"];
        log::command(format!("sbx {}   # keeps the sandbox running during setup", display(&args)));
        let child = self
            .command(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| self.spawn_error(e))?;
        Ok(KeepAlive { child })
    }

    /// Waits until commands can be executed inside the sandbox.
    pub fn wait_ready(&self, sandbox: &str, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        loop {
            if self.capture(args!["exec", sandbox, "true"])?.is_some() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                bail!(
                    "sandbox '{sandbox}' did not become ready within {}s (`sbx exec {sandbox} true` keeps failing)",
                    timeout.as_secs()
                );
            }
            thread::sleep(Duration::from_millis(750));
        }
    }
}

/// Background `sbx exec` session; closing its stdin lets it exit cleanly.
pub struct KeepAlive {
    child: Child,
}

impl Drop for KeepAlive {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        for _ in 0..20 {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// With stdin closed, sbx can report the declined prompt as the error.
fn needs_restart(output: &Output) -> bool {
    [&output.stdout, &output.stderr].iter().any(|stream| {
        let text = String::from_utf8_lossy(stream).to_ascii_lowercase();
        text.contains("docker sandboxes has been updated and needs to restart")
            || text.contains("daemon restart declined by user")
            || (!output.status.success() && text.contains("sbx daemon restart"))
    })
}

/// Whether a failed sbx command failed because the user is not signed in. sbx
/// has no error code for it, so this matches its messages: "not signed in to
/// Docker" (with "try: sbx login") and "your Docker session has expired; run
/// `sbx login` and try again". A session that could not be refreshed because
/// of the network is not one: signing in again would not help.
fn needs_login(output: &Output) -> bool {
    mentions_login(&format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr)))
}

fn mentions_login(message: &str) -> bool {
    let text = message.to_ascii_lowercase();
    if text.contains("could not be refreshed due to a network issue") {
        return false;
    }
    ["not signed in to docker", "docker session has expired", "docker session expired", "sbx login"]
        .iter()
        .any(|signal| text.contains(signal))
}

/// Finds `name`'s entry in the output of `sbx ls --json` and returns its
/// status. The schema is not documented, so this accepts an array or an object
/// wrapping one, and a `status` or `state` field.
pub(crate) fn parse_ls_state(json: &str, name: &str) -> Option<String> {
    fn find<'a>(value: &'a Value, name: &str) -> Option<&'a serde_json::Map<String, Value>> {
        match value {
            Value::Array(items) => items.iter().find_map(|item| find(item, name)),
            Value::Object(map) if map.get("name").and_then(Value::as_str) == Some(name) => Some(map),
            Value::Object(map) => map.values().find_map(|v| find(v, name)),
            _ => None,
        }
    }
    let parsed: Value = serde_json::from_str(json).ok()?;
    let entry = find(&parsed, name)?;
    entry
        .iter()
        .find(|(key, _)| ["status", "state"].contains(&key.to_ascii_lowercase().as_str()))
        .and_then(|(_, value)| value.as_str())
        .map(|state| state.trim().to_ascii_lowercase())
        .filter(|state| !state.is_empty())
}

/// The names of the sandboxes of `agent` in `state` in `sbx ls --json`: a
/// list, or an object that holds one.
fn parse_in_state(json: &str, agent: &str, state: &str) -> Vec<String> {
    let parsed: Value = serde_json::from_str(json).unwrap_or_default();
    let list = parsed.as_array().or_else(|| parsed.as_object()?.values().find_map(Value::as_array));
    let found = list.into_iter().flatten().filter(|s| {
        let is = s["status"].as_str().or(s["state"].as_str()).unwrap_or_default();
        s["agent"] == agent && is.eq_ignore_ascii_case(state)
    });
    found.filter_map(|s| s["name"].as_str()).map(str::to_string).collect()
}

/// Collect piped stdout without allowing a background probe to run forever.
pub(crate) fn read_bounded(mut child: Child, limit: usize, wait: Duration, program: &str) -> Result<Vec<u8>> {
    use std::io::Read;
    let stdout = child.stdout.take().unwrap();
    let reader = thread::spawn(move || {
        let mut data = Vec::new();
        stdout.take(limit as u64).read_to_end(&mut data)?;
        Ok::<_, io::Error>(data)
    });
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                bail!("{program} read failed");
            }
            return reader.join().map_err(|_| anyhow!("{program} reader stopped"))?.map_err(Into::into);
        }
        if start.elapsed() >= wait {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{program} read timed out");
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// Runs an arbitrary host command (docker, …), streaming its output to stderr.
pub fn run_host(program: &str, args: Vec<OsString>) -> Result<()> {
    log::command(format!("{program} {}", display(&args)));
    let status = Command::new(program)
        .args(&args)
        .stdout(io::stderr())
        .status()
        .with_context(|| format!("running `{program}` (is it installed?)"))?;
    if !status.success() {
        bail!("`{program} {}` failed ({status})", display(&args));
    }
    Ok(())
}

/// Stops a child the way a closed terminal would (SIGHUP, then SIGTERM), and
/// kills it if it is still there a few seconds later.
fn terminate(child: &mut Child) -> Result<ExitStatus> {
    #[cfg(unix)]
    for signal in ["-HUP", "-TERM"] {
        let _ = Command::new("kill").args([signal, &child.id().to_string()]).stderr(Stdio::null()).status();
        let until = Instant::now() + Duration::from_secs(3);
        while Instant::now() < until {
            if let Some(status) = child.try_wait()? {
                return Ok(status);
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
    let _ = child.kill();
    child.wait().context("waiting for sbx")
}

/// Leaves the alternate screen, shows the cursor and turns echo back on: a
/// terminal UI stopped from outside cannot do it itself.
fn restore_terminal() {
    let mut err = io::stderr();
    let _ = err.write_all(b"\x1b[?1049l\x1b[?25h\x1b[0m\r\n");
    let _ = err.flush();
    #[cfg(unix)]
    if io::stdin().is_terminal() {
        let _ = Command::new("stty").arg("sane").status();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pump_filters_line_by_line() {
        let mut out = Vec::new();
        pump(io::Cursor::new("one\r\ntwo\n\nlast"), &mut out, |line| line.to_uppercase());
        assert_eq!(String::from_utf8(out).unwrap(), "ONE\nTWO\n\nLAST\n");
    }

    #[test]
    fn login_failures_are_recognized() {
        // What sbx prints for each case.
        assert!(mentions_login("error: not signed in to Docker\n  try: sbx login"));
        assert!(mentions_login("your Docker session has expired; run `sbx login` and try again (401 Unauthorized)"));
        assert!(!mentions_login(
            "your Docker session could not be refreshed due to a network issue; this should resolve automatically, try again shortly"
        ));
        assert!(!mentions_login("pull failed due to an unauthenticated request"));
    }

    #[test]
    fn sandbox_state_comes_from_the_matching_entry() {
        let list = r#"[{"name": "codex-proj", "status": "stopped"}, {"name": "claude-proj", "Status": "Running"}]"#;
        assert_eq!(parse_ls_state(list, "claude-proj").as_deref(), Some("running"));
        assert_eq!(parse_ls_state(list, "codex-proj").as_deref(), Some("stopped"));
        assert_eq!(
            parse_ls_state(r#"{"sandboxes": [{"name": "x", "state": "running"}]}"#, "x").as_deref(),
            Some("running")
        );
        assert_eq!(parse_ls_state(list, "other"), None);
        assert_eq!(parse_ls_state(r#"[{"name": "x"}]"#, "x"), None);
        assert_eq!(parse_ls_state("not json", "x"), None);
        let list = r#"[{"name": "a", "agent": "claude", "status": "running"}, {"name": "b", "agent": "claude",
            "status": "stopped"}, {"name": "c", "agent": "codex", "status": "running"}]"#;
        assert_eq!(parse_in_state(list, "claude", "running"), ["a"]);
        assert_eq!(parse_in_state(list, "claude", "stopped"), ["b"]);
        assert_eq!(parse_in_state(&format!("{{\"sandboxes\": {list}}}"), "codex", "running"), ["c"]);
        assert!(parse_in_state("not json", "claude", "running").is_empty());
    }

    #[test]
    fn shell_quoting() {
        assert_eq!(shell_quote("npx"), "npx");
        assert_eq!(shell_quote("@agentclientprotocol/claude-agent-acp"), "@agentclientprotocol/claude-agent-acp");
        assert_eq!(shell_quote("https://api.anthropic.com/v1/models"), "https://api.anthropic.com/v1/models");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_quote("https://x/?a=1&b=$(id)"), "'https://x/?a=1&b=$(id)'");
        assert_eq!(shell_quote(""), "''");
    }
}
