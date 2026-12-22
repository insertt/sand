//! Network and mount prompts: the `sand` mod shipped into Claude Code
//! sandboxes asks in the agent's UI whether to allow a host the network policy
//! blocked, or to mount a host directory the agent asked for, and this side
//! answers. The mod only files a request; sand confirms each one
//! in a native dialog on the host, which the agent cannot click, before it
//! changes the policy with sbx.
//!
//! Requests and answers go through two directories per sandbox, mounted in
//! that sandbox alone, so the sandbox a request came from is the directory it
//! appeared in, never anything the request says. The agent can write only the
//! first, the root of its mount, where sand reads files and removes entries
//! without following links; what sand writes is in the second, read-only to it:
//!
//! ```text
//! ~/.sand-requests/<id>.json      the mod: {"host": ..., "approval": ..., "option": ...},
//!                                 or {"kind": "mount", "path": ..., "mode": ..., "reason": ...},
//!                                 or {"kind": "blocked", "hosts": [...]}: which of these sbx blocked
//!                                 or {"kind": "status", "status": ..., "waiting": ..., "session": ..., "seq": ...}:
//!                                 what the agent does, for that session's Tern pane (`attention`),
//!                                 filed when sand names the session in `SAND_SESSION`
//! ~/.sand-policy/pending.json     sand: the sbx approvals waiting for this sandbox
//! ~/.sand-policy/results/<id>.json  sand: {"ok": ..., "allowed": ..., "message": ..., "text": ...}
//! ~/.sand-policy/question.json    sand: {"id": ..., "question": ..., "yes": ..., "no": ...},
//!                                 answered by the mod with {"kind": "answer", "question": id, "said": "yes"|"no"}
//! ```
//!
//! `question.json` is for questions that are not about access (the nightly
//! update), asked in the agent's UI when no Tern card can: the sandbox can
//! forge that answer, so nothing it decides may widen what the agent reaches.
//! It names the session whose agent should show it.
//!
//! On the host only `sandd` reads and writes these directories (see
//! `daemon::server`): it hands each request to the session whose agent filed
//! it, whose `Bridge` asks the person in that session's own pane and does
//! what the answer allows; the daemon writes the outcome back.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::args;
use crate::harness::{AgentMod, Profile};
use crate::mounts::{self, Mode, Mount, MountSet};
use crate::panes::{self, Tern};
use crate::paths::{Dirs, POLICY_DIR_NAME, REQUESTS_DIR_NAME, container_path};
use crate::sbx::Sbx;
use crate::session;

mod browser;

/// Where the mod is copied, relative to the sandbox home.
pub const MOD_DIR: &str = ".local/share/sand/mods/sand";

/// The mod's files, relative to its folder.
const MOD_FILES: &[(&str, &str)] = &[
    (".claude-plugin/plugin.json", include_str!("../assets/claude-mod/sand/.claude-plugin/plugin.json")),
    ("hooks/hooks.json", include_str!("../assets/claude-mod/sand/hooks/hooks.json")),
    ("hooks/register.tsx", include_str!("../assets/claude-mod/sand/hooks/register.tsx")),
    ("commands/mount.md", include_str!("../assets/claude-mod/sand/commands/mount.md")),
    ("types/index.d.ts", include_str!("../assets/claude-mod/sand/types/index.d.ts")),
];

/// Where the MCP server that gives an ACP agent `request_mount` is copied,
/// relative to the sandbox home: the mod gives it to Claude Code's own UI,
/// which a session sand draws itself does not run.
pub const MCP_SERVER: &str = ".local/share/sand/mcp/sand.mjs";

/// OpenCode's mod: one plugin file in the plugins folder of OpenCode's
/// configuration directory, which OpenCode loads without being told.
const OPENCODE_PLUGIN: &str = include_str!("../assets/opencode-mod/sand.js");

/// The files `profile` ships into the sandbox, as the sandbox gets them: paths
/// relative to the sandbox home. The mod of the agent's UI, and the MCP server
/// it runs sand's tools through (which ACP sessions get as an MCP server).
pub fn mod_files(profile: &Profile) -> Vec<(String, &'static str)> {
    let mut files: Vec<(String, &'static str)> = match profile.shipped_mod() {
        Some(AgentMod::Claude) => {
            MOD_FILES.iter().map(|(rel, content)| (format!("{MOD_DIR}/{rel}"), *content)).collect()
        }
        Some(AgentMod::OpenCode) => {
            let config = profile.sandbox_config_dir.as_deref().unwrap_or(".config/opencode");
            vec![(format!("{}/plugins/sand.js", config.trim_end_matches('/')), OPENCODE_PLUGIN)]
        }
        None => Vec::new(),
    };
    // The mod runs sand's tools through it, and sessions over ACP get it as an MCP server.
    if profile.bridged(false) || profile.acp_tools {
        files.push((MCP_SERVER.to_string(), include_str!("../assets/mcp/sand.mjs")));
    }
    files
}

/// The server files requests under the launching session's id so the right pane asks.
fn server_env(home: &str) -> [(&'static str, String); 4] {
    [
        ("SAND_POLICY_DIR", format!("{home}/{POLICY_DIR_NAME}")),
        ("SAND_REQUESTS_DIR", format!("{home}/{REQUESTS_DIR_NAME}")),
        ("SAND_ASK_ON_HOST", if panes::asks_in_tern() { "1" } else { "0" }.into()),
        (crate::attention::SESSION_ENV, crate::attention::session_id()),
    ]
}

/// The MCP server, as ACP's `session/new` takes it.
pub fn mcp_server(sandbox_home: &str) -> Value {
    json!({
        // Not `sand`: the mod's hooks claim `mcp__sand__request_mount`, should anything load it.
        "name": "sand-acp",
        "command": "node",
        "args": [format!("{sandbox_home}/{MCP_SERVER}")],
        "env": server_env(sandbox_home).map(|(name, value)| json!({ "name": name, "value": value })),
    })
}

/// A Codex `-c` override. The sandbox config is shared by concurrent sessions,
/// so keep the routing id and the CLI-only server out of config.toml.
pub fn codex_server(sandbox_home: &str) -> anyhow::Result<String> {
    let mut env = std::collections::BTreeMap::from(server_env(sandbox_home));
    env.insert("SAND_WAIT_FOR_MOUNT", "1".into());
    let server = toml::Value::try_from(json!({
        "command": "node",
        "args": [format!("{sandbox_home}/{MCP_SERVER}")],
        // Allow the bridge's five-minute approval dialog to finish.
        "tool_timeout_sec": 350,
        "env": env,
    }))?;
    Ok(format!("mcp_servers.sand={server}"))
}

/// Settings that make the extra mounts working directories of Claude Code, so
/// that `@` suggests their files; `None` without extra mounts. The list stands
/// in for any the host settings name: inside the sandbox only mounted host
/// directories exist.
pub fn working_directories(mounts: &MountSet) -> Option<Value> {
    let dirs: Vec<String> = mounts.extras.iter().map(|m| container_path(&m.path.to_string_lossy())).collect();
    (!dirs.is_empty()).then(|| json!({ "permissions": { "additionalDirectories": dirs } }))
}

/// Settings that load the mod and tell it where the bridge directory is.
/// Claude Code reads `CLAUDE_CODE_PLUGIN_DIRS` from the user settings' `env`.
/// `SAND_ASK_ON_HOST` tells the mod that sand asks in its Tern dialog, so
/// that it files requests at once instead of offering them in a row first.
pub fn settings(sandbox_home: &str) -> Value {
    let mut env = json!({
        "CLAUDE_CODE_PLUGIN_DIRS": format!("{sandbox_home}/{MOD_DIR}"),
        "SAND_POLICY_DIR": format!("{sandbox_home}/{POLICY_DIR_NAME}"),
        "SAND_REQUESTS_DIR": format!("{sandbox_home}/{REQUESTS_DIR_NAME}"),
    });
    if panes::asks_in_tern() {
        env["SAND_ASK_ON_HOST"] = json!("1");
    }
    json!({ "env": env })
}

const POLL: Duration = Duration::from_millis(100);
/// Faster poll while any `host_run` command is waiting to finish so short commands return quickly.
const WAIT_POLL: Duration = Duration::from_millis(50);
/// Default and maximum seconds `host_run` waits for a command to finish before returning.
const DEFAULT_RUN_WAIT: u64 = 5;
const MAX_RUN_WAIT: u64 = 30;
/// A request this young that does not parse may still be being written.
const WRITE_GRACE: Duration = Duration::from_secs(2);
/// Results the mod had time to read are removed after this long.
const RESULT_TTL: Duration = Duration::from_secs(600);
/// A host declined on the host is not asked about again for this long: long
/// enough to swallow a burst of retries, short enough that asking again on
/// purpose shows the dialog again.
const DECLINE_COOLDOWN: Duration = Duration::from_secs(10);
/// Requests answered per round, so that a flood cannot keep the loop from stopping.
const PER_ROUND: usize = 10;
/// How long ago sbx may have logged a block that a tool's output reports.
const BLOCKED_WITHIN: Duration = Duration::from_secs(30 * 60);
/// How long the policy log may lag the 403 the proxy answered, before a host
/// a tool's output names is taken as never blocked.
#[cfg(not(test))]
const LOG_LAG: Duration = Duration::from_secs(1);
#[cfg(test)]
const LOG_LAG: Duration = Duration::ZERO;
/// Hosts one check looks up; a tool's output may name any number.
const MAX_CHECKED: usize = 20;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Choice {
    pub id: String,
    pub label: String,
}

/// An approval the sbx daemon published for this sandbox.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Approval {
    pub id: String,
    pub host: String,
    pub options: Vec<Choice>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Request {
    /// The daemon forwards the browser payload. Only the audit log omits it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    browser: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kind: Option<String>,
    #[serde(default)]
    host: String,
    #[serde(default)]
    approval: Option<String>,
    #[serde(default)]
    option: Option<String>,
    /// For a mount: the host directory as the agent wrote it, and the mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mode: Option<String>,
    /// For a mount: why the agent asks, shown in the dialog as its words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    /// For `host_capture`: a background run id (`run-N`) or Tern pane id (`tern_ls`);
    /// for `host_stop`: a background run id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    /// Legacy alias for `id` (Tern pane id).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    block: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scrollback: Option<bool>,
    /// For `host_capture`: how many of the last lines to return, and how many
    /// lines before the last they end, to page back through a long log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lines: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    offset: Option<u64>,
    /// For a command to run on the host (`path` is its directory).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    command: Option<String>,
    /// For `host_run`: seconds to wait for the command to finish before returning (0..=30).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    wait: Option<u64>,
    /// Optional Tern pane hints if the user chooses to run the command in a pane:
    /// "down" (the default), "right" or "float"; beside which pane (sand's own,
    /// or one an earlier command opened); and a float's corner (tl, tr, bl, br).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    layout: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    beside: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    corner: Option<String>,
    /// For an answer to sand's question in the agent's UI: its id, and "yes" or "no".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    question: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    said: Option<String>,
    /// For a check: the hosts a tool's output says the policy blocked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hosts: Option<Vec<String>>,
    /// For what the agent does (`status`: busy, waiting or idle; `waiting`: on
    /// what): the session it runs in, and the report's place in the mod's order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    waiting: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    seq: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Outcome {
    pub ok: bool,
    pub allowed: bool,
    pub message: String,
    /// What the agent asked to read (a pane listing, a pane's text).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

impl Outcome {
    fn allowed(message: String) -> Self {
        Self { ok: true, allowed: true, message, text: None }
    }
    fn done(message: String) -> Self {
        Self { ok: true, allowed: false, message, text: None }
    }
    fn failed(message: String) -> Self {
        Self { ok: false, allowed: false, message, text: None }
    }
    fn read(message: String, text: String) -> Self {
        Self { ok: true, allowed: true, message, text: Some(text) }
    }
}

/// Host actions (commands run on the host, Tern panes read) approved without
/// asking: turned on by a card's "Allow all", then off and on by the toggle at
/// the top right of sand's pane. Only the person flips it, in a UI the agent
/// cannot reach; it is kept in the sandbox's record on the host, and a session
/// of that sandbox starts with what its last one left.
static AUTO_APPROVE: AtomicBool = AtomicBool::new(false);

/// Whether host actions are approved without asking.
pub fn auto_approve() -> bool {
    AUTO_APPROVE.load(Ordering::Relaxed)
}

/// Turns approving host actions without asking on or off, for this sandbox's next sessions too.
pub fn set_auto_approve(on: bool) {
    AUTO_APPROVE.store(on, Ordering::Relaxed);
    save_auto_approve();
}

/// The sandbox whose record keeps the person's choice, while its session runs.
static REMEMBER: Mutex<Option<(Dirs, String)>> = Mutex::new(None);

/// Keeps what the person chooses for host actions in `name`'s record from now
/// on, and takes up what they chose in its last session. Answers whether host
/// actions are approved without asking now.
pub fn remember_auto_approve(dirs: &Dirs, name: &str) -> bool {
    let saved = kept_auto_approve(dirs, name);
    *REMEMBER.lock().unwrap_or_else(PoisonError::into_inner) = Some((dirs.clone(), name.to_string()));
    if let Some(saved) = saved {
        AUTO_IN_PANE.store(saved.in_pane, Ordering::Relaxed);
        AUTO_APPROVE.store(true, Ordering::Relaxed);
    }
    saved.is_some()
}

/// The session ends: host actions ask first in this process again, and what
/// the person chose stays in the record for the next session.
pub fn end_auto_approve() {
    REMEMBER.lock().unwrap_or_else(PoisonError::into_inner).take();
    AUTO_APPROVE.store(false, Ordering::Relaxed);
}

/// Host actions ask first again in this session, with no way to turn
/// approving back on here (no toggle could be drawn): the record keeps the
/// person's choice for a session that can show one.
pub fn pause_auto_approve() {
    AUTO_APPROVE.store(false, Ordering::Relaxed);
}

fn save_auto_approve() {
    let Some((dirs, name)) = REMEMBER.lock().unwrap_or_else(PoisonError::into_inner).clone() else { return };
    let saved = auto_approve().then(|| crate::state::HostActions { in_pane: auto_in_pane() });
    if let Err(err) = keep_auto_approve(&dirs, &name, saved) {
        crate::log::warn(format!("could not keep the choice for host actions: {err:#}"));
    }
}

/// What `name`'s record keeps for host actions: approved without asking, and how.
fn kept_auto_approve(dirs: &Dirs, name: &str) -> Option<crate::state::HostActions> {
    crate::state::load(dirs, name).ok().flatten().and_then(|s| s.host_actions)
}

fn keep_auto_approve(dirs: &Dirs, name: &str, saved: Option<crate::state::HostActions>) -> anyhow::Result<()> {
    crate::state::update(dirs, name, |state| state.host_actions = saved).map(drop)
}

/// While host actions are approved without asking, whether commands open in a
/// Tern pane instead of the background: chosen by "Allow all in pane", and
/// kept when the toggle turns approving off and on again.
static AUTO_IN_PANE: AtomicBool = AtomicBool::new(false);

/// Whether commands approved without asking open in a Tern pane.
pub fn auto_in_pane() -> bool {
    AUTO_IN_PANE.load(Ordering::Relaxed)
}

/// Approves host actions without asking from now on: commands in a Tern pane
/// (`in_pane`) or in the background.
pub fn approve_all(in_pane: bool) {
    AUTO_IN_PANE.store(in_pane, Ordering::Relaxed);
    set_auto_approve(true);
}

/// What the person answered in the host dialog.
#[derive(Debug, PartialEq)]
pub enum Answer {
    Allow,
    /// Allowed, and the person chose to open it in a Tern pane instead of running in the background.
    AllowInPane,
    Deny,
    /// No dialog could be shown, and why.
    Unavailable(String),
}

/// What the network policy blocked, as the proxy's 403 bodies say it.
#[derive(Debug, Default, PartialEq)]
pub struct Blocks {
    /// Hosts no rule allows, or held for an approval.
    pub hosts: Vec<String>,
    /// Hosts a local deny rule blocks (an earlier refusal).
    pub ruled: Vec<String>,
    /// The organization's policy blocked something; nothing to ask about.
    pub org: bool,
}

/// The blocks a tool's output reports, each host once, plain and lowercase.
pub fn blocks_in(text: &str) -> Blocks {
    fn hosts(text: &str, marker: &str) -> Vec<String> {
        let mut found: Vec<String> = Vec::new();
        for (at, _) in text.match_indices(marker) {
            let rest = &text[at + marker.len()..];
            let end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || ".-:".contains(c))).unwrap_or(rest.len());
            // A sentence ending right after the host ("...for example.com.") keeps its period.
            let host = rest[..end].trim_end_matches(['.', ':']).to_ascii_lowercase();
            if valid_host(&host) && !found.contains(&host) {
                found.push(host);
            }
        }
        found
    }
    let ruled = hosts(text, "Blocked by local rule for ");
    let mut open = Vec::new();
    for host in
        hosts(text, "Approval required for ").into_iter().chain(hosts(text, "Blocked by network policy: domain "))
    {
        if !ruled.contains(&host) && !open.contains(&host) {
            open.push(host);
        }
    }
    Blocks { hosts: open, ruled, org: text.contains("Blocked by org policy") }
}

/// Whether `host` is one plain host, as the policy log writes them: a name
/// with an optional port. No wildcards and no lists, so a request cannot widen
/// what it asks for past what the dialog shows.
pub fn valid_host(host: &str) -> bool {
    let (name, port) = match host.rsplit_once(':') {
        Some((name, port)) => (name, Some(port)),
        None => (host, None),
    };
    let label_ok = |l: &str| {
        !l.is_empty()
            && l.len() <= 63
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    };
    let port_ok = port.is_none_or(|p| !p.is_empty() && p.len() <= 5 && p.parse::<u16>().is_ok_and(|n| n > 0));
    !name.is_empty() && name.len() <= 253 && name.split('.').all(label_ok) && port_ok
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// Whether `id` can name a request's files: a plain name, nothing like a path.
pub fn valid_request_id(id: &str) -> bool {
    valid_id(id)
}

/// The request files in the sandbox's inbox, oldest first; anything else in
/// it is removed. Nothing here follows a link: the agent makes the entries.
pub fn inbox_entries(inbox: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = fs::read_dir(inbox) else { return Vec::new() };
    let mut found: Vec<(SystemTime, String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        // `DirEntry::metadata` does not follow links, unlike `Path::metadata`.
        let meta = entry.metadata().ok();
        match name.strip_suffix(".json").filter(|id| valid_id(id)) {
            Some(id) if meta.as_ref().is_some_and(fs::Metadata::is_file) => {
                let modified = meta.and_then(|m| m.modified().ok()).unwrap_or(SystemTime::UNIX_EPOCH);
                found.push((modified, id.to_string(), path));
            }
            _ => {
                let _ = crate::state::remove_any(&path);
            }
        }
    }
    found.sort();
    found.into_iter().map(|(_, id, path)| (id, path)).collect()
}

/// What a request file holds.
#[derive(Debug, PartialEq)]
pub enum Intake {
    /// The request, as sand reads it: only the fields it knows.
    Request(Value),
    /// It may still be being written.
    NotYet,
    /// It never will read.
    Unreadable,
}

/// Reads the request in `path`, not following a link.
pub fn read_request_file(path: &Path) -> Intake {
    let text = read_plain_file(path).unwrap_or_default();
    match serde_json::from_str::<Request>(&text) {
        Ok(request) => Intake::Request(serde_json::to_value(request).unwrap_or_default()),
        Err(_) => {
            let age = fs::symlink_metadata(path).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
            if age.is_some_and(|age| age < WRITE_GRACE) { Intake::NotYet } else { Intake::Unreadable }
        }
    }
}

/// Removes results nobody read in time.
pub fn expire_results(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let old = entry.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
        if old.is_some_and(|age| age > RESULT_TTL) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

pub fn is_deny(choice: &Choice) -> bool {
    let text = format!("{} {}", choice.id, choice.label).to_ascii_lowercase();
    ["deny", "reject", "block", "decline"].iter().any(|word| text.contains(word))
}

/// The option of an approval that allows it the least: the one that allows
/// it once, else the first that allows it at all.
fn allow_once(options: &[Choice]) -> Option<&Choice> {
    let allows = || options.iter().filter(|c| !is_deny(c));
    allows().find(|c| format!("{} {}", c.id, c.label).to_ascii_lowercase().contains("once")).or_else(|| allows().next())
}

/// The rule id in what `sbx policy check network` prints for a host a local
/// deny rule blocks: `Reason: denied by local rule rule "local:<id>"`.
fn parse_deny_rule(text: &str) -> Option<String> {
    let line = text.lines().find(|l| l.to_ascii_lowercase().contains("denied by local rule"))?;
    let id: String =
        line.split("local:").nth(1)?.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
    valid_id(&id).then_some(id)
}

/// Reads the approvals for `sandbox` from `sbx policy approval ls --json`. The
/// schema is not documented, so this takes any list of objects with an id and
/// a host, and keeps only those that name this sandbox: one that names none
/// cannot be told apart from another sandbox's.
pub fn parse_approvals(json: &str, sandbox: &str) -> Option<Vec<Approval>> {
    fn text<'a>(map: &'a serde_json::Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
        keys.iter().find_map(|k| map.get(*k).and_then(Value::as_str)).filter(|s| !s.is_empty())
    }
    fn collect<'a>(value: &'a Value, out: &mut Vec<&'a serde_json::Map<String, Value>>) {
        match value {
            Value::Array(items) => items.iter().for_each(|item| collect(item, out)),
            Value::Object(map) if map.contains_key("id") || map.contains_key("approval_id") => out.push(map),
            Value::Object(map) => map.values().for_each(|v| collect(v, out)),
            _ => {}
        }
    }
    let parsed: Value = serde_json::from_str(json).ok()?;
    let mut entries = Vec::new();
    collect(&parsed, &mut entries);
    let approvals = entries
        .into_iter()
        .filter(|map| text(map, &["sandbox", "sandbox_name", "sandbox_id", "sandboxName", "vm_name"]) == Some(sandbox))
        .filter_map(|map| {
            let id = text(map, &["id", "approval_id"])?.to_string();
            let host = text(map, &["host", "domain", "resource", "target"])?.to_string();
            let options = map
                .get("options")
                .and_then(Value::as_array)
                .map(|options| {
                    options
                        .iter()
                        .filter_map(|o| match o {
                            Value::String(id) => Some(Choice { id: id.clone(), label: id.clone() }),
                            Value::Object(o) => {
                                let id = text(o, &["id", "option_id", "name"])?.to_string();
                                let label = text(o, &["label", "description", "name"]).unwrap_or(&id).to_string();
                                Some(Choice { id, label })
                            }
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default();
            Some(Approval { id, host, options })
        })
        .collect();
    Some(approvals)
}

/// Writes `value` as JSON through a temporary file, so the mod never reads half of it.
pub fn write_json(path: &Path, value: &impl Serialize) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, serde_json::to_vec(value)?)?;
    fs::rename(&tmp, path)
}

/// Asks the person on the host. `SAND_CONFIRM` replaces the native dialog: a
/// command run with the question as its last argument, exit status 0 allowing.
/// In a Tern pane the question opens in a split under sand's pane, in Tern itself
/// (`SAND_TERN_DIALOG=0` turns that off); elsewhere, or when Tern cannot show
/// it, the system's dialog asks.
pub fn confirm(question: &str) -> Answer {
    if let Some(cmd) = std::env::var_os("SAND_CONFIRM").filter(|c| !c.is_empty()) {
        return run_dialog(Command::new(cmd).arg(question));
    }
    if let Some(answer) = crate::panes::ask_in_tern(question) {
        return answer;
    }
    native_dialog(question)
}

fn run_dialog(cmd: &mut Command) -> Answer {
    match cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).output() {
        // osascript answers "button returned:Allow", or "gave up:true" on its timeout.
        Ok(out) if out.status.success() => {
            let said = String::from_utf8_lossy(&out.stdout);
            if said.contains("gave up:true") { Answer::Deny } else { Answer::Allow }
        }
        Ok(_) => Answer::Deny,
        Err(err) => Answer::Unavailable(format!("{}: {err}", cmd.get_program().to_string_lossy())),
    }
}

#[cfg(target_os = "macos")]
fn native_dialog(question: &str) -> Answer {
    // The question goes in as an argument, never into the script's text.
    run_dialog(Command::new("osascript").args([
        "-e",
        "on run argv",
        "-e",
        "display dialog (item 1 of argv) with title \"sand\" buttons {\"Deny\", \"Allow\"} \
         default button \"Deny\" cancel button \"Deny\" with icon caution giving up after 300",
        "-e",
        "end run",
        question,
    ]))
}

#[cfg(windows)]
fn native_dialog(question: &str) -> Answer {
    // Read from the environment so that nothing in the question is parsed as PowerShell.
    let script = "Add-Type -AssemblyName System.Windows.Forms; \
        $r = [System.Windows.Forms.MessageBox]::Show($env:SAND_QUESTION, 'sand', 'YesNo', 'Warning', 'Button2'); \
        if ($r -eq 'Yes') { exit 0 } else { exit 1 }";
    run_dialog(
        Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .env("SAND_QUESTION", question),
    )
}

#[cfg(not(any(target_os = "macos", windows)))]
fn native_dialog(question: &str) -> Answer {
    if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
        return Answer::Unavailable("there is no graphical session on the host".into());
    }
    let zenity = Command::new("zenity")
        .args(["--question", "--title=sand", "--no-markup", "--default-cancel", "--timeout=300"])
        .args(["--ok-label=Allow", "--cancel-label=Deny"])
        .arg(format!("--text={question}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    match zenity {
        Ok(status) => return if status.success() { Answer::Allow } else { Answer::Deny },
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
            return Answer::Unavailable(format!("zenity: {err}"));
        }
        Err(_) => {}
    }
    match run_dialog(
        Command::new("kdialog")
            .args(["--title", "sand", "--yes-label", "Allow", "--no-label", "Deny", "--warningyesno"])
            .arg(question),
    ) {
        Answer::Unavailable(_) => Answer::Unavailable("neither zenity nor kdialog is installed on the host".into()),
        answer => answer,
    }
}

/// Where sand puts the question it asks in the agent's UI, in the policy directory.
pub const QUESTION_FILE: &str = "question.json";

/// A yes-or-no question asked in the agent's own UI, in the mod's row above
/// the prompt, when sand runs in a terminal other than Tern. The sandbox can
/// write that answer itself, so only questions whose answer gives the agent
/// nothing come here (whether to update to a newer image), never access.
/// The daemon puts it in `question.json`, naming this session, and hands the
/// answer back to this session alone.
#[derive(Clone)]
pub struct Inline(Arc<InlineState>);

struct InlineState {
    link: crate::daemon::client::Handle,
    closed: AtomicBool,
}

impl Inline {
    /// Asks in this session's agent's UI, through the daemon.
    pub fn new(link: crate::daemon::client::Handle) -> Self {
        Self(Arc::new(InlineState { link, closed: AtomicBool::new(false) }))
    }

    /// Asks `question` with buttons that say `yes` and `no` and waits for the
    /// answer: `Some(true)` for yes, `None` when the session ended first.
    pub fn ask(&self, question: &str, yes: &str, no: &str) -> Option<bool> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        if self.0.closed.load(Ordering::Relaxed) {
            return None;
        }
        let stamp = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_millis());
        let id = format!("q{stamp}-{}", NEXT.fetch_add(1, Ordering::Relaxed));
        let answers = self.0.link.ask_inline(&id, question, yes, no);
        let said = loop {
            if self.0.closed.load(Ordering::Relaxed) {
                break None;
            }
            match answers.recv_timeout(Duration::from_millis(250)) {
                Ok(said) => break Some(said),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break None,
            }
        };
        self.0.link.unask(&id);
        said
    }

    /// Stops asking: the session ended.
    pub fn close(&self) {
        self.0.closed.store(true, Ordering::Relaxed);
    }
}

/// What a session's bridge did, for the summary when the session ends.
#[derive(Default)]
pub struct Summary {
    pub allowed: Vec<String>,
    pub mounted: Vec<String>,
}

/// Hands the outcome of request `id` back to the daemon, which writes it for the agent.
type Deliver = Box<dyn Fn(&str, &Outcome) + Send>;

/// Mounts a directory into the running sandbox; answers whether anything changed.
type Mounter = Box<dyn Fn(&Mount) -> anyhow::Result<bool> + Send>;

/// Whether sbx logged a host blocked for the sandbox.
type Seen = Box<dyn Fn(&str) -> anyhow::Result<bool> + Send>;

/// Of the hosts given, those sbx logged blocked for the sandbox lately.
type Lately = Box<dyn Fn(&[String]) -> anyhow::Result<Vec<String>> + Send>;

/// Asks the person on the host whether to allow something.
pub type Confirm = Box<dyn Fn(&str) -> Answer + Send>;

/// Told the approvals sbx has pending for the sandbox, whenever they change.
pub type Watch = Box<dyn Fn(&[Approval]) + Send>;

/// What an outcome answers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Asked {
    /// Network access to a host (empty when the approval was gone).
    Host(String),
    /// A host directory the agent asked to mount, as it wrote it.
    Mount(String),
    /// The hosts a tool's output named, and of those the ones sbx really blocked.
    Blocked { asked: Vec<String>, blocked: Vec<String> },
}

/// Told how an answer given in the session's own UI, or a mount the agent
/// asked for, turned out.
pub type Told = Box<dyn Fn(&Asked, &Outcome) + Send>;

/// What the person chose in a UI the agent cannot reach.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answered {
    /// An option of one of sbx's approvals (approval id, option id).
    Approval(String, String),
    /// A host the policy blocked without an approval, allowed for this sandbox.
    Allow(String),
    /// A host directory to mount (`DIR`, `DIR:ro` or `DIR:rw`), asked for by the person.
    Mount(String),
    /// Hosts a tool's output says the policy blocked, to check with sbx before
    /// they are offered: answered with `Asked::Blocked`.
    Check(Vec<String>),
}

/// How a session that draws its own UI takes part: it asks the questions in
/// place of the host dialog, sees the approvals sbx has pending for the
/// sandbox, and answers them and the hosts it saw blocked, already confirmed
/// by the person in that UI, hearing back how each answer went.
pub struct Hooks {
    pub confirm: Confirm,
    pub pending: Watch,
    pub answers: Receiver<Answered>,
    pub told: Told,
}

/// Answers the requests of one sandbox while its session runs.
pub struct Bridge {
    stop: Arc<AtomicBool>,
    summary: Arc<Mutex<Summary>>,
    inline: Option<Inline>,
    /// The worker's background host commands, stopped when the session ends.
    jobs: Jobs,
}

impl Bridge {
    /// Answers the requests of this session's agent, which the daemon hands it
    /// over `link`. `inline` is the question this session asks in the agent's
    /// UI, closed when it ends. `ask_pending` when no mod offers sbx's
    /// approvals in the agent's UI: sand then asks about each one itself, as it
    /// comes, while this session is the sandbox's primary.
    pub fn start(
        sbx: Sbx,
        dirs: Dirs,
        sandbox: String,
        link: crate::daemon::client::Handle,
        inline: Option<Inline>,
        ask_pending: bool,
    ) -> Self {
        Self::start_full(sbx, dirs, sandbox, link, None, inline, ask_pending)
    }

    /// Like `start`, asking and showing through `hooks` when given; without
    /// them sand asks about sbx's approvals itself when `ask_pending`.
    pub fn start_with(
        sbx: Sbx,
        dirs: Dirs,
        sandbox: String,
        link: crate::daemon::client::Handle,
        hooks: Option<Hooks>,
        ask_pending: bool,
    ) -> Self {
        let ask_pending = ask_pending && hooks.is_none();
        Self::start_full(sbx, dirs, sandbox, link, hooks, None, ask_pending)
    }

    fn start_full(
        sbx: Sbx,
        dirs: Dirs,
        sandbox: String,
        link: crate::daemon::client::Handle,
        hooks: Option<Hooks>,
        inline: Option<Inline>,
        ask_pending: bool,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let summary = Arc::new(Mutex::new(Summary::default()));
        let mounter: Mounter = {
            let (sbx, dirs, sandbox) = (sbx.clone(), dirs.clone(), sandbox.clone());
            Box::new(move |mount| session::mount_in_session(&sbx, &dirs, &sandbox, mount))
        };
        let seen: Seen = {
            let (sbx, sandbox) = (sbx.clone(), sandbox.clone());
            Box::new(move |host| crate::policy::was_blocked(&sbx, &sandbox, host))
        };
        let lately: Lately = {
            let (sbx, sandbox) = (sbx.clone(), sandbox.clone());
            Box::new(move |hosts| crate::policy::blocked_lately(&sbx, &sandbox, hosts, BLOCKED_WITHIN))
        };
        let jobs = Jobs::default();
        let (approvals_tx, approvals) = std::sync::mpsc::channel();
        link.on_pending(move |listed| {
            if let Ok(listed) = serde_json::from_value::<Vec<Approval>>(listed) {
                let _ = approvals_tx.send(listed);
            }
        });
        let requests = link.requests();
        let primary = {
            let link = link.clone();
            Box::new(move || link.primary())
        };
        let deliver: Deliver = Box::new(move |id, outcome| {
            link.outcome(id, serde_json::to_value(outcome).unwrap_or_default());
        });
        let mut worker = Worker {
            sbx,
            seen,
            lately,
            log: dirs.sandbox_dir(&sandbox).join("network-prompts.log"),
            sandbox,
            dirs,
            mounter,
            requests: Some(requests),
            deliver,
            approvals: Some(approvals),
            primary,
            pending: Vec::new(),
            declined: HashMap::new(),
            summary: summary.clone(),
            confirm: Box::new(confirm),
            watch: None,
            answers: None,
            told: None,
            tern: panes::host_tern(),
            own_pane: panes::own_pane(),
            readable: HashSet::new(),
            started: HashSet::new(),
            previews: HashSet::new(),
            floats: HashMap::new(),
            jobs: jobs.clone(),
            waiting: Vec::new(),
            runs: 0,
            auto: &AUTO_APPROVE,
            auto_pane: &AUTO_IN_PANE,
            session: crate::attention::session_id(),
            asker: None,
            ask_pending,
            asked: HashSet::new(),
        };
        if let Some(hooks) = hooks {
            worker.confirm = hooks.confirm;
            worker.watch = Some(hooks.pending);
            worker.answers = Some(hooks.answers);
            worker.told = Some(hooks.told);
        }
        let flag = stop.clone();
        // Not joined: it may be waiting on a dialog nobody answers.
        thread::spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                worker.round(&flag);
                thread::sleep(if worker.waiting.is_empty() { POLL } else { WAIT_POLL });
            }
        });
        Self { stop, summary, inline, jobs }
    }

    /// Stops answering and says what was allowed.
    pub fn finish(self) -> Summary {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(inline) = &self.inline {
            inline.close();
        }
        panes::AutoToggle::end();
        end_auto_approve();
        // Here, not in the worker: it is not joined, and sand may exit before it next looks.
        self.jobs.stop_all();
        std::mem::take(&mut *self.summary.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

struct Worker {
    sbx: Sbx,
    /// Hosts come from text the agent controls (the mod's request, a tool's
    /// output); only one sbx really blocked is offered.
    seen: Seen,
    /// The same, for hosts a tool's output names before they are shown at all.
    lately: Lately,
    dirs: Dirs,
    sandbox: String,
    log: PathBuf,
    /// The requests the daemon hands this session, and where their outcomes go.
    requests: Option<Receiver<(String, Value)>>,
    deliver: Deliver,
    /// sbx's pending approvals for the sandbox, as the daemon lists them.
    approvals: Option<Receiver<Vec<Approval>>>,
    /// Whether this session is the sandbox's primary now.
    primary: Box<dyn Fn() -> bool + Send>,
    pending: Vec<Approval>,
    declined: HashMap<String, Instant>,
    summary: Arc<Mutex<Summary>>,
    confirm: Confirm,
    mounter: Mounter,
    /// Told whenever the pending approvals change.
    watch: Option<Watch>,
    /// Approvals and hosts answered in the session's own UI, and where their outcomes go.
    answers: Option<Receiver<Answered>>,
    told: Option<Told>,
    /// `tern` on the host, when sand runs in a Tern pane, and that pane.
    tern: Option<Tern>,
    own_pane: Option<String>,
    /// Panes the person let the agent read this session: (id, with scrollback).
    readable: HashSet<(u64, bool)>,
    previews: HashSet<u64>,
    /// Panes the agent's commands opened, which later ones may be placed beside.
    started: HashSet<u64>,
    /// Of those, the panes that float, which a later floating command may reuse
    /// once theirs has ended; and how many commands sand ran, to name their files.
    floats: HashMap<u64, Float>,
    /// Host commands running (or finished) directly in the background, keyed by `run-N`.
    jobs: Jobs,
    /// `host_run` requests waiting up to their deadline for completion before returning output.
    waiting: Vec<PendingRun>,
    runs: u64,
    /// Whether host actions are approved without asking: `AUTO_APPROVE`, which the toggle flips.
    /// It is this session's choice, for the requests that name this session (or none):
    /// a request's session is its agent's claim, which any agent in the sandbox can make.
    auto: &'static AtomicBool,
    /// Whether commands approved without asking open in a Tern pane: `AUTO_IN_PANE`.
    auto_pane: &'static AtomicBool,
    /// This session (`attention::session_id`), and the one whose agent filed
    /// the request being answered, when it says. The daemon hands a request
    /// to the session it names; one naming another session reaches this one
    /// only when that session is gone, and is asked about here.
    session: String,
    asker: Option<String>,
    /// No mod offers sbx's approvals in the agent's UI and no hooks show
    /// them: sand asks about each itself, once (`asked` holds their ids),
    /// while this session is the sandbox's primary.
    ask_pending: bool,
    asked: HashSet<String>,
}

/// Exit status of a background host command.
#[derive(Clone, Debug)]
struct ExitInfo {
    code: Option<i32>,
    success: bool,
}

impl ExitInfo {
    fn summary(&self) -> String {
        match self.code {
            Some(code) => format!("exited with status {code}"),
            None if self.success => "exited".into(),
            None => "terminated by signal".into(),
        }
    }
}

/// A host command running (or finished) in the background without a pane.
#[derive(Clone)]
struct BackgroundJob {
    command: String,
    dir: String,
    output: PathBuf,
    status: Arc<Mutex<Option<ExitInfo>>>,
    /// Its process id; on Unix also its process group's, which holds what it started.
    pid: u32,
}

/// The most of a background command's output read at once: a long-running
/// command's log is not read whole to show its end.
const MAX_RUN_READ: u64 = 4 << 20;

impl BackgroundJob {
    fn exit(&self) -> Option<ExitInfo> {
        self.status.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// The end of its output, at most `MAX_RUN_READ` bytes from the first whole
    /// line; and whether earlier output was left out.
    fn read_tail(&self) -> (String, bool) {
        let Ok(mut file) = fs::File::open(&self.output) else { return (String::new(), false) };
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        let start = len.saturating_sub(MAX_RUN_READ);
        if start > 0 && file.seek(SeekFrom::Start(start)).is_err() {
            return (String::new(), false);
        }
        let mut bytes = Vec::new();
        let _ = file.take(MAX_RUN_READ).read_to_end(&mut bytes);
        let mut text = String::from_utf8_lossy(&bytes).into_owned();
        if start > 0
            && let Some(newline) = text.find('\n')
        {
            text.drain(..=newline);
        }
        (text, start > 0)
    }

    /// Stops the command and what it started: asks them to end, or with
    /// `force` ends them at once (on Windows always at once).
    fn stop(&self, force: bool) {
        // Its own process group (`process_group(0)`), even once the shell has
        // ended: what it left running in the background is still in it.
        #[cfg(unix)]
        let _ = Command::new("kill")
            .args(["-s", if force { "KILL" } else { "TERM" }, "--", &format!("-{}", self.pid)])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        // Its process tree, only while cmd runs: once it has ended, its id may name another process.
        #[cfg(windows)]
        if self.exit().is_none() {
            let _ = force;
            let _ = Command::new("taskkill")
                .args(["/T", "/F", "/PID", &self.pid.to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }

    /// Stops it, and waits until it has ended: a moment after asking, then
    /// a moment after ending it at once. Whether it has.
    fn stop_and_wait(&self, asked: Duration) -> bool {
        for (force, within) in [(false, asked), (true, Duration::from_secs(1))] {
            self.stop(force);
            let deadline = Instant::now() + within;
            while self.exit().is_none() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            if self.exit().is_some() {
                return true;
            }
        }
        false
    }
}

/// The background host commands of a session, keyed by `run-N`: shared with
/// the `Bridge`, which stops them when the session ends.
#[derive(Clone, Default)]
struct Jobs(Arc<Mutex<HashMap<String, BackgroundJob>>>);

impl Jobs {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, BackgroundJob>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn get(&self, id: &str) -> Option<BackgroundJob> {
        self.lock().get(id).cloned()
    }

    fn insert(&self, id: String, job: BackgroundJob) {
        self.lock().insert(id, job);
    }

    /// Stops every command, and removes their output.
    fn stop_all(&self) {
        let jobs: Vec<BackgroundJob> = self.lock().drain().map(|(_, job)| job).collect();
        for job in &jobs {
            job.stop(false);
        }
        // A moment for them to end, then they are ended at once: on Windows a
        // file still open cannot be removed.
        for force in [false, true] {
            if force {
                for job in jobs.iter().filter(|job| job.exit().is_none()) {
                    job.stop(true);
                }
            }
            let deadline = Instant::now() + Duration::from_secs(1);
            while jobs.iter().any(|job| job.exit().is_none()) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
        }
        for job in &jobs {
            let _ = fs::remove_file(&job.output);
        }
    }
}

/// A `host_run` request waiting up to `deadline` for completion before
/// returning its output.
struct PendingRun {
    /// Request file id (writes `results/<id>.json`).
    id: String,
    request: Request,
    deadline: Instant,
    kind: PendingKind,
}

enum PendingKind {
    Background {
        run_id: String,
    },
    Pane {
        block: u64,
        command: String,
        dir: String,
        done: PathBuf,
        size: String,
        placed: String,
        reused: bool,
        whose: String,
    },
}

enum RunOutcome {
    Immediate(Outcome),
    /// Boxed: a waiting run holds its whole request.
    Pending(Box<PendingRun>),
}

/// A floating pane an agent's command opened.
struct Float {
    /// The pane it floats over.
    over: String,
    /// The file its script writes once the command has ended, in sand's own
    /// directory for the sandbox, which the sandbox cannot reach: an agent
    /// cannot make a busy pane look idle.
    done: PathBuf,
    /// When its last command ran, among sand's: the latest idle one is reused.
    run: u64,
}

impl Worker {
    fn round(&mut self, stop: &AtomicBool) {
        self.take_approvals();
        if self.ask_pending && (self.primary)() {
            self.ask_new_approvals();
        }
        let answered: Vec<Answered> = self.answers.as_ref().map(|rx| rx.try_iter().collect()).unwrap_or_default();
        for answer in answered {
            let (asked, outcome, request) = match answer {
                Answered::Approval(id, option) => {
                    let host = self.pending.iter().find(|a| a.id == id).map(|a| a.host.clone()).unwrap_or_default();
                    let outcome = self.answer_approval(&id, Some(&option), true);
                    let request = Request {
                        kind: Some("approval".into()),
                        host: host.clone(),
                        approval: Some(id),
                        option: Some(option),
                        ..Request::default()
                    };
                    (Asked::Host(host), outcome, request)
                }
                Answered::Allow(host) => {
                    let outcome = self.answer_allow(&host, true);
                    let request = Request { host: host.clone(), ..Request::default() };
                    (Asked::Host(host), outcome, request)
                }
                Answered::Mount(path) => {
                    let outcome = self.answer_mount(&path, None, None, true);
                    let request =
                        Request { kind: Some("mount".into()), path: Some(path.clone()), ..Request::default() };
                    (Asked::Mount(path), outcome, request)
                }
                // Only a look at the log: nothing to record.
                Answered::Check(hosts) => {
                    let blocked = self.check_blocked(&hosts);
                    if let Some(told) = &self.told {
                        told(&Asked::Blocked { asked: hosts, blocked }, &Outcome::done("checked".into()));
                    }
                    continue;
                }
            };
            self.record(&request, &outcome);
            if let Some(told) = &self.told {
                told(&asked, &outcome);
            }
        }
        self.poll_waiting();
        let handed: Vec<(String, Value)> =
            self.requests.as_ref().map(|rx| rx.try_iter().take(PER_ROUND).collect()).unwrap_or_default();
        for (id, request) in handed {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            self.take(&id, request);
        }
        self.poll_waiting();
    }

    /// The approvals the daemon listed since the last round.
    fn take_approvals(&mut self) {
        let Some(latest) = self.approvals.as_ref().and_then(|rx| rx.try_iter().last()) else { return };
        if latest == self.pending {
            return;
        }
        if let Some(watch) = &self.watch {
            watch(&latest);
        }
        self.pending = latest;
    }

    /// Lists sbx's pending approvals for the sandbox again, right before one
    /// is answered: its host and options come from sbx, never from the request
    /// or a list that may be a moment old.
    fn refresh_pending(&mut self) {
        let listed = self.sbx.capture(args!["policy", "approval", "ls", "--json"]).ok().flatten();
        if let Some(approvals) = listed.and_then(|json| parse_approvals(&json, &self.sandbox)) {
            if approvals != self.pending
                && let Some(watch) = &self.watch
            {
                watch(&approvals);
            }
            self.pending = approvals;
        }
    }

    /// Asks about each approval sbx published for the sandbox that nothing
    /// else offers, with the option that allows it once (else the first that
    /// allows): the agent's UI has no mod to offer it in, so without this the
    /// request would wait unseen. One declined, or that cannot be asked, stays
    /// pending in sbx.
    fn ask_new_approvals(&mut self) {
        if !self.ask_pending {
            return;
        }
        let fresh: Vec<Approval> = self.pending.iter().filter(|a| !self.asked.contains(&a.id)).cloned().collect();
        for approval in fresh {
            self.asked.insert(approval.id.clone());
            let Some(choice) = allow_once(&approval.options).cloned() else { continue };
            let outcome = self.answer_approval(&approval.id, Some(&choice.id), false);
            let request = Request {
                kind: Some("approval".into()),
                host: approval.host.clone(),
                approval: Some(approval.id.clone()),
                option: Some(choice.id.clone()),
                ..Request::default()
            };
            self.record(&request, &outcome);
        }
    }

    /// Answers request `id`, which the daemon read for this session, and hands
    /// the outcome back; a `host_run` that waits for its command hands it later.
    fn take(&mut self, id: &str, request: Value) {
        let Ok(request) = serde_json::from_value::<Request>(request) else {
            (self.deliver)(id, &Outcome::failed("sand could not read the request".into()));
            return;
        };
        self.asker = request.session.clone().filter(|s| crate::attention::valid_session(s));
        let outcome = self.take_request(id, request);
        self.asker = None;
        if let Some(outcome) = outcome {
            (self.deliver)(id, &outcome);
        }
    }

    fn take_request(&mut self, id: &str, request: Request) -> Option<Outcome> {
        // The daemon passes these on itself; one here has nowhere to go.
        if matches!(request.kind.as_deref(), Some("status" | "answer")) {
            return Some(Outcome::failed("not a request for a session".into()));
        }
        if request.kind.as_deref() == Some("host_run") {
            return match self.answer_host_run(id, &request) {
                RunOutcome::Immediate(outcome) => {
                    self.record(&request, &outcome);
                    Some(outcome)
                }
                RunOutcome::Pending(pending) => {
                    self.waiting.push(*pending);
                    None
                }
            };
        }
        let outcome = self.answer(&request);
        // A check asks nothing of the person and changes nothing.
        if request.kind.as_deref() != Some("blocked") {
            self.record(&request, &outcome);
        }
        // No mod reads the result back in a session sand draws: it tells the agent, when it is this one's.
        let ours = self.asker.as_ref().is_none_or(|s| *s == self.session);
        if let Some(told) = self.told.as_ref().filter(|_| ours && request.kind.as_deref() == Some("mount")) {
            told(&Asked::Mount(request.path.clone().unwrap_or_default()), &outcome);
        }
        Some(outcome)
    }

    fn answer(&mut self, request: &Request) -> Outcome {
        match request.kind.as_deref() {
            Some("mount") => {
                let path = request.path.as_deref().unwrap_or_default();
                return self.answer_mount(path, request.mode.as_deref(), request.reason.as_deref(), false);
            }
            Some("tern_ls") => return self.answer_tern_ls(),
            Some("browser") => return self.browser(request.browser.as_ref()),
            Some("host_capture") => {
                let target = request.id.as_deref().or(request.block.as_deref()).unwrap_or_default();
                return self.answer_host_capture(target, request);
            }
            Some("host_stop") => return self.answer_host_stop(request.id.as_deref().unwrap_or_default().trim()),
            Some("blocked") => {
                let confirmed = self.check_blocked(request.hosts.as_deref().unwrap_or_default());
                let text = serde_json::to_string(&confirmed).unwrap_or_else(|_| "[]".into());
                return Outcome::read(format!("{} of the hosts were blocked", confirmed.len()), text);
            }
            _ => {}
        }
        match &request.approval {
            Some(approval) => self.answer_approval(approval, request.option.as_deref(), false),
            None => self.answer_allow(&request.host, false),
        }
    }

    /// Mounts `path`; `confirmed` when the person asked for it in a UI the
    /// agent cannot reach (`/mount`), which needs no second question.
    fn answer_mount(&mut self, path: &str, mode: Option<&str>, reason: Option<&str>, confirmed: bool) -> Outcome {
        // `DIR:ro` / `DIR:rw`, as on sand's command line, wins over `mode`.
        let path = path.trim();
        let (raw, suffix) = mounts::split_mode(path);
        let mode = match (raw.len() < path.len(), mode) {
            (true, _) => suffix,
            (false, Some("ro")) => Mode::Ro,
            (false, Some("rw") | None) => Mode::Rw,
            (false, Some(other)) => return Outcome::failed(format!("'{other}' is not a mount mode (ro or rw)")),
        };
        let path = raw;
        if path.trim().is_empty() || path.chars().any(char::is_control) {
            return Outcome::failed("that is not a directory path".into());
        }
        // Relative paths are taken from the primary workspace, as `sand mount` takes them from where it runs.
        let state = crate::state::load(&self.dirs, &self.sandbox).ok().flatten();
        let cwd = state.as_ref().and_then(|s| s.mounts.primary.as_ref()).map(|m| m.path.clone());
        let cwd = cwd.unwrap_or_else(|| self.dirs.home.clone());
        let mount = match Mount::parse(&format!("{path}:{mode}"), &cwd, &self.dirs.home) {
            Ok(mount) if mount.path.is_dir() => mount,
            Ok(mount) => return Outcome::failed(format!("{} is not a directory", mount.path.display())),
            Err(err) => return Outcome::failed(format!("{err:#}")),
        };
        let shown = mount.path.display().to_string();
        if mounts::exposes(&mount.path, &self.dirs.sandboxes_dir()) {
            return Outcome::failed(format!(
                "{shown} holds sand's data for every sandbox; it is never mounted on request"
            ));
        }
        // Below a read-write mount the agent can swap the directory for a link
        // while the dialog is open, and have another one mounted than was shown.
        // It sees what is there already; only the person can ask for it (`/mount`).
        let writable = state.iter().flat_map(|s| {
            let user = s.mounts.all().filter(|m| m.mode == Mode::Rw).map(|m| m.path.clone());
            let own = s.internal_mounts.iter().filter(|m| m.mode == Mode::Rw).map(|m| PathBuf::from(&m.host));
            user.chain(own).collect::<Vec<_>>()
        });
        if !confirmed && let Some(within) = writable.into_iter().find(|w| mount.path.starts_with(w) && mount.path != *w)
        {
            return Outcome::failed(format!(
                "{shown} is inside {}, which the sandbox can already change; sand does not mount it on the agent's request",
                within.display()
            ));
        }
        let key = format!("mount:{shown}");
        if !confirmed && self.declined.get(&key).is_some_and(|at| at.elapsed() < DECLINE_COOLDOWN) {
            return Outcome::done(format!("mounting {shown}: declined on the host a moment ago"));
        }
        let access = match mode {
            Mode::Ro => "read-only".to_string(),
            Mode::Rw => "READ-WRITE: the agent can change and delete files in it".to_string(),
        };
        let mut question =
            format!("Sandbox '{}' asks to mount a directory of this computer:\n\n{shown}\n\n{access}", self.sandbox);
        if let Some(reason) = reason.map(one_line).filter(|r| !r.is_empty()) {
            question.push_str(&format!("\n\nThe agent says: \u{201c}{reason}\u{201d}"));
        }
        question.push_str("\n\nMount it?");
        match if confirmed { Answer::Allow } else { self.ask(&question, false) } {
            Answer::Allow | Answer::AllowInPane => {}
            Answer::Deny => {
                self.declined.insert(key, Instant::now());
                return Outcome::done(format!("mounting {shown}: declined on the host"));
            }
            Answer::Unavailable(why) => {
                return Outcome::failed(format!(
                    "sand could not ask on the host ({why}); to mount it, run on the host: `sand mount --name {} {}`",
                    crate::sbx::shell_quote(&self.sandbox),
                    crate::sbx::shell_quote(&format!("{shown}:{mode}"))
                ));
            }
        }
        // Still the directory the question named, not a link put there since.
        if dunce::canonicalize(&mount.path).ok().as_deref() != Some(mount.path.as_path()) {
            return Outcome::failed(format!("{shown} changed while sand was asking; it was not mounted"));
        }
        let target = container_path(&shown);
        match (self.mounter)(&mount) {
            Ok(true) => {
                self.summary.lock().unwrap_or_else(PoisonError::into_inner).mounted.push(mount.to_string());
                Outcome::allowed(format!("mounted {shown} ({}) at {target}", mount.mode))
            }
            Ok(false) => Outcome::done(format!("{shown} is already mounted ({}) at {target}", mount.mode)),
            Err(err) => Outcome::failed(format!("mounting {shown} failed: {err:#}")),
        }
    }

    /// The window's panes, as `tern ls` lists them: names only, not asked about.
    fn answer_tern_ls(&mut self) -> Outcome {
        let Some(tern) = &self.tern else { return not_in_tern() };
        match tern(&["ls", "--json"]) {
            Ok(json) => match panes::parse_window(&json) {
                Some(found) => Outcome::read(
                    format!("{} panes", found.panes.len()),
                    panes::listing(&found, self.own_pane.as_deref(), &self.started),
                ),
                None => Outcome::failed("sand could not read what `tern ls` listed".into()),
            },
            Err(err) => Outcome::failed(format!("tern ls failed: {err}")),
        }
    }

    /// Polls any `host_run` requests waiting for their command to finish (or hit
    /// their bounded wait deadline) and writes their results when ready.
    fn poll_waiting(&mut self) {
        if self.waiting.is_empty() {
            return;
        }
        let now = Instant::now();
        let pending = std::mem::take(&mut self.waiting);
        let mut still = Vec::new();
        for item in pending {
            let ready = match &item.kind {
                PendingKind::Background { run_id } => {
                    let exit = self.jobs.get(run_id).and_then(|j| j.exit());
                    if exit.is_some() || now >= item.deadline {
                        Some(self.format_background_run(run_id, exit))
                    } else {
                        None
                    }
                }
                PendingKind::Pane { block, command, dir, done, size, placed, reused, whose } => {
                    let finished = done.is_file();
                    if finished || now >= item.deadline {
                        let exit_code = finished
                            .then(|| fs::read_to_string(done).ok().and_then(|s| s.trim().parse::<i32>().ok()))
                            .flatten();
                        Some(self.format_pane_run(
                            *block, command, dir, size, placed, *reused, whose, finished, exit_code, true,
                        ))
                    } else {
                        None
                    }
                }
            };
            if let Some(outcome) = ready {
                self.record(&item.request, &outcome);
                (self.deliver)(&item.id, &outcome);
            } else {
                still.push(item);
            }
        }
        self.waiting = still;
    }

    /// Runs a command on the host, outside the sandbox, once the person allows it.
    /// By default it runs directly in the background on the host; on Tern the
    /// permission prompt also offers "Run in pane", which opens a split/float pane
    /// with the user's login shell left open after the command ends.
    fn answer_host_run(&mut self, req_id: &str, request: &Request) -> RunOutcome {
        let command = request.command.as_deref().unwrap_or_default().trim();
        let (dir, reason) = (request.path.as_deref(), request.reason.as_deref());
        if let Err(why) = runnable(command) {
            return RunOutcome::Immediate(Outcome::failed(format!("sand does not run that command: {why}")));
        }
        let wait = request.wait.unwrap_or(DEFAULT_RUN_WAIT).min(MAX_RUN_WAIT);
        let given = |v: &Option<String>| v.as_deref().map(str::trim).filter(|v| !v.is_empty()).map(str::to_string);
        // Optional Tern pane placement hints (used only if the person chooses "Run in pane").
        let direction = match given(&request.layout).as_deref() {
            None | Some("down") => Some("down".to_string()),
            Some("float") => None,
            Some("right") => Some("right".to_string()),
            Some(other) => {
                return RunOutcome::Immediate(Outcome::failed(format!(
                    "'{}' is not a pane layout (float, right or down)",
                    one_line(other)
                )));
            }
        };
        let corner = match (given(&request.corner), &direction) {
            (None, _) => None,
            (Some(_), Some(_)) => {
                return RunOutcome::Immediate(Outcome::failed("only a floating pane has a corner".into()));
            }
            (Some(c), None) if ["tl", "tr", "bl", "br"].contains(&c.as_str()) => Some(c),
            (Some(c), None) => {
                return RunOutcome::Immediate(Outcome::failed(format!(
                    "'{}' is not a corner (tl, tr, bl or br)",
                    one_line(&c)
                )));
            }
        };
        // Only sand's pane or one the agent's own commands opened: the user's other panes are left alone.
        // The pane of the session whose agent asks: a command run in a pane opens beside it.
        let asker_pane = self.asker_pane();
        let target = if let Some(own) = asker_pane.clone() {
            match given(&request.beside) {
                None => Some(own),
                Some(b) if b == own => Some(own),
                Some(b) => match b.parse::<u64>() {
                    Ok(id) if self.started.contains(&id) => Some(b),
                    _ => {
                        return RunOutcome::Immediate(Outcome::failed(format!(
                            "'{}' is not a pane sand can place a command beside: give sand's own, the default, \
                             or one an earlier host_run opened",
                            one_line(&b)
                        )));
                    }
                },
            }
        } else {
            None
        };
        // Relative directories are taken from the primary workspace, as mounts are.
        let state = crate::state::load(&self.dirs, &self.sandbox).ok().flatten();
        let workspace = state.as_ref().and_then(|s| s.mounts.primary.as_ref()).map(|m| m.path.clone());
        let base = workspace.unwrap_or_else(|| self.dirs.home.clone());
        let dir = match dir.map(str::trim).filter(|d| !d.is_empty()) {
            None => base,
            Some(d) if d.chars().any(char::is_control) => {
                return RunOutcome::Immediate(Outcome::failed("that is not a directory path".into()));
            }
            Some("~") => self.dirs.home.clone(),
            Some(d) => match d.strip_prefix("~/") {
                Some(rest) => self.dirs.home.join(rest),
                None => base.join(d),
            },
        };
        let Some(dir) = dunce::canonicalize(&dir).ok().filter(|d| d.is_dir()) else {
            return RunOutcome::Immediate(Outcome::failed(format!("{} is not a directory", dir.display())));
        };
        let shown = dir.display().to_string();
        let key = format!("run:{shown}:{command}");
        if self.auto_here() {
            let in_pane = self.auto_pane.load(Ordering::Relaxed) && self.tern.is_some();
            return match (asker_pane, target) {
                (Some(own), Some(target)) if in_pane => {
                    self.start_pane_run(req_id, request, command, &shown, direction, corner, own, target, wait)
                }
                _ => self.start_background_run(req_id, request, command, &dir, &shown, wait),
            };
        }
        if self.declined.get(&key).is_some_and(|at| at.elapsed() < DECLINE_COOLDOWN) {
            return RunOutcome::Immediate(Outcome::done(format!(
                "running `{command}`: declined on the host a moment ago"
            )));
        }
        let place = if self.tern.is_some() && asker_pane.is_some() {
            "in the background (or choose Run in pane to open a Tern pane)"
        } else {
            "in the background"
        };
        let mut question = format!(
            "Sandbox '{}' asks to run a command on this computer, outside the sandbox:\n\n$ {command}\n\n\
             in {shown}, {place}; the agent can read its output.",
            self.sandbox
        );
        if let Some(reason) = reason.map(one_line).filter(|r| !r.is_empty()) {
            question.push_str(&format!("\n\nThe agent says: \u{201c}{reason}\u{201d}"));
        }
        question.push_str("\n\nRun it?");
        match self.ask(&question, true) {
            Answer::Allow => self.start_background_run(req_id, request, command, &dir, &shown, wait),
            Answer::AllowInPane => {
                if let (Some(_), Some(own), Some(target)) = (&self.tern, asker_pane, target) {
                    self.start_pane_run(req_id, request, command, &shown, direction, corner, own, target, wait)
                } else {
                    self.start_background_run(req_id, request, command, &dir, &shown, wait)
                }
            }
            Answer::Deny => {
                self.declined.insert(key, Instant::now());
                RunOutcome::Immediate(Outcome::done(format!("running `{command}`: declined on the host")))
            }
            Answer::Unavailable(why) => RunOutcome::Immediate(Outcome::failed(format!(
                "sand could not ask on the host ({why}); nothing was run"
            ))),
        }
    }

    /// Starts a command directly on the host in the background (no terminal pane),
    /// capturing combined stdout and stderr to a file readable by `host_capture`.
    fn start_background_run(
        &mut self,
        req_id: &str,
        request: &Request,
        command: &str,
        dir: &Path,
        shown: &str,
        wait: u64,
    ) -> RunOutcome {
        let runs = self.dirs.sandbox_dir(&self.sandbox).join("runs");
        if let Err(err) = fs::create_dir_all(&runs) {
            return RunOutcome::Immediate(Outcome::failed(format!("sand could not prepare run directory: {err}")));
        }
        self.runs += 1;
        let run_id = format!("run-{}", self.runs);
        let output = runs.join(format!("{}-{}.out", std::process::id(), self.runs));
        let out = match fs::File::create(&output) {
            Ok(f) => f,
            Err(err) => {
                return RunOutcome::Immediate(Outcome::failed(format!("sand could not create output file: {err}")));
            }
        };
        let err = match out.try_clone() {
            Ok(f) => f,
            Err(err) => {
                return RunOutcome::Immediate(Outcome::failed(format!("sand could not clone output file: {err}")));
            }
        };
        #[cfg(unix)]
        let mut cmd = {
            use std::os::unix::process::CommandExt;
            let shell = std::env::var("SHELL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/sh".into());
            let mut c = Command::new(shell);
            c.args(["-lc", command]);
            // A process group of its own, which `BackgroundJob::stop` ends whole.
            c.process_group(0);
            c
        };
        // As typed at cmd's prompt: quoted as other programs' arguments are, its
        // quotes would reach cmd as `\"`. With /S cmd takes off only the outer pair.
        #[cfg(windows)]
        let mut cmd = {
            use std::os::windows::process::CommandExt;
            let mut c = Command::new("cmd");
            c.args(["/S", "/C"]).raw_arg(format!("\"{command}\""));
            c
        };
        let mut child =
            match cmd.current_dir(dir).stdin(Stdio::null()).stdout(Stdio::from(out)).stderr(Stdio::from(err)).spawn() {
                Ok(child) => child,
                Err(err) => {
                    return RunOutcome::Immediate(Outcome::failed(format!(
                        "could not start command on the host: {err}"
                    )));
                }
            };
        let pid = child.id();
        let status: Arc<Mutex<Option<ExitInfo>>> = Arc::new(Mutex::new(None));
        let done = status.clone();
        thread::spawn(move || {
            let info = match child.wait() {
                Ok(s) => ExitInfo { code: s.code(), success: s.success() },
                Err(_) => ExitInfo { code: None, success: false },
            };
            *done.lock().unwrap_or_else(PoisonError::into_inner) = Some(info);
        });
        self.jobs.insert(
            run_id.clone(),
            BackgroundJob { command: command.to_string(), dir: shown.to_string(), output, status, pid },
        );
        if wait == 0 {
            return RunOutcome::Immediate(self.format_background_run(&run_id, None));
        }
        RunOutcome::Pending(Box::new(PendingRun {
            id: req_id.to_string(),
            request: request.clone(),
            deadline: Instant::now() + Duration::from_secs(wait),
            kind: PendingKind::Background { run_id },
        }))
    }

    fn format_background_run(&self, run_id: &str, exit: Option<ExitInfo>) -> Outcome {
        let Some(job) = self.jobs.get(run_id) else {
            return Outcome::failed(format!("no host command '{run_id}' is known in this session"));
        };
        let (raw, _) = job.read_tail();
        let (picked, which) = panes::window(&raw, Some(panes::DEFAULT_CAPTURE_LINES), 0);
        let (shown, cut) = panes::tail(&picked, panes::MAX_CAPTURE);
        let mut extra = String::new();
        if let Some(which) = which {
            extra.push_str(&format!("\n{which}"));
        }
        if cut {
            extra.push_str(&format!("\n[truncated to last {} KiB]", panes::MAX_CAPTURE / 1024));
        }
        match exit {
            Some(info) => {
                let status = info.summary();
                let msg = format!("ran `{}` ({run_id}, {status})", job.command);
                if shown.is_empty() {
                    Outcome::read(
                        msg,
                        format!(
                            "Ran `{}` in {} on the user's computer (id \"{run_id}\"), {status} (no output).",
                            job.command, job.dir
                        ),
                    )
                } else {
                    let more = if !extra.is_empty() {
                        format!(" Read earlier lines with host_capture and id \"{run_id}\".")
                    } else {
                        String::new()
                    };
                    Outcome::read(
                        msg,
                        format!(
                            "Ran `{}` in {} on the user's computer (id \"{run_id}\"), {status}.{more}{extra}\n{shown}",
                            job.command, job.dir
                        ),
                    )
                }
            }
            None => {
                let msg = format!("started `{}` in the background ({run_id})", job.command);
                let header = format!(
                    "Started `{}` in {} in the background on the user's computer (id \"{run_id}\"). \
                     It is still running; read its output with host_capture and id \"{run_id}\".",
                    job.command, job.dir
                );
                if shown.is_empty() {
                    Outcome::read(msg, header)
                } else {
                    Outcome::read(msg, format!("{header}{extra}\n{shown}"))
                }
            }
        }
    }

    /// Starts a command in a Tern pane (split or floating) when the person chose
    /// "Run in pane" on Tern's prompt.
    #[allow(clippy::too_many_arguments)]
    fn start_pane_run(
        &mut self,
        req_id: &str,
        request: &Request,
        command: &str,
        shown: &str,
        direction: Option<String>,
        corner: Option<String>,
        own: String,
        target: String,
        wait: u64,
    ) -> RunOutcome {
        let whose = if target == own { "sand's".to_string() } else { format!("pane {target}") };
        let placed = match &direction {
            None => format!("floating over {whose}"),
            Some(d) if d == "right" => format!("split to the right of {whose}"),
            Some(_) => format!("split below {whose}"),
        };
        // A float an earlier command opened over the same pane, once that command
        // has ended, takes this one rather than a new float piling up over it.
        let reuse = if direction.is_none() { self.idle_float(&target, corner.as_deref()) } else { None };
        // The user's login shell, so that what they run in their own panes (docker, podman, …) is found.
        let shell = std::env::var("SHELL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/sh".into());
        let q = |p: &Path| crate::sbx::shell_quote(&p.display().to_string());
        // Where the pane's script records its exit code once the command has ended.
        let runs = self.dirs.sandbox_dir(&self.sandbox).join("runs");
        self.runs += 1;
        let done = runs.join(format!("{}-{}.done", std::process::id(), self.runs));
        let marked = fs::create_dir_all(&runs).is_ok();
        if let Some(id) = reuse {
            return self.run_in_float(req_id, request, id, command, shown, &done, &own, &whose, wait);
        }
        let Some(tern) = &self.tern else { return RunOutcome::Immediate(not_in_tern()) };
        let side = direction.as_deref().unwrap_or("right");
        // The command runs in an interactive login shell, as if the user typed it:
        // their rc files' personal aliases and functions work, and
        // with job control the shell takes the terminal back after each command.
        // An interactive login shell after the command, always, on a line of its own so that
        // nothing in the command (a comment, a `;`) can keep it from starting: a
        // command that ends at once still leaves the user a shell to look into what
        // it did. The pane closes when the user exits that shell.
        // Ctrl+C reaches the whole foreground process group, this shell with the
        // command: without a trap the shell dies with it, the login shell never
        // starts and the pane closes. A handler (not an ignore, which the command
        // would inherit) lets the command be interrupted as usual and the script go on.
        let mark = if marked {
            format!("__sand_rc=$?\nprintf '%s\\n' \"$__sand_rc\" > {}\n", q(&done))
        } else {
            String::new()
        };
        let script = format!("trap true INT\n{command}\n{mark}exec {} -il", crate::sbx::shell_quote(&shell));
        let args = ["split", &target, side, "--json", "--cwd", shown, "--", &shell, "-ilc", &script];
        let split = tern(&args);
        let block = match split {
            Ok(json) => serde_json::from_str::<Value>(&json).ok().and_then(|v| v["block"].as_u64()),
            Err(err) => return RunOutcome::Immediate(Outcome::failed(format!("tern split failed: {err}"))),
        };
        let Some(block) = block else {
            return RunOutcome::Immediate(Outcome::failed("sand could not read which pane Tern opened".into()));
        };
        // Tern opens new panes as splits; floating takes none of the pane beside it.
        // Either way the keys are left where they were.
        if direction.is_none() {
            let id = block.to_string();
            let mut pip = vec!["pip", &id, "--over", &target];
            if let Some(corner) = &corner {
                pip.extend(["--corner", corner]);
            }
            let _ = tern(&pip);
            if marked {
                self.floats.insert(block, Float { over: target.clone(), done: done.clone(), run: self.runs });
            }
        }
        let _ = tern(&["focus", &own]);
        // The person let it run there: reading what it prints needs no second question.
        self.readable.insert((block, true));
        self.started.insert(block);
        // Its size, for the agent to plan the next pane by.
        let size = tern(&["ls", "--json"])
            .ok()
            .and_then(|json| panes::parse_ls(&json))
            .and_then(|found| found.into_iter().find(|p| p.id == block)?.size)
            .map(|(cols, rows)| format!(" ({cols}×{rows})"))
            .unwrap_or_default();
        if wait == 0 || !marked {
            return RunOutcome::Immediate(
                self.format_pane_run(block, command, shown, &size, &placed, false, &whose, false, None, false),
            );
        }
        RunOutcome::Pending(Box::new(PendingRun {
            id: req_id.to_string(),
            request: request.clone(),
            deadline: Instant::now() + Duration::from_secs(wait),
            kind: PendingKind::Pane {
                block,
                command: command.to_string(),
                dir: shown.to_string(),
                done,
                size,
                placed,
                reused: false,
                whose,
            },
        }))
    }

    #[allow(clippy::too_many_arguments)]
    fn format_pane_run(
        &self,
        block: u64,
        command: &str,
        dir: &str,
        size: &str,
        placed: &str,
        reused: bool,
        whose: &str,
        finished: bool,
        exit_code: Option<i32>,
        capture: bool,
    ) -> Outcome {
        let (shown, extra) = if capture {
            let raw = self
                .tern
                .as_ref()
                .and_then(|tern| tern(&["capture", &block.to_string(), "--scrollback"]).ok())
                .unwrap_or_default();
            let (picked, which) = panes::window(&raw, Some(panes::DEFAULT_CAPTURE_LINES), 0);
            let (tail, cut) = panes::tail(&picked, panes::MAX_CAPTURE);
            let mut extra = String::new();
            if let Some(which) = which {
                extra.push_str(&format!("\n{which}"));
            }
            if cut {
                extra.push_str(&format!("\n[truncated to last {} KiB]", panes::MAX_CAPTURE / 1024));
            }
            (tail.to_string(), extra)
        } else {
            (String::new(), String::new())
        };
        let status_note = if finished {
            match exit_code {
                Some(code) => format!("exited with status {code}"),
                None => "finished".into(),
            }
        } else {
            "still running".into()
        };
        let msg = if finished {
            format!("ran `{command}` in pane {block} ({status_note})")
        } else {
            format!("started `{command}` in pane {block}")
        };
        let header = if reused {
            let state = if finished {
                format!(
                    "It {status_note}. Read more output with host_capture and id \"{block}\" (scrollback true; the earlier command's output is above)."
                )
            } else {
                format!(
                    "It keeps running there; read its output with host_capture and id \"{block}\" (scrollback true for all of it; the earlier command's output is above)."
                )
            };
            format!(
                "Started `{command}` in {dir}, in Tern pane {block} floating over {whose}, on the user's computer: \
                 the float an earlier host_run opened, reused as its command had ended. {state} \
                 When the command ends, the user's login shell is back at its prompt in the pane."
            )
        } else {
            let state = if finished {
                format!(
                    "It {status_note}. Read more output with host_capture and id \"{block}\" (scrollback true for all of it)."
                )
            } else {
                format!(
                    "It keeps running there; read its output with host_capture and id \"{block}\" (scrollback true for all of it)."
                )
            };
            format!(
                "Started `{command}` in {dir}, in Tern pane {block}{size} {placed}, on the user's computer. \
                 {state} When the command ends, the user's login shell stays open in the pane for them to go on there. \
                 A later host_run can place a pane beside it (beside \"{block}\"); tern_ls shows the layout."
            )
        };
        if shown.is_empty() {
            Outcome::read(msg, header)
        } else {
            Outcome::read(msg, format!("{header}{extra}\n{shown}"))
        }
    }

    /// The latest float an agent's command opened over pane `over` (in `corner`,
    /// when given) whose command has ended: only those, never a pane of the
    /// user's. Forgets floats that closed.
    fn idle_float(&mut self, over: &str, corner: Option<&str>) -> Option<u64> {
        let tern = self.tern.as_ref()?;
        let listed = tern(&["ls", "--json"]).ok().and_then(|json| panes::parse_ls(&json))?;
        self.floats.retain(|id, float| {
            let open = listed.iter().any(|p| p.id == *id);
            if !open {
                let _ = fs::remove_file(&float.done);
                let _ = fs::remove_file(float.done.with_extension("sh"));
            }
            open
        });
        let owner = over.parse::<u64>().ok()?;
        let floats_there = |id: u64| {
            listed.iter().any(|p| {
                p.id == id
                    && !p.exited
                    && p.pip.as_ref().is_some_and(|(o, c)| *o == owner && corner.is_none_or(|want| want == c))
            })
        };
        self.floats
            .iter()
            .filter(|(id, float)| float.over == over && float.done.is_file() && floats_there(**id))
            .max_by_key(|(_, float)| float.run)
            .map(|(id, _)| *id)
    }

    /// Runs an allowed command in float `id`, whose earlier command has ended:
    /// typed into the login shell waiting there, as a script in sand's own
    /// directory that goes to `dir`, shows the command, runs it and marks `done`.
    #[allow(clippy::too_many_arguments)]
    fn run_in_float(
        &mut self,
        req_id: &str,
        request: &Request,
        id: u64,
        command: &str,
        dir: &str,
        done: &Path,
        own: &str,
        whose: &str,
        wait: u64,
    ) -> RunOutcome {
        let Some(tern) = &self.tern else { return RunOutcome::Immediate(not_in_tern()) };
        let q = |s: &str| crate::sbx::shell_quote(s);
        let shell = std::env::var("SHELL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/sh".into());
        let script = done.with_extension("sh");
        let body = format!(
            "trap true INT\ncd {} || exit 1\nprintf '%s\\n' {}\n{command}\n__sand_rc=$?\nprintf '%s\\n' \"$__sand_rc\" > {}\n",
            q(dir),
            q(&format!("$ {command}")),
            q(&done.display().to_string())
        );
        if let Err(err) = fs::write(&script, body) {
            return RunOutcome::Immediate(Outcome::failed(format!("sand could not write the command's script: {err}")));
        }
        // Busy from now on, until this command ends.
        let float = self.floats.get_mut(&id).expect("an idle float is one sand keeps");
        let _ = fs::remove_file(&float.done);
        let _ = fs::remove_file(float.done.with_extension("sh"));
        float.done = done.to_path_buf();
        float.run = self.runs;
        // Interactive, as a new pane's command is: the rc files' aliases work.
        let line = format!("{} -i {}", q(&shell), q(&script.display().to_string()));
        if let Err(err) = tern(&["run", &id.to_string(), &line]) {
            return RunOutcome::Immediate(Outcome::failed(format!("tern run failed: {err}")));
        }
        let _ = tern(&["focus", own]);
        if wait == 0 {
            return RunOutcome::Immediate(
                self.format_pane_run(id, command, dir, "", "", true, whose, false, None, false),
            );
        }
        RunOutcome::Pending(Box::new(PendingRun {
            id: req_id.to_string(),
            request: request.clone(),
            deadline: Instant::now() + Duration::from_secs(wait),
            kind: PendingKind::Pane {
                block: id,
                command: command.to_string(),
                dir: dir.to_string(),
                done: done.to_path_buf(),
                size: String::new(),
                placed: String::new(),
                reused: true,
                whose: whose.to_string(),
            },
        }))
    }

    /// Reads output from a background host command (`run-N`) or from a Tern pane
    /// (`tern_ls` id). Background commands started by `host_run` are already
    /// readable; Tern panes opened by the user are asked about once per session.
    /// Only the lines the agent asks for come back (`lines`, `offset`), so that a
    /// long log does not fill its context.
    /// Stops a background command the agent started (`run-N`), with what it
    /// started. It stays known, so its output can still be read.
    fn answer_host_stop(&mut self, target: &str) -> Outcome {
        let Some(job) = self.jobs.get(target) else {
            return Outcome::failed(format!(
                "no host command '{}' is known in this session; host_stop takes a run id host_run returned",
                one_line(target)
            ));
        };
        if let Some(info) = job.exit() {
            return Outcome::done(format!("`{}` ({target}) had already ended: it {}", job.command, info.summary()));
        }
        match job.stop_and_wait(Duration::from_secs(3)).then(|| job.exit()).flatten() {
            Some(info) => Outcome::done(format!(
                "stopped `{}` ({target}): it {}. Its output can still be read with host_capture.",
                job.command,
                info.summary()
            )),
            None => Outcome::failed(format!("`{}` ({target}) did not stop", job.command)),
        }
    }

    fn answer_host_capture(&mut self, target: &str, request: &Request) -> Outcome {
        let (scrollback, reason) = (request.scrollback.unwrap_or(false), request.reason.as_deref());
        if request.lines == Some(0) {
            return Outcome::failed("lines is how many lines to read: 1 or more".into());
        }
        let offset = request.offset.map_or(0, |n| usize::try_from(n).unwrap_or(usize::MAX));
        let target = target.trim();
        if target.starts_with("run-") {
            let Some(job) = self.jobs.get(target) else {
                return Outcome::failed(format!("no host command '{target}' is known in this session"));
            };
            let lines =
                Some(request.lines.map_or(panes::DEFAULT_CAPTURE_LINES, |n| usize::try_from(n).unwrap_or(usize::MAX)));
            let (raw, dropped) = job.read_tail();
            let (picked, which) = panes::window(&raw, lines, offset);
            let (shown, cut) = panes::tail(&picked, panes::MAX_CAPTURE);
            let mut status = match job.exit() {
                Some(info) => info.summary(),
                None => "still running".into(),
            };
            if dropped {
                status.push_str(&format!("; only its last {} MiB of output can be read", MAX_RUN_READ >> 20));
            }
            let note = if cut { format!(" (its last {} KiB)", panes::MAX_CAPTURE / 1024) } else { String::new() };
            let mut text = format!("[{target}: {status}]");
            if let Some(which) = which {
                text.push_str(&format!(" {which}"));
            }
            if !shown.is_empty() {
                text.push('\n');
                text.push_str(shown);
            }
            return Outcome::read(format!("read output of {target}{note}"), text);
        }
        // The scrollback's end by default; the visible screen is short enough whole.
        let lines = match (request.lines, scrollback) {
            (Some(n), _) => Some(usize::try_from(n).unwrap_or(usize::MAX)),
            (None, true) => Some(panes::DEFAULT_CAPTURE_LINES),
            (None, false) => None,
        };
        let Some(tern) = &self.tern else { return not_in_tern() };
        // An id alone: a title or program name could name another pane than the dialog showed.
        let Some(id) = target.parse::<u64>().ok() else {
            return Outcome::failed(format!(
                "'{}' is not a run id or pane id; host_run returns run ids and tern_ls lists panes",
                one_line(target)
            ));
        };
        let listed = match tern(&["ls", "--json"]) {
            Ok(json) => panes::parse_ls(&json),
            Err(err) => return Outcome::failed(format!("tern ls failed: {err}")),
        };
        let Some(pane) = listed.unwrap_or_default().into_iter().find(|p| p.id == id) else {
            return Outcome::failed(format!("this Tern window has no pane {id}; tern_ls lists them"));
        };
        let label = pane.label();
        let key = format!("pane:{id}");
        // Auto-approved reads are not remembered: once the toggle is off, the pane is asked about again.
        if !self.auto_here() && !self.readable.contains(&(id, scrollback)) && !self.readable.contains(&(id, true)) {
            if self.declined.get(&key).is_some_and(|at| at.elapsed() < DECLINE_COOLDOWN) {
                return Outcome::done(format!("reading pane {label}: declined on the host a moment ago"));
            }
            let what = if scrollback { "everything it shows and its scrollback" } else { "what it shows now" };
            let mut question = format!(
                "Sandbox '{}' asks to read a Tern pane:\n\n{label}\n\nThe agent would get {what}, \
                 and may read this pane again for the rest of the session.",
                self.sandbox
            );
            if let Some(program) = &pane.program {
                question.push_str(&format!(" It runs {}.", one_line(program)));
            }
            if let Some(reason) = reason.map(one_line).filter(|r| !r.is_empty()) {
                question.push_str(&format!("\n\nThe agent says: \u{201c}{reason}\u{201d}"));
            }
            question.push_str("\n\nLet it read the pane?");
            match self.ask(&question, true) {
                Answer::Allow | Answer::AllowInPane => {
                    self.readable.insert((id, scrollback));
                }
                Answer::Deny => {
                    self.declined.insert(key, Instant::now());
                    return Outcome::done(format!("reading pane {label}: declined on the host"));
                }
                Answer::Unavailable(why) => {
                    return Outcome::failed(format!("sand could not ask on the host ({why}); nothing was read"));
                }
            }
        }
        let Some(tern) = &self.tern else { return not_in_tern() };
        let id = id.to_string();
        let mut args = vec!["capture", id.as_str()];
        if scrollback {
            args.push("--scrollback");
        }
        match tern(&args) {
            Ok(text) => {
                let (picked, which) = panes::window(&text, lines, offset);
                let (shown, cut) = panes::tail(&picked, panes::MAX_CAPTURE);
                let note = if cut { format!(" (its last {} KiB)", panes::MAX_CAPTURE / 1024) } else { String::new() };
                let text = match which {
                    Some(which) => format!("{which}\n{shown}"),
                    None => shown.to_string(),
                };
                Outcome::read(format!("read pane {label}{note}"), text)
            }
            Err(err) => Outcome::failed(format!("tern capture failed: {err}")),
        }
    }

    /// Answers approval `id` with `option`; `confirmed` when the person chose
    /// it in a UI the agent cannot reach, which needs no second question.
    fn answer_approval(&mut self, id: &str, option: Option<&str>, confirmed: bool) -> Outcome {
        self.refresh_pending();
        // The host and options come from sbx, not from the request.
        let Some(approval) = self.pending.iter().find(|a| a.id == id).cloned() else {
            return Outcome::failed("that approval is no longer pending".into());
        };
        let Some(option) = option else { return Outcome::failed("no option was chosen".into()) };
        let choice = match approval.options.iter().find(|c| c.id == option) {
            Some(choice) => choice.clone(),
            None if approval.options.is_empty() => Choice { id: option.into(), label: option.into() },
            None => return Outcome::failed(format!("'{option}' is not an option of that approval")),
        };
        let host = &approval.host;
        // Refusing needs no confirmation: it can only take access away.
        if !is_deny(&choice) && !confirmed {
            let question = format!(
                "Sandbox '{}' asks for network access to {host}.\n\nAnswer: {}\n\nAllow it?",
                self.sandbox, choice.label
            );
            match self.ask(&question, false) {
                Answer::Allow | Answer::AllowInPane => {}
                Answer::Deny => return Outcome::done(format!("{host}: declined on the host")),
                Answer::Unavailable(why) => return unavailable(&why, &self.sandbox, host),
            }
        }
        let respond = args!["policy", "approval", "respond", &approval.id, "--option", &choice.id];
        let responded = self.sbx_quiet(respond);
        // Answered: it is no longer pending, wherever it shows.
        self.pending.retain(|a| a.id != approval.id);
        if let Some(watch) = &self.watch {
            watch(&self.pending);
        }
        match responded {
            Ok(()) if is_deny(&choice) => Outcome::done(format!("{host}: {}", choice.label)),
            Ok(()) => {
                self.allowed(host);
                Outcome::allowed(format!("{host}: {}", choice.label))
            }
            Err(err) => Outcome::failed(format!("{host}: sbx refused: {err}")),
        }
    }

    /// Of `hosts`, which a tool's output says the policy blocked, those sbx
    /// logged blocked lately: text that only names a host (a file, a web page,
    /// sand's own source) is no request to it. A host the log does not hold
    /// yet is looked up once more, in case the log lags the proxy's answer.
    /// When the log cannot be read every host is kept: allowing one checks again.
    fn check_blocked(&self, hosts: &[String]) -> Vec<String> {
        let mut asked: Vec<String> = Vec::new();
        for host in hosts.iter().map(|h| h.trim().to_ascii_lowercase()) {
            if valid_host(&host) && !asked.contains(&host) && asked.len() < MAX_CHECKED {
                asked.push(host);
            }
        }
        if asked.is_empty() {
            return asked;
        }
        let Ok(mut confirmed) = (self.lately)(&asked) else { return asked };
        let missing: Vec<String> = asked.iter().filter(|h| !confirmed.contains(h)).cloned().collect();
        if !missing.is_empty() {
            thread::sleep(LOG_LAG);
            confirmed.extend((self.lately)(&missing).unwrap_or_default());
        }
        asked.into_iter().filter(|h| confirmed.contains(h)).collect()
    }

    /// Allows `host` for this sandbox; `confirmed` when the person chose it in
    /// a UI the agent cannot reach, which needs no second question.
    fn answer_allow(&mut self, host: &str, confirmed: bool) -> Outcome {
        if !valid_host(host) {
            return Outcome::failed(format!("'{host}' is not a single host sand can allow"));
        }
        if !confirmed && self.declined.get(host).is_some_and(|at| at.elapsed() < DECLINE_COOLDOWN) {
            return Outcome::done(format!("{host}: declined on the host a moment ago"));
        }
        // Without this the agent could print a block message for any host and
        // have it offered as if the policy had stopped it.
        match (self.seen)(host) {
            Ok(true) => {}
            Ok(false) => {
                return Outcome::failed(format!(
                    "sbx has no record of blocking {host} for this sandbox; nothing was allowed"
                ));
            }
            Err(err) => {
                return Outcome::failed(format!(
                    "sand could not check that {host} was blocked ({err:#}); allow it on the host with `sand allow`"
                ));
            }
        }
        // A deny rule (an earlier refusal) wins over any allow, and sbx refuses an
        // allow beside a deny of the same scope, so allowing has to remove it.
        let deny = self.deny_rule(host);
        let question = match &deny {
            None => {
                format!("Sandbox '{}' asks for network access to {host}.\n\nAllow it for this sandbox?", self.sandbox)
            }
            Some(_) => format!(
                "Sandbox '{}' asks for network access to {host}, which a deny rule blocks (it was refused before).\n\n\
                 Remove that rule and allow it for this sandbox?",
                self.sandbox
            ),
        };
        match if confirmed { Answer::Allow } else { self.ask(&question, false) } {
            Answer::Allow | Answer::AllowInPane => {}
            Answer::Deny => {
                self.declined.insert(host.to_string(), Instant::now());
                return Outcome::done(format!("{host}: declined on the host"));
            }
            Answer::Unavailable(why) => return unavailable(&why, &self.sandbox, host),
        }
        if let Some(id) = &deny {
            let remove = args!["policy", "rm", "network", "--sandbox", &self.sandbox, "--id", id, "--force"];
            if let Err(err) = self.sbx_quiet(remove) {
                // Not this sandbox's own rule: it is global (or the organization's), not sand's to lift.
                return Outcome::failed(format!(
                    "{host} is blocked by deny rule {id}, which is not this sandbox's own ({err}); \
                     if it applies to every sandbox, remove it on the host with `sbx policy rm network --id {id}`"
                ));
            }
        }
        match self.sbx_quiet(args!["policy", "allow", "network", "--sandbox", &self.sandbox, host]) {
            Ok(()) => {
                self.allowed(host);
                Outcome::allowed(format!("{host}: allowed for this sandbox"))
            }
            Err(err) => Outcome::failed(format!("{host}: sbx refused: {err}")),
        }
    }

    /// The id of the local deny rule that blocks `host` for this sandbox, from
    /// `sbx policy check network`; `None` when nothing denies it explicitly.
    fn deny_rule(&self, host: &str) -> Option<String> {
        // The check needs a port; the proxy reports the ones it blocked with theirs.
        let target = if host.contains(':') { host.to_string() } else { format!("{host}:443") };
        let out = self.sbx.output(args!["policy", "check", "network", "--sandbox", &self.sandbox, target]).ok()?;
        parse_deny_rule(&format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
    }

    /// Runs sbx without a word on the terminal, which the agent owns.
    fn sbx_quiet(&self, args: Vec<OsString>) -> Result<(), String> {
        self.sbx.run_quiet(args).map_err(|err| format!("{err:#}"))
    }

    fn allowed(&self, host: &str) {
        self.summary.lock().unwrap_or_else(PoisonError::into_inner).allowed.push(host.to_string());
    }

    /// Appends the request and its outcome to the sandbox's log on the host.
    /// Asks the person `question`: in the pane of the session whose agent
    /// asked, when that is another session sharing the sandbox and it answers
    /// (`relay`), else here. `host_action` for a command or a pane to read,
    /// which that session's Allow all covers.
    fn ask(&mut self, question: &str, _host_action: bool) -> Answer {
        (self.confirm)(question)
    }

    /// The Tern pane of the session whose agent filed the request: this
    /// session's. A request naming another session reaches this one only when
    /// that session is gone, and its command does not open beside this pane.
    fn asker_pane(&self) -> Option<String> {
        match self.asker.as_ref().filter(|s| **s != self.session) {
            Some(_) => None,
            None => self.own_pane.clone(),
        }
    }

    /// Whether this session approves host actions without asking and the
    /// request names it (or no session): one naming another session is asked
    /// about in that session's pane. The name is the agent's claim, not proof.
    fn auto_here(&self) -> bool {
        self.auto.load(Ordering::Relaxed) && self.asker.as_ref().is_none_or(|s| *s == self.session)
    }

    fn record(&self, request: &Request, outcome: &Outcome) {
        // What a pane showed stays out of the log: it can hold anything.
        let outcome = json!({ "ok": outcome.ok, "allowed": outcome.allowed, "message": outcome.message });
        // Browser URLs and form values can be sensitive.
        let mut request = json!(request);
        if let Some(fields) = request.as_object_mut() {
            fields.remove("browser");
        }
        let line = json!({ "at": crate::state::now(), "request": request, "outcome": outcome });
        // One write, whole: sessions of the sandbox append to the same log.
        if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(&self.log) {
            let _ = file.write_all(format!("{line}\n").as_bytes());
        }
    }
}

/// The text of `path` when it is a regular file, never what a link points to:
/// the agent could swap the file for a link after it was listed.
fn read_plain_file(path: &Path) -> Option<String> {
    let before = fs::symlink_metadata(path).ok().filter(fs::Metadata::is_file)?;
    let mut file = fs::File::open(path).ok()?;
    let opened = file.metadata().ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (before.dev(), before.ino()) != (opened.dev(), opened.ino()) {
            return None;
        }
    }
    #[cfg(not(unix))]
    let _ = (&before, &opened);
    let mut text = String::new();
    std::io::Read::read_to_string(&mut file, &mut text).ok()?;
    Some(text)
}

/// Text from the agent made fit for one line of a dialog.
fn one_line(text: &str) -> String {
    let flat: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let words = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    match words.char_indices().nth(200) {
        Some((at, _)) => format!("{}…", &words[..at]),
        None => words,
    }
}

/// Why `command` is not one sand offers to run: it must be shown whole in the
/// question, so one short line of visible characters, nothing that could hide
/// part of it (control characters, invisible or direction-changing ones).
fn runnable(command: &str) -> Result<(), &'static str> {
    const HIDING: &[char] = &[
        '\u{00ad}', '\u{061c}', '\u{180e}', '\u{200b}', '\u{200c}', '\u{200d}', '\u{200e}', '\u{200f}', '\u{202a}',
        '\u{202b}', '\u{202c}', '\u{202d}', '\u{202e}', '\u{2060}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',
        '\u{feff}',
    ];
    if command.is_empty() {
        Err("it is empty")
    } else if command.chars().count() > 300 {
        Err("it is longer than 300 characters; put it in a script the user can read first")
    } else if command.contains(['\n', '\r']) {
        Err("it spans several lines; give one line")
    } else if command.chars().any(|c| c.is_control() || HIDING.contains(&c)) {
        Err("it holds control or invisible characters")
    } else {
        Ok(())
    }
}

fn not_in_tern() -> Outcome {
    Outcome::failed("sand does not run in a Tern pane on the host, so it cannot reach Tern's panes".into())
}

fn unavailable(why: &str, sandbox: &str, host: &str) -> Outcome {
    Outcome::failed(format!(
        "sand could not ask on the host ({why}); to allow {host}, run on the host: `sand allow --name {} --host {}`",
        crate::sbx::shell_quote(sandbox),
        crate::sbx::shell_quote(host)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_single_plain_hosts_are_valid() {
        for good in ["example.com", "example.com:443", "api.anthropic.com", "localhost:8080", "a-b.c1.io"] {
            assert!(valid_host(good), "{good}");
        }
        for bad in [
            "",
            "*",
            "**",
            "*.example.com",
            "a.com,b.com",
            "-a.com",
            "a-.com",
            "a..com",
            "a.com:",
            "a.com:0",
            "a.com:99999",
            "a com",
            "a.com/x",
            "--sandbox",
            "a.com:443:1",
        ] {
            assert!(!valid_host(bad), "{bad}");
        }
    }

    #[test]
    fn request_ids_are_plain_names() {
        assert!(valid_id("4f9c2a1e-0b7d-4c3e-9a51-2b6d8e0f1c3a"));
        for bad in ["", "../x", "a.b", "a/b", &"x".repeat(65)] {
            assert!(!valid_id(bad), "{bad}");
        }
    }

    #[test]
    fn approvals_of_other_sandboxes_and_of_none_are_left_out() {
        let json = r#"{"approvals": [
            {"id": "a1", "host": "pypi.org:443", "sandbox": "claude-proj",
             "options": [{"id": "once", "label": "Allow once"}, {"id": "deny", "label": "Deny"}]},
            {"id": "a2", "domain": "evil.com", "sandbox_name": "codex-other", "options": ["allow"]},
            {"id": "a3", "host": "nobody.com"},
            {"approval_id": "a4", "resource": "zed.dev", "vm_name": "claude-proj", "options": ["allow", "deny"]}
        ]}"#;
        let approvals = parse_approvals(json, "claude-proj").unwrap();
        assert_eq!(
            approvals,
            vec![
                Approval {
                    id: "a1".into(),
                    host: "pypi.org:443".into(),
                    options: vec![
                        Choice { id: "once".into(), label: "Allow once".into() },
                        Choice { id: "deny".into(), label: "Deny".into() },
                    ],
                },
                Approval {
                    id: "a4".into(),
                    host: "zed.dev".into(),
                    options: vec![
                        Choice { id: "allow".into(), label: "allow".into() },
                        Choice { id: "deny".into(), label: "deny".into() },
                    ],
                },
            ]
        );
        assert_eq!(parse_approvals("[]", "x"), Some(vec![]));
        assert_eq!(parse_approvals("not json", "x"), None);
    }

    #[test]
    fn the_blocking_deny_rule_is_read_from_policy_check() {
        let denied = "Denied: example.com:443\nGovernance: Local policy only\nContext: sandbox:gov-lab-a\n\
                      Reason: denied by local rule rule \"local:66d96162-1162-4b19-b68d-226c4dc1fc29\"\n";
        assert_eq!(parse_deny_rule(denied).as_deref(), Some("66d96162-1162-4b19-b68d-226c4dc1fc29"));
        assert_eq!(parse_deny_rule("Allowed: example.com:443\n"), None);
        assert_eq!(
            parse_deny_rule("Denied: x\nReason: no matching allow rule - blocked by default deny policy\n"),
            None
        );
        assert_eq!(parse_deny_rule("Reason: denied by local rule rule \"local:$(id)\""), None);
    }

    #[test]
    fn deny_options_are_recognized() {
        let c = |id: &str, label: &str| Choice { id: id.into(), label: label.into() };
        assert!(is_deny(&c("deny", "Deny")) && is_deny(&c("x", "Reject request")) && is_deny(&c("block", "")));
        assert!(!is_deny(&c("once", "Allow once")) && !is_deny(&c("always", "Always allow")));
    }

    fn worker(dir: &Path, answer: Answer) -> (Worker, Arc<Mutex<Vec<String>>>) {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = asked.clone();
        let answer = Mutex::new(Some(answer));
        // Canonical, as `Dirs::discover` makes it, so that resolved mount paths compare equal.
        let root = dunce::canonicalize(dir).unwrap();
        let dirs = Dirs { home: root.join("home"), data: root.join("data"), config_file: root.join("config.toml") };
        let worker = Worker {
            sbx: Sbx::with_bin("/nonexistent/sbx"),
            seen: Box::new(|host| Ok(host != "never.example")),
            lately: Box::new(|hosts| {
                if hosts.iter().any(|h| h == "unreadable.example") {
                    anyhow::bail!("no log");
                }
                Ok(hosts.iter().filter(|h| !h.starts_with("never.")).cloned().collect())
            }),
            dirs,
            mounter: Box::new(|mount| Ok(!mount.path.ends_with("already"))),
            sandbox: "claude-proj".into(),
            log: dir.join("log"),
            requests: None,
            // Written where the daemon would write it.
            deliver: {
                let results = dir.join("policy/results");
                fs::create_dir_all(&results).unwrap();
                Box::new(move |id, outcome| write_json(&results.join(format!("{id}.json")), outcome).unwrap())
            },
            approvals: None,
            primary: Box::new(|| true),
            pending: Vec::new(),
            declined: HashMap::new(),
            summary: Arc::default(),
            confirm: Box::new(move |q| {
                seen.lock().unwrap().push(q.to_string());
                answer.lock().unwrap().take().unwrap_or(Answer::Deny)
            }),
            watch: None,
            answers: None,
            told: None,
            tern: None,
            own_pane: None,
            readable: HashSet::new(),
            started: HashSet::new(),
            previews: HashSet::new(),
            floats: HashMap::new(),
            jobs: Jobs::default(),
            waiting: Vec::new(),
            runs: 0,
            // Each test its own: the global one is the session's.
            auto: Box::leak(Box::new(AtomicBool::new(false))),
            auto_pane: Box::leak(Box::new(AtomicBool::new(false))),
            session: "1".into(),
            asker: None,
            ask_pending: false,
            asked: HashSet::new(),
        };
        (worker, asked)
    }

    #[test]
    fn without_a_mod_to_offer_them_approvals_are_asked_about_once() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut worker, asked) = worker(tmp.path(), Answer::Allow);
        let choice = |id: &str, label: &str| Choice { id: id.into(), label: label.into() };
        worker.pending = vec![
            Approval {
                id: "a1".into(),
                host: "pypi.org".into(),
                options: vec![choice("deny", "Deny"), choice("always", "Allow always"), choice("once", "Allow once")],
            },
            Approval { id: "a2".into(), host: "evil.example".into(), options: vec![choice("deny", "Deny")] },
        ];
        // A mod in the agent's UI offers them: nothing is asked on the host.
        worker.ask_new_approvals();
        assert!(asked.lock().unwrap().is_empty());

        worker.ask_pending = true;
        worker.ask_new_approvals();
        worker.ask_new_approvals();
        let questions = asked.lock().unwrap().clone();
        assert_eq!(questions.len(), 1, "{questions:?}");
        assert!(questions[0].contains("network access to pypi.org") && questions[0].contains("Answer: Allow once"));
        let log = fs::read_to_string(tmp.path().join("log")).unwrap();
        assert!(log.contains("\"approval\":\"a1\"") && log.contains("\"option\":\"once\""), "{log}");
    }

    #[test]
    fn approvals_answered_in_the_native_ui_are_not_asked_again() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut worker, asked) = worker(tmp.path(), Answer::Allow);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let watched = seen.clone();
        worker.watch = Some(Box::new(move |pending: &[Approval]| {
            watched.lock().unwrap().push(pending.iter().map(|a| a.id.clone()).collect::<Vec<_>>());
        }));
        let (tx, rx) = std::sync::mpsc::channel();
        worker.answers = Some(rx);
        let choice = |id: &str, label: &str| Choice { id: id.into(), label: label.into() };
        worker.pending = vec![
            Approval { id: "a1".into(), host: "api.github.com".into(), options: vec![choice("allow", "Allow")] },
            Approval { id: "a2".into(), host: "pypi.org".into(), options: vec![choice("allow", "Allow")] },
        ];
        let told = Arc::new(Mutex::new(Vec::new()));
        let heard = told.clone();
        worker.told = Some(Box::new(move |asked: &Asked, outcome: &Outcome| {
            heard.lock().unwrap().push((asked.clone(), outcome.ok));
        }));
        tx.send(Answered::Approval("a1".into(), "allow".into())).unwrap();
        tx.send(Answered::Allow("example.com".into())).unwrap();
        worker.round(&AtomicBool::new(false));
        assert!(asked.lock().unwrap().is_empty(), "the person chose in the pane; no host dialog");
        assert_eq!(seen.lock().unwrap().last().unwrap(), &vec!["a2".to_string()], "a1 is no longer pending");
        let log = fs::read_to_string(tmp.path().join("log")).unwrap();
        assert!(log.contains("\"approval\":\"a1\""), "{log}");
        assert!(log.contains("\"host\":\"example.com\""), "{log}");
        // sbx is not there to answer: both fail, and the pane hears so for each host.
        assert_eq!(
            *told.lock().unwrap(),
            [(Asked::Host("api.github.com".into()), false), (Asked::Host("example.com".into()), false)]
        );
    }

    #[test]
    fn each_harness_gets_its_own_mod() {
        let config = crate::config::Config::default();
        let rels = |name: &str| -> Vec<String> {
            mod_files(&Profile::resolve(name, &config).unwrap()).into_iter().map(|(rel, _)| rel).collect()
        };
        let claude = rels("claude");
        assert!(claude.contains(&format!("{MOD_DIR}/hooks/register.tsx")) && claude.contains(&MCP_SERVER.into()));
        assert_eq!(rels("opencode"), vec![".config/opencode/plugins/sand.js".to_string(), MCP_SERVER.into()]);
        assert_eq!(rels("codex"), vec![MCP_SERVER.to_string()]);
        let off: crate::config::Config = toml::from_str("[harness.claude]\nnetwork_prompts = false").unwrap();
        let only_server = mod_files(&Profile::resolve("claude", &off).unwrap());
        assert_eq!(only_server.into_iter().map(|(rel, _)| rel).collect::<Vec<_>>(), vec![MCP_SERVER.to_string()]);
    }

    #[test]
    fn the_mcp_server_files_mount_requests_for_the_bridge() {
        use std::io::{BufRead, BufReader};
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join("requests")).unwrap();
        let script = tmp.path().join("sand.mjs");
        fs::write(&script, include_str!("../assets/mcp/sand.mjs")).unwrap();
        let Ok(mut node) = Command::new("node")
            .arg(&script)
            .env("SAND_ASK_ON_HOST", "1")
            .env("SAND_REQUESTS_DIR", tmp.path().join("requests"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
        else {
            eprintln!("node is not installed; skipped");
            return;
        };
        let mut stdin = node.stdin.take().unwrap();
        for message in [
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}}),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": {"name": "request_mount", "arguments": {"path": "~/notes:ro", "reason": "the docs"}}}),
            json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "request_mount", "arguments": {}}}),
        ] {
            writeln!(stdin, "{message}").unwrap();
        }
        drop(stdin);
        let answers: Vec<Value> = BufReader::new(node.stdout.take().unwrap())
            .lines()
            .map(|l| serde_json::from_str(&l.unwrap()).unwrap())
            .collect();
        node.wait().unwrap();
        assert_eq!(answers.len(), 4, "the notification gets no answer");
        assert_eq!(answers[0]["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(answers[1]["result"]["tools"][0]["name"], "request_mount");
        for op in ["open", "snapshot", "act", "screenshot", "close"] {
            let name = format!("tern_browser_{op}");
            assert!(answers[1]["result"]["tools"].as_array().unwrap().iter().any(|tool| tool["name"] == name));
        }
        assert!(
            answers[2]["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with("Asked the user to mount ~/notes (ro)")
        );
        assert_eq!(answers[3]["result"]["isError"], true);
        let filed: Vec<_> = fs::read_dir(tmp.path().join("requests")).unwrap().flatten().collect();
        assert_eq!(filed.len(), 1);
        let request: Request = serde_json::from_str(&fs::read_to_string(filed[0].path()).unwrap()).unwrap();
        assert_eq!(
            (request.kind.as_deref(), request.path.as_deref(), request.mode.as_deref(), request.reason.as_deref()),
            (Some("mount"), Some("~/notes"), Some("ro"), Some("the docs"))
        );
        assert!(valid_id(filed[0].path().file_stem().unwrap().to_str().unwrap()), "the bridge takes its name");
    }

    /// A `tern` that lists two panes and shows `text` for any capture; records its calls.
    fn fake_tern(text: &'static str) -> (Tern, Arc<Mutex<Vec<String>>>) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = calls.clone();
        let tern: Tern = Box::new(move |args: &[&str]| {
            seen.lock().unwrap().push(args.join(" "));
            match args {
                ["ls", "--json"] => Ok(r#"{"sessions":[{"id":1,"name":"eko-logs","tabs":[{"number":1,"blocks":[
                    {"id":11,"title":"Claude Code","program":"/bin/zsh"},
                    {"id":42,"title":"eko2web/eko.log","command":"tail -F eko.log"},
                    {"id":78,"title":"logs","cols":140,"rows":40}]}]}]}"#
                    .into()),
                ["capture", "42", ..] => Ok(text.into()),
                ["split", "11", "right" | "down", ..] => Ok(r#"{"session": 1, "tab": 2, "block": 77}"#.into()),
                ["split", "77", "down", ..] => Ok(r#"{"session": 1, "tab": 2, "block": 78}"#.into()),
                ["pip", "77", "--over", "11"] | ["focus", "11"] => Ok(String::new()),
                _ => Err(format!("unexpected tern {}", args.join(" "))),
            }
        });
        (tern, calls)
    }

    /// Hands `request` to the worker as the daemon would, and reads its outcome where the daemon writes it.
    fn file(worker: &mut Worker, id: &str, request: Value) -> Value {
        let results = worker.dirs.home.parent().unwrap().join("policy/results");
        worker.take(id, request);
        worker.round(&AtomicBool::new(false));
        serde_json::from_str(&fs::read_to_string(results.join(format!("{id}.json"))).unwrap()).unwrap()
    }

    #[test]
    fn status_reports_and_answers_are_not_a_sessions_to_take() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut worker, asked) = worker(tmp.path(), Answer::Deny);
        let report = json!({"kind": "status", "status": "busy", "session": "4242", "seq": 7});
        assert_eq!(file(&mut worker, "s1", report)["ok"], false);
        assert_eq!(file(&mut worker, "s2", json!({"kind": "answer", "question": "q1", "said": "yes"}))["ok"], false);
        assert!(!worker.log.exists(), "not logged");
        assert!(asked.lock().unwrap().is_empty(), "nobody asked");
    }

    #[test]
    fn a_question_in_the_agents_ui_ends_with_the_session() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = Dirs { home: tmp.path().into(), data: tmp.path().join("data"), config_file: tmp.path().join("c") };
        // No daemon answers: the question waits until the session ends.
        let link = crate::daemon::client::Link::start(&dirs, crate::daemon::client::tests::info("claude-proj", "1"));
        let inline = Inline::new(link.handle());
        let asking = {
            let inline = inline.clone();
            thread::spawn(move || inline.ask("Download it?", "Download", "Skip this build"))
        };
        thread::sleep(Duration::from_millis(100));
        inline.close();
        assert_eq!(asking.join().unwrap(), None);
        assert_eq!(inline.ask("Again?", "Yes", "No"), None, "nothing is asked once the session ended");
    }

    #[test]
    fn without_a_dialog_the_answer_says_what_to_run_on_the_host() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut worker, _) =
            worker(tmp.path(), Answer::Unavailable("there is no graphical session on the host".into()));
        let allowed = file(&mut worker, "u1", json!({"host": "api.github.com", "approval": null, "option": null}));
        assert_eq!(allowed["ok"], false);
        let message = allowed["message"].as_str().unwrap();
        assert!(message.contains("no graphical session"), "{message}");
        assert!(message.contains("`sand allow --name claude-proj --host api.github.com`"), "{message}");

        let dir = tmp.path().join("my notes");
        fs::create_dir(&dir).unwrap();
        worker.confirm = Box::new(|_| Answer::Unavailable("zenity: gone".into()));
        let shown = dunce::canonicalize(&dir).unwrap().display().to_string();
        let mounted = file(&mut worker, "u2", json!({"kind": "mount", "path": shown, "mode": "ro"}));
        let message = mounted["message"].as_str().unwrap();
        assert!(message.contains(&format!("`sand mount --name claude-proj '{shown}:ro'`")), "{message}");
    }

    #[test]
    fn panes_are_listed_unasked_and_read_once_the_person_allows() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut worker, asked) = worker(tmp.path(), Answer::Allow);
        let (tern, calls) = fake_tern("ERROR boom\n");
        worker.tern = Some(tern);
        worker.own_pane = Some("11".into());

        let listed = file(&mut worker, "l1", json!({"kind": "tern_ls"}));
        assert_eq!(listed["ok"], true);
        let text = listed["text"].as_str().unwrap();
        assert!(text.contains("- 11: ") && text.contains("this agent's own pane"), "{text}");
        assert!(
            text.contains("- 42: \u{201c}eko2web/eko.log\u{201d}") && text.contains("runs tail -F eko.log"),
            "{text}"
        );
        assert!(asked.lock().unwrap().is_empty(), "names alone are not asked about");

        let read = file(
            &mut worker,
            "c1",
            json!({"kind": "host_capture", "id": "42", "scrollback": true, "reason": "the log"}),
        );
        assert_eq!((read["ok"].as_bool(), read["text"].as_str()), (Some(true), Some("ERROR boom\n")));
        let question = asked.lock().unwrap()[0].clone();
        assert!(question.starts_with("Sandbox 'claude-proj' asks to read a Tern pane:"), "{question}");
        assert!(question.contains("eko2web/eko.log") && question.contains("its scrollback"), "{question}");
        assert!(
            question.contains("It runs tail -F eko.log.") && question.contains("\u{201c}the log\u{201d}"),
            "{question}"
        );
        assert!(calls.lock().unwrap().contains(&"capture 42 --scrollback".to_string()));

        // Allowed with its scrollback: reading it again, with or without, asks nothing more.
        let again = file(&mut worker, "c2", json!({"kind": "host_capture", "id": "42"}));
        assert_eq!(again["text"], "ERROR boom\n");
        assert_eq!(asked.lock().unwrap().len(), 1);
        assert!(calls.lock().unwrap().contains(&"capture 42".to_string()));
        let none = file(&mut worker, "c3", json!({"kind": "host_capture", "id": "42", "lines": 0}));
        assert_eq!(none["ok"], false, "{none}");

        // What the pane showed stays out of the log on the host.
        let log = fs::read_to_string(tmp.path().join("log")).unwrap();
        assert!(log.contains("\"id\":\"42\"") && !log.contains("boom"), "{log}");
    }

    #[test]
    fn a_declined_pane_is_not_read_and_only_ids_of_this_window_are_taken() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut worker, asked) = worker(tmp.path(), Answer::Deny);
        let (tern, calls) = fake_tern("secret");
        worker.tern = Some(tern);

        let declined = file(&mut worker, "c1", json!({"kind": "host_capture", "id": "42"}));
        assert_eq!((declined["ok"].as_bool(), declined["allowed"].as_bool()), (Some(true), Some(false)));
        assert!(declined["message"].as_str().unwrap().ends_with("declined on the host"), "{declined}");
        assert!(declined.get("text").is_none());
        // A burst of retries is not asked about again right away.
        let retried = file(&mut worker, "c2", json!({"kind": "host_capture", "id": "42"}));
        assert!(retried["message"].as_str().unwrap().ends_with("a moment ago"), "{retried}");
        assert_eq!(asked.lock().unwrap().len(), 1);

        let named = file(&mut worker, "c3", json!({"kind": "host_capture", "id": "eko-logs/tail"}));
        assert_eq!(named["ok"], false);
        let unknown = file(&mut worker, "c4", json!({"kind": "host_capture", "id": "7"}));
        assert!(unknown["message"].as_str().unwrap().contains("has no pane 7"), "{unknown}");
        assert_eq!(asked.lock().unwrap().len(), 1);
        assert!(!calls.lock().unwrap().iter().any(|c| c.starts_with("capture")), "nothing was read");
    }

    #[test]
    fn a_command_runs_in_the_background_by_default_and_returns_its_output() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut worker, asked) = worker(tmp.path(), Answer::Allow);
        fs::create_dir_all(tmp.path().join("home/proj")).unwrap();
        let dir = dunce::canonicalize(tmp.path().join("home/proj")).unwrap();

        // Works without Tern on the host: runs in the background and waits up to `wait` seconds.
        worker.take(
            "b1",
            json!({"kind": "host_run", "command": "echo hello-from-host", "path": "~/proj", "reason": "check host", "wait": 5}),
        );
        let result_path = tmp.path().join("policy/results/b1.json");
        let start = Instant::now();
        while !result_path.exists() {
            assert!(start.elapsed() < Duration::from_secs(5), "background command did not finish in time");
            worker.round(&AtomicBool::new(false));
            thread::sleep(Duration::from_millis(20));
        }
        let ran: Value = serde_json::from_str(&fs::read_to_string(&result_path).unwrap()).unwrap();
        assert_eq!(ran["ok"], true, "{ran}");
        let text = ran["text"].as_str().unwrap();
        assert!(text.contains("id \"run-1\"") && text.contains("exited with status 0"), "{text}");
        assert!(text.contains("hello-from-host"), "{text}");
        let question = asked.lock().unwrap()[0].clone();
        assert!(question.contains("$ echo hello-from-host") && question.contains(&dir.display().to_string()));
        assert!(question.contains("in the background"), "{question}");

        // `host_capture` reads the background run's output again without asking.
        let captured = file(&mut worker, "c1", json!({"kind": "host_capture", "id": "run-1"}));
        assert_eq!(captured["ok"], true, "{captured}");
        assert!(captured["text"].as_str().unwrap().contains("hello-from-host"), "{captured}");
        assert_eq!(asked.lock().unwrap().len(), 1);

        let missing = file(&mut worker, "c2", json!({"kind": "host_capture", "id": "run-999"}));
        assert_eq!(missing["ok"], false, "{missing}");
    }

    #[test]
    fn a_background_command_keeps_its_quotes() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut worker, _) = worker(tmp.path(), Answer::Allow);
        fs::create_dir_all(tmp.path().join("home")).unwrap();
        let ran = file(&mut worker, "q1", json!({"kind": "host_run", "command": "echo \"hello world\"", "wait": 0}));
        assert_eq!(ran["ok"], true, "{ran}");
        let job = worker.jobs.get("run-1").unwrap();
        let start = Instant::now();
        while job.exit().is_none() {
            assert!(start.elapsed() < Duration::from_secs(10), "echo did not finish");
            thread::sleep(Duration::from_millis(20));
        }
        let (out, _) = job.read_tail();
        assert!(out.contains("hello world") && !out.contains("\\\""), "{out}");
    }

    #[test]
    fn background_commands_stop_with_the_session_and_leave_no_output() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut worker, _) = worker(tmp.path(), Answer::Allow);
        fs::create_dir_all(tmp.path().join("home")).unwrap();
        // What the command started in the background stops too.
        #[cfg(unix)]
        let command = "sleep 60 & echo child=$!; wait";
        #[cfg(windows)]
        let command = "echo child= && ping -n 60 127.0.0.1 > NUL";
        let ran = file(&mut worker, "s1", json!({"kind": "host_run", "command": command, "wait": 0}));
        assert_eq!(ran["ok"], true, "{ran}");
        let job = worker.jobs.get("run-1").unwrap();
        let start = Instant::now();
        let child = loop {
            let (out, _) = job.read_tail();
            if let Some(line) = out.lines().find_map(|l| l.trim().strip_prefix("child=")) {
                break line.trim().to_string();
            }
            assert!(start.elapsed() < Duration::from_secs(10), "no output: {out}");
            thread::sleep(Duration::from_millis(20));
        };
        assert!(job.exit().is_none(), "still running before the session ends");

        worker.jobs.stop_all();
        let start = Instant::now();
        while job.exit().is_none() {
            assert!(start.elapsed() < Duration::from_secs(10), "still running after the session ended");
            thread::sleep(Duration::from_millis(50));
        }
        assert!(!job.output.exists(), "its output is removed");
        assert!(worker.jobs.get("run-1").is_none());
        #[cfg(unix)]
        {
            let gone = || !Command::new("kill").args(["-0", &child]).stderr(Stdio::null()).status().unwrap().success();
            let start = Instant::now();
            while !gone() {
                assert!(start.elapsed() < Duration::from_secs(10), "sleep {child} still runs");
                thread::sleep(Duration::from_millis(50));
            }
        }
        #[cfg(windows)]
        let _ = child;
    }

    #[test]
    fn the_agent_stops_a_background_command_and_can_still_read_it() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut worker, asked) = worker(tmp.path(), Answer::Allow);
        fs::create_dir_all(tmp.path().join("home")).unwrap();
        #[cfg(unix)]
        let command = "echo up && sleep 60";
        #[cfg(windows)]
        let command = "echo up && ping -n 60 127.0.0.1 > NUL";
        let ran = file(&mut worker, "t1", json!({"kind": "host_run", "command": command, "wait": 0}));
        assert_eq!(ran["ok"], true, "{ran}");
        let job = worker.jobs.get("run-1").unwrap();
        let start = Instant::now();
        while !job.read_tail().0.contains("up") {
            assert!(start.elapsed() < Duration::from_secs(10), "no output");
            thread::sleep(Duration::from_millis(20));
        }

        let stopped = file(&mut worker, "t2", json!({"kind": "host_stop", "id": "run-1"}));
        assert_eq!(stopped["ok"], true, "{stopped}");
        assert!(stopped["message"].as_str().unwrap().starts_with("stopped `"), "{stopped}");
        assert!(job.exit().is_some_and(|info| !info.success), "it ended");
        let read = file(&mut worker, "t3", json!({"kind": "host_capture", "id": "run-1"}));
        assert!(read["text"].as_str().unwrap().contains("up"), "{read}");

        let again = file(&mut worker, "t4", json!({"kind": "host_stop", "id": "run-1"}));
        assert!(again["message"].as_str().unwrap().contains("had already ended"), "{again}");
        let unknown = file(&mut worker, "t5", json!({"kind": "host_stop", "id": "run-9"}));
        assert_eq!(unknown["ok"], false, "{unknown}");
        assert_eq!(asked.lock().unwrap().len(), 1, "only the command itself was asked about");
    }

    #[test]
    fn a_long_output_is_read_from_its_end() {
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("big.out");
        let line = "x".repeat(99) + "\n";
        let mut text = line.repeat(usize::try_from(MAX_RUN_READ).unwrap() / line.len() + 10);
        text.push_str("the end\n");
        fs::write(&output, &text).unwrap();
        let job = BackgroundJob {
            command: "make".into(),
            dir: "/".into(),
            output: output.clone(),
            status: Arc::default(),
            pid: 0,
        };
        let (tail, dropped) = job.read_tail();
        assert!(dropped);
        assert!(tail.len() as u64 <= MAX_RUN_READ && tail.ends_with("the end\n"));
        assert!(tail.starts_with(&line), "from a whole line");

        fs::write(&output, "short\n").unwrap();
        assert_eq!(job.read_tail(), ("short\n".to_string(), false));
    }

    #[test]
    fn with_auto_approve_on_commands_run_and_panes_are_read_without_asking() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut worker, asked) = worker(tmp.path(), Answer::Deny);
        let (tern, calls) = fake_tern("pane text");
        worker.tern = Some(tern);
        worker.auto.store(true, Ordering::Relaxed);
        fs::create_dir_all(tmp.path().join("home/proj")).unwrap();

        worker.take("a1", json!({"kind": "host_run", "command": "echo auto-ran", "path": "~/proj", "wait": 5}));
        let result_path = tmp.path().join("policy/results/a1.json");
        let start = Instant::now();
        while !result_path.exists() {
            assert!(start.elapsed() < Duration::from_secs(5), "background command did not finish in time");
            worker.round(&AtomicBool::new(false));
            thread::sleep(Duration::from_millis(20));
        }
        let ran: Value = serde_json::from_str(&fs::read_to_string(&result_path).unwrap()).unwrap();
        assert_eq!(ran["ok"], true, "{ran}");
        assert!(ran["text"].as_str().unwrap().contains("auto-ran"), "{ran}");

        let read = file(&mut worker, "a2", json!({"kind": "host_capture", "id": "42"}));
        assert_eq!(read["ok"], true, "{read}");
        assert!(calls.lock().unwrap().iter().any(|c| c.starts_with("capture 42")), "{:?}", calls.lock().unwrap());
        assert!(asked.lock().unwrap().is_empty(), "nothing was asked");

        // Off again: the pane read while it was on is asked about (and here denied).
        worker.auto.store(false, Ordering::Relaxed);
        let again = file(&mut worker, "a3", json!({"kind": "host_capture", "id": "42"}));
        assert!(again["message"].as_str().unwrap().contains("declined"), "{again}");
        assert_eq!(asked.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_request_of_a_session_that_is_gone_is_asked_here_never_approved_unasked() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut worker, asked) = worker(tmp.path(), Answer::Allow);
        worker.auto.store(true, Ordering::Relaxed);
        let (tern, calls) = fake_tern("pane text");
        worker.tern = Some(tern);
        worker.own_pane = Some("11".into());

        // This session approves its own agent's host actions without asking, not another's.
        let read = file(&mut worker, "s1", json!({"kind": "host_capture", "id": "42", "session": "99"}));
        assert_eq!(read["ok"], true, "{read}");
        assert_eq!(asked.lock().unwrap().len(), 1, "asked here");
        assert!(calls.lock().unwrap().iter().any(|c| c.starts_with("capture 42")));
        let own = file(&mut worker, "s2", json!({"kind": "host_capture", "id": "42", "session": "1"}));
        assert_eq!(own["ok"], true, "{own}");
        assert_eq!(asked.lock().unwrap().len(), 1, "its own: approved without asking");
        // Its command would not open beside this session's pane.
        assert_eq!(worker.asker_pane(), Some("11".into()));
        worker.asker = Some("99".into());
        assert_eq!(worker.asker_pane(), None);
    }

    #[test]
    fn a_command_runs_in_a_pane_when_the_person_chooses_pane() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut worker, asked) = worker(tmp.path(), Answer::AllowInPane);
        let (tern, calls) = fake_tern("compose output");
        worker.tern = Some(tern);
        worker.own_pane = Some("11".into());
        fs::create_dir_all(tmp.path().join("home/proj")).unwrap();
        let dir = dunce::canonicalize(tmp.path().join("home/proj")).unwrap();

        let ran = file(
            &mut worker,
            "r1",
            json!({"kind": "host_run", "command": "docker compose logs -f", "path": "~/proj", "reason": "to see the error", "layout": "float", "wait": 0}),
        );
        assert_eq!(ran["ok"], true, "{ran}");
        let text = ran["text"].as_str().unwrap();
        assert!(text.contains("Tern pane 77") && text.contains("host_capture"), "{text}");
        let question = asked.lock().unwrap()[0].clone();
        assert!(
            question.starts_with("Sandbox 'claude-proj' asks to run a command on this computer, outside the sandbox:")
        );
        assert!(question.contains("\n\n$ docker compose logs -f\n\n") && question.contains(&dir.display().to_string()));
        assert!(question.contains("\u{201c}to see the error\u{201d}"), "{question}");
        assert!(question.contains("Run in pane"), "{question}");
        let split = calls.lock().unwrap().iter().find(|c| c.starts_with("split")).cloned().unwrap();
        assert!(split.starts_with(&format!("split 11 right --json --cwd {} -- ", dir.display())), "{split}");
        let after: Vec<String> =
            calls.lock().unwrap().iter().skip_while(|c| !c.starts_with("split")).skip(1).cloned().collect();
        assert_eq!(after[..2], ["pip 77 --over 11", "focus 11"], "floated over sand's pane, keys back there");

        // The pane it runs in is the agent's to read, with no second question.
        let read = file(&mut worker, "c1", json!({"kind": "host_capture", "id": "77", "scrollback": true}));
        assert_eq!(read["ok"], false, "the fake lists no pane 77: {read}");
        assert_eq!(asked.lock().unwrap().len(), 1);
        assert!(worker.readable.contains(&(77, true)));
    }

    #[test]
    fn with_allow_all_in_pane_commands_open_in_a_pane_without_asking() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut worker, asked) = worker(tmp.path(), Answer::Deny);
        let (tern, calls) = fake_tern("compose output");
        worker.tern = Some(tern);
        worker.own_pane = Some("11".into());
        worker.auto.store(true, Ordering::Relaxed);
        worker.auto_pane.store(true, Ordering::Relaxed);
        fs::create_dir_all(tmp.path().join("home/proj")).unwrap();

        let ran =
            file(&mut worker, "p1", json!({"kind": "host_run", "command": "docker ps", "path": "~/proj", "wait": 0}));
        assert_eq!(ran["ok"], true, "{ran}");
        assert!(ran["text"].as_str().unwrap().contains("Tern pane 77"), "{ran}");
        assert!(calls.lock().unwrap().iter().any(|c| c.starts_with("split 11 down")), "{:?}", calls.lock().unwrap());
        assert!(asked.lock().unwrap().is_empty(), "nothing was asked");

        // Outside a Tern pane there is none to open: it runs in the background.
        worker.own_pane = None;
        let bg =
            file(&mut worker, "p2", json!({"kind": "host_run", "command": "echo bg", "path": "~/proj", "wait": 0}));
        assert!(bg["text"].as_str().unwrap_or_default().contains("in the background"), "{bg}");
        assert_eq!(calls.lock().unwrap().iter().filter(|c| c.starts_with("split")).count(), 1, "no second pane");
        assert!(asked.lock().unwrap().is_empty());
    }

    #[test]
    fn a_floating_command_reuses_an_idle_float_the_agent_opened() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut worker, asked) = worker(tmp.path(), Answer::AllowInPane);
        fs::create_dir_all(tmp.path().join("home")).unwrap();
        worker.own_pane = Some("11".into());
        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = calls.clone();
        let splits = std::sync::atomic::AtomicU64::new(0);
        // Pane 90 is the user's own float over sand's; 77 the one the agent's command opens.
        worker.tern = Some(Box::new(move |args: &[&str]| {
            seen.lock().unwrap().push(args.join(" "));
            if args[0] == "split" {
                splits.fetch_add(1, Ordering::Relaxed);
            }
            let opened = splits.load(Ordering::Relaxed);
            match args {
                ["ls", "--json"] => Ok(format!(
                    r#"{{"sessions":[{{"id":1,"name":"s","tabs":[{{"number":1,"blocks":[
                    {{"id":11,"title":"Claude Code","focused":true}},
                    {{"id":90,"title":"mine","pip":{{"owner":11,"corner":"br"}}}}{}]}}]}}]}}"#,
                    if opened > 0 { r#",{"id":77,"title":"logs","pip":{"owner":11,"corner":"tr"}}"# } else { "" }
                )),
                ["split", "11", "right", ..] => Ok(format!(r#"{{"block": {}}}"#, 76 + opened)),
                ["pip", ..] | ["focus", "11"] | ["run", "77", _] => Ok(String::new()),
                _ => Err(format!("unexpected tern {}", args.join(" "))),
            }
        }));
        let float = json!({"kind": "host_run", "command": "make test", "layout": "float", "wait": 0});
        let said = asked.clone();
        worker.confirm = Box::new(move |q| {
            said.lock().unwrap().push(q.to_string());
            Answer::AllowInPane
        });

        // The first opens a float, whose script marks when the command has ended.
        let first = file(&mut worker, "f1", float.clone());
        assert_eq!(first["ok"], true, "{first}");
        let done = worker.floats[&77].done.clone();
        let split = calls.lock().unwrap().iter().find(|c| c.starts_with("split")).cloned().unwrap();
        assert!(
            split.contains(&format!(
                "\nmake test\n__sand_rc=$?\nprintf '%s\\n' \"$__sand_rc\" > {}\nexec ",
                crate::sbx::shell_quote(&done.display().to_string())
            )),
            "{split}"
        );
        let data = dunce::canonicalize(tmp.path()).unwrap().join("data");
        assert!(done.starts_with(data), "in sand's own directory, out of the sandbox's reach");

        // While it runs, another float opens beside it; the user's own float is never taken.
        let busy = file(&mut worker, "f2", float.clone());
        assert!(busy["text"].as_str().unwrap().contains("Tern pane 78"), "{busy}");
        assert!(!calls.lock().unwrap().iter().any(|c| c.starts_with("run")));

        // Once its command has ended, the next one runs there.
        fs::write(&done, "0\n").unwrap();
        calls.lock().unwrap().clear();
        let reused =
            file(&mut worker, "f3", json!({"kind": "host_run", "command": "make lint", "layout": "float", "wait": 0}));
        assert_eq!(reused["ok"], true, "{reused}");
        assert!(reused["text"].as_str().unwrap().contains("Tern pane 77 floating over sand's"), "{reused}");
        let called = calls.lock().unwrap().clone();
        assert!(!called.iter().any(|c| c.starts_with("split")), "{called:?}");
        let run = called.iter().find(|c| c.starts_with("run 77 ")).unwrap();
        let script = worker.floats[&77].done.with_extension("sh");
        assert!(run.ends_with(&format!(" -i {}", crate::sbx::shell_quote(&script.display().to_string()))), "{run}");
        let body = fs::read_to_string(&script).unwrap();
        assert!(body.contains("\nmake lint\n__sand_rc=$?\n") && body.starts_with("trap true INT\ncd "), "{body}");
        assert!(!done.exists(), "busy again until make lint ends");

        // A split, or a float in another corner, opens a new pane.
        fs::write(&worker.floats[&77].done, "0\n").unwrap();
        calls.lock().unwrap().clear();
        let cornered = file(
            &mut worker,
            "f4",
            json!({"kind": "host_run", "command": "ls", "layout": "float", "corner": "bl", "wait": 0}),
        );
        assert_eq!(cornered["ok"], true, "{cornered}");
        assert!(calls.lock().unwrap().iter().any(|c| c.starts_with("split")));
    }

    #[test]
    fn a_command_can_run_split_beside_sands_pane_or_its_own() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut worker, asked) = worker(tmp.path(), Answer::AllowInPane);
        let (tern, calls) = fake_tern("");
        worker.tern = Some(tern);
        worker.own_pane = Some("11".into());
        fs::create_dir_all(tmp.path().join("home")).unwrap();

        let ran = file(
            &mut worker,
            "r1",
            json!({"kind": "host_run", "command": "npm run dev", "layout": "right", "wait": 0}),
        );
        assert_eq!(ran["ok"], true, "{ran}");
        assert!(ran["text"].as_str().unwrap().contains("Tern pane 77 split to the right of sand's"), "{ran}");
        let after: Vec<String> =
            calls.lock().unwrap().iter().skip_while(|c| !c.starts_with("split")).skip(1).cloned().collect();
        assert_eq!(after, ["focus 11", "ls --json"], "left as a split, keys back in sand's pane");

        // Beside a pane an earlier command opened: a layout of the agent's own panes.
        calls.lock().unwrap().clear();
        let seen = asked.clone();
        worker.confirm = Box::new(move |q| {
            seen.lock().unwrap().push(q.to_string());
            Answer::AllowInPane
        });
        let below = file(
            &mut worker,
            "r2",
            // No layout given: a split below.
            json!({"kind": "host_run", "command": "docker compose logs -f", "beside": "77", "wait": 0}),
        );
        assert_eq!(below["ok"], true, "{below}");
        assert!(below["text"].as_str().unwrap().contains("Tern pane 78 (140×40) split below pane 77"), "{below}");
        assert!(
            calls.lock().unwrap().iter().any(|c| c.starts_with("split 77 down --json")),
            "{:?}",
            calls.lock().unwrap()
        );

        // A shell always follows the command, on its own line, even one that ends at once.
        calls.lock().unwrap().clear();
        let shelled = file(&mut worker, "rs", json!({"kind": "host_run", "command": "make test # all", "wait": 0}));
        assert_eq!(shelled["ok"], true, "{shelled}");
        assert!(shelled["text"].as_str().unwrap().contains("login shell stays open"), "{shelled}");
        let split = calls.lock().unwrap().iter().find(|c| c.starts_with("split")).cloned().unwrap();
        assert!(!split.contains("--keep-open"), "{split}");
        let shell = std::env::var("SHELL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/sh".into());
        assert!(
            split.contains("trap true INT\nmake test # all\n__sand_rc=$?\n")
                && split.ends_with(&format!("\nexec {} -il", crate::sbx::shell_quote(&shell))),
            "{split}"
        );

        for (id, extra) in [
            ("r3", json!({"layout": "tab"})),
            ("r4", json!({"beside": "5"})),
            ("r5", json!({"layout": "down", "corner": "tl"})),
            ("r6", json!({"corner": "middle"})),
        ] {
            let mut request = json!({"kind": "host_run", "command": "ls", "wait": 0});
            request.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            let refused = file(&mut worker, id, request);
            assert_eq!(refused["ok"], false, "{id}: {refused}");
        }
        assert_eq!(asked.lock().unwrap().len(), 3, "refused without asking");
    }

    #[test]
    fn commands_that_could_hide_part_of_themselves_are_refused_unasked() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut worker, asked) = worker(tmp.path(), Answer::Allow);
        let (tern, calls) = fake_tern("");
        worker.tern = Some(tern);
        worker.own_pane = Some("11".into());
        let long = "x".repeat(301);
        for (i, command) in
            ["", "ls\nrm -rf ~", "echo \u{202e}fdp.exe", "echo a\u{200b}b", "echo \u{1b}[2J", long.as_str()]
                .iter()
                .enumerate()
        {
            let result = file(&mut worker, &format!("r{i}"), json!({"kind": "host_run", "command": command}));
            assert_eq!(result["ok"], false, "{command:?}: {result}");
        }
        let missing = file(&mut worker, "rd", json!({"kind": "host_run", "command": "ls", "path": "/no/such/dir"}));
        assert!(missing["message"].as_str().unwrap().ends_with("is not a directory"), "{missing}");
        assert!(asked.lock().unwrap().is_empty());
        assert!(!calls.lock().unwrap().iter().any(|c| c.starts_with("split")));
    }

    #[test]
    fn a_declined_command_does_not_run() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut worker, _) = worker(tmp.path(), Answer::Deny);
        let (tern, calls) = fake_tern("");
        worker.tern = Some(tern);
        worker.own_pane = Some("11".into());
        // No workspace recorded: commands run in the home directory by default.
        fs::create_dir_all(tmp.path().join("home")).unwrap();
        let declined = file(&mut worker, "r1", json!({"kind": "host_run", "command": "make deploy"}));
        assert_eq!((declined["ok"].as_bool(), declined["allowed"].as_bool()), (Some(true), Some(false)));
        let again = file(&mut worker, "r2", json!({"kind": "host_run", "command": "make deploy"}));
        assert!(again["message"].as_str().unwrap().ends_with("a moment ago"), "{again}");
        assert!(!calls.lock().unwrap().iter().any(|c| c.starts_with("split")));
    }

    #[test]
    fn browser_requires_explicit_approval_even_for_auto_approved_sessions() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut worker, asked) = worker(tmp.path(), Answer::Deny);
        worker.own_pane = Some("7".into());
        worker.tern = Some(Box::new(|_| panic!("must not run")));
        worker.auto.store(true, Ordering::Relaxed);
        for url in ["file:///etc/hosts", "javascript:void(0)", "http://user:pass@host", "https://a\\b", "https://a\nb"]
        {
            assert!(!worker.browser(Some(&json!({"op":"open","url":url}))).ok);
        }
        assert!(!worker.browser(Some(&json!({"op":"snapshot","block":7}))).ok);
        assert!(asked.lock().unwrap().is_empty());
        assert!(!worker.browser(Some(&json!({"op":"open","url":"https://example.com"}))).ok);
        assert_eq!(asked.lock().unwrap().len(), 1);
    }

    #[test]
    fn browser_only_drives_its_own_previews_and_rechecks_after_approval() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut worker, _) = worker(tmp.path(), Answer::Allow);
        worker.own_pane = Some("7".into());
        let asked = Arc::new(Mutex::new(Vec::new()));
        let heard = asked.clone();
        worker.confirm = Box::new(move |question| {
            heard.lock().unwrap().push(question.to_owned());
            Answer::Allow
        });
        fn element(name: &str) -> Value {
            json!({"tree":{"role":"document","children":[{"role":"textbox","name":name,"ref":"e1"}]}})
        }
        worker.tern = Some(Box::new(|args| {
            assert_eq!(args[0], "browser");
            let op: Value = serde_json::from_str(args[1]).unwrap();
            let reply = match op["op"].as_str().unwrap() {
                "open" => {
                    assert_eq!(op["owner"], 7);
                    assert!(op.get("profile").is_none());
                    json!({"block":42})
                }
                "blocks" => json!({"blocks":[{"block":42,"owner":7,"url":"http://localhost:3000/"}]}),
                "act" => {
                    assert_eq!(op, json!({"op":"act","block":42,"action":"fill","ref":"e1","text":"private"}));
                    json!({"done":true})
                }
                "capture" => json!({"data":"AQID"}),
                "snapshot" if op["root"] == "e1" => element("API\u{202e} token"),
                "snapshot" => json!({"tree":"untrusted"}),
                "close" => json!({}),
                _ => panic!("unexpected {op}"),
            };
            Ok(json!({"ok":reply}).to_string())
        }));
        let open = json!({"op":"open","url":"http://localhost:3000/"});
        assert!(!worker.browser(Some(&json!({"op":"open","url":"https://example.com","profile":null}))).ok);
        assert!(worker.browser(Some(&open)).ok);
        assert!(worker.browser(Some(&json!({"op":"snapshot","block":42}))).ok);
        assert_eq!(worker.browser(Some(&json!({"op":"screenshot","block":42}))).text.as_deref(), Some("AQID"));
        let act = json!({"op":"act","block":42,"action":"fill","ref":"e1","text":"private"});
        let path = tmp.path().join("br1.json");
        fs::write(&path, json!({"kind":"browser","browser":act}).to_string()).unwrap();
        let Intake::Request(request) = read_request_file(&path) else { panic!("invalid browser request") };
        assert_eq!(file(&mut worker, "br1", request)["ok"], true);
        let question = asked.lock().unwrap().last().unwrap().clone();
        assert!(
            question
                .contains(r#"fill the "textbox" the page names "API\u{202e} token", with "private", in preview 42?"#),
            "{question}"
        );
        assert!(!worker.browser(Some(&json!({"op":"act","block":42,"action":"click","ref":"body"}))).ok);
        assert!(!fs::read_to_string(&worker.log).unwrap().contains("private"));
        let close = json!({"op":"close","block":42});
        assert!(worker.browser(Some(&close)).ok);
        assert!(!worker.browser(Some(&close)).ok);
        assert!(worker.browser(Some(&open)).ok);
        let count = std::cell::Cell::new(0);
        worker.tern = Some(Box::new(move |args| {
            if args[1].contains("snapshot") {
                return Ok(json!({"ok":element("Token")}).to_string());
            }
            assert!(args[1].contains("blocks"));
            count.set(count.get() + 1);
            let owner = if count.get() == 1 { 7 } else { 9 };
            Ok(json!({"ok":{"blocks":[{"block":42,"owner":owner,"url":"https://example.com/"}]}}).to_string())
        }));
        assert!(!worker.browser(Some(&act)).ok);
        // The same ref now names something else than what was approved.
        let reads = std::cell::Cell::new(0);
        worker.tern = Some(Box::new(move |args| {
            let op: Value = serde_json::from_str(args[1]).unwrap();
            let reply = match op["op"].as_str().unwrap() {
                "blocks" => json!({"blocks":[{"block":42,"owner":7,"url":"https://example.com/"}]}),
                "snapshot" => {
                    reads.set(reads.get() + 1);
                    element(if reads.get() == 1 { "Cancel" } else { "Delete" })
                }
                _ => panic!("must not run {op}"),
            };
            Ok(json!({"ok":reply}).to_string())
        }));
        let changed = worker.browser(Some(&json!({"op":"act","block":42,"action":"click","ref":"e1"})));
        assert!(changed.message.contains("changed"), "{}", changed.message);
    }

    #[test]
    fn without_tern_on_the_host_panes_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut worker, asked) = worker(tmp.path(), Answer::Allow);
        for (id, kind) in [("l1", "tern_ls"), ("c1", "host_capture")] {
            let result = file(&mut worker, id, json!({"kind": kind, "id": "42"}));
            assert_eq!(result["ok"], false);
            assert!(result["message"].as_str().unwrap().contains("does not run in a Tern pane"), "{result}");
        }
        assert!(asked.lock().unwrap().is_empty());
    }

    #[test]
    fn mcp_browser_screenshot_round_trips_through_the_request_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let requests = tmp.path().join("requests");
        fs::create_dir_all(&requests).unwrap();
        let (mut worker, _) = worker(tmp.path(), Answer::Allow);
        worker.own_pane = Some("7".into());
        worker.previews.insert(42);
        worker.tern = Some(Box::new(|args| {
            let op: Value = serde_json::from_str(args[1]).unwrap();
            let reply = match op["op"].as_str() {
                Some("blocks") => json!({"blocks":[{"block":42,"owner":7,"url":"http://localhost:3000/"}]}),
                Some("capture") => {
                    assert_eq!(op["format"], "jpeg");
                    json!({"data":"/9j/2Q==","mime":"image/jpeg"})
                }
                _ => panic!("unexpected {op}"),
            };
            Ok(json!({"ok":reply}).to_string())
        }));
        let script = tmp.path().join("sand.mjs");
        fs::write(&script, include_str!("../assets/mcp/sand.mjs")).unwrap();
        let Ok(mut server) = Command::new("node")
            .arg(script)
            .env("SAND_REQUESTS_DIR", &requests)
            .env("SAND_POLICY_DIR", tmp.path().join("policy"))
            .env("SAND_ASK_ON_HOST", "1")
            .env("SAND_SESSION", "1")
            .env("SAND_WAIT_MS", "10000")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
        else {
            eprintln!("node is not installed; skipped");
            return;
        };
        let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"tern_browser_screenshot","arguments":{"block":42}}});
        writeln!(server.stdin.take().unwrap(), "{request}").unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let request = fs::read_dir(&requests).unwrap().flatten().find_map(|file| {
                let Intake::Request(value) = read_request_file(&file.path()) else { return None };
                Some((file.path(), value))
            });
            if let Some((path, value)) = request {
                worker.take(path.file_stem().unwrap().to_str().unwrap(), value);
                break;
            }
            assert!(Instant::now() < deadline, "MCP server did not file a request");
            thread::sleep(Duration::from_millis(25));
        }
        let output = server.wait_with_output().unwrap();
        let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(reply["result"]["content"], json!([{"type":"image","data":"/9j/2Q==","mimeType":"image/jpeg"}]));
        assert!(!fs::read_to_string(&worker.log).unwrap().contains("/9j/2Q=="));
    }

    #[test]
    fn the_mcp_server_waits_for_the_pane_sand_read() {
        use std::io::{BufRead, BufReader};
        let tmp = tempfile::tempdir().unwrap();
        let (requests, results) = (tmp.path().join("requests"), tmp.path().join("policy/results"));
        fs::create_dir_all(&requests).unwrap();
        fs::create_dir_all(&results).unwrap();
        let script = tmp.path().join("sand.mjs");
        fs::write(&script, include_str!("../assets/mcp/sand.mjs")).unwrap();
        // sand's side: answers each request it finds.
        let answering = {
            let (requests, results) = (requests.clone(), results.clone());
            thread::spawn(move || {
                let mut answered = 0;
                // A deadline, not a count: starting node can take seconds on a slow runner.
                let deadline = Instant::now() + Duration::from_secs(60);
                while Instant::now() < deadline {
                    for entry in fs::read_dir(&requests).unwrap().flatten() {
                        let Ok(text) = fs::read_to_string(entry.path()) else { continue };
                        let Ok(request) = serde_json::from_str::<Request>(&text) else { continue };
                        let outcome = match request.kind.as_deref() {
                            Some("host_capture") if request.id.as_deref() == Some("42") => {
                                Outcome::read("read".into(), format!("pane 42, scrollback {:?}", request.scrollback))
                            }
                            _ => Outcome::done("reading pane 7: declined on the host".into()),
                        };
                        write_json(&results.join(entry.file_name()), &outcome).unwrap();
                        fs::remove_file(entry.path()).unwrap();
                        answered += 1;
                    }
                    if answered == 2 {
                        return;
                    }
                    thread::sleep(Duration::from_millis(25));
                }
            })
        };
        let node = |args: &[&str]| {
            Command::new("node")
                .arg(&script)
                .args(args)
                // The tests may run in a sandbox of sand's, which sets it.
                .env_remove("SAND_ASK_ON_HOST")
                .env("SAND_REQUESTS_DIR", &requests)
                .env("SAND_POLICY_DIR", tmp.path().join("policy"))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
        };
        let Ok(mut server) = node(&[]) else {
            eprintln!("node is not installed; skipped");
            return;
        };
        let mut stdin = server.stdin.take().unwrap();
        for message in [
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": {"name": "host_capture", "arguments": {"id": "42", "scrollback": true}}}),
        ] {
            writeln!(stdin, "{message}").unwrap();
        }
        drop(stdin);
        let answers: Vec<Value> = BufReader::new(server.stdout.take().unwrap())
            .lines()
            .map(|l| serde_json::from_str(&l.unwrap()).unwrap())
            .collect();
        server.wait().unwrap();
        let names: Vec<&str> =
            answers[0]["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["request_mount", "tern_ls", "host_capture", "host_run", "host_stop"]);
        assert_eq!(answers[1]["result"]["content"][0]["text"], "pane 42, scrollback Some(true)");
        assert_eq!(answers[1]["result"]["isError"], false);

        // The mod's way in: one call on the command line, its result printed.
        let called = node(&["call", "host_capture", r#"{"id":"7"}"#]).unwrap().wait_with_output().unwrap();
        let result: Value = serde_json::from_slice(&called.stdout).unwrap();
        assert_eq!(result["content"][0]["text"], "reading pane 7: declined on the host");
        assert_eq!(result["isError"], false);
        let refused = node(&["call", "host_capture", r#"{"id":"a/b"}"#]).unwrap().wait_with_output().unwrap();
        let refused: Value = serde_json::from_slice(&refused.stdout).unwrap();
        assert_eq!(refused["isError"], true);
        answering.join().unwrap();
    }

    #[test]
    fn mount_requests_are_told_to_a_session_that_draws_its_own_ui() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut worker, _) = worker(tmp.path(), Answer::Deny);
        let told = Arc::new(Mutex::new(Vec::new()));
        let heard = told.clone();
        worker.told = Some(Box::new(move |asked: &Asked, outcome: &Outcome| {
            heard.lock().unwrap().push((asked.clone(), outcome.allowed));
        }));
        let request = json!({"kind": "mount", "path": tmp.path().to_string_lossy(), "mode": "ro"});
        file(&mut worker, "r1", request.clone());
        assert_eq!(*told.lock().unwrap(), [(Asked::Mount(tmp.path().to_string_lossy().into_owned()), false)]);
        assert!(tmp.path().join("policy/results/r1.json").exists(), "the result is written as for the mod");
        // Another session's agent asked: that session is told, not this one.
        let mut theirs = request;
        theirs["session"] = json!("99");
        file(&mut worker, "r2", theirs);
        assert_eq!(told.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_mount_the_person_asked_for_needs_no_second_question() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut worker, asked) = worker(tmp.path(), Answer::Deny);
        let told = Arc::new(Mutex::new(Vec::new()));
        let heard = told.clone();
        worker.told = Some(Box::new(move |asked: &Asked, outcome: &Outcome| {
            heard.lock().unwrap().push((asked.clone(), outcome.allowed));
        }));
        let (tx, rx) = std::sync::mpsc::channel();
        worker.answers = Some(rx);
        fs::create_dir_all(tmp.path().join("notes")).unwrap();
        let dir = format!("{}:ro", tmp.path().join("notes").display());
        tx.send(Answered::Mount(dir.clone())).unwrap();
        worker.round(&AtomicBool::new(false));
        assert!(asked.lock().unwrap().is_empty(), "/mount is the person's own ask");
        assert_eq!(*told.lock().unwrap(), [(Asked::Mount(dir), true)]);
    }

    #[test]
    fn blocks_are_read_from_the_proxys_403_bodies() {
        let text = "curl: (22) 403\nBlocked by network policy: domain PyPI.org\n  rule: x\n\
                    Approval required for api.github.com.\nBlocked by local rule for evil.test:8443\n\
                    Blocked by network policy: domain pypi.org\nBlocked by local rule for api.github.com";
        let blocks = blocks_in(text);
        assert_eq!(blocks.hosts, ["pypi.org"]);
        assert_eq!(blocks.ruled, ["evil.test:8443", "api.github.com"]);
        assert!(!blocks.org);
        assert!(blocks_in("Blocked by org policy").org);
        assert_eq!(blocks_in("Blocked by network policy: domain *.x"), Blocks::default());
    }

    #[test]
    fn mounts_are_confirmed_with_the_resolved_path_and_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut worker, asked) = worker(tmp.path(), Answer::Allow);
        let notes = worker.dirs.home.join("notes");
        fs::create_dir_all(&notes).unwrap();
        let notes = dunce::canonicalize(&notes).unwrap();

        let outcome = worker.answer_mount("~/notes", Some("ro"), Some("the user asked\nfor their notes"), false);
        let (shown, at) = (notes.display().to_string(), container_path(&notes.display().to_string()));
        assert_eq!(outcome, Outcome::allowed(format!("mounted {shown} (ro) at {at}")));
        let question = asked.lock().unwrap()[0].clone();
        assert!(question.contains(&format!("mount a directory of this computer:\n\n{}\n\nread-only", notes.display())));
        assert!(question.contains("The agent says: \u{201c}the user asked for their notes\u{201d}"), "{question}");
        assert_eq!(worker.summary.lock().unwrap().mounted, vec![format!("{} (ro)", notes.display())]);

        // Declined just now: not asked again. Refused outright, unasked:
        worker.confirm = Box::new(|_| Answer::Deny);
        assert!(!worker.answer_mount("~/notes", None, None, false).allowed);
        assert!(
            worker.answer_mount("~/notes", None, None, false).message.ends_with("declined on the host a moment ago")
        );
        assert!(!worker.answer_mount("~/missing", None, None, false).ok);
        // The command line's suffix names the mode, and wins over `mode`.
        worker.declined.clear();
        worker.confirm = Box::new(|q| if q.contains("read-only") { Answer::Allow } else { Answer::Deny });
        assert_eq!(
            worker.answer_mount("~/notes:ro", Some("rw"), None, false).message,
            format!("mounted {shown} (ro) at {at}")
        );
        assert!(!worker.answer_mount("~/notes:rw", None, None, false).allowed);
        worker.confirm = Box::new(|_| Answer::Deny);
        assert!(!worker.answer_mount("~/notes", Some("rwx"), None, false).ok);
        assert!(!worker.answer_mount("", None, None, false).ok);
        fs::create_dir_all(worker.dirs.sandboxes_dir()).unwrap();
        let data = worker.dirs.data.display().to_string();
        assert!(worker.answer_mount(&data, Some("ro"), None, false).message.contains("never mounted on request"));
        assert_eq!(asked.lock().unwrap().len(), 1);
    }

    #[test]
    fn extra_mounts_become_working_directories() {
        let mut set = MountSet { primary: Some(Mount::rw("/work/proj")), extras: vec![] };
        assert_eq!(working_directories(&set), None);
        set.extras = vec![Mount::rw("/work/lib"), Mount { path: "/docs".into(), mode: Mode::Ro }];
        assert_eq!(
            working_directories(&set),
            Some(json!({ "permissions": { "additionalDirectories": ["/work/lib", "/docs"] } }))
        );
    }

    #[test]
    fn agent_text_is_one_short_line() {
        assert_eq!(one_line("a\n\tb   c\u{1b}[31m"), "a b c [31m");
        assert_eq!(one_line(&"x".repeat(300)).chars().count(), 201);
    }

    #[test]
    fn a_declined_host_is_not_asked_about_again_right_away() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut worker, asked) = worker(tmp.path(), Answer::Deny);
        let declined = worker.answer_allow("example.com:443", false);
        assert_eq!(declined, Outcome::done("example.com:443: declined on the host".into()));
        let again = worker.answer_allow("example.com:443", false);
        assert_eq!(again.message, "example.com:443: declined on the host a moment ago");
        assert_eq!(asked.lock().unwrap().len(), 1);
        assert!(asked.lock().unwrap()[0].contains("Sandbox 'claude-proj' asks for network access to example.com:443"));
    }

    #[test]
    fn requests_that_widen_or_name_unknown_approvals_are_refused_unasked() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut worker, asked) = worker(tmp.path(), Answer::Allow);
        assert!(!worker.answer_allow("*.example.com", false).ok);
        assert!(!worker.answer_allow("a.com,b.com", false).ok);
        assert!(!worker.answer_approval("made-up", Some("once"), false).ok);
        assert!(asked.lock().unwrap().is_empty());
    }

    #[test]
    fn requests_are_read_oldest_first_and_junk_is_cleared() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut worker, _) = worker(tmp.path(), Answer::Deny);
        let requests = tmp.path().join("requests");
        fs::create_dir_all(&requests).unwrap();
        fs::write(requests.join("one.json"), r#"{"host": "a.com", "extra": "dropped"}"#).unwrap();
        fs::write(requests.join("not-json.txt"), "x").unwrap();
        fs::write(requests.join("half.json"), r#"{"host": "#).unwrap();
        let found: Vec<String> = inbox_entries(&requests).into_iter().map(|(id, _)| id).collect();
        assert_eq!(found.len(), 2);
        assert!(!requests.join("not-json.txt").exists());
        // A request that does not parse yet is left for the next look.
        assert_eq!(read_request_file(&requests.join("half.json")), Intake::NotYet);
        let Intake::Request(one) = read_request_file(&requests.join("one.json")) else { panic!("unread") };
        assert!(one.get("extra").is_none(), "only what sand knows is passed on");
        let outcome = file(&mut worker, "one", one);
        assert_eq!(outcome["message"], "a.com: declined on the host");
        assert!(fs::read_to_string(tmp.path().join("log")).unwrap().contains(r#""host":"a.com""#));
    }

    #[test]
    fn only_hosts_sbx_logged_blocked_are_offered() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut worker, asked) = worker(tmp.path(), Answer::Allow);
        let checked = file(
            &mut worker,
            "b1",
            json!({"kind": "blocked", "hosts": ["PyPI.org", "never.example", "pypi.org", "*.x", "evil.test:8443"]}),
        );
        assert_eq!(checked["ok"], true);
        assert_eq!(checked["allowed"], true, "the mod reads `text` only from an allowed result");
        let hosts: Vec<String> = serde_json::from_str(checked["text"].as_str().unwrap()).unwrap();
        assert_eq!(hosts, ["pypi.org", "evil.test:8443"]);
        assert!(asked.lock().unwrap().is_empty(), "a check asks nothing");
        assert!(!worker.log.exists(), "nor is it logged");
        // Unread, every host stays: allowing one checks the log again.
        assert_eq!(
            worker.check_blocked(&["a.dev".into(), "unreadable.example".into()]),
            ["a.dev", "unreadable.example"]
        );
        assert!(worker.check_blocked(&[]).is_empty());

        let (tx, rx) = std::sync::mpsc::channel();
        let told = Arc::new(Mutex::new(Vec::new()));
        let heard = told.clone();
        worker.answers = Some(rx);
        worker.told = Some(Box::new(move |asked: &Asked, _: &Outcome| heard.lock().unwrap().push(asked.clone())));
        tx.send(Answered::Check(vec!["pypi.org".into(), "never.example".into()])).unwrap();
        worker.round(&AtomicBool::new(false));
        let asked = vec!["pypi.org".to_string(), "never.example".to_string()];
        assert_eq!(*told.lock().unwrap(), [Asked::Blocked { asked, blocked: vec!["pypi.org".into()] }]);
    }

    #[test]
    fn only_hosts_sbx_logged_blocked_can_be_allowed() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut worker, asked) = worker(tmp.path(), Answer::Allow);
        // As if from the native UI, already confirmed there: still checked.
        let outcome = worker.answer_allow("never.example", true);
        assert!(!outcome.ok && outcome.message.contains("no record of blocking"), "{outcome:?}");
        assert!(!worker.answer_allow("never.example", false).ok);
        assert!(asked.lock().unwrap().is_empty(), "nothing to ask about");
        assert!(worker.summary.lock().unwrap().allowed.is_empty());
    }

    #[test]
    fn allow_all_for_host_actions_is_kept_in_the_sandboxs_record() {
        let tmp = tempfile::tempdir().unwrap();
        let (worker, _) = worker(tmp.path(), Answer::Allow);
        let dirs = &worker.dirs;
        assert_eq!(kept_auto_approve(dirs, "claude-proj"), None, "no record yet");
        let state = crate::state::SandboxState {
            name: "claude-proj".into(),
            harness: "claude".into(),
            agent: "claude".into(),
            kind: crate::state::Kind::Project,
            mounts: MountSet::default(),
            mcp: vec![],
            template: None,
            image_digest: None,
            declined_digest: None,
            internal_mounts: vec![],
            vertex_secret: None,
            created_at: 0,
            host_actions: None,
        };
        crate::state::save(dirs, &state).unwrap();
        assert_eq!(kept_auto_approve(dirs, "claude-proj"), None, "asks first at first");
        let in_pane = Some(crate::state::HostActions { in_pane: true });
        keep_auto_approve(dirs, "claude-proj", in_pane).unwrap();
        assert_eq!(kept_auto_approve(dirs, "claude-proj"), in_pane);
        let record = fs::read_to_string(dirs.state_file("claude-proj")).unwrap();
        assert!(record.contains("\"host_actions\""), "{record}");
        keep_auto_approve(dirs, "claude-proj", None).unwrap();
        assert_eq!(kept_auto_approve(dirs, "claude-proj"), None, "the toggle turned it off");
        assert!(!fs::read_to_string(dirs.state_file("claude-proj")).unwrap().contains("host_actions"));
    }

    #[test]
    fn mounts_below_a_writable_mount_are_refused_unless_the_person_asked() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut worker, asked) = worker(tmp.path(), Answer::Allow);
        let proj = worker.dirs.home.join("proj");
        fs::create_dir_all(proj.join("docs")).unwrap();
        let proj = dunce::canonicalize(&proj).unwrap();
        let state = crate::state::SandboxState {
            name: "claude-proj".into(),
            harness: "claude".into(),
            agent: "claude".into(),
            kind: crate::state::Kind::Project,
            mounts: MountSet { primary: Some(Mount::rw(&proj)), extras: vec![] },
            mcp: vec![],
            template: None,
            image_digest: None,
            declined_digest: None,
            internal_mounts: vec![],
            vertex_secret: None,
            created_at: 0,
            host_actions: None,
        };
        crate::state::save(&worker.dirs, &state).unwrap();

        let outcome = worker.answer_mount("docs", Some("rw"), None, false);
        assert!(!outcome.ok && outcome.message.contains("can already change"), "{outcome:?}");
        assert!(asked.lock().unwrap().is_empty(), "refused before the dialog");
        // The person's own `/mount` is not the agent's.
        assert!(worker.answer_mount("docs:ro", None, None, true).ok);
    }

    #[cfg(unix)]
    #[test]
    fn links_the_agent_files_are_removed_never_followed() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let precious = tmp.path().join("precious");
        fs::create_dir_all(precious.join("docs")).unwrap();
        fs::write(precious.join("notes.txt"), "keep").unwrap();
        fs::write(precious.join("secret.json"), r#"{"host": "leaked.example"}"#).unwrap();

        let requests = tmp.path().join("requests");
        fs::create_dir_all(&requests).unwrap();
        symlink(&precious, requests.join("dir")).unwrap();
        symlink(precious.join("secret.json"), requests.join("swapped.json")).unwrap();
        fs::write(requests.join("r1.json"), r#"{"host": "bad host"}"#).unwrap();
        let found = inbox_entries(&requests);
        assert_eq!(found.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), ["r1"]);

        assert!(precious.join("docs").is_dir() && precious.join("secret.json").exists());
        assert_eq!(fs::read_to_string(precious.join("notes.txt")).unwrap(), "keep");
        assert!(!requests.join("dir").exists() && !requests.join("swapped.json").exists(), "links are gone");
        assert_eq!(read_plain_file(&precious.join("notes.txt")).as_deref(), Some("keep"));
        symlink(precious.join("secret.json"), requests.join("late.json")).unwrap();
        assert_eq!(read_plain_file(&requests.join("late.json")), None);
    }
}
