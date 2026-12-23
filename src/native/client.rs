//! The client half of ACP (JSON-RPC 2.0, one message per line) for the agent
//! sand starts in the sandbox. sand offers no file system or terminal, so the
//! agent runs its own tools, inside the sandbox.

use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::sync::mpsc::Sender;
use std::thread;

use serde_json::{Value, json};

use super::model::Prompt;
use crate::acp::PathMap;

/// Requests sand sends, so that their responses can be told apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Call {
    Initialize,
    Options,
    NewSession,
    Prompt,
    SetMode,
    SetModel,
    SetConfig,
    ListSessions,
    RecentSessions,
    LoadSession,
    ResumeSession,
    ForkSession,
}

impl Call {
    fn method(self) -> &'static str {
        match self {
            Self::Initialize => "initialize",
            Self::Options => "session/options",
            Self::NewSession => "session/new",
            Self::Prompt => "session/prompt",
            Self::SetMode => "session/set_mode",
            Self::SetModel => "session/set_model",
            Self::SetConfig => "session/set_config_option",
            Self::ListSessions | Self::RecentSessions => "session/list",
            Self::LoadSession => "session/load",
            Self::ResumeSession => "session/resume",
            Self::ForkSession => "session/fork",
        }
    }
}

/// A message from the agent.
#[derive(Debug, PartialEq)]
pub enum Incoming {
    /// `session/update`: its `update`.
    Update(Option<String>, Value),
    /// The MCP servers Claude Code reports as it starts a turn (see [`Client::learn`]).
    Servers(Option<String>, Value),
    /// `session/request_permission`, to answer with [`Client::respond`].
    Permission { id: Value, params: Value },
    /// Any other request: sand answers that it has no such method.
    Unsupported { id: Value, method: String },
    /// The response to a request sand sent.
    Response { id: u64, result: Result<Value, String> },
    /// The agent's output ended.
    Closed,
}

/// Appends `line` to the file `SAND_ACP_LOG` names, to see what the agent sends.
fn log(line: &str) {
    use std::io::Write;
    let Some(path) = std::env::var_os("SAND_ACP_LOG") else { return };
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{line}");
    }
}

/// Classifies one line of the agent's output; `None` for anything that is
/// not a JSON-RPC message (agents may log on stdout).
pub fn parse(line: &str) -> Option<Incoming> {
    log(line);
    let message: Value = serde_json::from_str(line).ok()?;
    let method = message["method"].as_str();
    let id = message.get("id").filter(|id| !id.is_null());
    match (method, id) {
        (Some("session/update"), None) => Some(Incoming::Update(
            message["params"]["sessionId"].as_str().map(String::from),
            message["params"]["update"].clone(),
        )),
        (Some("_claude/sdkMessage"), None) => {
            let params = &message["params"];
            let servers = params["message"].get("mcp_servers")?;
            Some(Incoming::Servers(params["sessionId"].as_str().map(String::from), servers.clone()))
        }
        (Some(_), None) => None,
        (Some("session/request_permission"), Some(id)) => {
            Some(Incoming::Permission { id: id.clone(), params: message["params"].clone() })
        }
        (Some(method), Some(id)) => Some(Incoming::Unsupported { id: id.clone(), method: method.to_string() }),
        (None, Some(id)) => {
            let id = id.as_u64()?;
            let result = match message.get("error") {
                Some(error) => Err(error["message"].as_str().unwrap_or("the agent reported an error").to_string()),
                None => Ok(message["result"].clone()),
            };
            Some(Incoming::Response { id, result })
        }
        (None, None) => None,
    }
}

/// Reads the agent's output on a thread of its own, handing each message to
/// `tx` and calling `wake` so that the session loop picks it up.
pub fn read(
    from: impl BufRead + Send + 'static,
    paths: Option<PathMap>,
    tx: Sender<Incoming>,
    wake: impl Fn() + Send + 'static,
) {
    thread::spawn(move || {
        for line in from.lines() {
            let Ok(line) = line else { break };
            let line = match &paths {
                Some(paths) => paths.to_host(&line),
                None => line,
            };
            if let Some(message) = parse(&line) {
                if tx.send(message).is_err() {
                    return;
                }
                wake();
            }
        }
        let _ = tx.send(Incoming::Closed);
        wake();
    });
}

pub struct Client {
    to: Box<dyn Write + Send>,
    paths: Option<PathMap>,
    next_id: u64,
    calls: HashMap<u64, Call>,
    /// sand's own MCP servers, for every session opened.
    pub servers: Value,
    /// Whether the agent takes a `systemPrompt` to append sand's instructions with.
    pub system_prompt: bool,
    /// Whether the agent can be asked to report its MCP servers.
    pub reports_servers: bool,
    pub history: Option<String>,
    /// Whether the agent's own sand mod registers sand's tools and their guidance,
    /// so that the `sand-acp` server would only repeat them.
    pub mod_tools: bool,
}

/// What sand adds to the agent's system prompt: tool heads read the
/// description of a command, which Claude Code's Bash tool leaves optional
/// (and a session that skips it once tends to skip it throughout).
pub const INSTRUCTIONS: &str = "Whenever a shell or command tool takes a `description`, always give one: \
a clear 5-10 word summary of what the command does, in plain words (e.g. \"List files in the current \
directory\", \"Run the unit tests\"). The interface shows it as the command's title.";

const IMAGE_INSTRUCTIONS: &str = "To show an image you generated in the sandbox, use Markdown such as \
`![Screenshot](sandbox:/tmp/screenshot.png)` with its absolute sandbox path. \
Sand displays PNG, JPEG, GIF and WebP images up to 16 MiB inline. Leave the file in the sandbox.";

impl Client {
    pub fn new(to: Box<dyn Write + Send>, paths: Option<PathMap>) -> Self {
        Self {
            to,
            paths,
            next_id: 1,
            calls: HashMap::new(),
            servers: json!([]),
            system_prompt: false,
            reports_servers: false,
            history: None,
            mod_tools: false,
        }
    }

    fn send(&mut self, message: &Value) -> io::Result<()> {
        let line = message.to_string();
        let line = match &self.paths {
            Some(paths) => paths.to_sandbox(&line),
            None => line,
        };
        self.to.write_all(line.as_bytes())?;
        self.to.write_all(b"\n")?;
        self.to.flush()
    }

    pub fn request(&mut self, call: Call, params: Value) -> io::Result<()> {
        let id = self.next_id;
        self.next_id += 1;
        self.calls.insert(id, call);
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": call.method(), "params": params}))
    }

    /// Which request a response answers (each is answered once).
    pub fn call(&mut self, id: u64) -> Option<Call> {
        self.calls.remove(&id)
    }

    pub fn notify(&mut self, method: &str, params: Value) -> io::Result<()> {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}))
    }

    pub fn respond(&mut self, id: Value, result: Value) -> io::Result<()> {
        self.send(&json!({"jsonrpc": "2.0", "id": id, "result": result}))
    }

    pub fn respond_unsupported(&mut self, id: Value, method: &str) -> io::Result<()> {
        self.send(&json!({"jsonrpc": "2.0", "id": id,
            "error": {"code": -32601, "message": format!("sand does not offer {method}")}}))
    }

    pub fn initialize(&mut self) -> io::Result<()> {
        self.request(
            Call::Initialize,
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {
                    "fs": {"readTextFile": false, "writeTextFile": false},
                    "terminal": false,
                    // Each subagent's work comes as a session of its own (`Transcript::route`).
                    "subagents": {},
                    // A command's output as it runs, not only with its result.
                    "_meta": {"terminal_output_delta": true},
                },
                "clientInfo": {"name": "sand", "version": env!("CARGO_PKG_VERSION")},
            }),
        )
    }

    /// Takes what matters here of the agent's answer to `initialize`.
    pub fn learn(&mut self, init: &Value) {
        self.system_prompt = !init["agentCapabilities"]["sessionCapabilities"]["systemPrompt"].is_null();
        // ACP has no MCP status. Claude Code's adapter can forward the message
        // that carries it; no capability says so, so go by its name.
        self.reports_servers =
            init["agentInfo"]["name"].as_str().is_some_and(|name| name.ends_with("claude-agent-acp"));
    }

    /// The names of the MCP servers sand gives a session.
    pub fn attached(&self) -> Vec<String> {
        let params = self.session("", json!({}));
        let servers = params["mcpServers"].as_array().into_iter().flatten();
        servers.filter_map(|s| s["name"].as_str().map(String::from)).collect()
    }

    /// The params of a session to open in `cwd`, with `fields` and sand's instructions.
    fn session(&self, cwd: &str, fields: Value) -> Value {
        let mut params = json!({"cwd": cwd, "mcpServers": self.servers});
        if self.system_prompt {
            let mut text = format!("{INSTRUCTIONS}\n\n{IMAGE_INSTRUCTIONS}");
            if let Some(history) = &self.history {
                text.push_str("\n\n");
                text.push_str(history);
            }
            params["systemPrompt"] = json!({"mode": "append", "content": [{"type": "text", "text": text}]});
            // The mod already gives the agent these tools and their guidance; a
            // second copy costs context on every turn. Without a system prompt
            // the server stays, as the image guidance has no other way in.
            if self.mod_tools
                && let Some(servers) = params["mcpServers"].as_array_mut()
            {
                servers.retain(|s| s["name"] != "sand-acp");
            }
        } else if let Some(servers) = params["mcpServers"].as_array_mut() {
            // Some agents take instructions only through MCP. Scope these to
            // native sessions, since the same server also runs in plain CLIs.
            for server in servers.iter_mut().filter(|s| s["name"] == "sand-acp") {
                if let Some(env) = server["env"].as_array_mut() {
                    env.push(json!({"name":"SAND_IMAGE_INSTRUCTIONS", "value":IMAGE_INSTRUCTIONS}));
                }
            }
        }
        if self.reports_servers {
            params["_meta"] = json!({"claudeCode": {"emitRawSDKMessages": [{"type": "system", "subtype": "init"}]}});
        }
        if let (Some(params), Value::Object(fields)) = (params.as_object_mut(), fields) {
            params.extend(fields);
        }
        params
    }

    pub fn new_with_model(&mut self, cwd: &str, config: &str, value: &str) -> io::Result<()> {
        let params = self.session(cwd, json!({"configOptions":[{"configId":config,"value":value}]}));
        self.request(Call::NewSession, params)
    }

    pub fn new_session(&mut self, cwd: &str) -> io::Result<()> {
        let params = self.session(cwd, json!({}));
        self.request(Call::NewSession, params)
    }

    /// Sends a prompt: its images (as ACP image blocks), then its text.
    pub fn prompt(&mut self, session: &str, prompt: &Prompt) -> io::Result<()> {
        use base64::Engine as _;
        let mut blocks: Vec<Value> = prompt
            .images
            .iter()
            .map(|image| {
                let data = base64::engine::general_purpose::STANDARD.encode(image.data.as_slice());
                json!({"type": "image", "mimeType": image.mime, "data": data})
            })
            .collect();
        blocks.extend(prompt.context.iter().map(|note| json!({"type": "text", "text": note})));
        // Each mention in its place, as an editor's links sit in its text.
        let mut at = 0;
        for link in &prompt.links {
            if link.range.start > at {
                blocks.push(json!({"type": "text", "text": prompt.text[at..link.range.start]}));
            }
            blocks.push(match &link.text {
                Some(text) => json!({"type": "resource", "resource": {"uri": link.uri, "text": text}}),
                None => json!({"type": "resource_link", "uri": link.uri, "name": link.path}),
            });
            at = link.range.end;
        }
        if at < prompt.text.len() || blocks.is_empty() {
            blocks.push(json!({"type": "text", "text": prompt.text[at..]}));
        }
        self.request(Call::Prompt, json!({"sessionId": session, "prompt": blocks}))
    }

    pub fn set_mode(&mut self, session: &str, mode: &str) -> io::Result<()> {
        self.request(Call::SetMode, json!({"sessionId": session, "modeId": mode}))
    }

    pub fn set_model(&mut self, session: &str, model: &str) -> io::Result<()> {
        self.request(Call::SetModel, json!({"sessionId": session, "modelId": model}))
    }

    pub fn set_config(&mut self, session: &str, option: &str, value: &str) -> io::Result<()> {
        self.request(Call::SetConfig, json!({"sessionId": session, "configId": option, "value": value}))
    }

    pub fn list_sessions(&mut self, cwd: &str) -> io::Result<()> {
        self.request(Call::ListSessions, json!({"cwd": cwd}))
    }

    /// Resumes `session`: `session/load` replays its conversation,
    /// `session/resume` (for an agent that cannot load) does not.
    pub fn open_session(&mut self, session: &str, cwd: &str, load: bool) -> io::Result<()> {
        let call = if load { Call::LoadSession } else { Call::ResumeSession };
        let params = self.session(cwd, json!({"sessionId": session}));
        self.request(call, params)
    }

    /// Copies `session`, its conversation so far, into a new session.
    pub fn fork_session(&mut self, session: &str, cwd: &str) -> io::Result<()> {
        let params = self.session(cwd, json!({"sessionId": session}));
        self.request(Call::ForkSession, params)
    }

    pub fn cancel(&mut self, session: &str) -> io::Result<()> {
        self.notify("session/cancel", json!({"sessionId": session}))
    }

    /// Answers a permission request with the option picked, or as cancelled.
    pub fn permit(&mut self, id: Value, option: Option<&str>) -> io::Result<()> {
        let outcome = match option {
            Some(option) => json!({"outcome": "selected", "optionId": option}),
            None => json!({"outcome": "cancelled"}),
        };
        self.respond(id, json!({"outcome": outcome}))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    #[test]
    fn messages_are_told_apart() {
        let update = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"plan"}}}"#;
        assert_eq!(parse(update), Some(Incoming::Update(Some("s".into()), json!({"sessionUpdate": "plan"}))));
        let ask = r#"{"jsonrpc":"2.0","id":"a1","method":"session/request_permission","params":{"options":[]}}"#;
        assert_eq!(parse(ask), Some(Incoming::Permission { id: json!("a1"), params: json!({"options": []}) }));
        let read = r#"{"jsonrpc":"2.0","id":3,"method":"fs/read_text_file","params":{}}"#;
        assert_eq!(parse(read), Some(Incoming::Unsupported { id: json!(3), method: "fs/read_text_file".into() }));
        assert_eq!(
            parse(r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s"}}"#),
            Some(Incoming::Response { id: 2, result: Ok(json!({"sessionId": "s"})) })
        );
        assert_eq!(
            parse(r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32000,"message":"Authentication required"}}"#),
            Some(Incoming::Response { id: 2, result: Err("Authentication required".into()) })
        );
        assert_eq!(parse("npm WARN deprecated"), None);
        let init = r#"{"jsonrpc":"2.0","method":"_claude/sdkMessage","params":{"sessionId":"s","message":{"type":"system","subtype":"init","mcp_servers":[]}}}"#;
        assert_eq!(parse(init), Some(Incoming::Servers(Some("s".into()), json!([]))));
        assert_eq!(parse(r#"{"jsonrpc":"2.0","method":"other/notification"}"#), None);
    }

    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn requests_are_numbered_and_answered_once() {
        let out = Shared::default();
        let mut client = Client::new(Box::new(out.clone()), None);
        client.initialize().unwrap();
        client.new_session("/w").unwrap();
        client.permit(json!("a1"), Some("yes")).unwrap();
        client.permit(json!(9), None).unwrap();
        let text = String::from_utf8(out.0.lock().unwrap().clone()).unwrap();
        let lines: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines[0]["method"], "initialize");
        assert_eq!(lines[0]["params"]["clientCapabilities"]["terminal"], false);
        assert!(lines[0]["params"]["clientCapabilities"]["subagents"].is_object());
        assert_eq!(lines[0]["params"]["clientCapabilities"]["_meta"]["terminal_output_delta"], true);
        assert_eq!((lines[1]["id"].clone(), lines[1]["params"]["cwd"].clone()), (json!(2), json!("/w")));
        assert_eq!(
            lines[2],
            json!({"jsonrpc": "2.0", "id": "a1", "result": {"outcome": {"outcome": "selected", "optionId": "yes"}}})
        );
        assert_eq!(lines[3]["result"]["outcome"], json!({"outcome": "cancelled"}));
        assert_eq!(client.call(2), Some(Call::NewSession));
        assert_eq!(client.call(2), None);
    }

    #[test]
    fn native_image_guidance_reaches_agents_without_system_prompts() {
        let mut client = Client::new(Box::new(Shared::default()), None);
        client.servers = json!([crate::network::mcp_server("/home/agent")]);
        let params = client.session("/w", json!({}));
        let env = params["mcpServers"][0]["env"].as_array().unwrap();
        assert!(
            env.iter()
                .any(|e| e["name"] == "SAND_IMAGE_INSTRUCTIONS" && e["value"].as_str().unwrap().contains("sandbox:/"))
        );
        client.system_prompt = true;
        assert_eq!(client.session("/w", json!({}))["mcpServers"], client.servers);
    }

    #[test]
    fn the_server_is_left_out_when_the_mod_gives_the_tools() {
        let mut client = Client::new(Box::new(Shared::default()), None);
        client.servers = json!([crate::network::mcp_server("/home/agent"), {"name": "other"}]);
        client.mod_tools = true;
        // Without a system prompt only the server carries the image guidance.
        assert_eq!(client.session("/w", json!({}))["mcpServers"][0]["name"], "sand-acp");
        client.system_prompt = true;
        assert_eq!(client.session("/w", json!({}))["mcpServers"], json!([{"name": "other"}]));
        client.mod_tools = false;
        assert_eq!(client.session("/w", json!({}))["mcpServers"], client.servers);
    }

    #[test]
    fn only_claude_codes_adapter_is_asked_to_report_its_servers() {
        let mut client = Client::new(Box::new(Shared::default()), None);
        client.servers = json!([crate::network::mcp_server("/home/agent")]);
        client.mod_tools = true;
        client.learn(&json!({"agentInfo": {"name": "@agentclientprotocol/codex-acp"}}));
        assert!(client.session("/w", json!({})).get("_meta").is_none());
        assert_eq!(client.attached(), ["sand-acp"]);
        client.learn(&json!({
            "agentInfo": {"name": "@agentclientprotocol/claude-agent-acp"},
            "agentCapabilities": {"sessionCapabilities": {"systemPrompt": {}}},
        }));
        assert_eq!(
            client.session("/w", json!({}))["_meta"]["claudeCode"]["emitRawSDKMessages"],
            json!([{"type": "system", "subtype": "init"}])
        );
        assert!(client.attached().is_empty(), "the mod gives the tools instead");
    }

    #[test]
    fn sessions_append_sands_instructions_when_the_agent_takes_a_system_prompt() {
        let out = Shared::default();
        let mut client = Client::new(Box::new(out.clone()), None);
        client.new_session("/w").unwrap();
        client.system_prompt = true;
        client.new_session("/w").unwrap();
        client.open_session("S", "/w", true).unwrap();
        let text = String::from_utf8(out.0.lock().unwrap().clone()).unwrap();
        let lines: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert!(lines[0]["params"].get("systemPrompt").is_none());
        for line in &lines {
            assert!(line["params"].pointer("/_meta/claudeCode/options/tools").is_none());
        }
        let prompt = json!({"mode": "append", "content": [{"type": "text", "text": format!("{INSTRUCTIONS}\n\n{IMAGE_INSTRUCTIONS}")}]});
        assert_eq!(lines[1]["params"]["systemPrompt"], prompt);
        assert_eq!((&lines[2]["params"]["systemPrompt"], &lines[2]["params"]["sessionId"]), (&prompt, &json!("S")));
    }

    #[test]
    fn images_go_before_the_text_as_image_blocks() {
        let out = Shared::default();
        let mut client = Client::new(Box::new(out.clone()), None);
        let image = super::super::model::Image {
            id: 1,
            data: std::sync::Arc::new(b"png!".to_vec()),
            mime: "image/png".into(),
            name: "Image 1".into(),
            dims: None,
            blob: None,
        };
        let prompt = Prompt { text: "what is this?".into(), images: vec![image.clone()], ..Prompt::default() };
        client.prompt("S", &prompt).unwrap();
        client.prompt("S", &Prompt { images: vec![image], ..Prompt::default() }).unwrap();
        let text = String::from_utf8(out.0.lock().unwrap().clone()).unwrap();
        let lines: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(
            lines[0]["params"]["prompt"],
            json!([{"type": "image", "mimeType": "image/png", "data": "cG5nIQ=="},
                   {"type": "text", "text": "what is this?"}])
        );
        assert_eq!(lines[1]["params"]["prompt"].as_array().map(Vec::len), Some(1), "an image alone needs no text");
    }

    #[test]
    fn mentions_go_in_their_place_as_resources() {
        let out = Shared::default();
        let mut client = Client::new(Box::new(out.clone()), None);
        let link = |range, path: &str, text: Option<&str>| super::super::files::Link {
            range,
            path: path.into(),
            uri: format!("file:///w/{path}"),
            text: text.map(str::to_string),
        };
        let text = "fix @a.rs and @src/";
        let links = vec![link(4..9, "a.rs", Some("fn a() {}")), link(14..19, "src/", None)];
        client.prompt("S", &Prompt { text: text.into(), links, ..Prompt::default() }).unwrap();
        let text = String::from_utf8(out.0.lock().unwrap().clone()).unwrap();
        let line: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        assert_eq!(
            line["params"]["prompt"],
            json!([{"type": "text", "text": "fix "},
                   {"type": "resource", "resource": {"uri": "file:///w/a.rs", "text": "fn a() {}"}},
                   {"type": "text", "text": " and "},
                   {"type": "resource_link", "uri": "file:///w/src/", "name": "src/"}])
        );
    }
}
