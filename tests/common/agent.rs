//! A coding agent the test plays: it answers ACP over the pipes the fake `sbx`
//! opens for `sbx exec`, and saves transcripts where the real one does.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

use super::{Env, until};

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Claude,
    Codex,
}

/// One sandbox's agent. Every start of it (a switch away and back) is a new
/// connection, and all of them add to what it was asked.
pub struct Agent {
    inner: Arc<Inner>,
}

struct Inner {
    kind: Kind,
    sandbox: String,
    models: Vec<String>,
    history: PathBuf,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// Every request, in order: its method and params.
    asked: Vec<(String, Value)>,
    /// Turns stay open while this is set.
    held: bool,
    /// Why new sessions are refused, if they are.
    refuses: Option<String>,
    /// The slash commands it offers in a new session.
    commands: Value,
    /// How many connections ended.
    ended: usize,
}

impl Env {
    /// Plays the agent of `sandbox`, which offers `models` (the first is its default).
    pub fn agent(&self, kind: Kind, sandbox: &str, models: &[&str]) -> Agent {
        let dir = self.fake.join("agents").join(sandbox);
        fs::create_dir_all(&dir).unwrap();
        let inner = Arc::new(Inner {
            kind,
            sandbox: sandbox.into(),
            models: models.iter().map(|m| m.to_string()).collect(),
            history: self.sandbox_dir(sandbox).join("history"),
            state: Mutex::default(),
        });
        let served = Arc::downgrade(&inner);
        thread::spawn(move || {
            let mut seen = HashSet::new();
            // Until the test drops the agent.
            while let Some(inner) = served.upgrade() {
                for pipes in started(&dir) {
                    if seen.insert(pipes.clone()) {
                        let inner = Arc::clone(&inner);
                        thread::spawn(move || inner.serve(&pipes));
                    }
                }
                drop(inner);
                thread::sleep(Duration::from_millis(5));
            }
        });
        Agent { inner }
    }
}

/// The pipes of each start of the agent, without their extensions.
fn started(dir: &Path) -> Vec<PathBuf> {
    let entries = fs::read_dir(dir).into_iter().flatten().flatten();
    entries.map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "ready")).collect()
}

impl Agent {
    /// The messages it was sent, as the person wrote them.
    pub fn prompts(&self) -> Vec<String> {
        let text = |params: &Value| {
            let blocks = params["prompt"].as_array().into_iter().flatten();
            blocks.filter_map(|b| b["text"].as_str()).collect::<String>()
        };
        self.asked("session/prompt").iter().map(text).collect()
    }

    /// The params of every request of `method`.
    pub fn asked(&self, method: &str) -> Vec<Value> {
        self.inner.state().asked.iter().filter(|(m, _)| m == method).map(|(_, params)| params.clone()).collect()
    }

    pub fn wait_for_prompt(&self, text: &str) {
        until(&format!("{} to be sent {text:?}", self.inner.sandbox), || {
            self.prompts().iter().any(|p| p == text).then_some(())
        });
    }

    /// Waits until its `n`th connection ended: sand stopped it.
    pub fn wait_for_end(&self, n: usize) {
        until(&format!("{} to be stopped", self.inner.sandbox), || (self.inner.state().ended >= n).then_some(()));
    }

    /// Keeps its turns open until [`Agent::release`].
    pub fn hold(&self) {
        self.inner.state().held = true;
    }

    pub fn release(&self) {
        self.inner.state().held = false;
    }

    /// Offers slash commands (ACP's `availableCommands`) in the sessions started from now on.
    pub fn offer_commands(&self, commands: Value) {
        self.inner.state().commands = commands;
    }

    /// Answers every new session with an error.
    pub fn refuse_sessions(&self, why: &str) {
        self.inner.state().refuses = Some(why.into());
    }
}

impl Inner {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Answers one start of the agent until sand closes its input.
    fn serve(&self, pipes: &Path) {
        let open = |file: &mut OpenOptions, extension| file.open(pipes.with_extension(extension));
        // In the order the fake sbx opens them: each waits for the other side.
        let Ok(mut out) = open(OpenOptions::new().write(true), "out") else { return };
        let Ok(input) = open(OpenOptions::new().read(true), "in") else { return };
        let mut session = String::new();
        for line in BufReader::new(input).lines() {
            let Ok(line) = line else { break };
            let message: Value = serde_json::from_str(&line).expect("sand sends JSON");
            let (Some(method), params) = (message["method"].as_str(), &message["params"]) else { continue };
            self.state().asked.push((method.into(), params.clone()));
            let Some(id) = message.get("id") else { continue };
            let result = self.answer(method, params, &mut session, &mut out);
            let mut reply = json!({"jsonrpc": "2.0", "id": id});
            match result {
                Ok(result) => reply["result"] = result,
                Err(why) => reply["error"] = json!({"code": -32000, "message": why}),
            }
            if writeln!(out, "{reply}").is_err() {
                break;
            }
            // Once the session is known, as the real ones do.
            let commands = self.state().commands.clone();
            if method == "session/new" && commands.is_array() {
                let update = json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": session,
                    "update": {"sessionUpdate": "available_commands_update", "availableCommands": commands}}});
                if writeln!(out, "{update}").is_err() {
                    break;
                }
            }
        }
        self.state().ended += 1;
    }

    fn answer(&self, method: &str, params: &Value, session: &mut String, out: &mut File) -> Result<Value, String> {
        Ok(match method {
            "initialize" => json!({
                "protocolVersion": 1,
                "agentCapabilities": {"sessionCapabilities": {"options": {}, "systemPrompt": {}}},
            }),
            "session/options" => json!({"configOptions": self.options(&self.models[0])}),
            "session/new" => {
                if let Some(why) = &self.state().refuses {
                    return Err(why.clone());
                }
                static NEXT: AtomicU64 = AtomicU64::new(1);
                *session = format!("00000000-0000-4000-8000-{:012}", NEXT.fetch_add(1, Ordering::Relaxed));
                let model = params["configOptions"][0]["value"].as_str().unwrap_or(&self.models[0]);
                json!({"sessionId": session, "configOptions": self.options(model)})
            }
            "session/set_config_option" => {
                json!({"configOptions": self.options(params["value"].as_str().unwrap_or_default())})
            }
            "session/list" => json!({"sessions": []}),
            "session/prompt" => {
                let said = params["prompt"][0]["text"].as_str().unwrap_or_default();
                let reply = format!("{} heard: {said}", self.sandbox);
                for update in [
                    json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": reply}}),
                    json!({"sessionUpdate": "usage_update", "used": 50_000, "size": 200_000}),
                ] {
                    let update = json!({"jsonrpc": "2.0", "method": "session/update",
                        "params": {"sessionId": session, "update": update}});
                    writeln!(out, "{update}").map_err(|e| e.to_string())?;
                }
                self.save(session, said, &reply);
                while self.state().held {
                    thread::sleep(Duration::from_millis(5));
                }
                json!({"stopReason": "end_turn"})
            }
            other => return Err(format!("the test's agent has no {other}")),
        })
    }

    fn options(&self, current: &str) -> Value {
        let models: Vec<Value> = self.models.iter().map(|m| json!({"value": m, "name": m})).collect();
        json!([{"id": "model", "name": "Model", "category": "model", "type": "select",
            "currentValue": current, "options": models},
            {"id": "effort", "name": "Effort", "category": "thought_level", "type": "select", "currentValue": "medium",
                "options": [{"value": "low", "name": "Low"}, {"value": "medium", "name": "Medium"}]}])
    }

    /// Adds a turn to the session's transcript, which sand hands to the next agent.
    fn save(&self, session: &str, said: &str, reply: &str) {
        let at = "2026-01-02T03:04:05.000Z";
        let (file, lines) = match self.kind {
            Kind::Claude => (
                self.history.join(format!(".claude_projects/-proj/{session}.jsonl")),
                vec![
                    json!({"type": "user", "sessionId": session, "cwd": "/w", "timestamp": at,
                        "message": {"role": "user", "content": said}}),
                    json!({"type": "assistant", "sessionId": session, "timestamp": at, "message":
                        {"role": "assistant", "model": self.models[0], "content": [{"type": "text", "text": reply}]}}),
                ],
            ),
            Kind::Codex => (
                self.history.join(format!(".codex_sessions/2026/01/02/rollout-2026-01-02T03-04-05-{session}.jsonl")),
                vec![
                    json!({"type": "session_meta", "timestamp": at, "payload": {"id": session, "cwd": "/w"}}),
                    json!({"type": "turn_context", "timestamp": at, "payload": {"model": self.models[0]}}),
                    json!({"type": "event_msg", "timestamp": at, "payload": {"type": "user_message", "message": said}}),
                    json!({"type": "event_msg", "timestamp": at,
                        "payload": {"type": "agent_message", "message": reply}}),
                ],
            ),
        };
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let mut file = OpenOptions::new().create(true).append(true).open(file).unwrap();
        for line in lines {
            writeln!(file, "{line}").unwrap();
        }
    }
}
