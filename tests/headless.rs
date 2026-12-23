//! `sand --native` in the real Tern, without a window: that Tern draws what
//! sand sends, and that clicks and keys reach it. What sand does with them is
//! covered faster in `tests/native.rs`.
//!
//! They need Tern on Linux, so they run only when asked for:
//!
//! ```sh
//! SAND_E2E_TERN="$(command -v tern)" cargo test --test headless -- --ignored
//! ```
//!
//! Without a GPU, Mesa's software Vulkan (`mesa-vulkan-drivers`) draws.
//! `SAND_E2E_SHOTS` names a directory for the screenshots.
#![cfg(target_os = "linux")]

mod common;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use common::agent::{Agent, Kind};
use common::tern::HostRun;
use common::{Env, LIMIT, script, until};

const CLAUDE: &str = "claude-proj";
const CODEX: &str = "codex-proj";
const SIZE: (f64, f64) = (1100.0, 760.0);

/// A headless Tern with a `sand claude --native` in its pane.
struct Tern {
    server: Child,
    control: BufReader<UnixStream>,
    /// The process id of sand.
    sand: u32,
    name: &'static str,
    shots: usize,
}

impl Tern {
    fn start(env: &Env, name: &'static str) -> Self {
        let bin = std::env::var_os("SAND_E2E_TERN").expect("SAND_E2E_TERN names the Tern to run");
        let shots = std::env::var_os("SAND_E2E_SHOTS").map_or_else(|| env.root.join("shots"), PathBuf::from);
        fs::create_dir_all(&shots).unwrap();
        let socket = env.root.join("tern.sock");
        let server = Command::new(bin)
            .args(["serve", "--control"])
            .arg(&socket)
            // Tern writes to a folder of its own in there: one for each test.
            .arg("--out")
            .arg(shots.join(name))
            .env("HOME", &env.home)
            .env("STENCIL_GPU", "cpu")
            .env_remove("TERN_PANE")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(fs::File::create(env.root.join("tern.log")).unwrap())
            .spawn()
            .unwrap();
        let control = until("Tern's control socket", || UnixStream::connect(&socket).ok());
        let mut tern = Self { server, control: BufReader::new(control), sand: 0, name, shots: 0 };
        tern.ctl(&format!("size {} {} 1", SIZE.0, SIZE.1));
        tern.ctl("ready");

        let (launcher, pid) = (env.root.join("launch"), env.root.join("pid"));
        script(&launcher, &launch(&env.command(&["claude", "--native"]), &pid));
        tern.ctl(&format!("run {:?}", launcher.to_str().unwrap()));
        tern.see("[data-role='sand.composer.model.pick']", "opus");
        tern.sand = fs::read_to_string(pid).unwrap().trim().parse().unwrap();
        tern
    }

    fn try_ctl(&mut self, command: &str) -> Result<Value, String> {
        writeln!(self.control.get_mut(), "{command}").map_err(|e| e.to_string())?;
        let mut reply = String::new();
        self.control.read_line(&mut reply).map_err(|e| e.to_string())?;
        let reply: Value = serde_json::from_str(&reply).map_err(|e| format!("{e}: {reply:?}"))?;
        if reply["ok"] == true { Ok(reply) } else { Err(reply["error"].to_string()) }
    }

    /// Runs one of `tern ctl`'s commands.
    fn ctl(&mut self, command: &str) -> Value {
        self.try_ctl(command).unwrap_or_else(|e| panic!("tern ctl {command}: {e}"))
    }

    /// The elements on screen that match `selector`.
    fn nodes(&mut self, selector: &str) -> Vec<Value> {
        self.ctl(&format!("tree {selector}"))["nodes"].as_array().cloned().unwrap_or_default()
    }

    fn wait<T>(&mut self, what: &str, mut ready: impl FnMut(&mut Self) -> Option<T>) -> T {
        let deadline = Instant::now() + LIMIT;
        loop {
            if let Some(found) = ready(self) {
                return found;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            // Tern's own clock stands still between commands.
            self.ctl("wait 20");
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Waits until an element matching `selector` shows `text`.
    fn see(&mut self, selector: &str, text: &str) -> Value {
        self.wait(&format!("{selector} with {text:?}"), |tern| {
            let shows = |node: &Value| node["text"].as_str().unwrap_or_default().contains(text);
            tern.nodes(selector).into_iter().find(shows)
        })
    }

    fn gone(&mut self, selector: &str) {
        self.wait(&format!("{selector} to close"), |tern| tern.nodes(selector).is_empty().then_some(()));
    }

    /// Clicks the first element matching `selector`, once it is there.
    fn click(&mut self, selector: &str) {
        self.see(selector, "");
        self.ctl(&format!("click {selector}"));
    }

    /// Types a message into the input and sends it.
    fn say(&mut self, text: &str) {
        self.click("[data-role='sand.composer'] .sf-editor");
        self.ctl(&format!("type {text:?}"));
        self.ctl("key Enter");
    }

    fn shot(&mut self, what: &str) {
        self.shots += 1;
        self.ctl("wait 400");
        self.ctl(&format!("shot {}-{what}", self.shots));
    }

    fn host_run(&self, env: &Env, sandbox: &str, command: &str) -> HostRun {
        HostRun::ask(env, sandbox, self.sand, command)
    }
}

impl Drop for Tern {
    fn drop(&mut self) {
        if thread::panicking() {
            let _ = self.try_ctl("shot failed");
            let text = self.try_ctl("tree .tn-pane").unwrap_or_default();
            eprintln!("--- {} on screen\n{text:#}", self.name);
        }
        let _ = self.try_ctl("quit");
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}

/// A script that becomes `command`, with its environment, and leaves its process id in `pid`.
fn launch(command: &Command, pid: &std::path::Path) -> String {
    let quoted = |s: &std::ffi::OsStr| shell_words::quote(s.to_str().unwrap()).into_owned();
    let mut lines = vec!["#!/bin/sh".to_string()];
    lines.push(format!("cd {}", quoted(command.get_current_dir().unwrap().as_os_str())));
    for (name, value) in command.get_envs() {
        // Tern gives the terminal its own.
        let name = name.to_str().unwrap();
        match value {
            _ if name == "TERM" => {}
            Some(value) => lines.push(format!("export {name}={}", quoted(value))),
            None => lines.push(format!("unset {name}")),
        }
    }
    lines.push(format!("echo $$ > {}", quoted(pid.as_os_str())));
    let words: Vec<String> = std::iter::once(command.get_program()).chain(command.get_args()).map(quoted).collect();
    lines.push(format!("exec {}\n", words.join(" ")));
    lines.join("\n")
}

fn agents(env: &Env) -> (Agent, Agent) {
    (env.agent(Kind::Claude, CLAUDE, &["opus", "sonnet"]), env.agent(Kind::Codex, CODEX, &["gpt-large", "gpt-mini"]))
}

#[test]
#[ignore = "needs Tern (SAND_E2E_TERN)"]
fn allow_all_and_a_switch_of_agents_with_the_mouse_and_the_keyboard() {
    let env = Env::new();
    let (_claude, codex) = agents(&env);
    let mut tern = Tern::start(&env, "switch");
    tern.shot("start");

    let first = tern.host_run(&env, CLAUDE, "touch first");
    tern.see("[data-role='agent.request']", "touch first");
    tern.shot("asked");
    tern.click("[data-role='agent.request'] [title^='Allow this, and approve']");
    assert_eq!(first.result()["allowed"], true);
    tern.gone("[data-role='agent.request']");
    assert_eq!(tern.host_run(&env, CLAUDE, "touch second").result()["allowed"], true);
    assert!(env.proj.join("first").exists() && env.proj.join("second").exists());

    tern.say("fix the login");
    tern.see("[data-role='omp.assistant']", "claude-proj heard: fix the login");
    tern.shot("answered");

    tern.click("[data-role='sand.composer.model.pick']");
    tern.click("[data-role='sand.models.tab'][title='OpenAI']");
    tern.see("[data-role='sand.models.choice']", "Load Codex models");
    tern.click("[data-role='sand.models.choice']");
    tern.see("[data-role='sand.models.choice']", "gpt-large");
    tern.shot("models");
    tern.click("[data-role='sand.models.choice']");
    tern.see("[data-role='agent.where']", "sandbox codex-proj");
    tern.say("now the logout");
    tern.see("[data-role='omp.assistant']", "codex-proj heard: now the logout");
    assert_eq!(codex.prompts(), ["now the logout"]);

    // "Allow all" was for Claude Code.
    let asked = tern.host_run(&env, CODEX, "touch codex");
    tern.see("[data-role='agent.request']", "touch codex");
    tern.shot("switched");
    assert!(!asked.answered());
}

#[test]
#[ignore = "needs Tern (SAND_E2E_TERN)"]
fn every_panel_opens_inside_the_window_and_closes_with_escape() {
    let env = Env::new();
    let _agents = agents(&env);
    let mut tern = Tern::start(&env, "panels");
    // The context bar shows once the agent has said how much of it is used.
    tern.say("fix the login");
    tern.see("[data-role='omp.assistant']", "claude-proj heard: fix the login");

    for (name, button, panel) in [
        ("models", "sand.composer.model.pick", "sand.models"),
        ("effort", "sand.composer.effort", "sand.effort"),
        ("access", "sand.composer.access", "sand.access"),
        ("sandbox", "sand.composer.sandbox", "sand.sandbox"),
        ("usage", "sand.composer.usage", "omp.overlay.usage"),
        ("context", "omp.composer.context", "omp.overlay.context"),
    ] {
        tern.click(&format!("[data-role='{button}']"));
        // The overlay itself covers the window; its card is what a person sees.
        let panel = format!("[data-role='{panel}'] .sf-ov-card");
        tern.see(&panel, "");
        tern.shot(name);
        let node = tern.see(&panel, "");
        let side = |i: usize| node["rect"][i].as_f64().expect("a rectangle");
        let (x, y, width, height) = (side(0), side(1), side(2), side(3));
        assert!(width > 50.0 && height > 50.0, "{name} is {width}×{height}");
        assert!(x >= 0.0 && y >= 0.0 && x + width <= SIZE.0 && y + height <= SIZE.1, "{name} is cut off: {node}");
        tern.ctl("key Escape");
        tern.gone(&panel);
    }
}

#[test]
#[ignore = "needs Tern (SAND_E2E_TERN)"]
fn a_long_command_description_keeps_to_its_row_and_shows_whole_on_hover() {
    let env = Env::new();
    let (claude, _codex) = agents(&env);
    let long = "and goes on for much longer than a row of the picker is wide ".repeat(4);
    claude.offer_commands(serde_json::json!([
        {"name": "zap", "description": "Short"},
        {"name": "zlookup", "description": format!("Look it up {long}\nTRIGGER: {long}\nSKIP: {long}the end")},
        {"name": "zoom", "description": "Short too"}]));
    let mut tern = Tern::start(&env, "commands");

    tern.click("[data-role='sand.composer'] .sf-editor");
    tern.ctl("type \"/z\"");
    let row = "[data-role='omp.autocomplete'] .sf-item";
    tern.see(row, "/zoom");
    tern.shot("picker");
    let details = tern.nodes(&format!("{row} .sf-item-detail"));
    let heights: Vec<f64> = details.iter().map(|n| n["rect"][3].as_f64().expect("a rectangle")).collect();
    assert_eq!(heights.len(), 3, "{details:?}");
    assert!(heights.iter().all(|h| *h > 0.0 && *h == heights[0]), "every description is one line high: {heights:?}");

    tern.ctl(&format!("hover {row}[title^='Look it up']"));
    // Tern reports only the start of a long text, so each line is looked for by its own.
    for line in ["Look it up", "TRIGGER: ", "SKIP: "] {
        tern.see(".tooltip .tt-row", line);
    }
    let tip = tern.see(".tooltip", "Look it up");
    tern.shot("tooltip");
    let side = |i: usize| tip["rect"][i].as_f64().expect("a rectangle");
    assert!(side(0) >= 0.0 && side(1) >= 0.0, "the tooltip is cut off: {tip}");
    assert!(side(0) + side(2) <= SIZE.0 && side(1) + side(3) <= SIZE.1, "the tooltip is cut off: {tip}");
}

#[test]
#[ignore = "needs Tern (SAND_E2E_TERN)"]
fn the_sandbox_panel_has_its_buttons_at_the_top_right_and_explains_a_mount_on_hover() {
    let env = Env::new();
    let _agents = agents(&env);
    let mut tern = Tern::start(&env, "sandbox");
    tern.click("[data-role='sand.composer.sandbox']");
    let card = tern.see("[data-role='sand.sandbox'] .sf-ov-card", "");
    let shell = tern.see("[data-role='sand.sandbox.shell']", "Open shell");
    let mount = "[data-role='sand.sandbox.mount']";
    let row = tern.see(mount, "read-write");
    let edges = |node: &Value| {
        let side = |i: usize| node["rect"][i].as_f64().expect("a rectangle");
        (side(0), side(1), side(0) + side(2), side(1) + side(3))
    };
    let (card, shell, row) = (edges(&card), edges(&shell), edges(&row));
    assert!(card.2 - shell.2 < 30.0 && shell.1 - card.1 < 30.0, "the buttons are at the top right");
    assert!(row.0 >= card.0 && row.2 <= card.2, "the mount keeps inside the panel");
    for chip in tern.nodes("[data-role='sand.sandbox.chip']") {
        assert!(edges(&chip).2 <= row.2, "a chip is cut off: {chip}");
    }

    tern.ctl(&format!("hover {mount}"));
    for line in ["Primary workspace", "The sandbox can change the files here"] {
        tern.see(".tooltip", line);
    }
    tern.shot("mount");

    tern.click("[data-role='sand.sandbox.inspect']");
    tern.see("[data-role='sand.inspector'] [data-role='sand.sandbox.mount']", "read-write");
    tern.gone("[data-role='sand.sandbox'] .sf-ov-card");
    tern.shot("inspector");
}
