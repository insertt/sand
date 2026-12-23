//! A terminal that speaks Tern's Surface Protocol, for `sand --native`: it
//! keeps the nodes sand draws and sends the events Tern would. It draws
//! nothing: `tests/headless.rs` has the real Tern do that.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Instant;
use std::{fs, io, ptr};

use serde_json::{Map, Value, json};

use super::{Env, LIMIT, until};

/// A sand session drawn natively.
pub struct Session {
    child: Child,
    terminal: File,
    shared: Arc<Shared>,
}

#[derive(Default)]
struct Shared {
    screen: Mutex<Screen>,
    changed: Condvar,
}

/// What sand has drawn.
#[derive(Default)]
pub struct Screen {
    surface: String,
    nodes: HashMap<String, Node>,
    /// Everything the agent asked the person, in order, answered or not.
    pub asked: Vec<String>,
    /// What Tern would have refused.
    errors: Vec<String>,
    /// What sand printed beside the surface.
    printed: String,
    closed: bool,
}

pub struct Node {
    pub id: String,
    kind: String,
    props: Map<String, Value>,
    parent: String,
    children: Vec<String>,
}

impl Screen {
    /// The nodes with this role, in no particular order.
    pub fn role(&self, role: &str) -> impl Iterator<Item = &Node> {
        let role = Value::from(role);
        self.nodes.values().filter(move |n| n.props.get("role") == Some(&role))
    }

    /// The node with this role whose text has `text` in it.
    pub fn find(&self, role: &str, text: &str) -> Option<&Node> {
        self.role(role).find(|n| self.text(&n.id).contains(text))
    }

    /// The button `label` on a question about `about`.
    pub fn answer(&self, about: &str, label: &str) -> Option<&Node> {
        let card = self.find("agent.request", about)?;
        self.nodes.values().find(|n| {
            n.kind == "button" && n.id.starts_with(&card.id) && n.props.get("text").is_some_and(|t| t == label)
        })
    }

    /// All text in a node, as a person reads it.
    pub fn text(&self, id: &str) -> String {
        let Some(node) = self.nodes.get(id) else { return String::new() };
        let mut parts: Vec<String> = ["head", "label", "text"]
            .iter()
            .filter_map(|prop| node.props.get(*prop)?.as_str())
            .map(String::from)
            .collect();
        if let Some(spans) = node.props.get("spans").and_then(Value::as_array) {
            parts.push(spans.iter().filter_map(|s| s["t"].as_str()).collect());
        }
        parts.extend(node.children.iter().map(|child| self.text(child)));
        parts.retain(|p| !p.is_empty());
        parts.join(" ")
    }

    fn outline(&self, id: &str, depth: usize, out: &mut String) {
        let Some(node) = self.nodes.get(id) else { return };
        let role = node.props.get("role").and_then(Value::as_str).unwrap_or_default();
        let own: String = self.text(id).chars().take(100).collect();
        out.push_str(&format!("{}{} {role} {own:?}\n", "  ".repeat(depth), node.kind));
        for child in &node.children {
            self.outline(child, depth + 1, out);
        }
    }

    /// Everything known of the session, for a failed test.
    fn report(&self) -> String {
        let mut out = String::from("--- on screen\n");
        self.outline(&self.surface, 0, &mut out);
        format!("{out}--- printed\n{}\n--- refused\n{:#?}", self.printed, self.errors)
    }

    fn open(&mut self, id: &str) {
        self.surface = id.into();
        self.nodes.clear();
        self.insert(&json!({"id": id, "k": "surface"}), "");
    }

    fn insert(&mut self, node: &Value, parent: &str) {
        let id = node["id"].as_str().unwrap_or_default().to_string();
        let children: Vec<Value> = node["c"].as_array().cloned().unwrap_or_default();
        let made = Node {
            id: id.clone(),
            kind: node["k"].as_str().unwrap_or_default().into(),
            props: node["p"].as_object().cloned().unwrap_or_default(),
            parent: parent.into(),
            children: children.iter().filter_map(|c| c["id"].as_str().map(String::from)).collect(),
        };
        if self.nodes.insert(id.clone(), made).is_some() {
            self.errors.push(format!("add: {id} is there already"));
        }
        for child in &children {
            self.insert(child, &id);
        }
    }

    /// Takes a node out of its parent's children.
    fn detach(&mut self, id: &str) {
        let parent = self.nodes.get(id).map(|n| n.parent.clone()).unwrap_or_default();
        if let Some(parent) = self.nodes.get_mut(&parent) {
            parent.children.retain(|c| c != id);
        }
    }

    fn attach(&mut self, id: &str, parent: &str, before: Option<&str>) {
        match self.nodes.get_mut(parent) {
            Some(node) => {
                let at = before.and_then(|b| node.children.iter().position(|c| c == b));
                node.children.insert(at.unwrap_or(node.children.len()), id.into());
            }
            None => self.errors.push(format!("no parent {parent} for {id}")),
        }
    }

    fn delete(&mut self, id: &str) {
        for child in self.nodes.remove(id).map(|n| n.children).unwrap_or_default() {
            self.delete(&child);
        }
    }

    fn apply(&mut self, op: &Value) {
        let arg = |i: usize| op[i].as_str().unwrap_or_default();
        let (name, id) = (arg(0), arg(1));
        if matches!(name, "set" | "text" | "splice" | "move" | "del") && !self.nodes.contains_key(id) {
            return self.errors.push(format!("{name}: unknown id {id}"));
        }
        match name {
            "add" => {
                self.insert(&op[4], arg(2));
                self.attach(id, arg(2), op[3].as_str());
                if op[4]["p"]["role"] == "agent.request" {
                    let asked = self.text(id);
                    self.asked.push(asked);
                }
            }
            "del" => {
                self.detach(id);
                self.delete(id);
            }
            "move" => {
                self.detach(id);
                self.attach(id, arg(2), op[3].as_str());
                self.nodes.get_mut(id).unwrap().parent = arg(2).into();
            }
            "set" => {
                let props = &mut self.nodes.get_mut(id).unwrap().props;
                for (key, value) in op[2].as_object().into_iter().flatten() {
                    match value {
                        Value::Null => props.remove(key),
                        value => props.insert(key.clone(), value.clone()),
                    };
                }
            }
            "text" => {
                let props = &mut self.nodes.get_mut(id).unwrap().props;
                let before = if arg(2) == "append" { props.get("text").and_then(Value::as_str) } else { None };
                let text = format!("{}{}", before.unwrap_or_default(), arg(3));
                props.insert("text".into(), text.into());
            }
            "splice" => {
                let props = &mut self.nodes.get_mut(id).unwrap().props;
                let mut text: Vec<u16> =
                    props.get("text").and_then(Value::as_str).unwrap_or_default().encode_utf16().collect();
                let at = (op[2].as_u64().unwrap_or(0) as usize).min(text.len());
                let end = (at + op[3].as_u64().unwrap_or(0) as usize).min(text.len());
                text.splice(at..end, arg(4).encode_utf16());
                props.insert("text".into(), String::from_utf16_lossy(&text).into());
            }
            _ => {}
        }
    }
}

impl Shared {
    fn screen(&self) -> MutexGuard<'_, Screen> {
        self.screen.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Reads what sand writes until it closes the terminal, answering as Tern does.
    fn read(&self, mut terminal: File) {
        let (mut buffer, mut chunk) = (Vec::new(), vec![0; 65536]);
        // Linux answers a closed terminal with an error, macOS with nothing read.
        while let Ok(n @ 1..) = terminal.read(&mut chunk) {
            buffer.extend_from_slice(&chunk[..n]);
            let mut replies = Vec::new();
            let mut screen = self.screen();
            while let Some((before, verb, body, after)) = message(&buffer) {
                screen.printed.push_str(&String::from_utf8_lossy(&buffer[..before]));
                let body = serde_json::from_slice(&buffer[body.0..body.1]).unwrap_or(Value::Null);
                match verb {
                    b'q' => replies.push(packet(
                        "r",
                        // Large enough that sand never splits a message.
                        &json!({"r": "hello", "v": 1, "term": "tern", "ver": "1.0.2", "kinds": [], "apc": 1 << 26,
                            "features": ["flow", "styles", "send", "edit", "undo"], "credits": 4, "cols": 120}),
                    )),
                    b'o' => screen.open(body["id"].as_str().unwrap_or_default()),
                    b'f' => {
                        for op in body["ops"].as_array().into_iter().flatten() {
                            screen.apply(op);
                        }
                        replies.push(packet("e", &json!({"ev": "ack", "sf": body["sf"], "s": body["s"]})));
                    }
                    _ => {}
                }
                buffer.drain(..after);
            }
            drop(screen);
            self.changed.notify_all();
            for reply in replies {
                let _ = terminal.write_all(&reply);
            }
        }
        let mut screen = self.screen();
        screen.printed.push_str(&String::from_utf8_lossy(&buffer));
        screen.closed = true;
        self.changed.notify_all();
    }
}

/// The first whole message in `bytes`: where it starts, its verb, its body and its end.
fn message(bytes: &[u8]) -> Option<(usize, u8, (usize, usize), usize)> {
    const START: &[u8] = b"\x1b_tsp;";
    let start = bytes.windows(START.len()).position(|w| w == START)?;
    let end = start + bytes[start..].windows(2).position(|w| w == b"\x1b\\")?;
    let verb = *bytes.get(start + START.len())?;
    Some((start, verb, (start + START.len() + 2, end), end + 2))
}

fn packet(verb: &str, body: &Value) -> Vec<u8> {
    format!("\x1b_tsp;{verb};{body}\x1b\\").into_bytes()
}

/// A new terminal: the side the test holds, and the program's.
fn open_terminal() -> (File, OwnedFd) {
    let (mut ours, mut theirs) = (0, 0);
    let size = libc::winsize { ws_row: 40, ws_col: 120, ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: both descriptors are written before it returns 0, and the unused
    // arguments may be null. macOS declares the pointers mutable.
    let opened = unsafe {
        libc::openpty(&mut ours, &mut theirs, ptr::null_mut(), ptr::null_mut(), &raw const size as *mut libc::winsize)
    };
    assert_eq!(opened, 0, "{}", io::Error::last_os_error());
    for fd in [ours, theirs] {
        // SAFETY: a descriptor just opened; no other process is to inherit it.
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    // SAFETY: both were just opened, and nothing else owns them.
    unsafe { (File::from_raw_fd(ours), OwnedFd::from_raw_fd(theirs)) }
}

impl Session {
    /// Starts `sand <args> --native` in `dir` and waits until it can be typed to.
    pub fn start(env: &Env, args: &[&str], dir: &std::path::Path) -> Self {
        let session = Self::open(env, args, dir);
        session.ready();
        session
    }

    /// The same, without waiting for the agent: setup may ask something first.
    pub fn open(env: &Env, args: &[&str], dir: &std::path::Path) -> Self {
        let (terminal, theirs) = open_terminal();
        let mut command: Command = env.command(args);
        let stdio = || Stdio::from(theirs.try_clone().unwrap());
        command.arg("--native").current_dir(dir).stdin(stdio()).stdout(stdio()).stderr(stdio());
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            command.pre_exec(|| {
                // The terminal becomes the program's own, as in a pane.
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().unwrap();
        drop((command, theirs));
        let shared = Arc::new(Shared::default());
        let (reader, copy) = (Arc::clone(&shared), terminal.try_clone().unwrap());
        thread::spawn(move || reader.read(copy));
        Self { child, terminal, shared }
    }

    /// Waits for the agent.
    pub fn ready(&self) {
        // The model's name shows once the agent's session is open.
        self.wait("the agent's session", |s| s.role("sand.composer.model").next().map(|_| ()));
    }

    /// Waits until `ready` answers something of the screen.
    pub fn wait<T>(&self, what: &str, ready: impl Fn(&Screen) -> Option<T>) -> T {
        let deadline = Instant::now() + LIMIT;
        let mut screen = self.shared.screen();
        loop {
            assert!(screen.errors.is_empty(), "sand sent what Tern refuses: {:?}", screen.errors);
            if let Some(found) = ready(&screen) {
                return found;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            let gone = screen.closed;
            assert!(!gone && !left.is_zero(), "no {what} (sand ended: {gone})");
            screen = self.shared.changed.wait_timeout(screen, left).unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    /// Waits for a node with this role and text, and answers its id.
    pub fn see(&self, role: &str, text: &str) -> String {
        self.wait(&format!("{role} with {text:?}"), |s| s.find(role, text).map(|n| n.id.clone()))
    }

    pub fn screen(&self) -> MutexGuard<'_, Screen> {
        self.shared.screen()
    }

    fn event(&self, mut event: Value) {
        event["sf"] = self.screen().surface.clone().into();
        (&self.terminal).write_all(&packet("e", &event)).unwrap();
    }

    fn click_id(&self, id: &str) {
        {
            let screen = self.screen();
            let node = &screen.nodes[id];
            assert_eq!(node.props["actions"]["click"], "click", "{id} takes no clicks");
        }
        self.event(json!({"ev": "action", "id": id, "act": "click"}));
    }

    /// Clicks the node with this role and text, once it is there.
    pub fn click(&self, role: &str, text: &str) {
        self.click_id(&self.see(role, text));
    }

    /// Clicks the node with this role and tooltip, once it is there.
    pub fn click_titled(&self, role: &str, title: &str) {
        let id = self.wait(&format!("{role} titled {title:?}"), |s| {
            s.role(role).find(|n| n.props.get("title").is_some_and(|t| t == title)).map(|n| n.id.clone())
        });
        self.click_id(&id);
    }

    /// Answers the question about `about` with the button `label`.
    pub fn answer(&self, about: &str, label: &str) {
        let id = self.wait(&format!("{label:?} on a question about {about:?}"), |s| {
            s.answer(about, label).map(|n| n.id.clone())
        });
        self.click_id(&id);
    }

    /// Picks a row of a list.
    pub fn pick(&self, role: &str, text: &str) {
        let item = self.see(role, text);
        let list = {
            let screen = self.screen();
            let mut id = item.clone();
            while screen.nodes[&id].kind != "list" {
                id = screen.nodes[&id].parent.clone();
            }
            id
        };
        self.event(json!({"ev": "select", "id": list, "item": item}));
    }

    /// Sends a message from the input.
    pub fn send(&self, text: &str) {
        let editor = self.wait("the input", |s| s.nodes.values().find(|n| n.kind == "editor").map(|n| n.id.clone()));
        self.event(json!({"ev": "send", "id": editor, "text": text}));
    }

    /// Has this session's agent ask to run `command` on the host, as sand's tools in the sandbox do.
    pub fn host_run(&self, env: &Env, sandbox: &str, command: &str) -> HostRun {
        HostRun::ask(env, sandbox, self.child.id(), command)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if thread::panicking() {
            eprintln!("{}", self.screen().report());
        }
    }
}

/// A command the agent asked to run on the host.
pub struct HostRun {
    result: PathBuf,
    command: String,
}

impl HostRun {
    /// `session` is the process id of the sand it asks.
    pub fn ask(env: &Env, sandbox: &str, session: u32, command: &str) -> Self {
        use std::sync::atomic::{AtomicU32, Ordering};
        static NEXT: AtomicU32 = AtomicU32::new(1);
        let id = format!("ask-{}", NEXT.fetch_add(1, Ordering::Relaxed));
        let dir = env.sandbox_dir(sandbox);
        let request = json!({"kind": "host_run", "command": command, "wait": 20, "session": session.to_string()});
        let file = env.root.join(&id);
        fs::write(&file, request.to_string()).unwrap();
        // Whole at once, so that sand never reads half of it.
        fs::rename(file, dir.join("requests").join(format!("{id}.json"))).unwrap();
        Self { result: dir.join("policy/results").join(format!("{id}.json")), command: command.into() }
    }

    /// Whether sand has answered.
    pub fn answered(&self) -> bool {
        self.result.exists()
    }

    /// What sand answers the agent.
    pub fn result(&self) -> Value {
        until(&format!("an answer to `{}`", self.command), || {
            serde_json::from_str(&fs::read_to_string(&self.result).ok()?).ok()
        })
    }
}
