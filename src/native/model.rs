//! What the native session shows: the sandbox's setup as sand reports it,
//! then the transcript built from the agent's ACP messages, the plan, a
//! permission waiting for an answer, usage and where the turn is. Pure state;
//! `view` draws it.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::commands::SlashCommand;
use super::files::Link;
use super::images::{Inline, Preview, Reply};
use crate::log::Line;

mod agents;
pub use agents::{AgentState, Subagent};

/// An image pasted into the composer, sent with a prompt.
#[derive(Clone, Debug, PartialEq)]
pub struct Image {
    /// sand's own id for it, never reused: its chip's key, and what removes it.
    pub id: u64,
    pub data: std::sync::Arc<Vec<u8>>,
    pub mime: String,
    pub name: String,
    /// Width and height, when sand can tell.
    pub dims: Option<(u32, u32)>,
    /// Tern's blob for its thumbnail, once sent.
    pub blob: Option<String>,
}

/// What the person sends: text, the files it mentions, and images; and
/// what sand tells the agent with it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Prompt {
    pub text: String,
    pub images: Vec<Image>,
    pub links: Vec<Link>,
    /// sand's notes for the agent (a host allowed since), before the text.
    pub context: Vec<String>,
}

impl Prompt {
    #[cfg(test)]
    pub fn text(text: impl Into<String>) -> Self {
        Self { text: text.into(), ..Self::default() }
    }

    pub fn is_empty(&self) -> bool {
        self.text.trim().is_empty() && self.images.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Entry {
    /// A message of the person's, with the images sent with it.
    User(String, Vec<Image>),
    Agent(Reply),
    Image(Inline),
    Thought(Thought),
    Tool(ToolCall),
    /// Something sand says, such as a cancelled turn.
    Notice(String),
    /// The end of a turn: how long it took and what it cost.
    TurnEnd(TurnUsage),
    /// Where a resumed session's earlier conversation ends.
    Resumed(String),
    /// A subagent launched here, by its session's id.
    Subagent(String),
    /// A subagent ended after the conversation went on past its launch.
    AgentEnded {
        id: String,
        state: AgentState,
        took: Option<Duration>,
    },
}

/// A note above the composer about something that happened while the pane was hidden.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note {
    pub text: String,
    /// `success`, `warning` or `error`.
    pub tone: &'static str,
}

/// A session the agent can resume (ACP's `session/list`), or one of another
/// harness, which it can continue from its transcript.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionEntry {
    pub id: String,
    pub title: Option<String>,
    pub cwd: Option<String>,
    /// When it last changed, as the agent says (ISO 8601).
    pub updated: Option<String>,
    /// The model it last used, from its transcript.
    pub model: Option<String>,
    pub branch: Option<String>,
    pub sandbox: Option<String>,
    /// Latest provider key accepted by `sand open`. This may differ from
    /// the first session id, which stays visible across provider changes.
    pub reopen: Option<String>,
    /// Another harness's (`codex` in Claude Code), whose session this agent cannot resume.
    pub harness: Option<String>,
}

impl SessionEntry {
    pub fn parse(session: &Value) -> Option<Self> {
        let text = |key: &str| session[key].as_str().filter(|v| !v.is_empty()).map(str::to_string);
        Some(Self {
            id: text("sessionId")?,
            title: text("title"),
            cwd: text("cwd"),
            updated: text("updatedAt"),
            ..Self::default()
        })
    }

    pub fn label(&self) -> String {
        self.title.clone().unwrap_or_else(|| format!("Session {}", self.id.chars().take(8).collect::<String>()))
    }
}

/// The session picker `/sessions` and `/resume` open.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionPicker {
    pub sessions: Vec<SessionEntry>,
    /// Conversations from other projects always open in a separate pane.
    pub all: bool,
    /// The search typed into it.
    pub query: String,
    /// The highlighted session, by index into [`SessionPicker::matches`].
    pub selected: usize,
    pub loading: bool,
    pub error: Option<String>,
    /// The session open now, marked current.
    pub current: Option<String>,
    /// When the agent listed them (Unix seconds): their ages count from it.
    pub listed_at: Option<i64>,
}

impl SessionPicker {
    /// The sessions the search matches, in the agent's order, as indexes into
    /// `sessions` with the label's matched ranges (UTF-16): every word of the
    /// query found in the label, the directory or the id, ignoring case.
    pub fn matches(&self) -> Vec<(usize, Vec<[usize; 2]>)> {
        let words: Vec<&str> = self.query.split_whitespace().collect();
        self.sessions
            .iter()
            .enumerate()
            .filter_map(|(i, session)| {
                let label = session.label();
                let mut hits = Vec::new();
                for word in &words {
                    match find_ignoring_case(&label, word) {
                        Some(hit) => hits.push(hit),
                        None => {
                            let elsewhere = [
                                session.cwd.as_deref(),
                                Some(&session.id),
                                session.harness.as_deref(),
                                session.model.as_deref(),
                                session.branch.as_deref(),
                                session.sandbox.as_deref(),
                                session.reopen.as_deref(),
                            ]
                            .into_iter()
                            .flatten()
                            .any(|hay| find_ignoring_case(hay, word).is_some());
                            if !elsewhere {
                                return None;
                            }
                        }
                    }
                }
                hits.sort_unstable();
                Some((i, hits))
            })
            .collect()
    }

    /// Puts the sessions newest first, those of every harness together. A
    /// highlight the person moved stays on its session; else it stays on top.
    pub fn sort_newest_first(&mut self) {
        let chosen = self.chosen().filter(|_| self.selected > 0).map(|s| (s.id.clone(), s.harness.clone()));
        let at = |s: &SessionEntry| s.updated.as_deref().and_then(unix_seconds).unwrap_or(i64::MIN);
        self.sessions.sort_by_key(|s| std::cmp::Reverse(at(s)));
        // The highlight stays on the session it was on.
        if let Some(chosen) = chosen
            && let Some(row) = self
                .matches()
                .iter()
                .position(|(i, _)| (&self.sessions[*i].id, &self.sessions[*i].harness) == (&chosen.0, &chosen.1))
        {
            self.selected = row;
        }
    }

    /// The highlighted session, if any matches.
    pub fn chosen(&self) -> Option<&SessionEntry> {
        let matches = self.matches();
        let (i, _) = matches.get(self.selected.min(matches.len().checked_sub(1)?))?;
        self.sessions.get(*i)
    }

    /// Moves the highlight `by` rows through the matches, wrapping around.
    pub fn step(&mut self, by: isize) {
        let count = self.matches().len() as isize;
        if count > 0 {
            self.selected = (self.selected.min(count as usize - 1) as isize + by).rem_euclid(count) as usize;
        }
    }

    /// How long before the listing `session` last changed: `now`, `5m`,
    /// `3h`, `2d`, or its date once a month old.
    pub fn age(&self, session: &SessionEntry) -> Option<String> {
        let updated = session.updated.as_deref()?;
        let Some(then) = unix_seconds(updated) else {
            return Some(updated.chars().take(10).collect());
        };
        let secs = self.listed_at.map_or(0, |now| (now - then).max(0));
        Some(match secs {
            ..60 => "now".to_string(),
            60..3600 => format!("{}m", secs / 60),
            3600..86_400 => format!("{}h", secs / 3600),
            86_400..2_592_000 => format!("{}d", secs / 86_400),
            _ => updated.chars().take(10).collect(),
        })
    }
}

/// Where `needle` first sits in `hay`, ignoring case, as a UTF-16 range.
fn find_ignoring_case(hay: &str, needle: &str) -> Option<[usize; 2]> {
    let fold = |c: char| c.to_lowercase().collect::<String>();
    let hay: Vec<char> = hay.chars().collect();
    let needle: Vec<String> = needle.chars().map(fold).collect();
    if needle.is_empty() || needle.len() > hay.len() {
        return None;
    }
    let start =
        (0..=hay.len() - needle.len()).find(|&at| needle.iter().enumerate().all(|(k, n)| fold(hay[at + k]) == *n))?;
    let units = |chars: &[char]| chars.iter().map(|c| c.len_utf16()).sum::<usize>();
    let from = units(&hay[..start]);
    Some([from, from + units(&hay[start..start + needle.len()])])
}

/// An ISO 8601 time (`2026-11-02T10:00:00Z`, `…​.123+02:00`) in Unix seconds.
fn unix_seconds(iso: &str) -> Option<i64> {
    let num = |s: &str| s.parse::<i64>().ok();
    let (date, time) = iso.split_once(['T', ' '])?;
    let mut ymd = date.splitn(3, '-').map(num);
    let (y, m, d) = (ymd.next()??, ymd.next()??, ymd.next()??);
    let (clock, offset) = match time.find(['Z', 'z', '+', '-']) {
        Some(at) => (&time[..at], &time[at..]),
        None => (time, ""),
    };
    let mut hms = clock.split(':');
    let h = num(hms.next()?)?;
    let min = num(hms.next()?)?;
    let s = hms.next().map_or(Some(0), |s| num(s.split('.').next()?))?;
    let offset = match offset.as_bytes().first() {
        Some(sign @ (b'+' | b'-')) => {
            let (oh, om) = offset[1..].split_once(':').unwrap_or((&offset[1..3.min(offset.len())], "0"));
            let secs = num(oh)? * 3600 + num(om)? * 60;
            if *sign == b'+' { secs } else { -secs }
        }
        _ => 0,
    };
    // Days since 1970-01-01 in the proleptic Gregorian calendar.
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + h * 3600 + min * 60 + s - offset)
}

/// The model picker while its menu is open: the search typed into it and
/// the highlighted match, by index into [`Transcript::model_matches`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelMenu {
    pub query: String,
    pub active: usize,
    pub tab: super::models::Tab,
}

/// How reading what fills the context stands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Reading {
    #[default]
    Idle,
    /// Asked for, not answered yet.
    Pending,
    Failed,
    /// The harness has no way to say.
    Unsupported,
}

/// Subscription quota windows, in percent used.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Limits {
    pub windows: crate::usage::Windows,
    pub fetched_at: u64,
    pub stale: bool,
    pub banked: Option<crate::usage::Banked>,
}

impl From<crate::daemon::proto::Limits> for Limits {
    fn from(limits: crate::daemon::proto::Limits) -> Self {
        Self {
            windows: limits.windows,
            fetched_at: limits.fetched_at,
            stale: limits.stale.is_some(),
            banked: limits.banked,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TurnUsage {
    pub took: Duration,
    pub tokens: Option<u64>,
    pub cost: Option<f64>,
    /// Why the turn ended early (`Interrupted`).
    pub stopped: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepStatus {
    Running,
    Done,
    Warned,
    Failed,
}

/// One step of the setup, as sand's log reports it.
#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    pub title: String,
    /// What sand said about it, in order.
    pub notes: Vec<String>,
    /// What a failed command printed.
    pub output: Option<String>,
    /// Something slow under way.
    pub waiting: Option<String>,
    pub status: StepStatus,
    pub started: Instant,
    pub took: Option<Duration>,
}

#[derive(Debug, PartialEq)]
pub struct Setup {
    pub steps: Vec<Step>,
    pub started: Instant,
    /// Set once the agent starts (or setup ends otherwise).
    pub took: Option<Duration>,
}

impl Setup {
    pub fn new(now: Instant) -> Self {
        Self { steps: Vec::new(), started: now, took: None }
    }

    /// The step notes go to: the running one, else the last.
    fn current(&mut self, now: Instant) -> &mut Step {
        if self.steps.is_empty() {
            self.steps.push(Step::new("Preparing", StepStatus::Running, now));
        }
        let at = self.steps.iter().rposition(|s| s.status == StepStatus::Running).unwrap_or(self.steps.len() - 1);
        &mut self.steps[at]
    }

    fn settle(&mut self, now: Instant) {
        for step in &mut self.steps {
            if step.status == StepStatus::Running {
                step.status = StepStatus::Done;
                step.took = Some(now.saturating_duration_since(step.started));
                step.waiting = None;
            }
        }
    }

    pub fn log(&mut self, line: Line, now: Instant) {
        match line {
            Line::Step(title) => {
                self.settle(now);
                self.steps.push(Step::new(title, StepStatus::Running, now));
            }
            Line::Info(note) | Line::Ok(note) | Line::Command(note) => {
                let step = self.current(now);
                step.notes.push(note);
                step.waiting = None;
            }
            Line::Wait(what) => self.current(now).waiting = Some(what),
            Line::Warn(note) => {
                self.steps.push(Step { took: Some(Duration::ZERO), ..Step::new(note, StepStatus::Warned, now) })
            }
            Line::Error(note) => {
                let step = self.current(now);
                step.status = StepStatus::Failed;
                step.waiting = None;
                step.notes.push(note);
            }
            Line::Output(text) => self.current(now).output.get_or_insert_default().push_str(&text),
        }
    }

    /// Mark the running step as failed even when a warning followed it.
    /// Its command output goes in the dialog, once.
    pub fn fail(&mut self, now: Instant) -> Option<String> {
        let step = self.current(now);
        step.status = StepStatus::Failed;
        step.waiting = None;
        step.took = Some(now.saturating_duration_since(step.started));
        let output = step.output.take();
        self.finish(now);
        output
    }

    pub fn finish(&mut self, now: Instant) {
        self.settle(now);
        self.took.get_or_insert(now.saturating_duration_since(self.started));
    }

    pub fn failed(&self) -> bool {
        self.steps.iter().any(|s| s.status == StepStatus::Failed)
    }
}

impl Step {
    fn new(title: impl Into<String>, status: StepStatus, now: Instant) -> Self {
        Self { title: title.into(), notes: Vec::new(), output: None, waiting: None, status, started: now, took: None }
    }
}

/// A question setup asks, answered with one of `options`.
#[derive(Clone, Debug, PartialEq)]
pub struct Question {
    pub text: String,
    pub options: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Thought {
    pub text: String,
    pub started: Instant,
    /// Set once anything else follows the thought.
    pub took: Option<Duration>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolStatus {
    Pending,
    Running,
    Done,
    Failed,
    Cancelled,
}

impl ToolStatus {
    fn parse(status: &str) -> Option<Self> {
        Some(match status {
            "pending" => Self::Pending,
            "in_progress" => Self::Running,
            "completed" => Self::Done,
            "failed" => Self::Failed,
            _ => return None,
        })
    }

    pub fn settled(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Cancelled)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetKind {
    Command,
    Path,
    Pattern,
    Query,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ToolContent {
    Image(Inline),
    Text(String),
    Diff { path: String, old: Option<String>, new: String },
}

/// How the person answered a tool's permission request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Approval {
    Once,
    Always,
    Denied,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub title: String,
    /// ACP's tool kind: read, edit, delete, move, search, execute, think, fetch, other.
    pub kind: String,
    pub status: ToolStatus,
    pub target: Option<(String, TargetKind)>,
    /// What the agent says the call does (Claude Code's `description`).
    pub description: Option<String>,
    /// A label sand reads off the command, for one without a description.
    pub label: Option<String>,
    /// Codex terminal titles are another rendering of the command.
    terminal: bool,
    /// The text is what the command's terminal showed: raw, never Markdown.
    pub streamed: bool,
    /// One of sand's own host tools (`host_run`, `host_capture`, …), by its
    /// MCP tool name: the head names it, and `host_run` draws as a command.
    pub host: Option<&'static str>,
    pub content: Vec<ToolContent>,
    pub started: Instant,
    pub finished: Option<Instant>,
    pub approval: Option<Approval>,
}

/// A host the network policy blocked, as a tool's output said.
#[derive(Clone, Debug, PartialEq)]
pub struct Blocked {
    pub host: String,
    /// A local deny rule blocks it (it was refused before).
    pub ruled: bool,
    /// Allowed in the pane: sand is changing the policy.
    pub sent: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlanEntry {
    pub content: String,
    /// pending, in_progress or completed.
    pub status: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PermissionOption {
    pub id: String,
    pub name: String,
    /// allow_once, allow_always, reject_once or reject_always.
    pub kind: String,
}

/// A `session/request_permission` the agent waits on.
#[derive(Clone, Debug, PartialEq)]
pub struct Permission {
    /// Distinct even when a new ACP connection reuses both RPC and tool ids.
    pub serial: u64,
    /// The JSON-RPC id to answer.
    pub request: Value,
    pub tool: String,
    pub options: Vec<PermissionOption>,
    /// The option ↑/↓ highlight in the approval above the composer, which Enter picks.
    pub selected: usize,
    /// The subagent that asks, by its session's id.
    pub agent: Option<String>,
}

impl Permission {
    /// Tern offers Allow / Deny on an asking tool, with no ACP option picker.
    /// Leave ambiguous or persistent-only choices to the list in the pane.
    pub fn notification_choices(&self) -> Option<(usize, usize)> {
        let unique = |kind: &str| {
            let mut matching = self.options.iter().enumerate().filter(|(_, o)| o.kind == kind);
            let (index, _) = matching.next()?;
            matching.next().is_none().then_some(index)
        };
        Some((unique("allow_once")?, unique("reject_once")?))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Turn {
    /// sand is setting the sandbox up.
    Setup,
    /// The agent is starting: `initialize` and `session/new` are under way.
    Starting,
    Idle,
    Working,
    /// The agent is gone; any key closes the surface.
    Exited,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Choice {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
}

impl Choice {
    pub fn parse(option: &Value, key: &str) -> Option<Self> {
        let id = option[key].as_str()?;
        Some(Self {
            id: id.into(),
            name: option["name"].as_str().unwrap_or(id).into(),
            description: option["description"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned),
        })
    }
}

/// A session setting the agent offers (ACP's `configOptions`): its model,
/// its reasoning effort, and others.
#[derive(Clone, Debug, PartialEq)]
pub struct ConfigOption {
    pub id: String,
    /// `model`, `thought_level`, `mode`, …
    pub category: String,
    pub current: String,
    pub choices: Vec<Choice>,
}

impl ConfigOption {
    fn parse(option: &Value) -> Option<Self> {
        let mut choices = Vec::new();
        fn collect(options: &Value, out: &mut Vec<Choice>) {
            for option in options.as_array().into_iter().flatten() {
                match Choice::parse(option, "value") {
                    Some(choice) => out.push(choice),
                    // A group of choices.
                    None => collect(&option["options"], out),
                }
            }
        }
        collect(&option["options"], &mut choices);
        Some(Self {
            id: option["id"].as_str()?.to_string(),
            category: option["category"].as_str().unwrap_or_default().to_string(),
            current: option["currentValue"].as_str().unwrap_or_default().to_string(),
            choices,
        })
    }

    pub fn current_name(&self) -> &str {
        self.choices.iter().find(|c| c.id == self.current).map_or(self.current.as_str(), |c| c.name.as_str())
    }

    fn is_effort(&self) -> bool {
        self.category == "thought_level" || ["effort", "reasoning", "thinking"].iter().any(|w| self.id.contains(w))
    }
}

/// The choice that stands for the model `model`: the choice's own value, or
/// the name a transcript has for it (`claude-opus-5-6` for "Opus 5.6"), or
/// else its family's (`opus`), once that version is no longer offered.
pub fn model_choice<'a>(choices: &'a [Choice], model: &str) -> Option<&'a Choice> {
    if let Some(exact) = choices.iter().find(|c| c.id == model) {
        return Some(exact);
    }
    let plain = |name: &str| name.to_lowercase().replace(['-', '.'], " ");
    let name = plain(model.strip_prefix("claude-")?);
    // Some ids end in their date (`claude-haiku-4-5-20251001`).
    let name = match name.rsplit_once(' ') {
        Some((rest, date)) if date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()) => rest,
        _ => &name,
    };
    let family = name.split(' ').next()?;
    choices.iter().find(|c| plain(&c.name) == name).or_else(|| choices.iter().find(|c| c.id == family))
}

/// Which setting a chip changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Setting {
    Model,
    /// The permission mode (ask, accept edits, bypass permissions, …).
    Mode,
    Effort,
}

#[derive(Debug)]
pub struct Failure {
    pub message: String,
    pub detail: Option<String>,
}

#[derive(Debug)]
pub struct Transcript {
    pub failure: Option<Failure>,
    pub setup: Setup,
    pub question: Option<Question>,
    /// Follow-ups written while the agent works (or starts), sent in order
    /// as each turn ends; paused after a stop or a failure.
    pub queue: Vec<Prompt>,
    /// Identifies the current arrangement of the queue and its controls.
    pub queue_revision: u64,
    pub queue_paused: bool,
    /// Position from the end (a failed forced prompt can still be prepended)
    /// and the original draft, including undo history, pastes and attachments.
    pub queue_edit: Option<(usize, Box<super::composer::Composer>)>,
    /// The pane is hidden (another tab): what happens meanwhile is noted.
    pub hidden: bool,
    /// Notes for the person, about what happened while the pane was hidden.
    pub notes: Vec<Note>,
    /// The session before this one, for the welcome card's Continue.
    pub last_session: Option<SessionEntry>,
    /// Network access the sandbox was blocked from, waiting for the person.
    pub network: Vec<crate::network::Approval>,
    /// Hosts a tool's output says the policy blocked with no approval to
    /// answer, waiting for the person.
    pub blocked: Vec<Blocked>,
    /// Whether host actions (commands on the host, Tern panes read) are
    /// approved without asking: off until Allow all or the toggle turns it on.
    pub auto_approve: bool,
    /// While approving without asking, whether commands open in a Tern pane.
    pub auto_in_pane: bool,
    /// sand's notifications the person has seen in the status line's bell,
    /// by `Notice::seen`: they still count, but the bell no longer pulses.
    pub seen_notices: Vec<String>,
    /// (tool call, host) pairs already offered, so that a tool's output
    /// sent again, or a dismissed host, is not offered twice.
    blocked_seen: HashSet<(String, String)>,
    /// Hosts a tool's output names as blocked, to be checked with sbx before
    /// they are offered: text that only names a host is no request to it.
    pub checks: Vec<String>,
    /// Those being checked, and whether a deny rule blocks each.
    checking: HashMap<String, bool>,
    /// Questions only the person may answer (a mount, a host, a new image), oldest first.
    pub confirms: Vec<Confirm>,
    pub entries: Vec<Entry>,
    /// Tool call id to its index in `entries`.
    tools: HashMap<String, usize>,
    pub plan: Vec<PlanEntry>,
    pub permission: Option<Permission>,
    /// Requests that came while that one waits: subagents work side by side.
    asks: VecDeque<Permission>,
    /// The subagents, their own too, in the order they were launched.
    pub agents: Vec<Subagent>,
    /// The subagent whose conversation is on screen, by its session's id.
    pub viewing: Option<String>,
    /// Since when the conversation on screen is.
    shown_since: Instant,
    pub turn: Turn,
    pub modes: Vec<Choice>,
    pub mode: Option<String>,
    pub commands: Vec<SlashCommand>,
    /// The workspace's files and directories, for `@` mentions.
    pub files: Vec<String>,
    /// A directory above the workspace an `@../` mention reaches, and what is in it.
    pub above: Option<(String, Vec<String>)>,
    pub picker: Option<SessionPicker>,
    /// The model picker's menu, while open.
    pub model_menu: Option<ModelMenu>,
    /// The person's favourite models and the default for new sessions.
    pub preferences: super::models::Preferences,
    pub other_harness: Option<String>,
    pub other_models: Vec<Choice>,
    pub loading_models: bool,
    pub next_model: Option<Choice>,
    /// An image shown full size over the session.
    pub preview: Option<Preview>,
    pub inspector: Option<super::inspector::Inspector>,
    /// The workspace's changes, in a sheet the branch chip opens; `None`
    /// inside while they are read.
    pub changes: Option<Option<Vec<super::git::FileDiff>>>,
    /// The usage panel the cost in the bar opens, while open.
    pub usage: bool,
    /// The window of what fills the context, which the context bar opens, while open.
    pub context_open: bool,
    pub settings: Option<super::settings::Dialog>,
    /// The permissions' panel the shield opens, while open.
    pub access: bool,
    /// The sandbox's panel the box opens, while open.
    pub sandbox_open: bool,
    /// The efforts' panel the effort's ring opens, while open.
    pub effort_menu: bool,
    /// A session being resumed: the working line says so until the agent answers.
    pub resuming: Option<String>,
    /// A first press of an exit key (when, and which), waiting for the second.
    pub exit_armed: Option<(Instant, String)>,
    /// The model, by id, and the models the agent offers (ACP's `models`).
    pub model: Option<String>,
    pub models: Vec<Choice>,
    pub options: Vec<ConfigOption>,
    /// Context used and the window's size, in tokens.
    pub context: Option<(u64, u64)>,
    /// What fills it, as last read, and how reading it stands.
    pub breakdown: Option<super::context::Breakdown>,
    pub breakdown_read: Reading,
    /// What the session has cost so far, in USD.
    pub cost: Option<f64>,
    /// The subscription limits; `None` for API keys and Vertex AI, which have none.
    pub limits: Option<Limits>,
    /// Every account there is, once sandd listed them for the usage panel.
    pub accounts: Vec<crate::accounts::Account>,
    /// The agents' activity of the past year, once sandd sent it.
    pub activity: Option<crate::activity::Activity>,
    pub activity_updated_at: Option<u64>,
    /// When the turn started, and the cost then.
    turn_start: Option<(Instant, Option<f64>)>,
    /// Folds the person toggled by hand, by node key, which the view keeps
    /// over its own defaults (a tool folding once it is done).
    pub folds: HashMap<String, bool>,
}

impl Default for Transcript {
    fn default() -> Self {
        Self {
            setup: Setup::new(Instant::now()),
            failure: None,
            question: None,
            queue: Vec::new(),
            queue_revision: 0,
            queue_paused: false,
            queue_edit: None,
            hidden: false,
            notes: Vec::new(),
            last_session: None,
            network: Vec::new(),
            confirms: Vec::new(),
            entries: Vec::new(),
            tools: HashMap::new(),
            plan: Vec::new(),
            permission: None,
            asks: VecDeque::new(),
            agents: Vec::new(),
            viewing: None,
            shown_since: Instant::now(),
            turn: Turn::Setup,
            modes: Vec::new(),
            mode: None,
            commands: Vec::new(),
            files: Vec::new(),
            above: None,
            blocked: Vec::new(),
            auto_approve: false,
            auto_in_pane: false,
            seen_notices: Vec::new(),
            blocked_seen: HashSet::new(),
            checks: Vec::new(),
            checking: HashMap::new(),
            picker: None,
            model_menu: None,
            preferences: Default::default(),
            other_harness: None,
            other_models: Vec::new(),
            loading_models: false,
            next_model: None,
            preview: None,
            inspector: None,
            changes: None,
            usage: false,
            context_open: false,
            settings: None,
            access: false,
            sandbox_open: false,
            effort_menu: false,
            resuming: None,
            exit_armed: None,
            model: None,
            models: Vec::new(),
            options: Vec::new(),
            context: None,
            breakdown: None,
            breakdown_read: Reading::default(),
            cost: None,
            limits: None,
            accounts: Vec::new(),
            activity: None,
            activity_updated_at: None,
            turn_start: None,
            folds: HashMap::new(),
        }
    }
}

/// The text of an ACP content block, or a stand-in for content without text.
fn block_text(block: &Value) -> Option<String> {
    match block["type"].as_str()? {
        "text" => block["text"].as_str().map(str::to_string),
        "resource_link" => block["name"].as_str().or(block["uri"].as_str()).map(|n| format!("`{n}`")),
        "resource" => block["resource"]["uri"].as_str().map(|u| format!("`{u}`")),
        "image" => Some("*[image]*".to_string()),
        "audio" => Some("*[audio]*".to_string()),
        _ => None,
    }
}

/// sand's own host tools: the tools of its MCP servers that act on the
/// person's computer.
const HOST_TOOLS: [&str; 10] = [
    "tern_browser_open",
    "tern_browser_snapshot",
    "tern_browser_act",
    "tern_browser_screenshot",
    "tern_browser_close",
    "host_run",
    "host_capture",
    "host_stop",
    "tern_ls",
    "request_mount",
];

/// The host tool `name` calls, from Claude Code's `mcp__<server>__<tool>`
/// or an ACP title (`<server>: <tool>` or Codex's `Tool: <server>/<tool>`).
fn host_tool(name: &str) -> Option<&'static str> {
    let (server, tool) = name
        .strip_prefix("mcp__")
        .and_then(|rest| rest.split_once("__"))
        .or_else(|| name.strip_prefix("Tool: ").and_then(|rest| rest.split_once('/')))
        .or_else(|| name.split_once(": "))?;
    sand_tool(server, tool)
}

fn sand_tool(server: &str, tool: &str) -> Option<&'static str> {
    if server != "sand" && !server.starts_with("sand-") && !server.starts_with("sand_") {
        return None;
    }
    HOST_TOOLS.into_iter().find(|t| *t == tool.trim())
}

/// Tern's ACP chat also recognizes Claude metadata and Codex MCP invocations.
/// Prefer the structured identity over a display title that may change.
fn host_call(fields: &Value, title: &str) -> Option<&'static str> {
    let meta = &fields["_meta"];
    for name in [&meta["tool_name"], &meta["claudeCode"]["toolName"], &fields["name"]] {
        if let Some(name) = name.as_str().filter(|name| name.starts_with("mcp__")) {
            return host_tool(name);
        }
    }
    let raw = &fields["rawInput"];
    let flagged = meta["is_mcp_tool_call"] == true;
    if (flagged || raw.get("arguments").is_some())
        && let (Some(server), Some(tool)) = (raw["server"].as_str(), raw["tool"].as_str())
    {
        return sand_tool(server, tool);
    }
    if flagged && let Some((server, tool)) = title.strip_prefix("mcp.").and_then(|s| s.split_once('.')) {
        return sand_tool(server, tool);
    }
    fields["name"].as_str().and_then(host_tool).or_else(|| host_tool(title))
}

/// What a tool acts on, from its input or the locations it reports.
fn target(raw_input: &Value, locations: &Value) -> Option<(String, TargetKind)> {
    let command = match &raw_input["command"] {
        Value::String(c) => Some(c.clone()),
        Value::Array(words) => Some(words.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" ")),
        _ => None,
    };
    if let Some(command) = command.filter(|c| !c.is_empty()) {
        return Some((command, TargetKind::Command));
    }
    if let Some(location) = locations.as_array().and_then(|l| l.first())
        && let Some(path) = location["path"].as_str()
    {
        let target = match location["line"].as_u64() {
            Some(line) => format!("{path}:{line}"),
            None => path.to_string(),
        };
        return Some((target, TargetKind::Path));
    }
    let field = |keys: &[&str]| keys.iter().find_map(|k| raw_input[*k].as_str().filter(|v| !v.is_empty()));
    if let Some(path) = field(&["file_path", "path", "notebook_path"]) {
        return Some((path.to_string(), TargetKind::Path));
    }
    if let Some(pattern) = field(&["pattern"]) {
        return Some((pattern.to_string(), TargetKind::Pattern));
    }
    field(&["url", "query"]).map(|q| (q.to_string(), TargetKind::Query))
}

fn tool_content(content: &Value) -> Vec<ToolContent> {
    let Some(items) = content.as_array() else { return Vec::new() };
    items
        .iter()
        .filter_map(|item| match item["type"].as_str()? {
            "content" if item["content"]["type"] == "image" => Some(ToolContent::Image(Inline::acp(&item["content"]))),
            "content" => block_text(&item["content"]).map(ToolContent::Text),
            "diff" => Some(ToolContent::Diff {
                path: item["path"].as_str().unwrap_or_default().to_string(),
                old: item["oldText"].as_str().map(str::to_string),
                new: item["newText"].as_str().unwrap_or_default().to_string(),
            }),
            // Terminals are the client's; sand offers none.
            _ => None,
        })
        .collect()
}

/// Codex reports the shell invocation as input and the script as its title.
/// Only unwrap one launcher. Extra arguments can affect the script ($0, $1, ...).
pub(super) fn shell_script(command: &str) -> Option<String> {
    let words = shell_words::split(command).ok()?;
    let [shell, flag, script] = words.as_slice() else { return None };
    let name = shell.rsplit('/').next()?;
    (matches!(name, "bash" | "sh" | "zsh") && matches!(flag.as_str(), "-lc" | "-c") && !script.is_empty())
        .then(|| script.clone())
}

/// Older Codex ACP builds content from streamed chunks. Without chunks the
/// command's captured output is only in the final rawOutput event.
fn command_output(raw: &Value) -> Option<String> {
    if let Some(output) = raw["aggregated_output"].as_str().filter(|s| !s.is_empty()) {
        return Some(output.to_string());
    }
    let stdout = raw["stdout"].as_str().unwrap_or_default();
    let stderr = raw["stderr"].as_str().unwrap_or_default();
    if stdout.is_empty() && stderr.is_empty() {
        return None;
    }
    let separator = if stdout.is_empty() || stdout.ends_with('\n') || stderr.is_empty() { "" } else { "\n" };
    Some(format!("{stdout}{separator}{stderr}"))
}

impl ToolCall {
    fn new(id: &str, now: Instant) -> Self {
        Self {
            id: id.to_string(),
            title: String::new(),
            kind: "other".to_string(),
            status: ToolStatus::Pending,
            target: None,
            description: None,
            label: None,
            terminal: false,
            streamed: false,
            host: None,
            content: Vec::new(),
            started: now,
            finished: None,
            approval: None,
        }
    }

    /// Takes every field `fields` (a `tool_call` or `tool_call_update`) sets.
    fn merge(&mut self, fields: &Value, now: Instant) {
        if let Some(title) = fields["title"].as_str() {
            self.title = title.to_string();
        }
        if let Some(kind) = fields["kind"].as_str() {
            self.kind = kind.to_string();
        }
        if let Some(host) = host_call(fields, &self.title) {
            self.host = Some(host);
        }
        // A command run on the host is a command: it draws as Bash does.
        if self.host == Some("host_run") {
            self.kind = "execute".to_string();
        }
        if let Some(status) = fields["status"].as_str().and_then(ToolStatus::parse) {
            self.set_status(status, now);
        }
        self.terminal |= fields["_meta"]["terminal_info"].is_object();
        // Codex ACP wraps MCP arguments in its serialized McpInvocation.
        let raw = &fields["rawInput"];
        let input = if raw["server"].is_string() && raw["tool"].is_string() && raw["arguments"].is_object() {
            &raw["arguments"]
        } else {
            raw
        };
        if (fields.get("rawInput").is_some() || fields.get("locations").is_some())
            && let Some(mut target) = target(input, &fields["locations"])
        {
            if self.kind == "execute"
                && fields["_meta"]["terminal_info"].is_object()
                && let (command, TargetKind::Command) = &mut target
                && let Some(script) = shell_script(command)
            {
                *command = script;
            }
            self.label = match &target {
                (command, TargetKind::Command) => super::describe::describe(command),
                _ => None,
            };
            self.target = Some(target);
        }
        // Claude Code's CLI accepts `command_description` for a command's
        // `description` (since 2.1.295), and the input keeps the key the model used;
        // sand's own MCP tools take a `reason`.
        if let Some(description) = ["description", "command_description", "reason"]
            .iter()
            .find_map(|key| input[*key].as_str().map(str::trim).filter(|d| !d.is_empty()))
        {
            self.description = Some(description.to_string());
        }
        // Content that only names the command's terminal says nothing of its
        // output, which comes in `_meta`: what is shown stays.
        let names_terminal = fields["content"]
            .as_array()
            .is_some_and(|items| !items.is_empty() && items.iter().all(|item| item["type"] == "terminal"));
        if fields.get("content").is_some_and(|c| !c.is_null()) && !names_terminal {
            self.content = tool_content(&fields["content"]);
            self.streamed = false;
        }
        // `terminal_output_delta` adds to what the terminal shows, and
        // `terminal_output` is all of it: Claude Code's adapter ends a command
        // it streamed with its whole output. The last chunk can arrive with the
        // exit status, including on replay.
        let meta = &fields["_meta"];
        let whole = meta["terminal_output"]["data"].as_str();
        if let Some(chunk) = whole.or_else(|| meta["terminal_output_delta"]["data"].as_str()).filter(|s| !s.is_empty())
        {
            // Text from before the terminal's (why a call was denied) goes too.
            if whole.is_some() || !self.streamed {
                self.content.retain(|c| !matches!(c, ToolContent::Text(_)));
            }
            self.streamed = true;
            match self.content.last_mut() {
                Some(ToolContent::Text(text)) => text.push_str(chunk),
                _ => self.content.push(ToolContent::Text(chunk.to_string())),
            }
        }
        if self.kind == "execute"
            && self.content.is_empty()
            && let Some(output) = command_output(&fields["rawOutput"])
        {
            self.content.push(ToolContent::Text(output));
        }
    }

    /// Prefer the agent's explanation. For commands, fall back to a
    /// descriptive title or the action inferred from the command.
    pub fn summary(&self) -> Option<&str> {
        if self.description.is_some() || self.kind != "execute" {
            return self.description.as_deref();
        }
        let title = self.title.trim().trim_matches('`').trim();
        let command = self.target.as_ref().filter(|(_, kind)| *kind == TargetKind::Command).map(|(c, _)| c.trim());
        let titled = !self.terminal
            && !title.is_empty()
            && command.is_some_and(|c| !c.starts_with(title))
            && !matches!(title, "Terminal" | "Bash" | "bash" | "shell");
        if titled { Some(title) } else { self.label.as_deref().or(command.map(|_| "Run shell command")) }
    }

    fn set_status(&mut self, status: ToolStatus, now: Instant) {
        if status.settled() && self.finished.is_none() {
            self.finished = Some(now);
        }
        self.status = status;
    }
}

impl Transcript {
    /// A row index means something different after an insert, move or removal.
    pub fn queue_mut(&mut self) -> &mut Vec<Prompt> {
        self.queue_revision += 1;
        &mut self.queue
    }

    /// Tool identifiers and pending permissions belong to a single connection.
    pub fn reset_provider(&mut self) {
        self.stop_agents(Instant::now());
        self.tools.clear();
        self.permission = None;
        self.asks.clear();
        self.inspector = None;
        self.network.clear();
        self.blocked.clear();
        self.blocked_seen.clear();
        self.checks.clear();
        self.checking.clear();
    }

    /// Replay stored history without running live tool side effects or scanning
    /// historical output for network approval requests.
    pub fn replay(&mut self, items: Vec<crate::transcript::Item>) {
        use crate::transcript::Item;
        for item in items {
            self.entries.push(match item {
                Item::User(text) => Entry::User(text, Vec::new()),
                Item::Agent(text) => Entry::Agent(Reply { text, ..Reply::default() }),
                Item::Summary(text) => Entry::Notice(text),
                Item::Tool { name, input, output, .. } => {
                    let now = Instant::now();
                    let mut tool = ToolCall::new(&format!("history-{}", self.entries.len()), now);
                    tool.title = name;
                    tool.finished = Some(now);
                    tool.status = if output.is_some() { ToolStatus::Done } else { ToolStatus::Cancelled };
                    tool.content = std::iter::once(input).chain(output).map(ToolContent::Text).collect();
                    Entry::Tool(tool)
                }
            });
        }
    }

    /// Applies one `session/update`.
    pub fn apply(&mut self, update: &Value, now: Instant) {
        match update["sessionUpdate"].as_str().unwrap_or_default() {
            "agent_message_chunk" => {
                let block = &update["content"];
                self.settle_thought(now);
                if block["type"] == "image" {
                    self.entries.push(Entry::Image(Inline::acp(block)));
                } else if let Some(text) = block_text(block) {
                    if let Some(Entry::Agent(reply)) = self.entries.last_mut() {
                        reply.push(&text);
                    } else {
                        let mut reply = Reply::default();
                        reply.push(&text);
                        self.entries.push(Entry::Agent(reply));
                    }
                }
            }
            "user_message_chunk" => {
                let Some(text) = block_text(&update["content"]) else { return };
                self.settle_thought(now);
                match self.entries.last_mut() {
                    Some(Entry::User(message, _)) => message.push_str(&text),
                    _ => self.entries.push(Entry::User(text, Vec::new())),
                }
            }
            "agent_thought_chunk" => {
                let Some(text) = block_text(&update["content"]) else { return };
                match self.entries.last_mut() {
                    Some(Entry::Thought(thought)) if thought.took.is_none() => thought.text.push_str(&text),
                    _ => self.entries.push(Entry::Thought(Thought { text, started: now, took: None })),
                }
            }
            "tool_call" | "tool_call_update" => {
                let Some(id) = update["toolCallId"].as_str() else { return };
                self.tool_mut(id, now).merge(update, now);
                // A resumed session's replay tells of blocks long answered.
                // Scan streamed output once at completion, not after every chunk.
                if self.resuming.is_none()
                    && (!update["content"].is_null()
                        || update["status"].as_str().and_then(ToolStatus::parse).is_some_and(ToolStatus::settled))
                {
                    self.scan_blocks(id);
                }
            }
            "plan" => {
                self.plan = update["entries"]
                    .as_array()
                    .map(|entries| {
                        entries
                            .iter()
                            .map(|e| PlanEntry {
                                content: e["content"].as_str().unwrap_or_default().to_string(),
                                status: e["status"].as_str().unwrap_or("pending").to_string(),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
            }
            "current_mode_update" => {
                if let Some(mode) = update["currentModeId"].as_str() {
                    self.mode = Some(mode.to_string());
                }
            }
            "usage_update" => {
                if let (Some(used), Some(size)) = (update["used"].as_u64(), update["size"].as_u64()) {
                    self.context = Some((used, size));
                }
                if let Some(cost) = update["cost"]["amount"].as_f64() {
                    self.cost = Some(cost);
                }
                if let Some(window) = crate::usage::acp_window(&update["_meta"]) {
                    let limits = self.limits.get_or_insert_with(Limits::default);
                    if let Some(previous) = limits.windows.iter_mut().find(|w| w.seconds == window.seconds) {
                        previous.used = window.used;
                        previous.resets_at = window.resets_at.or(previous.resets_at);
                    } else {
                        limits.windows.push(window);
                        limits.windows.sort_by_key(|w| w.seconds);
                    }
                    limits.fetched_at = crate::state::now();
                    limits.stale = false;
                }
            }
            "config_option_update" => self.set_options(&update["configOptions"]),
            "current_model_update" => {
                if let Some(model) = update["currentModelId"].as_str().or(update["modelId"].as_str()) {
                    self.model = Some(model.to_string());
                }
            }
            "available_commands_update" => {
                // Runs of spaces go: Tern's tooltips read two as a shortcut's start.
                let one_line = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
                self.commands = update["availableCommands"]
                    .as_array()
                    .map(|commands| {
                        commands
                            .iter()
                            .filter_map(|c| {
                                Some(SlashCommand {
                                    name: c["name"].as_str()?.trim_start_matches('/').to_string(),
                                    description: c["description"]
                                        .as_str()
                                        .unwrap_or_default()
                                        .lines()
                                        .map(one_line)
                                        .filter(|line| !line.is_empty())
                                        .collect::<Vec<_>>()
                                        .join("\n"),
                                    hint: c["input"]["hint"].as_str().map(one_line),
                                    builtin: false,
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
            }
            _ => {}
        }
    }

    /// The tool call `id`, added (after settling a thought) when it is new.
    fn tool_mut(&mut self, id: &str, now: Instant) -> &mut ToolCall {
        let index = match self.tools.get(id) {
            Some(&index) => index,
            None => {
                self.settle_thought(now);
                self.entries.push(Entry::Tool(ToolCall::new(id, now)));
                self.tools.insert(id.to_string(), self.entries.len() - 1);
                self.entries.len() - 1
            }
        };
        match &mut self.entries[index] {
            Entry::Tool(tool) => tool,
            _ => unreachable!("tool index points at a tool"),
        }
    }

    pub fn tool(&self, id: &str) -> Option<&ToolCall> {
        match self.entries.get(*self.tools.get(id)?) {
            Some(Entry::Tool(tool)) => Some(tool),
            _ => None,
        }
    }

    /// A thought still streaming ends when anything else arrives.
    fn settle_thought(&mut self, now: Instant) {
        if let Some(Entry::Thought(thought)) = self.entries.last_mut()
            && thought.took.is_none()
        {
            thought.took = Some(now.saturating_duration_since(thought.started));
        }
    }

    /// The person sent a prompt; the turn starts.
    pub fn prompt(&mut self, prompt: &Prompt, now: Instant) {
        self.settle_thought(now);
        self.entries.push(Entry::User(prompt.text.clone(), prompt.images.clone()));
        for agent in &mut self.agents {
            agent.put_away = !agent.state.live();
        }
        self.turn = Turn::Working;
        self.turn_start = Some((now, self.cost));
    }

    /// The prompt's turn ended with ACP's `stopReason`, and the usage the
    /// response reports (if any).
    pub fn turn_ended(&mut self, stop_reason: Option<&str>, usage: &Value, now: Instant) {
        self.settle_thought(now);
        self.settle_tools(ToolStatus::Cancelled, now);
        let tokens = usage["totalTokens"].as_u64().or_else(|| {
            let (input, output) = (usage["inputTokens"].as_u64(), usage["outputTokens"].as_u64());
            (input.is_some() || output.is_some()).then(|| input.unwrap_or(0) + output.unwrap_or(0))
        });
        if let Some((started, cost_before)) = self.turn_start.take() {
            let cost = match (self.cost, cost_before) {
                (Some(now), Some(before)) => Some(now - before),
                (cost, None) => cost,
                (None, Some(_)) => None,
            };
            self.entries.push(Entry::TurnEnd(TurnUsage {
                took: now.saturating_duration_since(started),
                tokens,
                cost: cost.filter(|c| *c > 0.0),
                stopped: (stop_reason == Some("cancelled")).then(|| "Interrupted".into()),
            }));
        }
        if self.turn != Turn::Exited {
            self.turn = Turn::Idle;
        }
    }

    /// Notes `text` for later, if the pane is hidden now.
    pub fn note(&mut self, text: impl Into<String>, tone: &'static str) {
        if self.hidden {
            self.notes.push(Note { text: text.into(), tone });
        }
    }

    /// Queues for a check the hosts tool `id`'s output says the network policy
    /// blocked; `confirm_blocked` offers those sbx really blocked.
    fn scan_blocks(&mut self, id: &str) {
        let Some(Entry::Tool(tool)) = self.tools.get(id).and_then(|&i| self.entries.get(i)) else { return };
        let text: Vec<&str> = tool
            .content
            .iter()
            .filter_map(|c| match c {
                ToolContent::Text(text) => Some(text.as_str()),
                ToolContent::Diff { .. } | ToolContent::Image(_) => None,
            })
            .collect();
        let blocks = crate::network::blocks_in(&text.join("\n"));
        if blocks.org && self.blocked_seen.insert((id.to_string(), String::new())) {
            self.entries.push(Entry::Notice(
                "A request was blocked by your organization's policy; ask your IT team if you need access".into(),
            ));
        }
        let found = blocks.ruled.into_iter().map(|h| (h, true)).chain(blocks.hosts.into_iter().map(|h| (h, false)));
        for (host, ruled) in found {
            if !self.blocked_seen.insert((id.to_string(), host.clone())) {
                continue;
            }
            self.check_host(host, ruled);
        }
    }

    /// Queues `host`, which a tool's output says was blocked, for a check.
    fn check_host(&mut self, host: String, ruled: bool) {
        if let Some(known) = self.blocked.iter_mut().find(|b| b.host == host) {
            known.ruled |= ruled;
            return;
        }
        match self.checking.get_mut(&host) {
            Some(known) => *known |= ruled,
            None => {
                self.checking.insert(host.clone(), ruled);
                self.checks.push(host);
            }
        }
    }

    /// Of the hosts `asked` about, offers those sbx `blocked`; the rest were
    /// only named in a tool's output.
    pub fn confirm_blocked(&mut self, asked: &[String], blocked: &[String]) {
        for host in asked {
            let Some(ruled) = self.checking.remove(host) else { continue };
            if !blocked.contains(host) || self.blocked.iter().any(|b| b.host == *host) {
                continue;
            }
            self.note(format!("The sandbox was blocked from reaching {host}"), "warning");
            self.blocked.push(Blocked { host: host.clone(), ruled, sent: false });
        }
    }

    /// Forgets the conversation (setup stays), for another session.
    pub fn reset_conversation(&mut self) {
        self.entries.clear();
        self.failure = None;
        self.preview = None;
        self.tools.clear();
        self.folds.clear();
        self.plan.clear();
        self.permission = None;
        self.asks.clear();
        self.agents.clear();
        self.viewing = None;
        self.forget_context();
        self.cost = None;
        self.turn_start = None;
    }

    /// The context in use and the window's size: as the agent reports them, and
    /// before it has, as estimated.
    pub fn context_use(&self) -> Option<(u64, u64)> {
        let estimate = || self.breakdown.as_ref().map(|b| (b.used(), b.window));
        self.context.or_else(estimate).filter(|(_, size)| *size > 0)
    }

    /// Another session or agent: its context is not this one's.
    pub fn forget_context(&mut self) {
        self.context = None;
        self.breakdown = None;
        self.breakdown_read = Reading::default();
        self.context_open = false;
    }

    /// The tool running now, newest first, for the working line.
    pub fn running_tool(&self) -> Option<&ToolCall> {
        self.entries.iter().rev().find_map(|e| match e {
            Entry::Tool(tool) if tool.status == ToolStatus::Running => Some(tool),
            _ => None,
        })
    }

    /// Tools still open when their turn ends never finish.
    fn settle_tools(&mut self, status: ToolStatus, now: Instant) {
        for entry in &mut self.entries {
            if let Entry::Tool(tool) = entry
                && !tool.status.settled()
            {
                tool.set_status(status, now);
            }
        }
    }

    pub fn error(&mut self, text: impl Into<String>, detail: Option<String>) {
        self.failure = Some(Failure { message: text.into(), detail });
    }

    /// The agent asks before running a tool; `params` are the request's.
    pub fn ask(&mut self, request: Value, params: &Value, now: Instant) {
        let fields = &params["toolCall"];
        let Some(id) = fields["toolCallId"].as_str() else { return };
        let agent = params["sessionId"].as_str().and_then(|s| self.agents.iter_mut().find(|a| a.id == s));
        let agent = match agent {
            Some(agent) => {
                agent.talk.tool_mut(id, now).merge(fields, now);
                Some(agent.id.clone())
            }
            None => {
                self.tool_mut(id, now).merge(fields, now);
                None
            }
        };
        let options: Vec<PermissionOption> = params["options"]
            .as_array()
            .map(|options| {
                options
                    .iter()
                    .filter_map(|o| {
                        Some(PermissionOption {
                            id: o["optionId"].as_str()?.to_string(),
                            name: o["name"].as_str().unwrap_or_default().to_string(),
                            kind: o["kind"].as_str().unwrap_or_default().to_string(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        // As omp: the highlight starts on allowing once.
        let selected = options.iter().position(|o: &PermissionOption| o.kind == "allow_once").unwrap_or(0);
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let serial = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.asks.push_back(Permission { serial, request, tool: id.to_string(), options, selected, agent });
        if self.permission.is_none() {
            self.permission = self.asks.pop_front();
        }
    }

    /// Records the answer to the waiting permission on its tool and hands the
    /// request back, with the option picked (`None`: the request is cancelled).
    pub fn answer(&mut self, approval: Approval) -> Option<(Value, Option<String>)> {
        let kinds: &[&str] = match approval {
            Approval::Once => &["allow_once", "allow_always"],
            Approval::Always => &["allow_always", "allow_once"],
            Approval::Denied => &["reject_once", "reject_always"],
        };
        let permission = self.permission.as_ref()?;
        let index = kinds.iter().find_map(|kind| permission.options.iter().position(|o| o.kind == *kind));
        match index {
            Some(index) => self.answer_option(index),
            // The agent offers no such option: the request is cancelled.
            None => {
                let permission = std::mem::replace(&mut self.permission, self.asks.pop_front())?;
                self.record_approval(&permission, approval);
                Some((permission.request, None))
            }
        }
    }

    /// Answers the waiting permission with its option at `index`.
    pub fn answer_option(&mut self, index: usize) -> Option<(Value, Option<String>)> {
        let option = self.permission.as_ref()?.options.get(index)?.clone();
        let permission = std::mem::replace(&mut self.permission, self.asks.pop_front())?;
        let recorded = match option.kind.as_str() {
            "allow_always" => Approval::Always,
            kind if kind.starts_with("reject") => Approval::Denied,
            _ => Approval::Once,
        };
        self.record_approval(&permission, recorded);
        Some((permission.request, Some(option.id)))
    }

    fn record_approval(&mut self, permission: &Permission, approval: Approval) {
        let talk = match &permission.agent {
            Some(id) => {
                let Some(agent) = self.agents.iter_mut().find(|a| a.id == *id) else { return };
                &mut agent.talk
            }
            None => self,
        };
        if let Some(&index) = talk.tools.get(&permission.tool)
            && let Entry::Tool(tool) = &mut talk.entries[index]
        {
            tool.approval = Some(approval);
        }
    }

    /// The agent is gone: the turn cannot end, and nothing can be sent.
    pub fn exited(&mut self, message: impl Into<String>, detail: Option<String>, now: Instant) {
        self.settle_thought(now);
        self.settle_tools(ToolStatus::Cancelled, now);
        self.stop_agents(now);
        self.permission = None;
        self.asks.clear();
        self.error(message, detail);
        self.turn = Turn::Exited;
    }

    /// Takes the agent's `configOptions` (all of them, as it sends them).
    pub fn set_options(&mut self, options: &Value) {
        if let Some(options) = options.as_array() {
            self.options = options.iter().filter_map(ConfigOption::parse).collect();
        }
    }

    /// Takes the agent's `models` (`currentModelId` and `availableModels`).
    pub fn set_models(&mut self, models: &Value) {
        if let Some(available) = models["availableModels"].as_array() {
            self.models = available.iter().filter_map(|m| Choice::parse(m, "modelId")).collect();
        }
        if let Some(current) = models["currentModelId"].as_str() {
            self.model = Some(current.to_string());
        }
    }

    pub fn option(&self, setting: Setting) -> Option<&ConfigOption> {
        self.options.iter().find(|o| match setting {
            Setting::Model => o.category == "model" || o.id == "model",
            Setting::Mode => o.category == "mode" || o.id == "mode",
            Setting::Effort => o.is_effort(),
        })
    }

    /// The model's name, as the agent reports it.
    pub fn model_name(&self) -> Option<&str> {
        if let Some(option) = self.option(Setting::Model) {
            return Some(option.current_name());
        }
        let id = self.model.as_deref()?;
        Some(self.models.iter().find(|m| m.id == id).map_or(id, |m| m.name.as_str()))
    }

    pub fn effort_name(&self) -> Option<&str> {
        self.option(Setting::Effort).map(ConfigOption::current_name)
    }

    /// The agent's choices in display order and the current value.
    pub fn choices(&self, setting: Setting) -> (&[Choice], Option<&str>) {
        match (self.option(setting), setting) {
            (Some(option), _) => (&option.choices, Some(&option.current)),
            (None, Setting::Model) => (&self.models, self.model.as_deref()),
            (None, Setting::Mode) => (&self.modes, self.mode.as_deref()),
            (None, Setting::Effort) => (&[], None),
        }
    }

    /// The name of the current mode, as the agent calls it.
    pub fn mode_name(&self) -> Option<&str> {
        if let Some(option) = self.option(Setting::Mode) {
            return Some(option.current_name());
        }
        let id = self.mode.as_deref()?;
        Some(self.modes.iter().find(|m| m.id == id).map_or(id, |m| m.name.as_str()))
    }

    /// The value of the mode after the current one, wrapping around.
    pub fn next_mode(&self) -> Option<String> {
        let (choices, current) = self.choices(Setting::Mode);
        let at = choices.iter().position(|c| Some(c.id.as_str()) == current);
        choices.get(at.map_or(0, |i| (i + 1) % choices.len())).map(|c| c.id.clone())
    }
}

/// How the person answered a [`Confirm`] card on the native surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfirmAnswer {
    Allow,
    AllowInPane,
    /// Allowed, and the host actions after it approved without asking.
    AllowAll,
    /// Run in a pane, and the commands after it opened in panes without asking.
    AllowAllInPane,
    Deny,
}

/// A question only the person may answer, with what its buttons say.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Confirm {
    pub question: String,
    pub yes: String,
    pub alt: Option<String>,
    /// For a host action (a command, a pane to read): the button that allows
    /// it and approves the ones after it without asking.
    pub all: Option<String>,
    /// For a command run in a Tern pane: the button that runs it in one and
    /// opens the ones after it in panes without asking.
    pub all_pane: Option<String>,
    pub no: String,
}

impl Confirm {
    pub fn new(question: impl Into<String>, yes: impl Into<String>, no: impl Into<String>) -> Self {
        Self { question: question.into(), yes: yes.into(), alt: None, all: None, all_pane: None, no: no.into() }
    }
}

/// A mount, host, pane or command: allowed (or run in a pane) or denied.
impl From<&str> for Confirm {
    fn from(question: &str) -> Self {
        if question.lines().next().is_some_and(|s| s.contains("asks to run a command")) {
            Self {
                question: question.into(),
                yes: "Run".into(),
                alt: crate::panes::own_pane().map(|_| "Run in pane".into()),
                all: Some(crate::panes::ALLOW_ALL.into()),
                all_pane: crate::panes::own_pane().map(|_| crate::panes::ALLOW_ALL_IN_PANE.into()),
                no: "Deny".into(),
            }
        } else if question.lines().next().is_some_and(|s| s.contains("asks to read a Tern pane")) {
            Self { all: Some(crate::panes::ALLOW_ALL.into()), ..Self::new(question, "Allow", "Deny") }
        } else {
            Self::new(question, "Allow", "Deny")
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn chunk(kind: &str, text: &str) -> Value {
        json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}})
    }

    fn session(id: &str, title: Option<&str>, cwd: &str, updated: &str) -> SessionEntry {
        SessionEntry {
            id: id.into(),
            title: title.map(str::to_string),
            cwd: Some(cwd.into()),
            updated: Some(updated.into()),
            ..SessionEntry::default()
        }
    }

    #[test]
    fn a_transcripts_model_finds_the_agents_choice() {
        let choice = |id: &str, name: &str| Choice { id: id.into(), name: name.into(), description: None };
        let choices = [
            choice("opus[1m]", "Opus 5.6 (1M context)"),
            choice("opus", "Opus 5.6"),
            choice("haiku", "Haiku 4.5"),
            choice("gpt-6.3-astra", "GPT-6.3 Astra"),
        ];
        let found = |model: &str| model_choice(&choices, model).map(|c| c.id.as_str());
        assert_eq!(found("opus[1m]"), Some("opus[1m]"), "the agent's own value");
        assert_eq!(found("claude-opus-5-6"), Some("opus"));
        assert_eq!(found("claude-haiku-4-5-20251001"), Some("haiku"));
        assert_eq!(found("claude-opus-5-5"), Some("opus"), "its family, once the version is gone");
        assert_eq!(found("gpt-6.3-astra"), Some("gpt-6.3-astra"));
        assert_eq!((found("claude-sonnet-5-6"), found("gpt-5")), (None, None));
    }

    #[test]
    fn sessions_of_every_harness_sort_together_and_keep_the_highlight() {
        let mut p = SessionPicker {
            sessions: vec![
                session("a", Some("Mine"), "/w", "2026-11-02T10:00:00Z"),
                SessionEntry {
                    harness: Some("codex".into()),
                    model: Some("astra".into()),
                    ..session("b", Some("Theirs"), "/w", "2026-11-02T11:00:00Z")
                },
            ],
            ..SessionPicker::default()
        };
        let mut moved = p.clone();
        p.sort_newest_first();
        assert_eq!(p.sessions[0].id, "b");
        assert_eq!(p.chosen().unwrap().id, "b", "an untouched highlight stays on top");
        moved.sessions.push(session("c", Some("Oldest"), "/w", "2026-11-01T10:00:00Z"));
        moved.selected = 1;
        moved.sort_newest_first();
        assert_eq!(moved.sessions[0].id, "b");
        assert_eq!(
            (moved.selected, moved.chosen().unwrap().id.as_str()),
            (0, "b"),
            "a moved highlight follows its session"
        );
        // The harness and the model are searched too.
        for query in ["codex", "astra"] {
            p.query = query.into();
            assert_eq!(p.matches().len(), 1, "{query}");
        }
    }

    #[test]
    fn the_session_picker_searches_label_directory_and_id() {
        let mut p = SessionPicker {
            sessions: vec![
                session("aaa111", Some("Fix the build"), "/w", "2026-11-02T10:00:00Z"),
                session("bbb222", Some("Write the Docs"), "/w/docs", "2026-11-02T09:00:00Z"),
                session("ccc333", None, "/w", "2026-11-01T09:00:00Z"),
            ],
            ..SessionPicker::default()
        };
        assert_eq!(p.matches().len(), 3);
        p.query = "docs write".into();
        // Both words are marked in the label, in order, whatever their case.
        assert_eq!(p.matches(), [(1, vec![[0, 5], [10, 14]])]);
        p.query = "w/docs".into();
        assert_eq!(p.matches(), [(1, vec![])], "the directory matches, unmarked");
        p.query = "CCC".into();
        assert_eq!(p.matches(), [(2, vec![[8, 11]])], "an untitled session is labeled by its id");
        p.query = "nothing".into();
        assert!(p.matches().is_empty());
        assert_eq!(p.chosen(), None);

        p.query.clear();
        p.selected = 0;
        p.step(-1);
        assert_eq!(p.chosen().unwrap().id, "ccc333", "up from the top wraps to the bottom");
        p.step(1);
        assert_eq!(p.chosen().unwrap().id, "aaa111");
        // Narrowing the search past the highlight keeps one highlighted.
        p.selected = 2;
        p.query = "the".into();
        assert_eq!(p.chosen().unwrap().id, "bbb222");
    }

    #[test]
    fn the_session_picker_says_how_old_each_session_is() {
        let p = SessionPicker { listed_at: unix_seconds("2026-11-02T12:00:00Z"), ..SessionPicker::default() };
        let age = |updated: &str| p.age(&session("s", None, "/w", updated)).unwrap();
        assert_eq!(age("2026-11-02T11:59:30Z"), "now");
        assert_eq!(age("2026-11-02T11:04:00.123Z"), "56m");
        assert_eq!(age("2026-11-02T14:00:00+02:00"), "now", "offsets count");
        assert_eq!(age("2026-11-02T00:00:00Z"), "12h");
        assert_eq!(age("2026-10-30T12:00:00Z"), "3d");
        assert_eq!(age("2026-09-01T12:00:00Z"), "2026-09-01");
        assert_eq!(age("yesterday"), "yesterday");
        assert_eq!(unix_seconds("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(unix_seconds("2000-03-01T00:00:00Z"), Some(951_868_800));
    }

    #[test]
    fn chunks_are_joined_into_messages_and_thoughts() {
        let (mut t, now) = (Transcript::default(), Instant::now());
        t.prompt(&Prompt::text("hi"), now);
        t.apply(&chunk("agent_thought_chunk", "Let me "), now);
        t.apply(&chunk("agent_thought_chunk", "think"), now);
        t.apply(&chunk("agent_message_chunk", "Hello"), now + Duration::from_secs(2));
        t.apply(&chunk("agent_message_chunk", ", world"), now);
        assert_eq!(t.entries.len(), 3);
        let Entry::Thought(thought) = &t.entries[1] else { panic!("{:?}", t.entries[1]) };
        assert_eq!(thought.text, "Let me think");
        assert_eq!(thought.took, Some(Duration::from_secs(2)));
        assert_eq!(t.entries[2], Entry::Agent(Reply { text: "Hello, world".into(), images: vec![] }));
    }

    #[test]
    fn a_command_takes_its_description_under_either_key() {
        let (mut t, now) = (Transcript::default(), Instant::now());
        t.apply(
            &json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "ls", "kind": "execute", "rawInput": {}}),
            now,
        );
        assert_eq!(t.tool("t1").unwrap().summary(), None);
        t.apply(
            &json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1",
                "rawInput": {"command": "ls", "command_description": "List files"}}),
            now,
        );
        assert_eq!(t.tool("t1").unwrap().summary(), Some("List files"));
    }

    #[test]
    fn sands_host_tools_are_known_by_name() {
        assert_eq!(host_tool("mcp__sand__host_run"), Some("host_run"));
        assert_eq!(host_tool("sand-acp: tern_ls"), Some("tern_ls"));
        assert_eq!(host_tool("mcp__other__host_run"), None);
        assert_eq!(host_tool("sand: something_else"), None);
        assert_eq!(host_tool("Bash"), None);
    }

    #[test]
    fn host_calls_follow_acp_metadata_and_structured_invocations() {
        for fields in [
            json!({"_meta": {"tool_name": "mcp__sand__host_run"}}),
            json!({"_meta": {"claudeCode": {"toolName": "mcp__sand-acp__host_run"}}}),
            json!({"rawInput": {"server": "sand", "tool": "host_run", "arguments": {}}}),
            json!({"title": "mcp.sand.host_run", "_meta": {"is_mcp_tool_call": true}}),
        ] {
            let now = Instant::now();
            let mut tool = ToolCall::new("1", now);
            tool.merge(&fields, now);
            tool.merge(&json!({"status": "completed"}), now);
            assert_eq!(tool.host, Some("host_run"));
            assert_eq!(tool.kind, "execute");
        }
        let other = json!({"rawInput": {"server": "other", "tool": "host_run", "arguments": {}}});
        assert_eq!(host_call(&other, "sand: host_run"), None);
        assert_eq!(host_call(&json!({}), "mcp.sand.host_run"), None);
    }

    #[test]
    fn codex_mcp_invocations_show_the_host_command_and_reason() {
        let now = Instant::now();
        let mut tool = ToolCall::new("1", now);
        tool.merge(
            &json!({"title": "Tool: sand-acp/host_run",
            "rawInput": {"server": "sand-acp", "tool": "host_run",
                         "arguments": {"command": "docker ps", "reason": "List containers"}}}),
            now,
        );
        assert_eq!(tool.host, Some("host_run"));
        assert_eq!(tool.kind, "execute");
        assert_eq!(tool.target, Some(("docker ps".into(), TargetKind::Command)));
        assert_eq!(tool.summary(), Some("List containers"));
        assert_eq!(host_tool("Tool: other/host_run"), None);
    }

    #[test]
    fn only_the_outer_terminal_launcher_is_removed() {
        assert_eq!(shell_script("/bin/bash -lc 'bash -lc pwd'").as_deref(), Some("bash -lc pwd"));
        assert_eq!(shell_script("/bin/bash -lc 'echo $0' name"), None);
        assert_eq!(shell_script("bash script.sh"), None);
        assert_eq!(shell_script("bash -lc 'unfinished"), None);
    }

    #[test]
    fn codex_can_send_all_output_with_the_success_status() {
        let (mut t, now) = (Transcript::default(), Instant::now());
        t.apply(
            &json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "kind": "execute",
                "status": "in_progress", "rawInput": {"command": "/bin/bash -lc 'pwd'"}}),
            now,
        );
        t.apply(
            &json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed",
                "_meta": {"terminal_output_delta": {"terminal_id": "t1", "data": "/w\n"},
                          "terminal_exit": {"terminal_id": "t1", "exit_code": 0}}}),
            now,
        );
        let tool = t.tool("t1").unwrap();
        assert_eq!(tool.content, vec![ToolContent::Text("/w\n".into())]);
        // Without terminal_info this might be an explicit shell invocation.
        assert_eq!(tool.target, Some(("/bin/bash -lc 'pwd'".into(), TargetKind::Command)));
    }

    /// As claude-agent-acp 0.119.1 reports a command that runs for seconds.
    #[test]
    fn a_running_commands_output_grows_until_its_result_replaces_it() {
        let (mut t, now) = (Transcript::default(), Instant::now());
        let terminal = json!([{"type": "terminal", "terminalId": "t1"}]);
        t.apply(
            &json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Terminal", "kind": "execute",
                "status": "pending", "rawInput": {}, "content": terminal,
                "_meta": {"terminal_info": {"terminal_id": "t1"}}}),
            now,
        );
        assert!(t.tool("t1").unwrap().content.is_empty());
        let mut says = |key: &str, data: &str| {
            let meta = json!({key: {"terminal_id": "t1", "data": data}});
            t.apply(&json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "_meta": meta}), now);
            t.tool("t1").unwrap().content.clone()
        };
        assert_eq!(says("terminal_output_delta", "one\n"), [ToolContent::Text("one\n".into())]);
        assert_eq!(says("terminal_output_delta", "two\n"), [ToolContent::Text("one\ntwo\n".into())]);
        let whole = [ToolContent::Text("Exit code 3\none\ntwo\nthree".into())];
        assert_eq!(says("terminal_output", "Exit code 3\none\ntwo\nthree"), whole);
        // The result can name the terminal again: the output stays.
        t.apply(
            &json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "failed", "content": terminal,
                "_meta": {"terminal_exit": {"terminal_id": "t1", "exit_code": 3}}}),
            now,
        );
        let tool = t.tool("t1").unwrap();
        assert_eq!((tool.status, tool.content.as_slice()), (ToolStatus::Failed, whole.as_slice()));
    }

    #[test]
    fn terminal_output_takes_the_place_of_earlier_text() {
        let now = Instant::now();
        let mut tool = ToolCall::new("1", now);
        tool.merge(&json!({"content": [{"type": "content", "content": {"type": "text", "text": "Denied"}}]}), now);
        tool.merge(&json!({"_meta": {"terminal_output_delta": {"data": "Denied: not now"}}}), now);
        assert_eq!(tool.content, [ToolContent::Text("Denied: not now".into())]);
    }

    #[test]
    fn tool_calls_merge_their_updates() {
        let (mut t, now) = (Transcript::default(), Instant::now());
        t.apply(
            &json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Run tests", "kind": "execute",
                "status": "pending", "rawInput": {"command": "cargo test"}}),
            now,
        );
        t.apply(&json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "in_progress"}), now);
        let later = now + Duration::from_millis(1500);
        t.apply(
            &json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed",
                "rawOutput": {"aggregated_output": "duplicate"},
                "content": [{"type": "content", "content": {"type": "text", "text": "ok"}},
                            {"type": "diff", "path": "/w/a.rs", "oldText": "a", "newText": "b"},
                            {"type": "terminal", "terminalId": "x"}]}),
            later,
        );
        assert_eq!(t.entries.len(), 1);
        let tool = t.tool("t1").unwrap();
        assert_eq!(tool.title, "Run tests");
        assert_eq!(tool.status, ToolStatus::Done);
        assert_eq!(tool.target, Some(("cargo test".into(), TargetKind::Command)));
        assert_eq!(tool.finished, Some(later));
        assert_eq!(
            tool.content,
            vec![
                ToolContent::Text("ok".into()),
                ToolContent::Diff { path: "/w/a.rs".into(), old: Some("a".into()), new: "b".into() }
            ]
        );
    }

    #[test]
    fn targets_come_from_input_or_locations() {
        let loc = json!([{"path": "/w/src/main.rs", "line": 12}]);
        assert_eq!(target(&json!({}), &loc), Some(("/w/src/main.rs:12".into(), TargetKind::Path)));
        assert_eq!(target(&json!({"pattern": "fn main"}), &Value::Null), Some(("fn main".into(), TargetKind::Pattern)));
        assert_eq!(target(&json!({"command": ["ls", "-la"]}), &loc), Some(("ls -la".into(), TargetKind::Command)));
        assert_eq!(
            target(&json!({"url": "https://x.dev"}), &Value::Null),
            Some(("https://x.dev".into(), TargetKind::Query))
        );
        assert_eq!(target(&json!({"other": 1}), &Value::Null), None);
    }

    #[test]
    fn permissions_pick_the_matching_option_and_mark_the_tool() {
        let (mut t, now) = (Transcript::default(), Instant::now());
        let params = json!({"sessionId": "s", "toolCall": {"toolCallId": "t1", "title": "rm -rf build", "kind": "execute"},
            "options": [{"optionId": "yes", "name": "Allow", "kind": "allow_once"},
                        {"optionId": "always", "name": "Always allow", "kind": "allow_always"},
                        {"optionId": "no", "name": "Reject", "kind": "reject_once"}]});
        t.ask(json!(7), &params, now);
        assert_eq!(t.permission.as_ref().unwrap().tool, "t1");
        assert_eq!(t.answer(Approval::Always), Some((json!(7), Some("always".into()))));
        assert_eq!(t.tool("t1").unwrap().approval, Some(Approval::Always));
        assert!(t.permission.is_none());

        t.ask(json!(8), &params, now);
        assert_eq!(t.answer(Approval::Denied), Some((json!(8), Some("no".into()))));
        assert_eq!(t.tool("t1").unwrap().approval, Some(Approval::Denied));
        assert_eq!(t.answer(Approval::Once), None);
    }

    #[test]
    fn an_offered_only_always_option_is_recorded_as_always() {
        let (mut t, now) = (Transcript::default(), Instant::now());
        let params = json!({"toolCall": {"toolCallId": "t"},
            "options": [{"optionId": "a", "name": "Always", "kind": "allow_always"}]});
        t.ask(json!(1), &params, now);
        assert_eq!(t.answer(Approval::Once), Some((json!(1), Some("a".into()))));
        assert_eq!(t.tool("t").unwrap().approval, Some(Approval::Always));
    }

    #[test]
    fn a_turn_end_settles_open_tools_and_says_why() {
        let (mut t, now) = (Transcript::default(), Instant::now());
        t.prompt(&Prompt::text("go"), now);
        t.apply(&json!({"sessionUpdate": "tool_call", "toolCallId": "t", "status": "in_progress"}), now);
        t.apply(&json!({"sessionUpdate": "usage_update", "used": 64000, "size": 200000, "cost": {"amount": 0.25, "currency": "USD"}}), now);
        let later = now + Duration::from_secs(3);
        t.turn_ended(Some("cancelled"), &json!({"inputTokens": 1000, "outputTokens": 200}), later);
        assert_eq!(t.tool("t").unwrap().status, ToolStatus::Cancelled);
        assert_eq!(
            t.entries.last(),
            Some(&Entry::TurnEnd(TurnUsage {
                took: Duration::from_secs(3),
                tokens: Some(1200),
                cost: Some(0.25),
                stopped: Some("Interrupted".into())
            }))
        );
        assert_eq!((t.context, t.turn), (Some((64000, 200000)), Turn::Idle));
        // A response without a turn in flight adds nothing.
        t.turn_ended(Some("end_turn"), &Value::Null, now);
        assert_eq!(t.entries.len(), 3);
    }

    #[test]
    fn subscription_limits_come_with_the_usage_updates() {
        let now = Instant::now();
        let mut t = Transcript::default();
        t.apply(&json!({"sessionUpdate": "usage_update", "used": 1, "size": 2}), now);
        assert_eq!(t.limits, None);
        let event = |kind: &str, used: f64| {
            json!({"sessionUpdate": "usage_update", "used": 1, "size": 2,
                "_meta": {"_claude/rateLimit": {"status": "allowed", "rateLimitType": kind, "utilization": used, "resetsAt": 1793642400}}})
        };
        t.apply(&event("five_hour", 0.235), now);
        assert_eq!(t.limits.as_ref().unwrap().windows[0].used.round(), 24.0);
        let mut partial = event("five_hour", 0.3);
        partial["_meta"]["_claude/rateLimit"]["resetsAt"] = Value::Null;
        t.apply(&partial, now);
        let window = &t.limits.as_ref().unwrap().windows[0];
        assert_eq!((window.used, window.resets_at), (30.0, Some(1793642400)));
        t.apply(&event("seven_day", 0.9), now);
        t.apply(&event("seven_day_opus", 0.5), now);
        assert_eq!(t.limits.unwrap().windows[1].used.round(), 90.0);
    }

    #[test]
    fn setup_steps_follow_the_log() {
        let now = Instant::now();
        let mut setup = Setup::new(now);
        setup.log(Line::Step("Looking for an existing sandbox".into()), now);
        setup.log(Line::Info("found 'claude-app'".into()), now);
        setup.log(Line::Step("Starting the sandbox".into()), now + Duration::from_secs(1));
        setup.log(Line::Wait("waiting for the sandbox".into()), now);
        setup.log(Line::Warn("newer image".into()), now);
        setup.log(Line::Ok("sandbox is running".into()), now + Duration::from_secs(4));
        let titles: Vec<(&str, StepStatus)> = setup.steps.iter().map(|s| (s.title.as_str(), s.status)).collect();
        assert_eq!(
            titles,
            [
                ("Looking for an existing sandbox", StepStatus::Done),
                ("Starting the sandbox", StepStatus::Running),
                ("newer image", StepStatus::Warned)
            ]
        );
        assert_eq!(setup.steps[0].took, Some(Duration::from_secs(1)));
        assert_eq!(setup.steps[1].notes, ["sandbox is running"]);
        assert_eq!(setup.steps[1].waiting, None);
        setup.log(Line::Output("boom\n".into()), now);
        setup.log(Line::Error("`sbx run` failed".into()), now);
        assert!(setup.failed());
        assert_eq!(setup.steps[1].output.as_deref(), Some("boom\n"));
        setup.finish(now + Duration::from_secs(5));
        assert_eq!(setup.took, Some(Duration::from_secs(5)));
    }

    #[test]
    fn plan_modes_and_commands_are_kept() {
        let (mut t, now) = (Transcript::default(), Instant::now());
        t.apply(
            &json!({"sessionUpdate": "plan", "entries": [{"content": "Read", "status": "completed", "priority": "high"},
                                                          {"content": "Fix", "status": "in_progress"}]}),
            now,
        );
        assert_eq!(t.plan.len(), 2);
        assert_eq!(t.plan[1], PlanEntry { content: "Fix".into(), status: "in_progress".into() });
        t.modes = vec![
            Choice { description: None, id: "default".into(), name: "Default".into() },
            Choice { description: None, id: "plan".into(), name: "Plan".into() },
        ];
        t.apply(&json!({"sessionUpdate": "current_mode_update", "currentModeId": "plan"}), now);
        assert_eq!(t.mode_name(), Some("Plan"));
        assert_eq!(t.next_mode().as_deref(), Some("default"));
        t.apply(
            &json!({"sessionUpdate": "available_commands_update", "availableCommands": [
                {"name": "init", "description": "Write CLAUDE.md"},
                {"name": "review", "description": "Review a PR", "input": {"hint": "PR number"}}]}),
            now,
        );
        assert_eq!(t.commands.len(), 2);
        assert_eq!((t.commands[0].name.as_str(), t.commands[0].description.as_str()), ("init", "Write CLAUDE.md"));
        assert_eq!(t.commands[1].hint.as_deref(), Some("PR number"));
    }

    #[test]
    fn a_commands_description_keeps_its_lines_without_blanks() {
        let mut t = Transcript::default();
        t.apply(
            &json!({"sessionUpdate": "available_commands_update", "availableCommands": [
                {"name": "api", "description": "Reference.\nTRIGGER: first\r\n\n  SKIP: never\n", "input": {"hint": "a\nb"}}]}),
            Instant::now(),
        );
        assert_eq!(t.commands[0].description, "Reference.\nTRIGGER: first\nSKIP: never");
        assert_eq!(t.commands[0].hint.as_deref(), Some("a b"));
    }

    #[test]
    fn model_and_effort_come_from_config_options_or_models() {
        let (mut t, now) = (Transcript::default(), Instant::now());
        t.set_models(&json!({"currentModelId": "sonnet", "availableModels": [
            {"modelId": "sonnet", "name": "Sonnet 5.5"}, {"modelId": "opus", "name": "Opus 5.5"}]}));
        assert_eq!((t.model_name(), t.effort_name()), (Some("Sonnet 5.5"), None));
        t.apply(
            &json!({"sessionUpdate": "config_option_update", "configOptions": [
                {"id": "model", "name": "Model", "category": "model", "type": "select", "currentValue": "opus",
                 "options": [{"group": "Claude", "name": "Claude", "options": [
                    {"value": "opus", "name": "Opus 5.5"}, {"value": "haiku", "name": "Haiku 5.5"}]}]},
                {"id": "effort", "name": "Effort", "category": "thought_level", "type": "select", "currentValue": "high",
                 "options": [{"value": "low", "name": "low"}, {"value": "high", "name": "high"}]}]}),
            now,
        );
        assert_eq!((t.model_name(), t.effort_name()), (Some("Opus 5.5"), Some("high")));
        assert_eq!(t.option(Setting::Model).map(|o| o.choices.len()), Some(2));
    }
}
